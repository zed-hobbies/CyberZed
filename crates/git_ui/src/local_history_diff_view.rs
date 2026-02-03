use anyhow::Result;
use buffer_diff::BufferDiff;
use editor::{Editor, EditorEvent, MultiBuffer};
use futures::{FutureExt as _, select_biased};
use gpui::{
    AnyElement, App, AsyncApp, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    Render, Task, WeakEntity, Window,
};
use language::{self, Buffer, Point};
use postage::{prelude::Stream, watch};
use project::Project;
use std::{path::PathBuf, pin::pin, sync::Arc, time::Duration};
use ui::{Label, SharedString, prelude::*};
use workspace::{
    Item, Workspace,
    item::{SaveOptions, TabContentParams},
};

const DIFF_RECALCULATE_DEBOUNCE: Duration = Duration::from_millis(250);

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
                        pane.add_item(Box::new(view), true, true, None, window, cx);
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

        let recalc = cx.spawn(async move |_this, cx| {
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
    diff_buffer: &Entity<BufferDiff>,
    source_buffer: &Entity<Buffer>,
    snapshot_buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let source_snapshot = source_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let language = source_snapshot.language().cloned();
    let language_registry = source_buffer.read_with(cx, |buffer, _| buffer.language_registry());

    let base_snapshot = snapshot_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let base_text = base_snapshot.text();

    let update = diff_buffer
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

    diff_buffer
        .update(cx, |diff, cx| {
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

    fn tab_content(&self, params: TabContentParams, _window: &Window, _cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), _cx)).into_any_element()
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(self.path.clone())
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
}

impl Render for LocalHistoryDiffView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.diff_editor.clone())
    }
}
