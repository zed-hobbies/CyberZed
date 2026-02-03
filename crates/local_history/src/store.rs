use crate::db::LocalHistoryDb;
use anyhow::Result;
use gpui::{App, AppContext, Global, Task};
use language::Buffer;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use util::ResultExt;

#[derive(Clone)]
pub struct LocalHistoryEntry {
    pub id: i64,
    pub timestamp: i64,
    pub content_hash: Vec<u8>,
    pub label: Option<String>,
}

pub struct LocalHistoryStore {
    tx: smol::channel::Sender<DbRequest>,
}

impl Global for LocalHistoryStore {}

enum DbRequest {
    SaveSnapshot {
        db_dir: PathBuf,
        path: PathBuf,
        content: String,
        timestamp: i64,
    },
    ListEntries {
        db_dir: PathBuf,
        path_hash: Vec<u8>,
        offset: i64,
        limit: i64,
        reply: smol::channel::Sender<Result<Vec<LocalHistoryEntry>>>,
    },
    LoadSnapshot {
        db_dir: PathBuf,
        content_hash: Vec<u8>,
        reply: smol::channel::Sender<Result<Option<String>>>,
    },
    UpdateLabel {
        db_dir: PathBuf,
        id: i64,
        label: Option<String>,
        reply: smol::channel::Sender<Result<()>>,
    },
    DeleteEntry {
        db_dir: PathBuf,
        id: i64,
        reply: smol::channel::Sender<Result<()>>,
    },
}

impl LocalHistoryStore {
    pub fn new(_cx: &mut App) -> Self {
        let (tx, rx) = smol::channel::unbounded::<DbRequest>();
        std::thread::spawn(move || {
            smol::block_on(async move {
                let mut dbs: HashMap<PathBuf, Arc<LocalHistoryDb>> = HashMap::new();
                let mut saves_since_gc: u64 = 0;
                const GC_EVERY_N_SAVES: u64 = 200;
                while let Ok(req) = rx.recv().await {
                    match req {
                        DbRequest::SaveSnapshot {
                            db_dir,
                            path,
                            content,
                            timestamp,
                        } => {
                            let db = Self::db_for_dir(&mut dbs, db_dir).await;
                            if let Err(e) =
                                Self::process_save(db.clone(), path, content, timestamp).await
                            {
                                log::error!("Failed to save local history: {:?}", e);
                            } else {
                                saves_since_gc += 1;
                                if saves_since_gc >= GC_EVERY_N_SAVES {
                                    saves_since_gc = 0;
                                    db.gc_unreferenced_blobs().await.log_err();
                                }
                            }
                        }
                        DbRequest::ListEntries {
                            db_dir,
                            path_hash,
                            offset,
                            limit,
                            reply,
                        } => {
                            let db = Self::db_for_dir(&mut dbs, db_dir).await;
                            let result =
                                db.list_entries(path_hash, offset, limit).await.map(|rows| {
                                    rows.into_iter()
                                        .map(|(id, ts, hash, label)| LocalHistoryEntry {
                                            id,
                                            timestamp: ts,
                                            content_hash: hash,
                                            label,
                                        })
                                        .collect()
                                });
                            let _ = reply.send(result).await;
                        }
                        DbRequest::LoadSnapshot {
                            db_dir,
                            content_hash,
                            reply,
                        } => {
                            let db = Self::db_for_dir(&mut dbs, db_dir).await;
                            let result = Self::process_load(db.clone(), content_hash).await;
                            let _ = reply.send(result).await;
                        }
                        DbRequest::UpdateLabel {
                            db_dir,
                            id,
                            label,
                            reply,
                        } => {
                            let db = Self::db_for_dir(&mut dbs, db_dir).await;
                            let result = db.update_label(id, label).await;
                            let _ = reply.send(result).await;
                        }
                        DbRequest::DeleteEntry { db_dir, id, reply } => {
                            let db = Self::db_for_dir(&mut dbs, db_dir).await;
                            let result = match db.delete_entry(id).await {
                                Ok(()) => db.gc_unreferenced_blobs().await,
                                Err(e) => Err(e),
                            };
                            let _ = reply.send(result).await;
                        }
                    }
                }
            });
        });
        Self { tx }
    }

    pub fn save_buffer(&self, buffer: &Buffer, worktree_root: &Path, _cx: &App) {
        let Some(file) = buffer.file() else { return };
        if !file.is_local() {
            return;
        }
        let db_dir = Self::db_dir_for_worktree_root(worktree_root);
        let root_name = worktree_root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "worktree".to_string());
        let history_key_path = PathBuf::from(root_name).join(file.path().as_std_path());
        log::info!(
            "local_history save snapshot: key_path={} db_dir={}",
            history_key_path.to_string_lossy(),
            db_dir.to_string_lossy()
        );
        let req = DbRequest::SaveSnapshot {
            db_dir,
            path: history_key_path,
            content: buffer.as_rope().clone().to_string(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64,
        };
        self.tx.try_send(req).log_err();
    }

