use anyhow::Result;
use buffer_diff::BufferDiff;
use editor::{Editor, EditorEvent, MultiBuffer};
use futures::{FutureExt as _, select_biased};
use gpui::{
    AnyElement, App, AsyncApp, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    Render, ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, Window, actions,
    uniform_list,
};
use language::{self, Buffer, Point};
use local_history::{LocalHistoryEntry, LocalHistoryStore};
use postage::{
    prelude::{Sink, Stream},
    watch,
};
use project::{Project, ProjectPath};
use std::{any::TypeId, path::PathBuf, pin::pin, sync::Arc, time::Duration};
use time::OffsetDateTime;
use ui::{Color, Icon, IconName, Label, ListItem, SharedString, prelude::*};
use util::ResultExt;
use workspace::{
    Item, Workspace,
    item::{ItemEvent, SaveOptions, TabContentParams},
    searchable::SearchableItemHandle,
};

actions!(local_history_ui, [OpenSelectedSnapshot, LoadMore]);

const PAGE_SIZE: i64 = 50;
const DIFF_RECALCULATE_DEBOUNCE: Duration = Duration::from_millis(250);

pub fn init(cx: &mut App) {}

pub struct LocalHistoryView {
    project_path: ProjectPath,
    abs_path: PathBuf,
    history_key_path: PathBuf,
    worktree_root: PathBuf,
    entries: Vec<LocalHistoryEntry>,
    workspace: WeakEntity<Workspace>,
    selected_entry: Option<usize>,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    loading_more: bool,
    has_more: bool,
}

impl LocalHistoryView {
    pub fn open(
        project_path: ProjectPath,
        abs_path: PathBuf,
        worktree_root: PathBuf,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(store) = cx.try_global::<LocalHistoryStore>() else {
            return;
        };
        let history_key_path = local_history_key_path(&worktree_root, &project_path);
        let initial_entries_task =
            store.list_entries(history_key_path.clone(), &worktree_root, 0, PAGE_SIZE, cx);

        window
            .spawn(cx, async move |cx| {
                let entries = initial_entries_task.await.log_err().unwrap_or_default();

                workspace
                    .update_in(cx, |workspace, window, cx| {
                        let view = cx.new(|cx| {
                            LocalHistoryView::new(
                                project_path,
                                abs_path,
                                history_key_path,
                                worktree_root,
                                entries,
                                workspace.weak_handle(),
                                cx,
                            )
                        });
                        let pane = workspace.active_pane();
                        pane.update(cx, |pane, cx| {
                            pane.add_item(Box::new(view), true, true, None, window, cx)
                        });
                    })
                    .log_err();
            })
            .detach();
    }

    fn new(
        project_path: ProjectPath,
        abs_path: PathBuf,
        history_key_path: PathBuf,
        worktree_root: PathBuf,
        entries: Vec<LocalHistoryEntry>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let scroll_handle = UniformListScrollHandle::new();
        let has_more = entries.len() as i64 >= PAGE_SIZE;
        Self {
            project_path,
            abs_path,
            history_key_path,
            worktree_root,
            entries,
            workspace,
            selected_entry: None,
            scroll_handle,
            focus_handle,
            loading_more: false,
            has_more,
        }
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading_more || !self.has_more {
            return;
        }
        self.loading_more = true;
        cx.notify();

        let offset = self.entries.len() as i64;
        let history_key_path = self.history_key_path.clone();
        let worktree_root = self.worktree_root.clone();
        let store = cx.try_global::<LocalHistoryStore>();
        let Some(store) = store else {
            self.loading_more = false;
            self.has_more = false;
            cx.notify();
            return;
        };

        let task = store.list_entries(history_key_path, &worktree_root, offset, PAGE_SIZE, cx);
        let this = cx.weak_entity();
        window
            .spawn(cx, async move |cx| {
                let more = task.await.unwrap_or_default();
                this.update(cx, |this, cx| {
                    this.loading_more = false;
                    this.has_more = more.len() as i64 >= PAGE_SIZE;
                    this.entries.extend(more);
                    cx.notify();
                })
                .ok();
            })
            .detach();
    }

    fn select_ix(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.selected_entry = ix;
        if let Some(ix) = ix {
            self.scroll_handle.scroll_to_item(ix, ScrollStrategy::Top);
        }
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_entry else {
            return;
        };
        let Some(entry) = self.entries.get(ix).cloned() else {
            return;
        };
        self.open_diff(entry, window, cx);
    }

