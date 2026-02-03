use anyhow::Result;
use db::sqlez::domain::Domain;
use db::sqlez::thread_safe_connection::ThreadSafeConnection;
use db::sqlez_macros::sql;
use std::ops::Deref;

pub enum LocalHistoryDomain {}

impl Domain for LocalHistoryDomain {
    const NAME: &'static str = "local_history";
    const MIGRATIONS: &'static [&'static str] = &[
        sql!(
            CREATE TABLE content_blobs (
                hash BLOB PRIMARY KEY,
                content BLOB NOT NULL,
                size INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE history_entries (
                id INTEGER PRIMARY KEY,
                path_hash BLOB NOT NULL,
                path TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                content_hash BLOB NOT NULL,
                FOREIGN KEY(content_hash) REFERENCES content_blobs(hash)
            );

            CREATE INDEX idx_history_path ON history_entries(path_hash, timestamp DESC);
        ),
        sql!(
            ALTER TABLE history_entries ADD COLUMN label TEXT;
        ),
    ];
}

pub struct LocalHistoryDb(ThreadSafeConnection);

impl LocalHistoryDb {
    pub fn new(connection: ThreadSafeConnection) -> Self {
        Self(connection)
    }

    pub async fn open() -> Self {
        let db_dir = db::database_dir().join("local_history");
        let connection = db::open_db::<LocalHistoryDomain>(&db_dir, "local_history").await;
        Self::new(connection)
    }

    pub async fn open_at(db_dir: std::path::PathBuf) -> Self {
        let connection = db::open_db::<LocalHistoryDomain>(&db_dir, "local_history").await;
        Self::new(connection)
    }

    pub async fn write_snapshot(
        &self,
        path: String,
        path_hash: Vec<u8>,
        content_hash: Vec<u8>,
        content: Vec<u8>,
        timestamp: i64,
    ) -> Result<()> {
        self.0
            .write(move |conn| {
                let content_size = content.len() as i64;
                if conn.select_row_bound::<Vec<u8>, Vec<u8>>(sql!(
                    SELECT content_hash
                    FROM history_entries
                    WHERE path_hash = ?1
                    ORDER BY timestamp DESC
                    LIMIT 1
                ))?(path_hash.clone())?
                .as_ref()
                .is_some_and(|last_hash| last_hash == &content_hash)
                {
                    return Ok(());
                }

                conn.exec_bound(sql!(
                    INSERT OR IGNORE INTO content_blobs (hash, content, size, created_at)
                    VALUES (?1, ?2, ?3, ?4)
                ))?((content_hash.clone(), content, content_size, timestamp))?;

                conn.exec_bound(sql!(
                    INSERT INTO history_entries (path_hash, path, timestamp, content_hash)
                    VALUES (?1, ?2, ?3, ?4)
                ))?((path_hash.clone(), path, timestamp, content_hash))?;

                const MAX_ENTRIES_PER_FILE: i64 = 500;
                const LIMIT_ALL: i64 = i64::MAX;
                conn.exec_bound(sql!(
                    DELETE FROM history_entries WHERE id IN (
                        SELECT id FROM history_entries WHERE path_hash = ?1
                        ORDER BY timestamp DESC LIMIT ?2 OFFSET ?3
                    )
                ))?((path_hash, LIMIT_ALL, MAX_ENTRIES_PER_FILE))?;

                Ok(())
            })
            .await
    }

    pub async fn gc_unreferenced_blobs(&self) -> Result<()> {
        self.0
            .write(|conn| {
                conn.exec(sql!(
                    DELETE FROM content_blobs
                    WHERE hash NOT IN (SELECT DISTINCT content_hash FROM history_entries)
                ))?()?;
                Ok(())
            })
            .await
    }

    pub async fn list_entries(
        &self,
        path_hash: Vec<u8>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<(i64, i64, Vec<u8>, Option<String>)>> {
        self.0
            .write(move |conn| {
                conn.select_bound::<(Vec<u8>, i64, i64), (i64, i64, Vec<u8>, Option<String>)>(
                    sql!(
                        SELECT id, timestamp, content_hash, label
                        FROM history_entries
                        WHERE path_hash = ?1
                        ORDER BY timestamp DESC
                        LIMIT ?2 OFFSET ?3
                    ),
                )?((path_hash, limit, offset))
            })
            .await
    }

    pub async fn update_label(&self, id: i64, label: Option<String>) -> Result<()> {
        self.0
            .write(move |conn| {
                conn.exec_bound(sql!(
                    UPDATE history_entries
                    SET label = ?2
                    WHERE id = ?1
                ))?((id, label))?;
                Ok(())
            })
            .await
    }

    pub async fn delete_entry(&self, id: i64) -> Result<()> {
        self.0
            .write(move |conn| {
                conn.exec_bound(sql!(
                    DELETE FROM history_entries
                    WHERE id = ?1
                ))?(id)?;
                Ok(())
            })
            .await
    }

    pub async fn read_compressed_blob(&self, content_hash: Vec<u8>) -> Result<Option<Vec<u8>>> {
        self.0
            .write(move |conn| {
                conn.select_row_bound::<Vec<u8>, Vec<u8>>(sql!(
                    SELECT content
                    FROM content_blobs
                    WHERE hash = ?1
                    LIMIT 1
                ))?(content_hash)
            })
            .await
    }
}

impl Deref for LocalHistoryDb {
    type Target = ThreadSafeConnection;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