    pub fn list_entries(
        &self,
        path: PathBuf,
        worktree_root: &Path,
        offset: i64,
        limit: i64,
        cx: &App,
    ) -> Task<Result<Vec<LocalHistoryEntry>>> {
        let (reply_tx, reply_rx) = smol::channel::bounded(1);
        let db_dir = Self::db_dir_for_worktree_root(worktree_root);
        let path_hash = Self::sha256_bytes(Self::path_key(&path).as_bytes());
        let _ = self.tx.try_send(DbRequest::ListEntries {
            db_dir,
            path_hash,
            offset,
            limit,
            reply: reply_tx,
        });
        cx.background_spawn(async move {
            reply_rx
                .recv()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("DB worker gone")))
        })
    }

    pub fn load_snapshot_text(
        &self,
        content_hash: Vec<u8>,
        worktree_root: &Path,
        cx: &App,
    ) -> Task<Result<Option<String>>> {
        let (reply_tx, reply_rx) = smol::channel::bounded(1);
        let db_dir = Self::db_dir_for_worktree_root(worktree_root);
        let _ = self.tx.try_send(DbRequest::LoadSnapshot {
            db_dir,
            content_hash,
            reply: reply_tx,
        });
        cx.background_spawn(async move {
            reply_rx
                .recv()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("DB worker gone")))
        })
    }

    pub fn update_label(
        &self,
        id: i64,
        label: Option<String>,
        worktree_root: &Path,
        cx: &App,
    ) -> Task<Result<()>> {
        let (reply_tx, reply_rx) = smol::channel::bounded(1);
        let db_dir = Self::db_dir_for_worktree_root(worktree_root);
        let _ = self.tx.try_send(DbRequest::UpdateLabel {
            db_dir,
            id,
            label,
            reply: reply_tx,
        });
        cx.background_spawn(async move {
            reply_rx
                .recv()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("DB worker gone")))
        })
    }

    pub fn delete_entry(&self, id: i64, worktree_root: &Path, cx: &App) -> Task<Result<()>> {
        let (reply_tx, reply_rx) = smol::channel::bounded(1);
        let db_dir = Self::db_dir_for_worktree_root(worktree_root);
        let _ = self.tx.try_send(DbRequest::DeleteEntry {
            db_dir,
            id,
            reply: reply_tx,
        });
        cx.background_spawn(async move {
            reply_rx
                .recv()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("DB worker gone")))
        })
    }

    async fn process_save(
        db: Arc<LocalHistoryDb>,
        path: PathBuf,
        content: String,
        timestamp: i64,
    ) -> Result<()> {
        let path_str = path.to_string_lossy().to_string();
        let path_hash = Self::sha256_bytes(Self::path_key(&path).as_bytes());
        let content_hash = Self::sha256_bytes(content.as_bytes());
        let compressed = zstd::stream::encode_all(content.as_bytes(), 3)?;
        db.write_snapshot(path_str, path_hash, content_hash, compressed, timestamp)
            .await
    }

    async fn process_load(
        db: Arc<LocalHistoryDb>,
        content_hash: Vec<u8>,
    ) -> Result<Option<String>> {
        let Some(bytes) = db.read_compressed_blob(content_hash).await? else {
            return Ok(None);
        };
        let text = zstd::stream::decode_all(bytes.as_slice())?;
        Ok(Some(String::from_utf8_lossy(&text).to_string()))
    }

    fn sha256_bytes(data: &[u8]) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher.finalize().to_vec()
    }

    async fn db_for_dir(
        dbs: &mut HashMap<PathBuf, Arc<LocalHistoryDb>>,
        db_dir: PathBuf,
    ) -> Arc<LocalHistoryDb> {
        if let Some(db) = dbs.get(&db_dir) {
            return db.clone();
        }
        std::fs::create_dir_all(&db_dir).log_err();
        let db = Arc::new(LocalHistoryDb::open_at(db_dir.clone()).await);
        dbs.insert(db_dir, db.clone());
        db
    }

    fn db_dir_for_worktree_root(worktree_root: &Path) -> PathBuf {
        worktree_root
            .join(".zed")
            .join("cyberslaver")
            .join("local_history")
    }

    fn path_key(path: &PathBuf) -> String {
        let s = path.to_string_lossy().to_string();
        #[cfg(windows)]
        {
            return s.replace('/', "\\").to_lowercase();
        }
        #[cfg(not(windows))]
        s
    }
}