    fn open_diff(&mut self, entry: LocalHistoryEntry, window: &mut Window, cx: &mut Context<Self>) {
        let Some(store) = cx.try_global::<LocalHistoryStore>() else {
            return;
        };
        let workspace = self.workspace.clone();
        let project_path = self.project_path.clone();
        let abs_path = self.abs_path.clone();
        let worktree_root = self.worktree_root.clone();

        let snapshot_task =
            store.load_snapshot_text(entry.content_hash.clone(), &worktree_root, cx);

        window
            .spawn(cx, async move |cx| {
                let Some(snapshot_text) = snapshot_task.await.log_err().flatten() else {
                    return;
                };
                let open_task = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_path(project_path.clone(), None, false, window, cx)
                    })
                    .ok();
                let Some(open_task) = open_task else { return };
                let Some(item) = open_task.await.log_err() else {
                    return;
                };
                let Some(editor) = item.downcast::<Editor>() else {
                    return;
                };
                let Some(source_buffer) =
                    editor.read_with(cx, |e: &Editor, cx| e.buffer().read(cx).as_singleton())
                else {
                    return;
                };
                workspace
                    .update_in(cx, |_ws, window, cx| {
                        LocalHistoryDiffView::open(
                            abs_path,
                            source_buffer,
                            snapshot_text,
                            workspace.clone(),
                            window,
                            cx,
                        );
                    })
                    .ok();
            })
            .detach();
    }
}

fn local_history_key_path(worktree_root: &PathBuf, project_path: &ProjectPath) -> PathBuf {
    let root_name = worktree_root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "worktree".to_string());
    PathBuf::from(root_name).join(project_path.path.as_std_path())
}

impl EventEmitter<ItemEvent> for LocalHistoryView {}

impl Focusable for LocalHistoryView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for LocalHistoryView {
    type Event = ItemEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::RotateCcw).color(Color::Muted))
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, _cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), _cx)).into_any_element()
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Local History".into()
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(self.abs_path.to_string_lossy().to_string().into())
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn save(
        &mut self,
        _options: SaveOptions,
        _project: Entity<Project>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn as_searchable(
        &self,
        _handle: &Entity<Self>,
        _cx: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        None
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        (type_id == TypeId::of::<Self>()).then(|| self_handle.clone().into_any())
    }
}

impl Render for LocalHistoryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.entries.len();
        let view = cx.weak_entity();
        let list = uniform_list("local-history-list", count, move |range, window, cx| {
            let Some(view) = view.upgrade() else {
                return Vec::new();
            };
            view.update(cx, |this, cx| {
                let mut items = Vec::with_capacity(range.end - range.start);
                for ix in range {
                    if let Some(entry) = this.entries.get(ix) {
                        let ts = time_format::format_localized_timestamp(
                            OffsetDateTime::from_unix_timestamp(entry.timestamp / 1000)
                                .unwrap_or_else(|_| OffsetDateTime::UNIX_EPOCH),
                            OffsetDateTime::now_utc(),
                            time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC),
                            time_format::TimestampFormat::Relative,
                        );
                        items.push(
                            ListItem::new(("local_history", ix))
                                .toggle_state(Some(ix) == this.selected_entry)
                                .on_click(cx.listener(move |this, _evt, _window, cx| {
                                    this.select_ix(Some(ix), cx)
                                }))
                                .child(Label::new(ts).into_any_element())
                                .into_any_element(),
                        );
                    }
                }
                items
            })
        })
        .flex_1()
        .size_full()
        .track_scroll(&self.scroll_handle);

        v_flex()
            .size_full()
            .child(list)
            .on_action(
                cx.listener(|this, _: &OpenSelectedSnapshot, window, cx| this.confirm(window, cx)),
            )
            .on_action(cx.listener(|this, _: &LoadMore, window, cx| this.load_more(window, cx)))
            .into_any_element()
    }
}

pub struct LocalHistoryDiffView {
    diff_editor: Entity<Editor>,
    title: SharedString,
    path: SharedString,
    _recalculate_task: Task<Result<()>>,
    buffer_changes_tx: watch::Sender<()>,
}

impl LocalHistoryDiffView {
    pub fn open(
        abs_path: PathBuf,
        source_buffer: Entity<Buffer>,
        snapshot_text: String,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let source_snapshot = source_buffer.read(cx).snapshot();
        let diff_buffer = cx.new(|cx| BufferDiff::new(&source_snapshot.text, cx));
        let snapshot_buffer = build_snapshot_buffer(snapshot_text, &source_buffer, cx);

        window
            .spawn(cx, async move |cx| {
                update_diff_buffer(&diff_buffer, &source_buffer, &snapshot_buffer, cx).await?;
                workspace.update_in(cx, |workspace, window, cx| {
                    let project = workspace.project().clone();
                    let view = cx.new(|cx| {
                        LocalHistoryDiffView::new(
                            abs_path,
                            source_buffer,
                            snapshot_buffer,
                            diff_buffer,
                            project,
                            window,
                            cx,
                        )
                    });
                    let pane = workspace.active_pane();
                    pane.update(cx, |pane, cx| {
                        pane.add_item(Box::new(view), true, true, None, window, cx)
                    });
                })?;
                Ok::<(), anyhow::Error>(())
            })
            .detach_and_log_err(cx);
    }

    fn new(
        abs_path: PathBuf,
        source_buffer: Entity<Buffer>,
        snapshot_buffer: Entity<Buffer>,
        diff_buffer: Entity<BufferDiff>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let multibuffer = cx.new(|cx| {
            let mut mb = MultiBuffer::new(language::Capability::ReadWrite);
            let max = source_buffer.read(cx).snapshot().max_point();
            mb.push_excerpts(
                source_buffer.clone(),
                [editor::ExcerptRange::new(Point::new(0, 0)..max)],
                cx,
            );
            mb.add_diff(diff_buffer.clone(), cx);
            mb
        });
        let diff_editor = cx.new(|cx| {
            let mut editor = Editor::for_multibuffer(multibuffer, Some(project), window, cx);
            editor.start_temporary_diff_override();
            editor.disable_diagnostics(cx);
            editor.set_expand_all_diff_hunks(cx);
            editor.set_render_diff_hunk_controls(
                Arc::new(|_, _, _, _, _, _, _, _| gpui::Empty.into_any_element()),
                cx,
            );
            editor
        });

        let (buffer_changes_tx, mut buffer_changes_rx) = watch::channel::<()>();
        cx.subscribe(&source_buffer, move |this, _, event, _| match event {
            language::BufferEvent::Edited
            | language::BufferEvent::Reparsed
            | language::BufferEvent::Reloaded => {
                *this.buffer_changes_tx.borrow_mut() = ();
            }
            _ => {}
        })
        .detach();

        let title = format!(
            "Local History ↔ {}",
            abs_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
        )
        .into();
        let path = abs_path.to_string_lossy().to_string().into();

        let recalc = cx.spawn(async move |this, cx| {
            while buffer_changes_rx.recv().await.is_some() {
                loop {
                    let mut timer = cx
                        .background_executor()
                        .timer(DIFF_RECALCULATE_DEBOUNCE)
                        .fuse();
                    let mut recv = pin!(buffer_changes_rx.recv().fuse());
                    select_biased! {
                        _ = timer => break,
                        _ = recv => continue,
                    }
                }
                update_diff_buffer(&diff_buffer, &source_buffer, &snapshot_buffer, cx).await?;
            }
            Ok(())
        });

        Self {
            diff_editor,
            title,
            path,
            _recalculate_task: recalc,
            buffer_changes_tx,
        }
    }
}

fn build_snapshot_buffer(
    text: String,
    source_buffer: &Entity<Buffer>,
    cx: &mut App,
) -> Entity<Buffer> {
    let snapshot = source_buffer.read(cx).snapshot();
    cx.new(|cx| {
        let mut buffer = language::Buffer::local(snapshot.text(), cx);
        let language = source_buffer.read(cx).language().cloned();
        buffer.set_language(language, cx);
        let max = snapshot.max_point();
        let start = snapshot.point_to_offset(Point::new(0, 0));
        let end = snapshot.point_to_offset(max);
        buffer.edit([(start..end, text)], None, cx);
        buffer
    })
}

async fn update_diff_buffer(
    diff: &Entity<BufferDiff>,
    source_buffer: &Entity<Buffer>,
    snapshot_buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let source_snapshot = source_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let language = source_snapshot.language().cloned();
    let language_registry = source_buffer.read_with(cx, |buffer, _| buffer.language_registry());

    let base_snapshot = snapshot_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let base_text = base_snapshot.text();

    let update = diff
        .update(cx, |diff, cx| {
            diff.update_diff(
                source_snapshot.text.clone(),
                Some(Arc::from(base_text.as_str())),
                Some(true),
                language.clone(),
                cx,
            )
        })
        .await;

    diff.update(cx, |diff, cx| {
        diff.language_changed(language, language_registry, cx);
        diff.set_snapshot(update, &source_snapshot.text, cx)
    })
    .await;
    Ok(())
}

impl EventEmitter<EditorEvent> for LocalHistoryDiffView {}

impl Focusable for LocalHistoryDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.diff_editor.focus_handle(cx)
    }
}

impl Item for LocalHistoryDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, _cx: &App) -> AnyElement {
        Label::new(if params.selected {
            self.title.clone()
        } else {
            self.title.clone()
        })
        .into_any_element()
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(self.path.clone())
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn save(
        &mut self,
        _options: SaveOptions,
        _project: Entity<Project>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn as_searchable(
        &self,
        _handle: &Entity<Self>,
        _cx: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.diff_editor.clone()))
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        (type_id == TypeId::of::<Self>()).then(|| self_handle.clone().into_any())
    }
}

impl Render for LocalHistoryDiffView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.diff_editor.clone()
    }
}
