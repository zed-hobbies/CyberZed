use std::{
    collections::{HashMap as StdHashMap, HashSet as StdHashSet},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use acp_thread::{AcpThread, AgentSessionInfo, MentionUri};
use agent::{ContextServerRegistry, SharedThread, ThreadStore};
use agent_client_protocol as acp;
use agent_servers::AgentServer;
use agent_servers::AgentServerDelegate;
use db::kvp::{Dismissable, KEY_VALUE_STORE};
use itertools::Itertools;
use project::{
    ExternalAgentServerName,
    agent_server_store::{CLAUDE_AGENT_NAME, CODEX_NAME, GEMINI_NAME},
};
use serde::{Deserialize, Serialize};
use settings::{LanguageModelProviderSetting, LanguageModelSelection};

use zed_actions::agent::{OpenClaudeAgentOnboardingModal, ReauthenticateAgent, ReviewBranchDiff};

use crate::ui::{AcpOnboardingModal, ClaudeCodeOnboardingModal};
use crate::{
    AddContextServer, AgentDiffPane, ConnectionView, CopyThreadToClipboard, Follow,
    InlineAssistant, KeepAll, LoadThreadFromClipboard, NewTextThread, NewThread,
    OpenActiveThreadAsMarkdown, OpenAgentDiff, OpenHistory, RejectAll, ResetTrialEndUpsell,
    ResetTrialUpsell, ToggleNavigationMenu, ToggleNewThreadMenu, ToggleOptionsMenu,
    agent_configuration::{AgentConfiguration, AssistantConfigurationEvent},
    slash_command::SlashCommandCompletionProvider,
    text_thread_editor::{AgentPanelDelegate, TextThreadEditor, make_lsp_adapter_delegate},
    ui::EndTrialUpsell,
};
use crate::{
    AgentInitialContent, ExternalAgent, NewExternalAgentThread, NewNativeAgentThreadFromSummary,
};
use crate::{
    ExpandMessageEditor, ThreadHistory, ThreadHistoryEvent,
    text_thread_history::{TextThreadHistory, TextThreadHistoryEvent},
};
use crate::{ManageProfiles, connection_view::ThreadView};
use agent_settings::AgentSettings;
use ai_onboarding::AgentPanelOnboarding;
use anyhow::{Result, anyhow};
use assistant_slash_command::SlashCommandWorkingSet;
use assistant_text_thread::{TextThread, TextThreadEvent, TextThreadSummary};
use client::UserStore;
use cloud_api_types::Plan;
use editor::{Anchor, AnchorRangeExt as _, Editor, EditorEvent, MultiBuffer};
use extension::ExtensionEvents;
use extension_host::ExtensionStore;
use fs::Fs;
use gpui::{
    Action, Animation, AnimationExt, AnyElement, App, AsyncWindowContext, ClipboardItem, Corner,
    DismissEvent, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable, KeyContext,
    MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Subscription, Task, UpdateGlobal,
    WeakEntity, prelude::*, pulsating_between,
};
use language::LanguageRegistry;
use language_model::{ConfigurationError, LanguageModelRegistry};
use project::{Project, ProjectPath, Worktree};
use prompt_store::{PromptBuilder, PromptStore, UserPromptId};
use rules_library::{RulesLibrary, open_rules_library};
use search::{BufferSearchBar, buffer_search};
use settings::{Settings, update_settings_file};
use theme::ThemeSettings;
use ui::{
    Callout, ContextMenu, ContextMenuEntry, KeyBinding, PopoverMenu,
    PopoverMenuHandle, SpinnerLabel, Tab, Tooltip, prelude::*, right_click_menu,
    utils::WithRemSize,
};
use util::ResultExt as _;
use workspace::{
    CollaboratorId, DraggedSelection, DraggedTab, ToggleZoom, ToolbarItemView, Workspace,
    WorkspaceId,
    dock::{DockPosition, Panel, PanelEvent},
};
use zed_actions::{
    DecreaseBufferFontSize, IncreaseBufferFontSize, ResetBufferFontSize,
    agent::{OpenAcpOnboardingModal, OpenSettings, ResetAgentZoom, ResetOnboarding},
    assistant::{OpenRulesLibrary, Toggle, ToggleFocus},
};

const AGENT_PANEL_KEY: &str = "agent_panel";
const RECENTLY_UPDATED_MENU_LIMIT: usize = 6;
const DEFAULT_THREAD_TITLE: &str = "New Thread";
const SESSIONS_RESIZE_HANDLE_SIZE: Pixels = px(6.);
const SESSIONS_DEFAULT_WIDTH: Pixels = px(260.);
const SESSIONS_MIN_WIDTH: Pixels = px(180.);
const SESSIONS_MAX_WIDTH: Pixels = px(560.);
const SESSIONS_SIDEBAR_INITIAL_LIMIT: usize = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionsSidebarCacheKey {
    history_revision: u64,
    completed_epoch: u64,
    cutoff_day_bucket: i64,
}

#[derive(Debug, Clone)]
struct CachedSidebarSession {
    info: AgentSessionInfo,
    normalized_title: String,
}

#[derive(Debug, Default)]
struct SessionsSidebarCache {
    key: Option<SessionsSidebarCacheKey>,
    active_history: Vec<CachedSidebarSession>,
    completed_history: Vec<CachedSidebarSession>,
}

#[derive(Clone)]
struct DraggedSessionsSidebar;

impl Render for DraggedSessionsSidebar {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

fn read_serialized_panel(workspace_id: workspace::WorkspaceId) -> Option<SerializedAgentPanel> {
    let scope = KEY_VALUE_STORE.scoped(AGENT_PANEL_KEY);
    let key = i64::from(workspace_id).to_string();
    scope
        .read(&key)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<SerializedAgentPanel>(&json).log_err())
}

async fn save_serialized_panel(
    workspace_id: workspace::WorkspaceId,
    panel: SerializedAgentPanel,
) -> Result<()> {
    let scope = KEY_VALUE_STORE.scoped(AGENT_PANEL_KEY);
    let key = i64::from(workspace_id).to_string();
    scope.write(key, serde_json::to_string(&panel)?).await?;
    Ok(())
}

/// Migration: reads the original single-panel format stored under the
/// `"agent_panel"` KVP key before per-workspace keying was introduced.
fn read_legacy_serialized_panel() -> Option<SerializedAgentPanel> {
    KEY_VALUE_STORE
        .read_kvp(AGENT_PANEL_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<SerializedAgentPanel>(&json).log_err())
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SerializedAgentPanel {
    width: Option<Pixels>,
    selected_agent: Option<AgentType>,
    #[serde(default)]
    last_active_thread: Option<SerializedActiveThread>,
    #[serde(default)]
    sessions_sidebar_width: Option<Pixels>,
    #[serde(default)]
    pinned_sessions: Vec<String>,
    #[serde(default)]
    completed_sessions: Vec<String>,
    #[serde(default)]
    last_seen_sessions: Vec<(String, i64)>,
    #[serde(default)]
    session_title_overrides: Vec<(String, String)>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SerializedActiveThread {
    session_id: String,
    agent_type: AgentType,
    title: Option<String>,
    cwd: Option<std::path::PathBuf>,
}

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _cx: &mut Context<Workspace>| {
            workspace
                .register_action(|workspace, action: &NewThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| panel.new_thread(action, window, cx));
                        workspace.focus_panel::<AgentPanel>(window, cx);
                    }
                })
                .register_action(
                    |workspace, action: &NewNativeAgentThreadFromSummary, window, cx| {
                        if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                            panel.update(cx, |panel, cx| {
                                panel.new_native_agent_thread_from_summary(action, window, cx)
                            });
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        }
                    },
                )
                .register_action(|workspace, _: &ExpandMessageEditor, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.expand_message_editor(window, cx));
                    }
                })
                .register_action(|workspace, _: &OpenHistory, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.open_history(window, cx));
                    }
                })
                .register_action(|workspace, _: &OpenSettings, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| panel.open_configuration(window, cx));
                    }
                })
                .register_action(|workspace, _: &NewTextThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.new_text_thread(window, cx);
                        });
                    }
                })
                .register_action(|workspace, action: &NewExternalAgentThread, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.external_thread(action.agent.clone(), None, None, window, cx)
                        });
                    }
                })
                .register_action(|workspace, action: &OpenRulesLibrary, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.deploy_rules_library(action, window, cx)
                        });
                    }
                })
                .register_action(|workspace, _: &Follow, window, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .register_action(|workspace, _: &OpenAgentDiff, window, cx| {
                    let thread = workspace
                        .panel::<AgentPanel>(cx)
                        .and_then(|panel| panel.read(cx).active_thread_view().cloned())
                        .and_then(|thread_view| {
                            thread_view
                                .read(cx)
                                .active_thread()
                                .map(|r| r.read(cx).thread.clone())
                        });

                    if let Some(thread) = thread {
                        AgentDiffPane::deploy_in_workspace(thread, workspace, window, cx);
                    }
                })
                .register_action(|workspace, _: &ToggleNavigationMenu, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.toggle_navigation_menu(&ToggleNavigationMenu, window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ToggleOptionsMenu, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.toggle_options_menu(&ToggleOptionsMenu, window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ToggleNewThreadMenu, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &OpenAcpOnboardingModal, window, cx| {
                    AcpOnboardingModal::toggle(workspace, window, cx)
                })
                .register_action(
                    |workspace, _: &OpenClaudeAgentOnboardingModal, window, cx| {
                        ClaudeCodeOnboardingModal::toggle(workspace, window, cx)
                    },
                )
                .register_action(|_workspace, _: &ResetOnboarding, window, cx| {
                    window.dispatch_action(workspace::RestoreBanner.boxed_clone(), cx);
                    window.refresh();
                })
                .register_action(|workspace, _: &ResetTrialUpsell, _window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, _| {
                            panel
                                .on_boarding_upsell_dismissed
                                .store(false, Ordering::Release);
                        });
                    }
                    OnboardingUpsell::set_dismissed(false, cx);
                })
                .register_action(|_workspace, _: &ResetTrialEndUpsell, _window, cx| {
                    TrialEndUpsell::set_dismissed(false, cx);
                })
                .register_action(|workspace, _: &ResetAgentZoom, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.reset_agent_zoom(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &CopyThreadToClipboard, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.copy_thread_to_clipboard(window, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &LoadThreadFromClipboard, window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.load_thread_from_clipboard(window, cx);
                        });
                    }
                })
                .register_action(|workspace, action: &ReviewBranchDiff, window, cx| {
                    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                        return;
                    };

                    let mention_uri = MentionUri::GitDiff {
                        base_ref: action.base_ref.to_string(),
                    };
                    let diff_uri = mention_uri.to_uri().to_string();

                    let content_blocks = vec![
                        acp::ContentBlock::Text(acp::TextContent::new(
                            "Please review this branch diff carefully. Point out any issues, \
                             potential bugs, or improvement opportunities you find.\n\n"
                                .to_string(),
                        )),
                        acp::ContentBlock::Resource(acp::EmbeddedResource::new(
                            acp::EmbeddedResourceResource::TextResourceContents(
                                acp::TextResourceContents::new(
                                    action.diff_text.to_string(),
                                    diff_uri,
                                ),
                            ),
                        )),
                    ];

                    workspace.focus_panel::<AgentPanel>(window, cx);

                    panel.update(cx, |panel, cx| {
                        panel.external_thread(
                            None,
                            None,
                            Some(AgentInitialContent::ContentBlock {
                                blocks: content_blocks,
                                auto_submit: true,
                            }),
                            window,
                            cx,
                        );
                    });
                });
        },
    )
    .detach();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryKind {
    AgentThreads,
    TextThreads,
}

enum ActiveView {
    Uninitialized,
    AgentThread {
        server_view: Entity<ConnectionView>,
    },
    TextThread {
        text_thread_editor: Entity<TextThreadEditor>,
        title_editor: Entity<Editor>,
        buffer_search_bar: Entity<BufferSearchBar>,
        _subscriptions: Vec<gpui::Subscription>,
    },
    History {
        kind: HistoryKind,
    },
    Configuration,
}

enum WhichFontSize {
    AgentFont,
    BufferFont,
    None,
}

// TODO unify this with ExternalAgent
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentType {
    #[default]
    NativeAgent,
    TextThread,
    Custom {
        name: SharedString,
    },
}

impl AgentType {
    fn label(&self) -> SharedString {
        match self {
            Self::NativeAgent | Self::TextThread => "Zed Agent".into(),
            Self::Custom { name, .. } => name.into(),
        }
    }

    fn icon(&self) -> Option<IconName> {
        match self {
            Self::NativeAgent | Self::TextThread => None,
            Self::Custom { .. } => Some(IconName::Sparkle),
        }
    }
}

impl From<ExternalAgent> for AgentType {
    fn from(value: ExternalAgent) -> Self {
        match value {
            ExternalAgent::Custom { name } => Self::Custom { name },
            ExternalAgent::NativeAgent => Self::NativeAgent,
        }
    }
}

impl ActiveView {
    pub fn which_font_size_used(&self) -> WhichFontSize {
        match self {
            ActiveView::Uninitialized
            | ActiveView::AgentThread { .. }
            | ActiveView::History { .. } => WhichFontSize::AgentFont,
            ActiveView::TextThread { .. } => WhichFontSize::BufferFont,
            ActiveView::Configuration => WhichFontSize::None,
        }
    }

    pub fn text_thread(
        text_thread_editor: Entity<TextThreadEditor>,
        language_registry: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let title = text_thread_editor.read(cx).title(cx).to_string();

        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(title, window, cx);
            editor
        });

        // This is a workaround for `editor.set_text` emitting a `BufferEdited` event, which would
        // cause a custom summary to be set. The presence of this custom summary would cause
        // summarization to not happen.
        let mut suppress_first_edit = true;

        let subscriptions = vec![
            window.subscribe(&editor, cx, {
                {
                    let text_thread_editor = text_thread_editor.clone();
                    move |editor, event, window, cx| match event {
                        EditorEvent::BufferEdited => {
                            if suppress_first_edit {
                                suppress_first_edit = false;
                                return;
                            }
                            let new_summary = editor.read(cx).text(cx);

                            text_thread_editor.update(cx, |text_thread_editor, cx| {
                                text_thread_editor
                                    .text_thread()
                                    .update(cx, |text_thread, cx| {
                                        text_thread.set_custom_summary(new_summary, cx);
                                    })
                            })
                        }
                        EditorEvent::Blurred => {
                            if editor.read(cx).text(cx).is_empty() {
                                let summary = text_thread_editor
                                    .read(cx)
                                    .text_thread()
                                    .read(cx)
                                    .summary()
                                    .or_default();

                                editor.update(cx, |editor, cx| {
                                    editor.set_text(summary, window, cx);
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }),
            window.subscribe(&text_thread_editor.read(cx).text_thread().clone(), cx, {
                let editor = editor.clone();
                move |text_thread, event, window, cx| match event {
                    TextThreadEvent::SummaryGenerated => {
                        let summary = text_thread.read(cx).summary().or_default();

                        editor.update(cx, |editor, cx| {
                            editor.set_text(summary, window, cx);
                        })
                    }
                    TextThreadEvent::PathChanged { .. } => {}
                    _ => {}
                }
            }),
        ];

        let buffer_search_bar =
            cx.new(|cx| BufferSearchBar::new(Some(language_registry), window, cx));
        buffer_search_bar.update(cx, |buffer_search_bar, cx| {
            buffer_search_bar.set_active_pane_item(Some(&text_thread_editor), window, cx)
        });

        Self::TextThread {
            text_thread_editor,
            title_editor: editor,
            buffer_search_bar,
            _subscriptions: subscriptions,
        }
    }
}

pub struct AgentPanel {
    workspace: WeakEntity<Workspace>,
    /// Workspace id is used as a database key
    workspace_id: Option<WorkspaceId>,
    user_store: Entity<UserStore>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    language_registry: Arc<LanguageRegistry>,
    acp_history: Entity<ThreadHistory>,
    text_thread_history: Entity<TextThreadHistory>,
    thread_store: Entity<ThreadStore>,
    text_thread_store: Entity<assistant_text_thread::TextThreadStore>,
    prompt_store: Option<Entity<PromptStore>>,
    context_server_registry: Entity<ContextServerRegistry>,
    configuration: Option<Entity<AgentConfiguration>>,
    configuration_subscription: Option<Subscription>,
    focus_handle: FocusHandle,
    active_view: ActiveView,
    previous_view: Option<ActiveView>,
    _active_view_observation: Option<Subscription>,
    new_thread_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_panel_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_navigation_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_navigation_menu: Option<Entity<ContextMenu>>,
    _extension_subscription: Option<Subscription>,
    width: Option<Pixels>,
    height: Option<Pixels>,
    zoomed: bool,
    pending_serialization: Option<Task<Result<()>>>,
    onboarding: Entity<AgentPanelOnboarding>,
    selected_agent: AgentType,
    sessions_sidebar_width: Pixels,
    bounds: gpui::Bounds<Pixels>,
    previous_sessions_drag_x: Option<Pixels>,
    sessions_query_editor: Entity<Editor>,
    sessions_query: SharedString,
    sessions_sidebar_show_all: bool,
    sessions_sidebar_cache: SessionsSidebarCache,
    pinned_sessions: Vec<acp::SessionId>,
    completed_sessions: Vec<acp::SessionId>,
    completed_sessions_epoch: u64,
    last_seen_sessions: Vec<(acp::SessionId, i64)>,
    renaming_session: Option<acp::SessionId>,
    rename_editor: Entity<Editor>,
    session_title_overrides: Vec<(acp::SessionId, SharedString)>,
    show_trust_workspace_message: bool,
    last_configuration_error_telemetry: Option<String>,
    on_boarding_upsell_dismissed: AtomicBool,
}

impl AgentPanel {
    fn serialize(&mut self, cx: &mut App) {
        let Some(workspace_id) = self.workspace_id else {
            return;
        };

        let width = self.width;
        let selected_agent = self.selected_agent.clone();
        let sessions_sidebar_width = Some(self.sessions_sidebar_width);
        let pinned_sessions = self
            .pinned_sessions
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>();
        let completed_sessions = self
            .completed_sessions
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>();
        let last_seen_sessions = self
            .last_seen_sessions
            .iter()
            .map(|(id, ts)| (id.to_string(), *ts))
            .collect::<Vec<_>>();
        let session_title_overrides = self
            .session_title_overrides
            .iter()
            .map(|(id, title)| (id.to_string(), title.to_string()))
            .collect::<Vec<_>>();

        let last_active_thread = self.active_agent_thread(cx).map(|thread| {
            let thread = thread.read(cx);
            let title = thread.title();
            SerializedActiveThread {
                session_id: thread.session_id().0.to_string(),
                agent_type: self.selected_agent.clone(),
                title: if title.as_ref() != DEFAULT_THREAD_TITLE {
                    Some(title.to_string())
                } else {
                    None
                },
                cwd: None,
            }
        });

        self.pending_serialization = Some(cx.background_spawn(async move {
            save_serialized_panel(
                workspace_id,
                SerializedAgentPanel {
                    width,
                    selected_agent: Some(selected_agent),
                    last_active_thread,
                    sessions_sidebar_width,
                    pinned_sessions,
                    completed_sessions,
                    last_seen_sessions,
                    session_title_overrides,
                },
            )
            .await?;
            anyhow::Ok(())
        }));
    }

    pub fn load(
        workspace: WeakEntity<Workspace>,
        prompt_builder: Arc<PromptBuilder>,
        mut cx: AsyncWindowContext,
    ) -> Task<Result<Entity<Self>>> {
        let prompt_store = cx.update(|_window, cx| PromptStore::global(cx));
        cx.spawn(async move |cx| {
            let prompt_store = match prompt_store {
                Ok(prompt_store) => prompt_store.await.ok(),
                Err(_) => None,
            };
            let workspace_id = workspace
                .read_with(cx, |workspace, _| workspace.database_id())
                .ok()
                .flatten();

            let serialized_panel = cx
                .background_spawn(async move {
                    workspace_id
                        .and_then(read_serialized_panel)
                        .or_else(read_legacy_serialized_panel)
                })
                .await;

            let slash_commands = Arc::new(SlashCommandWorkingSet::default());
            let text_thread_store = workspace
                .update(cx, |workspace, cx| {
                    let project = workspace.project().clone();
                    assistant_text_thread::TextThreadStore::new(
                        project,
                        prompt_builder,
                        slash_commands,
                        cx,
                    )
                })?
                .await?;

            let panel = workspace.update_in(cx, |workspace, window, cx| {
                let panel =
                    cx.new(|cx| Self::new(workspace, text_thread_store, prompt_store, window, cx));

                if let Some(serialized_panel) = &serialized_panel {
                    panel.update(cx, |panel, cx| {
                        panel.width = serialized_panel.width.map(|w| w.round());
                        panel.sessions_sidebar_width = serialized_panel
                            .sessions_sidebar_width
                            .unwrap_or(SESSIONS_DEFAULT_WIDTH)
                            .round();
                        panel.pinned_sessions = serialized_panel
                            .pinned_sessions
                            .iter()
                            .map(|id| acp::SessionId::new(id.clone()))
                            .collect();
                        panel.completed_sessions = serialized_panel
                            .completed_sessions
                            .iter()
                            .map(|id| acp::SessionId::new(id.clone()))
                            .collect();
                        panel.last_seen_sessions = serialized_panel
                            .last_seen_sessions
                            .iter()
                            .map(|(id, ts)| (acp::SessionId::new(id.clone()), *ts))
                            .collect();
                        panel.session_title_overrides = serialized_panel
                            .session_title_overrides
                            .iter()
                            .map(|(id, title)| {
                                (acp::SessionId::new(id.clone()), title.clone().into())
                            })
                            .collect();
                        if let Some(selected_agent) = serialized_panel.selected_agent.clone() {
                            panel.selected_agent = selected_agent;
                        }
                        cx.notify();
                    });
                }

                panel
            })?;

            if let Some(thread_info) = serialized_panel.and_then(|p| p.last_active_thread) {
                let session_id = acp::SessionId::new(thread_info.session_id.clone());
                let load_task = panel.update(cx, |panel, cx| {
                    let thread_store = panel.thread_store.clone();
                    thread_store.update(cx, |store, cx| store.load_thread(session_id, cx))
                });
                let thread_exists = load_task
                    .await
                    .map(|thread: Option<agent::DbThread>| thread.is_some())
                    .unwrap_or(false);

                if thread_exists {
                    panel.update_in(cx, |panel, window, cx| {
                        panel.selected_agent = thread_info.agent_type.clone();
                        let session_info = AgentSessionInfo {
                            session_id: acp::SessionId::new(thread_info.session_id),
                            cwd: thread_info.cwd,
                            title: thread_info.title.map(SharedString::from),
                            updated_at: None,
                            meta: None,
                        };
                        panel.load_agent_thread(session_info, window, cx);
                    })?;
                } else {
                    log::error!(
                        "could not restore last active thread: \
                         no thread found in database with ID {:?}",
                        thread_info.session_id
                    );
                }
            }

            Ok(panel)
        })
    }

    pub(crate) fn new(
        workspace: &Workspace,
        text_thread_store: Entity<assistant_text_thread::TextThreadStore>,
        prompt_store: Option<Entity<PromptStore>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let fs = workspace.app_state().fs.clone();
        let user_store = workspace.app_state().user_store.clone();
        let project = workspace.project();
        let language_registry = project.read(cx).languages().clone();
        let client = workspace.client().clone();
        let workspace_id = workspace.database_id();
        let workspace = workspace.weak_handle();

        let context_server_registry =
            cx.new(|cx| ContextServerRegistry::new(project.read(cx).context_server_store(), cx));

        let thread_store = ThreadStore::global(cx);
        let acp_history = cx.new(|cx| ThreadHistory::new(None, window, cx));
        let text_thread_history =
            cx.new(|cx| TextThreadHistory::new(text_thread_store.clone(), window, cx));
        cx.subscribe_in(
            &acp_history,
            window,
            |this, _, event, window, cx| match event {
                ThreadHistoryEvent::Open(thread) => {
                    this.load_agent_thread(thread.clone(), window, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &text_thread_history,
            window,
            |this, _, event, window, cx| match event {
                TextThreadHistoryEvent::Open(thread) => {
                    this.open_saved_text_thread(thread.path.clone(), window, cx)
                        .detach_and_log_err(cx);
                }
            },
        )
        .detach();

        let active_view = ActiveView::Uninitialized;

        let weak_panel = cx.entity().downgrade();

        window.defer(cx, move |window, cx| {
            let panel = weak_panel.clone();
            let agent_navigation_menu =
                ContextMenu::build_persistent(window, cx, move |mut menu, _window, cx| {
                    if let Some(panel) = panel.upgrade() {
                        if let Some(kind) = panel.read(cx).history_kind_for_selected_agent(cx) {
                            menu =
                                Self::populate_recently_updated_menu_section(menu, panel, kind, cx);
                            let view_all_label = match kind {
                                HistoryKind::AgentThreads => "View All",
                                HistoryKind::TextThreads => "View All Text Threads",
                            };
                            menu = menu.action(view_all_label, Box::new(OpenHistory));
                        }
                    }

                    menu = menu
                        .fixed_width(px(320.).into())
                        .keep_open_on_confirm(false)
                        .key_context("NavigationMenu");

                    menu
                });
            weak_panel
                .update(cx, |panel, cx| {
                    cx.subscribe_in(
                        &agent_navigation_menu,
                        window,
                        |_, menu, _: &DismissEvent, window, cx| {
                            menu.update(cx, |menu, _| {
                                menu.clear_selected();
                            });
                            cx.focus_self(window);
                        },
                    )
                    .detach();
                    panel.agent_navigation_menu = Some(agent_navigation_menu);
                })
                .ok();
        });

        let weak_panel = cx.entity().downgrade();
        let onboarding = cx.new(|cx| {
            AgentPanelOnboarding::new(
                user_store.clone(),
                client,
                move |_window, cx| {
                    weak_panel
                        .update(cx, |panel, _| {
                            panel
                                .on_boarding_upsell_dismissed
                                .store(true, Ordering::Release);
                        })
                        .ok();
                    OnboardingUpsell::set_dismissed(true, cx);
                },
                cx,
            )
        });

        // Subscribe to extension events to sync agent servers when extensions change
        let extension_subscription = if let Some(extension_events) = ExtensionEvents::try_global(cx)
        {
            Some(
                cx.subscribe(&extension_events, |this, _source, event, cx| match event {
                    extension::Event::ExtensionInstalled(_)
                    | extension::Event::ExtensionUninstalled(_)
                    | extension::Event::ExtensionsInstalledChanged => {
                        this.sync_agent_servers_from_extensions(cx);
                    }
                    _ => {}
                }),
            )
        } else {
            None
        };

        let sessions_query_editor = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_placeholder_text("Search Agents...", window, cx);
            input
        });
        cx.subscribe(&sessions_query_editor, |this, editor, event, cx| {
            if let EditorEvent::BufferEdited = event {
                let query = editor.read(cx).text(cx);
                if this.sessions_query.as_ref() != query {
                    this.sessions_query = query.into();
                    cx.notify();
                }
            }
        })
        .detach();

        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        cx.subscribe_in(
            &rename_editor,
            window,
            |this, _editor, event, window, cx| {
                if let EditorEvent::Blurred = event {
                    this.commit_rename_session(window, cx);
                }
            },
        )
        .detach();

        let mut panel = Self {
            workspace_id,
            active_view,
            workspace,
            user_store,
            project: project.clone(),
            fs: fs.clone(),
            language_registry,
            text_thread_store,
            prompt_store,
            configuration: None,
            configuration_subscription: None,
            focus_handle: cx.focus_handle(),
            context_server_registry,
            previous_view: None,
            _active_view_observation: None,
            new_thread_menu_handle: PopoverMenuHandle::default(),
            agent_panel_menu_handle: PopoverMenuHandle::default(),
            agent_navigation_menu_handle: PopoverMenuHandle::default(),
            agent_navigation_menu: None,
            _extension_subscription: extension_subscription,
            width: None,
            height: None,
            zoomed: false,
            pending_serialization: None,
            onboarding,
            acp_history,
            text_thread_history,
            thread_store,
            selected_agent: AgentType::default(),
            sessions_sidebar_width: SESSIONS_DEFAULT_WIDTH,
            bounds: gpui::Bounds::<Pixels> {
                origin: gpui::point(px(0.), px(0.)),
                size: gpui::Size {
                    width: px(0.),
                    height: px(0.),
                },
            },
            previous_sessions_drag_x: None,
            sessions_query_editor,
            sessions_query: SharedString::default(),
            sessions_sidebar_show_all: false,
            sessions_sidebar_cache: SessionsSidebarCache::default(),
            pinned_sessions: Vec::new(),
            completed_sessions: Vec::new(),
            completed_sessions_epoch: 0,
            last_seen_sessions: Vec::new(),
            renaming_session: None,
            rename_editor,
            session_title_overrides: Vec::new(),
            show_trust_workspace_message: false,
            last_configuration_error_telemetry: None,
            on_boarding_upsell_dismissed: AtomicBool::new(OnboardingUpsell::dismissed()),
        };

        // Initial sync of agent servers from extensions
        panel.sync_agent_servers_from_extensions(cx);
        panel
    }

    pub fn toggle_focus(
        workspace: &mut Workspace,
        _: &ToggleFocus,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            workspace.toggle_panel_focus::<Self>(window, cx);
        }
    }

    pub fn toggle(
        workspace: &mut Workspace,
        _: &Toggle,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).enabled(cx))
        {
            if !workspace.toggle_panel_focus::<Self>(window, cx) {
                workspace.close_panel::<Self>(window, cx);
            }
        }
    }

    pub(crate) fn prompt_store(&self) -> &Option<Entity<PromptStore>> {
        &self.prompt_store
    }

    pub fn thread_store(&self) -> &Entity<ThreadStore> {
        &self.thread_store
    }

    pub fn history(&self) -> &Entity<ThreadHistory> {
        &self.acp_history
    }

    pub fn open_thread(
        &mut self,
        thread: AgentSessionInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_thread(
            Some(crate::ExternalAgent::NativeAgent),
            Some(thread),
            None,
            window,
            cx,
        );
    }

    pub(crate) fn context_server_registry(&self) -> &Entity<ContextServerRegistry> {
        &self.context_server_registry
    }

    pub fn is_visible(workspace: &Entity<Workspace>, cx: &App) -> bool {
        let workspace_read = workspace.read(cx);

        workspace_read
            .panel::<AgentPanel>(cx)
            .map(|panel| {
                let panel_id = Entity::entity_id(&panel);

                workspace_read.all_docks().iter().any(|dock| {
                    dock.read(cx)
                        .visible_panel()
                        .is_some_and(|visible_panel| visible_panel.panel_id() == panel_id)
                })
            })
            .unwrap_or(false)
    }

    pub(crate) fn active_thread_view(&self) -> Option<&Entity<ConnectionView>> {
        match &self.active_view {
            ActiveView::AgentThread { server_view, .. } => Some(server_view),
            ActiveView::Uninitialized
            | ActiveView::TextThread { .. }
            | ActiveView::History { .. }
            | ActiveView::Configuration => None,
        }
    }

    fn new_thread(&mut self, _action: &NewThread, window: &mut Window, cx: &mut Context<Self>) {
        self.new_agent_thread(AgentType::NativeAgent, window, cx);
    }

    fn new_native_agent_thread_from_summary(
        &mut self,
        action: &NewNativeAgentThreadFromSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self
            .acp_history
            .read(cx)
            .session_for_id(&action.from_session_id)
        else {
            return;
        };

        self.external_thread(
            Some(ExternalAgent::NativeAgent),
            None,
            Some(AgentInitialContent::ThreadSummary(thread)),
            window,
            cx,
        );
    }

    fn new_text_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        telemetry::event!("Agent Thread Started", agent = "zed-text");

        let context = self
            .text_thread_store
            .update(cx, |context_store, cx| context_store.create(cx));
        let lsp_adapter_delegate = make_lsp_adapter_delegate(&self.project, cx)
            .log_err()
            .flatten();

        let text_thread_editor = cx.new(|cx| {
            let mut editor = TextThreadEditor::for_text_thread(
                context,
                self.fs.clone(),
                self.workspace.clone(),
                self.project.clone(),
                lsp_adapter_delegate,
                window,
                cx,
            );
            editor.insert_default_prompt(window, cx);
            editor
        });

        if self.selected_agent != AgentType::TextThread {
            self.selected_agent = AgentType::TextThread;
            self.serialize(cx);
        }

        self.set_active_view(
            ActiveView::text_thread(
                text_thread_editor.clone(),
                self.language_registry.clone(),
                window,
                cx,
            ),
            true,
            window,
            cx,
        );
        text_thread_editor.focus_handle(cx).focus(window, cx);
    }

    fn external_thread(
        &mut self,
        agent_choice: Option<crate::ExternalAgent>,
        resume_thread: Option<AgentSessionInfo>,
        initial_content: Option<AgentInitialContent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let project = self.project.clone();
        let fs = self.fs.clone();
        let is_via_collab = self.project.read(cx).is_via_collab();

        const LAST_USED_EXTERNAL_AGENT_KEY: &str = "agent_panel__last_used_external_agent";

        #[derive(Serialize, Deserialize)]
        struct LastUsedExternalAgent {
            agent: crate::ExternalAgent,
        }

        let thread_store = self.thread_store.clone();

        cx.spawn_in(window, async move |this, cx| {
            let ext_agent = match agent_choice {
                Some(agent) => {
                    cx.background_spawn({
                        let agent = agent.clone();
                        async move {
                            if let Some(serialized) =
                                serde_json::to_string(&LastUsedExternalAgent { agent }).log_err()
                            {
                                KEY_VALUE_STORE
                                    .write_kvp(LAST_USED_EXTERNAL_AGENT_KEY.to_string(), serialized)
                                    .await
                                    .log_err();
                            }
                        }
                    })
                    .detach();

                    agent
                }
                None => {
                    if is_via_collab {
                        ExternalAgent::NativeAgent
                    } else {
                        cx.background_spawn(async move {
                            KEY_VALUE_STORE.read_kvp(LAST_USED_EXTERNAL_AGENT_KEY)
                        })
                        .await
                        .log_err()
                        .flatten()
                        .and_then(|value| {
                            serde_json::from_str::<LastUsedExternalAgent>(&value).log_err()
                        })
                        .map(|agent| agent.agent)
                        .unwrap_or(ExternalAgent::NativeAgent)
                    }
                }
            };

            let server = ext_agent.server(fs, thread_store);
            this.update_in(cx, |agent_panel, window, cx| {
                agent_panel._external_thread(
                    server,
                    resume_thread,
                    initial_content,
                    workspace,
                    project,
                    ext_agent,
                    window,
                    cx,
                );
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn deploy_rules_library(
        &mut self,
        action: &OpenRulesLibrary,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        open_rules_library(
            self.language_registry.clone(),
            Box::new(PromptLibraryInlineAssist::new(self.workspace.clone())),
            Rc::new(|| {
                Rc::new(SlashCommandCompletionProvider::new(
                    Arc::new(SlashCommandWorkingSet::default()),
                    None,
                    None,
                ))
            }),
            action
                .prompt_to_select
                .map(|uuid| UserPromptId(uuid).into()),
            cx,
        )
        .detach_and_log_err(cx);
    }

    fn expand_message_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread_view) = self.active_thread_view() else {
            return;
        };

        let Some(active_thread) = thread_view.read(cx).active_thread().cloned() else {
            return;
        };

        active_thread.update(cx, |active_thread, cx| {
            active_thread.expand_message_editor(&ExpandMessageEditor, window, cx);
            active_thread.focus_handle(cx).focus(window, cx);
        })
    }

    fn history_kind_for_selected_agent(&self, cx: &App) -> Option<HistoryKind> {
        match self.selected_agent {
            AgentType::NativeAgent => Some(HistoryKind::AgentThreads),
            AgentType::TextThread => Some(HistoryKind::TextThreads),
            AgentType::Custom { .. } => {
                if self.acp_history.read(cx).has_session_list() {
                    Some(HistoryKind::AgentThreads)
                } else {
                    None
                }
            }
        }
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = self.history_kind_for_selected_agent(cx) else {
            return;
        };

        if let ActiveView::History { kind: active_kind } = self.active_view {
            if active_kind == kind {
                if let Some(previous_view) = self.previous_view.take() {
                    self.set_active_view(previous_view, true, window, cx);
                }
                return;
            }
        }

        self.set_active_view(ActiveView::History { kind }, true, window, cx);
        cx.notify();
    }

    pub(crate) fn open_saved_text_thread(
        &mut self,
        path: Arc<Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let text_thread_task = self
            .text_thread_store
            .update(cx, |store, cx| store.open_local(path, cx));
        cx.spawn_in(window, async move |this, cx| {
            let text_thread = text_thread_task.await?;
            this.update_in(cx, |this, window, cx| {
                this.open_text_thread(text_thread, window, cx);
            })
        })
    }

    pub(crate) fn open_text_thread(
        &mut self,
        text_thread: Entity<TextThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lsp_adapter_delegate = make_lsp_adapter_delegate(&self.project.clone(), cx)
            .log_err()
            .flatten();
        let editor = cx.new(|cx| {
            TextThreadEditor::for_text_thread(
                text_thread,
                self.fs.clone(),
                self.workspace.clone(),
                self.project.clone(),
                lsp_adapter_delegate,
                window,
                cx,
            )
        });

        if self.selected_agent != AgentType::TextThread {
            self.selected_agent = AgentType::TextThread;
            self.serialize(cx);
        }

        self.set_active_view(
            ActiveView::text_thread(editor, self.language_registry.clone(), window, cx),
            true,
            window,
            cx,
        );
    }

    pub fn go_back(&mut self, _: &workspace::GoBack, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_view {
            ActiveView::Configuration | ActiveView::History { .. } => {
                if let Some(previous_view) = self.previous_view.take() {
                    self.set_active_view(previous_view, true, window, cx);
                }
                cx.notify();
            }
            _ => {}
        }
    }

    pub fn toggle_navigation_menu(
        &mut self,
        _: &ToggleNavigationMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.history_kind_for_selected_agent(cx).is_none() {
            return;
        }
        self.agent_navigation_menu_handle.toggle(window, cx);
    }

    pub fn toggle_options_menu(
        &mut self,
        _: &ToggleOptionsMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent_panel_menu_handle.toggle(window, cx);
    }

    pub fn toggle_new_thread_menu(
        &mut self,
        _: &ToggleNewThreadMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_thread_menu_handle.toggle(window, cx);
    }

    pub fn increase_font_size(
        &mut self,
        action: &IncreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(1.0), cx);
    }

    pub fn decrease_font_size(
        &mut self,
        action: &DecreaseBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_font_size_action(action.persist, px(-1.0), cx);
    }

    fn handle_font_size_action(&mut self, persist: bool, delta: Pixels, cx: &mut Context<Self>) {
        match self.active_view.which_font_size_used() {
            WhichFontSize::AgentFont => {
                if persist {
                    update_settings_file(self.fs.clone(), cx, move |settings, cx| {
                        let agent_ui_font_size =
                            ThemeSettings::get_global(cx).agent_ui_font_size(cx) + delta;
                        let agent_buffer_font_size =
                            ThemeSettings::get_global(cx).agent_buffer_font_size(cx) + delta;

                        let _ = settings
                            .theme
                            .agent_ui_font_size
                            .insert(f32::from(theme::clamp_font_size(agent_ui_font_size)).into());
                        let _ = settings.theme.agent_buffer_font_size.insert(
                            f32::from(theme::clamp_font_size(agent_buffer_font_size)).into(),
                        );
                    });
                } else {
                    theme::adjust_agent_ui_font_size(cx, |size| size + delta);
                    theme::adjust_agent_buffer_font_size(cx, |size| size + delta);
                }
            }
            WhichFontSize::BufferFont => {
                // Prompt editor uses the buffer font size, so allow the action to propagate to the
                // default handler that changes that font size.
                cx.propagate();
            }
            WhichFontSize::None => {}
        }
    }

    pub fn reset_font_size(
        &mut self,
        action: &ResetBufferFontSize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.persist {
            update_settings_file(self.fs.clone(), cx, move |settings, _| {
                settings.theme.agent_ui_font_size = None;
                settings.theme.agent_buffer_font_size = None;
            });
        } else {
            theme::reset_agent_ui_font_size(cx);
            theme::reset_agent_buffer_font_size(cx);
        }
    }

    pub fn reset_agent_zoom(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        theme::reset_agent_ui_font_size(cx);
        theme::reset_agent_buffer_font_size(cx);
    }

    pub fn toggle_zoom(&mut self, _: &ToggleZoom, window: &mut Window, cx: &mut Context<Self>) {
        if self.zoomed {
            cx.emit(PanelEvent::ZoomOut);
        } else {
            if !self.focus_handle(cx).contains_focused(window, cx) {
                cx.focus_self(window);
            }
            cx.emit(PanelEvent::ZoomIn);
        }
    }

    pub(crate) fn open_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let agent_server_store = self.project.read(cx).agent_server_store().clone();
        let context_server_store = self.project.read(cx).context_server_store();
        let fs = self.fs.clone();

        self.set_active_view(ActiveView::Configuration, true, window, cx);
        self.configuration = Some(cx.new(|cx| {
            AgentConfiguration::new(
                fs,
                agent_server_store,
                context_server_store,
                self.context_server_registry.clone(),
                self.language_registry.clone(),
                self.workspace.clone(),
                window,
                cx,
            )
        }));

        if let Some(configuration) = self.configuration.as_ref() {
            self.configuration_subscription = Some(cx.subscribe_in(
                configuration,
                window,
                Self::handle_agent_configuration_event,
            ));

            configuration.focus_handle(cx).focus(window, cx);
        }
    }

    pub(crate) fn open_active_thread_as_markdown(
        &mut self,
        _: &OpenActiveThreadAsMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(thread_view) = self.active_thread_view()
            && let Some(active_thread) = thread_view.read(cx).active_thread().cloned()
        {
            active_thread.update(cx, |thread, cx| {
                thread
                    .open_thread_as_markdown(workspace, window, cx)
                    .detach_and_log_err(cx);
            });
        }
    }

    fn copy_thread_to_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.active_native_agent_thread(cx) else {
            Self::show_deferred_toast(&self.workspace, "No active native thread to copy", cx);
            return;
        };

        let workspace = self.workspace.clone();
        let load_task = thread.read(cx).to_db(cx);

        cx.spawn_in(window, async move |_this, cx| {
            let db_thread = load_task.await;
            let shared_thread = SharedThread::from_db_thread(&db_thread);
            let thread_data = shared_thread.to_bytes()?;
            let encoded = base64::Engine::encode(&base64::prelude::BASE64_STANDARD, &thread_data);

            cx.update(|_window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(encoded));
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        struct ThreadCopiedToast;
                        workspace.show_toast(
                            workspace::Toast::new(
                                workspace::notifications::NotificationId::unique::<ThreadCopiedToast>(),
                                "Thread copied to clipboard (base64 encoded)",
                            )
                            .autohide(),
                            cx,
                        );
                    });
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn show_deferred_toast(
        workspace: &WeakEntity<workspace::Workspace>,
        message: &'static str,
        cx: &mut App,
    ) {
        let workspace = workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    struct ClipboardToast;
                    workspace.show_toast(
                        workspace::Toast::new(
                            workspace::notifications::NotificationId::unique::<ClipboardToast>(),
                            message,
                        )
                        .autohide(),
                        cx,
                    );
                });
            }
        });
    }

    fn load_thread_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            Self::show_deferred_toast(&self.workspace, "No clipboard content available", cx);
            return;
        };

        let Some(encoded) = clipboard.text() else {
            Self::show_deferred_toast(&self.workspace, "Clipboard does not contain text", cx);
            return;
        };

        let thread_data = match base64::Engine::decode(&base64::prelude::BASE64_STANDARD, &encoded)
        {
            Ok(data) => data,
            Err(_) => {
                Self::show_deferred_toast(
                    &self.workspace,
                    "Failed to decode clipboard content (expected base64)",
                    cx,
                );
                return;
            }
        };

        let shared_thread = match SharedThread::from_bytes(&thread_data) {
            Ok(thread) => thread,
            Err(_) => {
                Self::show_deferred_toast(
                    &self.workspace,
                    "Failed to parse thread data from clipboard",
                    cx,
                );
                return;
            }
        };

        let db_thread = shared_thread.to_db_thread();
        let session_id = acp::SessionId::new(uuid::Uuid::new_v4().to_string());
        let thread_store = self.thread_store.clone();
        let title = db_thread.title.clone();
        let workspace = self.workspace.clone();

        cx.spawn_in(window, async move |this, cx| {
            thread_store
                .update(&mut cx.clone(), |store, cx| {
                    store.save_thread(session_id.clone(), db_thread, Default::default(), cx)
                })
                .await?;

            let thread_metadata = acp_thread::AgentSessionInfo {
                session_id,
                cwd: None,
                title: Some(title),
                updated_at: Some(chrono::Utc::now()),
                meta: None,
            };

            this.update_in(cx, |this, window, cx| {
                this.open_thread(thread_metadata, window, cx);
            })?;

            this.update_in(cx, |_, _window, cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        struct ThreadLoadedToast;
                        workspace.show_toast(
                            workspace::Toast::new(
                                workspace::notifications::NotificationId::unique::<ThreadLoadedToast>(),
                                "Thread loaded from clipboard",
                            )
                            .autohide(),
                            cx,
                        );
                    });
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn handle_agent_configuration_event(
        &mut self,
        _entity: &Entity<AgentConfiguration>,
        event: &AssistantConfigurationEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AssistantConfigurationEvent::NewThread(provider) => {
                if LanguageModelRegistry::read_global(cx)
                    .default_model()
                    .is_none_or(|model| model.provider.id() != provider.id())
                    && let Some(model) = provider.default_model(cx)
                {
                    update_settings_file(self.fs.clone(), cx, move |settings, _| {
                        let provider = model.provider_id().0.to_string();
                        let enable_thinking = model.supports_thinking();
                        let effort = model
                            .default_effort_level()
                            .map(|effort| effort.value.to_string());
                        let model = model.id().0.to_string();
                        settings
                            .agent
                            .get_or_insert_default()
                            .set_model(LanguageModelSelection {
                                provider: LanguageModelProviderSetting(provider),
                                model,
                                enable_thinking,
                                effort,
                            })
                    });
                }

                self.new_thread(&NewThread, window, cx);
                if let Some((thread, model)) = self
                    .active_native_agent_thread(cx)
                    .zip(provider.default_model(cx))
                {
                    thread.update(cx, |thread, cx| {
                        thread.set_model(model, cx);
                    });
                }
            }
        }
    }

    pub fn as_active_server_view(&self) -> Option<&Entity<ConnectionView>> {
        match &self.active_view {
            ActiveView::AgentThread { server_view } => Some(server_view),
            _ => None,
        }
    }

    pub fn as_active_thread_view(&self, cx: &App) -> Option<Entity<ThreadView>> {
        let server_view = self.as_active_server_view()?;
        server_view.read(cx).active_thread().cloned()
    }

    pub fn active_agent_thread(&self, cx: &App) -> Option<Entity<AcpThread>> {
        match &self.active_view {
            ActiveView::AgentThread { server_view, .. } => server_view
                .read(cx)
                .active_thread()
                .map(|r| r.read(cx).thread.clone()),
            _ => None,
        }
    }

    pub(crate) fn active_native_agent_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        match &self.active_view {
            ActiveView::AgentThread { server_view, .. } => {
                server_view.read(cx).as_native_thread(cx)
            }
            _ => None,
        }
    }

    pub(crate) fn active_text_thread_editor(&self) -> Option<Entity<TextThreadEditor>> {
        match &self.active_view {
            ActiveView::TextThread {
                text_thread_editor, ..
            } => Some(text_thread_editor.clone()),
            _ => None,
        }
    }

    fn set_active_view(
        &mut self,
        new_view: ActiveView,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_is_uninitialized = matches!(self.active_view, ActiveView::Uninitialized);
        let current_is_history = matches!(self.active_view, ActiveView::History { .. });
        let new_is_history = matches!(new_view, ActiveView::History { .. });

        let current_is_config = matches!(self.active_view, ActiveView::Configuration);
        let new_is_config = matches!(new_view, ActiveView::Configuration);

        let current_is_special = current_is_history || current_is_config;
        let new_is_special = new_is_history || new_is_config;

        if current_is_uninitialized || (current_is_special && !new_is_special) {
            self.active_view = new_view;
        } else if !current_is_special && new_is_special {
            self.previous_view = Some(std::mem::replace(&mut self.active_view, new_view));
        } else {
            if !new_is_special {
                self.previous_view = None;
            }
            self.active_view = new_view;
        }

        self._active_view_observation = match &self.active_view {
            ActiveView::AgentThread { server_view } => {
                Some(cx.observe(server_view, |this, _, cx| {
                    cx.emit(AgentPanelEvent::ActiveViewChanged);
                    this.serialize(cx);
                    cx.notify();
                }))
            }
            _ => None,
        };

        if focus {
            self.focus_handle(cx).focus(window, cx);
        }
        cx.emit(AgentPanelEvent::ActiveViewChanged);
    }

    fn populate_recently_updated_menu_section(
        mut menu: ContextMenu,
        panel: Entity<Self>,
        kind: HistoryKind,
        cx: &mut Context<ContextMenu>,
    ) -> ContextMenu {
        match kind {
            HistoryKind::AgentThreads => {
                let entries = panel
                    .read(cx)
                    .acp_history
                    .read(cx)
                    .sessions()
                    .iter()
                    .take(RECENTLY_UPDATED_MENU_LIMIT)
                    .cloned()
                    .collect::<Vec<_>>();

                if entries.is_empty() {
                    return menu;
                }

                menu = menu.header("Recently Updated");

                for entry in entries {
                    let title = entry
                        .title
                        .as_ref()
                        .filter(|title| !title.is_empty())
                        .cloned()
                        .unwrap_or_else(|| SharedString::new_static(DEFAULT_THREAD_TITLE));

                    menu = menu.entry(title, None, {
                        let panel = panel.downgrade();
                        let entry = entry.clone();
                        move |window, cx| {
                            let entry = entry.clone();
                            panel
                                .update(cx, move |this, cx| {
                                    this.load_agent_thread(entry.clone(), window, cx);
                                })
                                .ok();
                        }
                    });
                }
            }
            HistoryKind::TextThreads => {
                let entries = panel
                    .read(cx)
                    .text_thread_store
                    .read(cx)
                    .ordered_text_threads()
                    .take(RECENTLY_UPDATED_MENU_LIMIT)
                    .cloned()
                    .collect::<Vec<_>>();

                if entries.is_empty() {
                    return menu;
                }

                menu = menu.header("Recent Text Threads");

                for entry in entries {
                    let title = if entry.title.is_empty() {
                        SharedString::new_static(DEFAULT_THREAD_TITLE)
                    } else {
                        entry.title.clone()
                    };

                    menu = menu.entry(title, None, {
                        let panel = panel.downgrade();
                        let entry = entry.clone();
                        move |window, cx| {
                            let path = entry.path.clone();
                            panel
                                .update(cx, move |this, cx| {
                                    this.open_saved_text_thread(path.clone(), window, cx)
                                        .detach_and_log_err(cx);
                                })
                                .ok();
                        }
                    });
                }
            }
        }

        menu.separator()
    }

    pub fn selected_agent(&self) -> AgentType {
        self.selected_agent.clone()
    }

    fn selected_external_agent(&self) -> Option<ExternalAgent> {
        match &self.selected_agent {
            AgentType::NativeAgent => Some(ExternalAgent::NativeAgent),
            AgentType::Custom { name } => Some(ExternalAgent::Custom { name: name.clone() }),
            AgentType::TextThread => None,
        }
    }

    fn override_title(&self, session_id: &acp::SessionId) -> Option<SharedString> {
        self.session_title_overrides
            .iter()
            .find(|(id, _)| id == session_id)
            .map(|(_, title)| title.clone())
    }

    fn set_override_title(&mut self, session_id: acp::SessionId, title: SharedString) {
        if let Some(ix) = self
            .session_title_overrides
            .iter()
            .position(|(id, _)| id == &session_id)
        {
            self.session_title_overrides[ix].1 = title;
        } else {
            self.session_title_overrides.push((session_id, title));
        }
    }

    fn preferred_project_cwd(&self, cx: &App) -> PathBuf {
        let mut worktrees = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .collect::<Vec<_>>();
        worktrees.sort_by(|left, right| {
            left.read(cx)
                .is_single_file()
                .cmp(&right.read(cx).is_single_file())
        });

        worktrees
            .into_iter()
            .find_map(|worktree| {
                if worktree.read(cx).is_single_file() {
                    worktree.read(cx).abs_path().parent().map(Path::to_path_buf)
                } else {
                    Some(worktree.read(cx).abs_path().to_path_buf())
                }
            })
            .unwrap_or_else(|| paths::home_dir().as_path().to_path_buf())
    }

    fn format_relative_time(
        updated_at: Option<chrono::DateTime<chrono::Utc>>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> String {
        let updated_at = updated_at.unwrap_or(now);
        let delta = now.signed_duration_since(updated_at);
        if delta.num_seconds() <= 0 {
            return "now".to_string();
        }
        if delta.num_seconds() < 60 {
            return "now".to_string();
        }
        if delta.num_minutes() < 60 {
            return format!("{}m", delta.num_minutes());
        }
        if delta.num_hours() < 24 {
            return format!("{}h", delta.num_hours());
        }
        format!("{}d", delta.num_days())
    }

    fn mark_seen(&mut self, session_id: acp::SessionId, cx: &mut Context<Self>) {
        let ts = chrono::Utc::now().timestamp();
        if let Some(ix) = self
            .last_seen_sessions
            .iter()
            .position(|(id, _)| id == &session_id)
        {
            self.last_seen_sessions[ix].1 = ts;
        } else {
            self.last_seen_sessions.push((session_id, ts));
        }
        self.serialize(cx);
    }

    fn toggle_pinned_session(&mut self, session_id: acp::SessionId, cx: &mut Context<Self>) {
        if let Some(ix) = self.pinned_sessions.iter().position(|id| id == &session_id) {
            self.pinned_sessions.remove(ix);
        } else {
            self.pinned_sessions.push(session_id);
        }
        cx.notify();
        self.serialize(cx);
    }

    fn toggle_completed_session(&mut self, session_id: acp::SessionId, cx: &mut Context<Self>) {
        if let Some(ix) = self
            .completed_sessions
            .iter()
            .position(|id| id == &session_id)
        {
            self.completed_sessions.remove(ix);
        } else {
            self.completed_sessions.push(session_id);
        }
        self.completed_sessions_epoch = self.completed_sessions_epoch.saturating_add(1);
        self.sessions_sidebar_cache.key = None;
        cx.notify();
        self.serialize(cx);
    }

    fn activate_session(
        &mut self,
        session_id: acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mark_seen(session_id.clone(), cx);
        let thread = self
            .acp_history
            .read(cx)
            .session_for_id(&session_id)
            .unwrap_or_else(|| AgentSessionInfo::new(session_id));
        self.load_agent_thread(thread, window, cx);
    }

    fn start_rename_session(
        &mut self,
        session_id: acp::SessionId,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.renaming_session = Some(session_id);
        self.rename_editor
            .update(cx, |editor, cx| editor.set_text(title, window, cx));
        let editor = self.rename_editor.clone();
        window.defer(cx, move |window, cx| {
            editor.focus_handle(cx).focus(window, cx);
            editor.update(cx, |editor, cx| {
                editor.select_all(&editor::actions::SelectAll, window, cx)
            });
        });
        cx.notify();
    }

    fn commit_rename_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.renaming_session.take() else {
            return;
        };
        let new_title = self.rename_editor.read(cx).text(cx);
        let new_title = new_title.trim().to_string();
        if new_title.is_empty() {
            cx.notify();
            return;
        }
        self.rename_session_title(session_id, new_title.into(), window, cx);
        cx.notify();
    }

    fn rename_session_title(
        &mut self,
        session_id: acp::SessionId,
        new_title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_override_title(session_id.clone(), new_title.clone());

        if let Some(server_view) = self.as_active_server_view()
            && let Some(view) = server_view.read(cx).thread_view(&session_id)
            && let Some(native_thread) = view.read(cx).as_native_thread(cx)
        {
            native_thread.update(cx, |thread, cx| thread.set_title(new_title.clone(), cx));
        }

        let thread_store = self.thread_store.clone();
        let load_task =
            thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx));
        cx.spawn_in(window, async move |_this, cx| {
            if let Some(mut db_thread) = load_task.await.ok().flatten() {
                db_thread.title = new_title.clone();
                let save_task = cx.update(|_window, cx| {
                    thread_store.update(cx, |store, cx| {
                        store.save_thread(session_id, db_thread, Default::default(), cx)
                    })
                })?;
                save_task.await.log_err();
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn build_external_clone_prompt(markdown: String) -> String {
        format!(
            "Continue this conversation as a new branch. Use the transcript below as context.\n\n{markdown}"
        )
    }

    fn live_external_session_markdown(
        &self,
        session_id: &acp::SessionId,
        cx: &App,
    ) -> Option<String> {
        let server_view = self.as_active_server_view()?;
        let view = server_view.read(cx).thread_view(session_id)?;
        Some(view.read(cx).thread.read(cx).to_markdown(cx))
    }

    fn duplicate_session(
        &mut self,
        session_id: acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.selected_agent, AgentType::NativeAgent) {
            let Some(ext_agent) = self.selected_external_agent() else {
                return;
            };

            if let Some(markdown) = self.live_external_session_markdown(&session_id, cx) {
                let prompt = Self::build_external_clone_prompt(markdown);
                self.external_thread(
                    Some(ext_agent),
                    None,
                    Some(AgentInitialContent::ContentBlock {
                        blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))],
                        auto_submit: false,
                    }),
                    window,
                    cx,
                );
                return;
            }

            let fallback_cwd = self.preferred_project_cwd(cx);
            let source_session = self
                .acp_history
                .read(cx)
                .session_for_id(&session_id)
                .unwrap_or_else(|| AgentSessionInfo {
                    session_id: session_id.clone(),
                    cwd: Some(fallback_cwd.clone()),
                    title: None,
                    updated_at: None,
                    meta: None,
                });
            let session_cwd = source_session
                .cwd
                .clone()
                .unwrap_or_else(|| fallback_cwd.clone());
            let project = self.project.clone();
            let store = project.read(cx).agent_server_store().clone();
            let server = ext_agent.server(self.fs.clone(), self.thread_store.clone());
            let delegate = AgentServerDelegate::new(store, project.clone(), None, None);
            let connect_task = server.connect(delegate, cx);

            cx.spawn_in(window, async move |this, cx| {
                let connection = connect_task.await?;
                if !connection.supports_load_session() {
                    anyhow::bail!("This external agent does not support loading session history");
                }

                let load_task = cx.update(|_window, cx| {
                    connection.clone().load_session(
                        source_session.clone(),
                        project.clone(),
                        session_cwd.as_path(),
                        cx,
                    )
                })?;
                let thread = load_task.await?;
                let markdown = cx.update(|_window, cx| thread.read(cx).to_markdown(cx))?;

                this.update_in(cx, |this, window, cx| {
                    let prompt = Self::build_external_clone_prompt(markdown);
                    this.external_thread(
                        Some(ext_agent),
                        None,
                        Some(AgentInitialContent::ContentBlock {
                            blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))],
                            auto_submit: false,
                        }),
                        window,
                        cx,
                    );
                })?;

                anyhow::Ok(())
            })
            .detach_and_log_err(cx);

            return;
        }

        let thread_store = self.thread_store.clone();
        let load_task = thread_store.update(cx, |store, cx| store.load_thread(session_id, cx));
        cx.spawn_in(window, async move |this, cx| {
            let db_thread = load_task
                .await?
                .ok_or_else(|| anyhow::anyhow!("thread not found"))?;
            let new_session_id = acp::SessionId::new(uuid::Uuid::new_v4().to_string());
            let title = db_thread.title.clone();
            let save_task = cx.update(|_window, cx| {
                thread_store.update(cx, |store, cx| {
                    store.save_thread(new_session_id.clone(), db_thread, Default::default(), cx)
                })
            })?;
            save_task.await?;
            this.update_in(cx, |this, window, cx| {
                this.open_thread(
                    AgentSessionInfo {
                        session_id: new_session_id,
                        cwd: None,
                        title: Some(title),
                        updated_at: Some(chrono::Utc::now()),
                        meta: None,
                    },
                    window,
                    cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn delete_session(
        &mut self,
        session_id: acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.pinned_sessions.iter().position(|id| id == &session_id) {
            self.pinned_sessions.remove(ix);
        }
        let mut completed_changed = false;
        if let Some(ix) = self
            .completed_sessions
            .iter()
            .position(|id| id == &session_id)
        {
            self.completed_sessions.remove(ix);
            completed_changed = true;
        }
        if let Some(ix) = self
            .session_title_overrides
            .iter()
            .position(|(id, _)| id == &session_id)
        {
            self.session_title_overrides.remove(ix);
        }
        if completed_changed {
            self.completed_sessions_epoch = self.completed_sessions_epoch.saturating_add(1);
            self.sessions_sidebar_cache.key = None;
        }
        let delete_task = self
            .acp_history
            .update(cx, |history, cx| history.delete_session(&session_id, cx));
        cx.spawn_in(window, async move |_, _cx| {
            delete_task.await.log_err();
        })
        .detach();
        cx.notify();
        self.serialize(cx);
    }

    fn reset_sessions_sidebar_width(&mut self, cx: &mut Context<Self>) {
        self.sessions_sidebar_width = SESSIONS_DEFAULT_WIDTH;
        cx.notify();
    }

    fn resize_sessions_sidebar_by_drag(
        &mut self,
        drag_x: Pixels,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.previous_sessions_drag_x == Some(drag_x) {
            return;
        }
        self.previous_sessions_drag_x = Some(drag_x);
        let max = (self.bounds.size.width - px(24.)).max(SESSIONS_MIN_WIDTH);
        let width = (self.bounds.right() - drag_x)
            .clamp(SESSIONS_MIN_WIDTH, SESSIONS_MAX_WIDTH.min(max))
            .round();
        self.sessions_sidebar_width = width;
        self.serialize(cx);
        cx.notify();
    }

    fn sync_agent_servers_from_extensions(&mut self, cx: &mut Context<Self>) {
        if let Some(extension_store) = ExtensionStore::try_global(cx) {
            let (manifests, extensions_dir) = {
                let store = extension_store.read(cx);
                let installed = store.installed_extensions();
                let manifests: Vec<_> = installed
                    .iter()
                    .map(|(id, entry)| (id.clone(), entry.manifest.clone()))
                    .collect();
                let extensions_dir = paths::extensions_dir().join("installed");
                (manifests, extensions_dir)
            };

            self.project.update(cx, |project, cx| {
                project.agent_server_store().update(cx, |store, cx| {
                    let manifest_refs: Vec<_> = manifests
                        .iter()
                        .map(|(id, manifest)| (id.as_ref(), manifest.as_ref()))
                        .collect();
                    store.sync_extension_agents(manifest_refs, extensions_dir, cx);
                });
            });
        }
    }

    pub fn new_external_thread_with_text(
        &mut self,
        initial_text: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_thread(
            None,
            None,
            initial_text.map(|text| AgentInitialContent::ContentBlock {
                blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(text))],
                auto_submit: false,
            }),
            window,
            cx,
        );
    }

    pub fn new_agent_thread(
        &mut self,
        agent: AgentType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match agent {
            AgentType::TextThread => {
                window.dispatch_action(NewTextThread.boxed_clone(), cx);
            }
            AgentType::NativeAgent => self.external_thread(
                Some(crate::ExternalAgent::NativeAgent),
                None,
                None,
                window,
                cx,
            ),
            AgentType::Custom { name } => self.external_thread(
                Some(crate::ExternalAgent::Custom { name }),
                None,
                None,
                window,
                cx,
            ),
        }
    }

    pub fn load_agent_thread(
        &mut self,
        thread: AgentSessionInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(agent) = self.selected_external_agent() else {
            return;
        };
        self.mark_seen(thread.session_id.clone(), cx);
        self.external_thread(Some(agent), Some(thread), None, window, cx);
    }

    fn _external_thread(
        &mut self,
        server: Rc<dyn AgentServer>,
        resume_thread: Option<AgentSessionInfo>,
        initial_content: Option<AgentInitialContent>,
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        ext_agent: ExternalAgent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected_agent = AgentType::from(ext_agent);
        let can_reuse_server_view = self.selected_agent == selected_agent
            && (matches!(self.active_view, ActiveView::AgentThread { .. })
                || matches!(
                    (&self.active_view, &self.previous_view),
                    (
                        ActiveView::History { .. } | ActiveView::Configuration,
                        Some(ActiveView::AgentThread { .. })
                    )
                ));

        if self.selected_agent != selected_agent {
            self.selected_agent = selected_agent;
            self.sessions_sidebar_show_all = false;
            self.serialize(cx);
        }

        if can_reuse_server_view {
            if matches!(
                self.active_view,
                ActiveView::History { .. } | ActiveView::Configuration
            ) {
                if let Some(previous_view) = self.previous_view.take() {
                    self.set_active_view(previous_view, true, window, cx);
                }
            }

            if let Some(server_view) = self.as_active_server_view().cloned() {
                if let Some(resume_thread) = resume_thread {
                    server_view.update(cx, |server_view, cx| {
                        server_view.open_session(resume_thread, window, cx);
                    });
                } else {
                    server_view.update(cx, |server_view, cx| {
                        server_view.new_session(initial_content, window, cx);
                    });
                }
                return;
            }
        }

        let thread_store = server
            .clone()
            .downcast::<agent::NativeAgentServer>()
            .is_some()
            .then(|| self.thread_store.clone());

        let server_view = cx.new(|cx| {
            crate::ConnectionView::new(
                server,
                resume_thread,
                initial_content,
                workspace.clone(),
                project,
                thread_store,
                self.prompt_store.clone(),
                self.acp_history.clone(),
                window,
                cx,
            )
        });

        self.set_active_view(ActiveView::AgentThread { server_view }, true, window, cx);
    }
}

impl Focusable for AgentPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.active_view {
            ActiveView::Uninitialized => self.focus_handle.clone(),
            ActiveView::AgentThread { server_view, .. } => server_view.focus_handle(cx),
            ActiveView::History { kind } => match kind {
                HistoryKind::AgentThreads => self.acp_history.focus_handle(cx),
                HistoryKind::TextThreads => self.text_thread_history.focus_handle(cx),
            },
            ActiveView::TextThread {
                text_thread_editor, ..
            } => text_thread_editor.focus_handle(cx),
            ActiveView::Configuration => {
                if let Some(configuration) = self.configuration.as_ref() {
                    configuration.focus_handle(cx)
                } else {
                    self.focus_handle.clone()
                }
            }
        }
    }
}

fn agent_panel_dock_position(cx: &App) -> DockPosition {
    AgentSettings::get_global(cx).dock.into()
}

pub enum AgentPanelEvent {
    ActiveViewChanged,
}

impl EventEmitter<PanelEvent> for AgentPanel {}
impl EventEmitter<AgentPanelEvent> for AgentPanel {}

impl Panel for AgentPanel {
    fn persistent_name() -> &'static str {
        "AgentPanel"
    }

    fn panel_key() -> &'static str {
        AGENT_PANEL_KEY
    }

    fn position(&self, _window: &Window, cx: &App) -> DockPosition {
        agent_panel_dock_position(cx)
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position != DockPosition::Bottom
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings
                .agent
                .get_or_insert_default()
                .set_dock(position.into());
        });
    }

    fn size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = AgentSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => {
                self.width.unwrap_or(settings.default_width)
            }
            DockPosition::Bottom => self.height.unwrap_or(settings.default_height),
        }
    }

    fn set_size(&mut self, size: Option<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => self.width = size,
            DockPosition::Bottom => self.height = size,
        }
        self.serialize(cx);
        cx.notify();
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active && matches!(self.active_view, ActiveView::Uninitialized) {
            let selected_agent = self.selected_agent.clone();
            self.new_agent_thread(selected_agent, window, cx);
        }
    }

    fn remote_id() -> Option<proto::PanelId> {
        Some(proto::PanelId::AssistantPanel)
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        (self.enabled(cx) && AgentSettings::get_global(cx).button).then_some(IconName::ZedAssistant)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Agent Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        3
    }

    fn enabled(&self, cx: &App) -> bool {
        AgentSettings::get_global(cx).enabled(cx)
    }

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }
}

impl AgentPanel {
    fn render_title_view(&self, _window: &mut Window, cx: &Context<Self>) -> AnyElement {
        const LOADING_SUMMARY_PLACEHOLDER: &str = "Loading Summary…";

        let content = match &self.active_view {
            ActiveView::AgentThread { server_view } => {
                let is_generating_title = server_view
                    .read(cx)
                    .as_native_thread(cx)
                    .map_or(false, |t| t.read(cx).is_generating_title());

                if let Some(title_editor) = server_view
                    .read(cx)
                    .parent_thread(cx)
                    .map(|r| r.read(cx).title_editor.clone())
                {
                    let container = div()
                        .w_full()
                        .on_action({
                            let thread_view = server_view.downgrade();
                            move |_: &menu::Confirm, window, cx| {
                                if let Some(thread_view) = thread_view.upgrade() {
                                    thread_view.focus_handle(cx).focus(window, cx);
                                }
                            }
                        })
                        .on_action({
                            let thread_view = server_view.downgrade();
                            move |_: &editor::actions::Cancel, window, cx| {
                                if let Some(thread_view) = thread_view.upgrade() {
                                    thread_view.focus_handle(cx).focus(window, cx);
                                }
                            }
                        })
                        .child(title_editor);

                    if is_generating_title {
                        container
                            .with_animation(
                                "generating_title",
                                Animation::new(Duration::from_secs(2))
                                    .repeat()
                                    .with_easing(pulsating_between(0.4, 0.8)),
                                |div, delta| div.opacity(delta),
                            )
                            .into_any_element()
                    } else {
                        container.into_any_element()
                    }
                } else {
                    Label::new(server_view.read(cx).title(cx))
                        .color(Color::Muted)
                        .truncate()
                        .into_any_element()
                }
            }
            ActiveView::TextThread {
                title_editor,
                text_thread_editor,
                ..
            } => {
                let summary = text_thread_editor.read(cx).text_thread().read(cx).summary();

                match summary {
                    TextThreadSummary::Pending => Label::new(TextThreadSummary::DEFAULT)
                        .color(Color::Muted)
                        .truncate()
                        .into_any_element(),
                    TextThreadSummary::Content(summary) => {
                        if summary.done {
                            div()
                                .w_full()
                                .child(title_editor.clone())
                                .into_any_element()
                        } else {
                            Label::new(LOADING_SUMMARY_PLACEHOLDER)
                                .truncate()
                                .color(Color::Muted)
                                .with_animation(
                                    "generating_title",
                                    Animation::new(Duration::from_secs(2))
                                        .repeat()
                                        .with_easing(pulsating_between(0.4, 0.8)),
                                    |label, delta| label.alpha(delta),
                                )
                                .into_any_element()
                        }
                    }
                    TextThreadSummary::Error => h_flex()
                        .w_full()
                        .child(title_editor.clone())
                        .child(
                            IconButton::new("retry-summary-generation", IconName::RotateCcw)
                                .icon_size(IconSize::Small)
                                .on_click({
                                    let text_thread_editor = text_thread_editor.clone();
                                    move |_, _window, cx| {
                                        text_thread_editor.update(cx, |text_thread_editor, cx| {
                                            text_thread_editor.regenerate_summary(cx);
                                        });
                                    }
                                })
                                .tooltip(move |_window, cx| {
                                    cx.new(|_| {
                                        Tooltip::new("Failed to generate title")
                                            .meta("Click to try again")
                                    })
                                    .into()
                                }),
                        )
                        .into_any_element(),
                }
            }
            ActiveView::History { kind } => {
                let title = match kind {
                    HistoryKind::AgentThreads => "History",
                    HistoryKind::TextThreads => "Text Thread History",
                };
                Label::new(title).truncate().into_any_element()
            }
            ActiveView::Configuration => Label::new("Settings").truncate().into_any_element(),
            ActiveView::Uninitialized => Label::new("Agent").truncate().into_any_element(),
        };

        h_flex()
            .key_context("TitleEditor")
            .id("TitleEditor")
            .flex_grow()
            .w_full()
            .max_w_full()
            .overflow_x_scroll()
            .child(content)
            .into_any()
    }

    fn handle_regenerate_thread_title(thread_view: Entity<ConnectionView>, cx: &mut App) {
        thread_view.update(cx, |thread_view, cx| {
            if let Some(thread) = thread_view.as_native_thread(cx) {
                thread.update(cx, |thread, cx| {
                    thread.generate_title(cx);
                });
            }
        });
    }

    fn handle_regenerate_text_thread_title(
        text_thread_editor: Entity<TextThreadEditor>,
        cx: &mut App,
    ) {
        text_thread_editor.update(cx, |text_thread_editor, cx| {
            text_thread_editor.regenerate_summary(cx);
        });
    }

    fn render_panel_options_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);

        let full_screen_label = if self.is_zoomed(window, cx) {
            "Disable Full Screen"
        } else {
            "Enable Full Screen"
        };

        let text_thread_view = match &self.active_view {
            ActiveView::TextThread {
                text_thread_editor, ..
            } => Some(text_thread_editor.clone()),
            _ => None,
        };
        let text_thread_with_messages = match &self.active_view {
            ActiveView::TextThread {
                text_thread_editor, ..
            } => text_thread_editor
                .read(cx)
                .text_thread()
                .read(cx)
                .messages(cx)
                .any(|message| message.role == language_model::Role::Assistant),
            _ => false,
        };

        let thread_view = match &self.active_view {
            ActiveView::AgentThread { server_view } => Some(server_view.clone()),
            _ => None,
        };
        let thread_with_messages = match &self.active_view {
            ActiveView::AgentThread { server_view } => {
                server_view.read(cx).has_user_submitted_prompt(cx)
            }
            _ => false,
        };
        let has_auth_methods = match &self.active_view {
            ActiveView::AgentThread { server_view } => server_view.read(cx).has_auth_methods(),
            _ => false,
        };

        PopoverMenu::new("agent-options-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-options-menu", IconName::Ellipsis)
                    .icon_size(IconSize::Small),
                {
                    let focus_handle = focus_handle.clone();
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            "Toggle Agent Menu",
                            &ToggleOptionsMenu,
                            &focus_handle,
                            cx,
                        )
                    }
                },
            )
            .anchor(Corner::TopRight)
            .with_handle(self.agent_panel_menu_handle.clone())
            .menu({
                move |window, cx| {
                    Some(ContextMenu::build(window, cx, |mut menu, _window, _| {
                        menu = menu.context(focus_handle.clone());

                        if thread_with_messages | text_thread_with_messages {
                            menu = menu.header("Current Thread");

                            if let Some(text_thread_view) = text_thread_view.as_ref() {
                                menu = menu
                                    .entry("Regenerate Thread Title", None, {
                                        let text_thread_view = text_thread_view.clone();
                                        move |_, cx| {
                                            Self::handle_regenerate_text_thread_title(
                                                text_thread_view.clone(),
                                                cx,
                                            );
                                        }
                                    })
                                    .separator();
                            }

                            if let Some(thread_view) = thread_view.as_ref() {
                                menu = menu
                                    .entry("Regenerate Thread Title", None, {
                                        let thread_view = thread_view.clone();
                                        move |_, cx| {
                                            Self::handle_regenerate_thread_title(
                                                thread_view.clone(),
                                                cx,
                                            );
                                        }
                                    })
                                    .separator();
                            }
                        }

                        menu = menu
                            .header("MCP Servers")
                            .action(
                                "View Server Extensions",
                                Box::new(zed_actions::Extensions {
                                    category_filter: Some(
                                        zed_actions::ExtensionCategoryFilter::ContextServers,
                                    ),
                                    id: None,
                                }),
                            )
                            .action("Add Custom Server…", Box::new(AddContextServer))
                            .separator()
                            .action("Rules", Box::new(OpenRulesLibrary::default()))
                            .action("Profiles", Box::new(ManageProfiles::default()))
                            .action("Settings", Box::new(OpenSettings))
                            .separator()
                            .action(full_screen_label, Box::new(ToggleZoom));

                        if has_auth_methods {
                            menu = menu.action("Reauthenticate", Box::new(ReauthenticateAgent))
                        }

                        menu
                    }))
                }
            })
    }

    fn render_recent_entries_menu(
        &self,
        icon: IconName,
        corner: Corner,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);

        PopoverMenu::new("agent-nav-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-nav-menu", icon).icon_size(IconSize::Small),
                {
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            "Toggle Recently Updated Threads",
                            &ToggleNavigationMenu,
                            &focus_handle,
                            cx,
                        )
                    }
                },
            )
            .anchor(corner)
            .with_handle(self.agent_navigation_menu_handle.clone())
            .menu({
                let menu = self.agent_navigation_menu.clone();
                move |window, cx| {
                    telemetry::event!("View Thread History Clicked");

                    if let Some(menu) = menu.as_ref() {
                        menu.update(cx, |_, cx| {
                            cx.defer_in(window, |menu, window, cx| {
                                menu.rebuild(window, cx);
                            });
                        })
                    }
                    menu.clone()
                }
            })
    }

    fn render_toolbar_back_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);

        IconButton::new("go-back", IconName::ArrowLeft)
            .icon_size(IconSize::Small)
            .on_click(cx.listener(|this, _, window, cx| {
                this.go_back(&workspace::GoBack, window, cx);
            }))
            .tooltip({
                move |_window, cx| {
                    Tooltip::for_action_in("Go Back", &workspace::GoBack, &focus_handle, cx)
                }
            })
    }

    fn render_toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let agent_server_store = self.project.read(cx).agent_server_store().clone();
        let focus_handle = self.focus_handle(cx);

        let (selected_agent_custom_icon, selected_agent_label) =
            if let AgentType::Custom { name, .. } = &self.selected_agent {
                let store = agent_server_store.read(cx);
                let icon = store.agent_icon(&ExternalAgentServerName(name.clone()));

                let label = store
                    .agent_display_name(&ExternalAgentServerName(name.clone()))
                    .unwrap_or_else(|| self.selected_agent.label());
                (icon, label)
            } else {
                (None, self.selected_agent.label())
            };

        let active_thread = match &self.active_view {
            ActiveView::AgentThread { server_view } => server_view.read(cx).as_native_thread(cx),
            ActiveView::Uninitialized
            | ActiveView::TextThread { .. }
            | ActiveView::History { .. }
            | ActiveView::Configuration => None,
        };

        let new_thread_menu = PopoverMenu::new("new_thread_menu")
            .trigger_with_tooltip(
                IconButton::new("new_thread_menu_btn", IconName::Plus).icon_size(IconSize::Small),
                {
                    let focus_handle = focus_handle.clone();
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            "New Thread…",
                            &ToggleNewThreadMenu,
                            &focus_handle,
                            cx,
                        )
                    }
                },
            )
            .anchor(Corner::TopRight)
            .with_handle(self.new_thread_menu_handle.clone())
            .menu({
                let selected_agent = self.selected_agent.clone();
                let is_agent_selected = move |agent_type: AgentType| selected_agent == agent_type;

                let workspace = self.workspace.clone();
                let is_via_collab = workspace
                    .update(cx, |workspace, cx| {
                        workspace.project().read(cx).is_via_collab()
                    })
                    .unwrap_or_default();

                move |window, cx| {
                    telemetry::event!("New Thread Clicked");

                    let active_thread = active_thread.clone();
                    Some(ContextMenu::build(window, cx, |menu, _window, cx| {
                        menu.context(focus_handle.clone())
                            .when_some(active_thread, |this, active_thread| {
                                let thread = active_thread.read(cx);

                                if !thread.is_empty() {
                                    let session_id = thread.id().clone();
                                    this.item(
                                        ContextMenuEntry::new("New From Summary")
                                            .icon(IconName::ThreadFromSummary)
                                            .icon_color(Color::Muted)
                                            .handler(move |window, cx| {
                                                window.dispatch_action(
                                                    Box::new(NewNativeAgentThreadFromSummary {
                                                        from_session_id: session_id.clone(),
                                                    }),
                                                    cx,
                                                );
                                            }),
                                    )
                                } else {
                                    this
                                }
                            })
                            .item(
                                ContextMenuEntry::new("Zed Agent")
                                    .when(
                                        is_agent_selected(AgentType::NativeAgent)
                                            | is_agent_selected(AgentType::TextThread),
                                        |this| {
                                            this.action(Box::new(NewExternalAgentThread {
                                                agent: None,
                                            }))
                                        },
                                    )
                                    .icon(IconName::ZedAgent)
                                    .icon_color(Color::Muted)
                                    .handler({
                                        let workspace = workspace.clone();
                                        move |window, cx| {
                                            if let Some(workspace) = workspace.upgrade() {
                                                workspace.update(cx, |workspace, cx| {
                                                    if let Some(panel) =
                                                        workspace.panel::<AgentPanel>(cx)
                                                    {
                                                        panel.update(cx, |panel, cx| {
                                                            panel.new_agent_thread(
                                                                AgentType::NativeAgent,
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }
                                                });
                                            }
                                        }
                                    }),
                            )
                            .item(
                                ContextMenuEntry::new("Text Thread")
                                    .action(NewTextThread.boxed_clone())
                                    .icon(IconName::TextThread)
                                    .icon_color(Color::Muted)
                                    .handler({
                                        let workspace = workspace.clone();
                                        move |window, cx| {
                                            if let Some(workspace) = workspace.upgrade() {
                                                workspace.update(cx, |workspace, cx| {
                                                    if let Some(panel) =
                                                        workspace.panel::<AgentPanel>(cx)
                                                    {
                                                        panel.update(cx, |panel, cx| {
                                                            panel.new_agent_thread(
                                                                AgentType::TextThread,
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }
                                                });
                                            }
                                        }
                                    }),
                            )
                            .separator()
                            .header("External Agents")
                            .map(|mut menu| {
                                let agent_server_store = agent_server_store.read(cx);
                                let registry_store =
                                    project::AgentRegistryStore::try_global(cx);
                                let registry_store_ref =
                                    registry_store.as_ref().map(|s| s.read(cx));

                                struct AgentMenuItem {
                                    id: ExternalAgentServerName,
                                    display_name: SharedString,
                                }

                                let agent_items = agent_server_store
                                    .external_agents()
                                    .map(|name| {
                                        let display_name = agent_server_store
                                            .agent_display_name(name)
                                            .or_else(|| {
                                                registry_store_ref
                                                    .as_ref()
                                                    .and_then(|store| store.agent(name.0.as_ref()))
                                                    .map(|a| a.name().clone())
                                            })
                                            .unwrap_or_else(|| name.0.clone());
                                        AgentMenuItem {
                                            id: name.clone(),
                                            display_name,
                                        }
                                    })
                                    .sorted_unstable_by_key(|e| e.display_name.to_lowercase())
                                    .collect::<Vec<_>>();

                                for item in &agent_items {
                                    let mut entry =
                                        ContextMenuEntry::new(item.display_name.clone());

                                    let icon_path = agent_server_store
                                        .agent_icon(&item.id)
                                        .or_else(|| {
                                            registry_store_ref
                                                .as_ref()
                                                .and_then(|store| store.agent(item.id.0.as_str()))
                                                .and_then(|a| a.icon_path().cloned())
                                        });

                                    if let Some(icon_path) = icon_path {
                                        entry = entry.custom_icon_svg(icon_path);
                                    } else {
                                        entry = entry.icon(IconName::Sparkle);
                                    }

                                    entry = entry
                                        .when(
                                            is_agent_selected(AgentType::Custom {
                                                name: item.id.0.clone(),
                                            }),
                                            |this| {
                                                this.action(Box::new(
                                                    NewExternalAgentThread { agent: None },
                                                ))
                                            },
                                        )
                                        .icon_color(Color::Muted)
                                        .disabled(is_via_collab)
                                        .handler({
                                            let workspace = workspace.clone();
                                            let agent_id = item.id.clone();
                                            move |window, cx| {
                                                if let Some(workspace) = workspace.upgrade() {
                                                    workspace.update(cx, |workspace, cx| {
                                                        if let Some(panel) =
                                                            workspace.panel::<AgentPanel>(cx)
                                                        {
                                                            panel.update(cx, |panel, cx| {
                                                                panel.new_agent_thread(
                                                                    AgentType::Custom {
                                                                        name: agent_id.0.clone(),
                                                                    },
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    });
                                                }
                                            }
                                        });

                                    menu = menu.item(entry);
                                }

                                menu
                            })
                            .separator()
                            .map(|mut menu| {
                                let agent_server_store = agent_server_store.read(cx);
                                let registry_store =
                                    project::AgentRegistryStore::try_global(cx);
                                let registry_store_ref =
                                    registry_store.as_ref().map(|s| s.read(cx));

                                let previous_built_in_ids: &[ExternalAgentServerName] =
                                    &[CLAUDE_AGENT_NAME.into(), CODEX_NAME.into(), GEMINI_NAME.into()];

                                let promoted_items = previous_built_in_ids
                                    .iter()
                                    .filter(|id| {
                                        !agent_server_store.external_agents.contains_key(*id)
                                    })
                                    .map(|name| {
                                        let display_name = registry_store_ref
                                            .as_ref()
                                            .and_then(|store| store.agent(name.0.as_ref()))
                                            .map(|a| a.name().clone())
                                            .unwrap_or_else(|| name.0.clone());
                                        (name.clone(), display_name)
                                    })
                                    .sorted_unstable_by_key(|(_, display_name)| display_name.to_lowercase())
                                    .collect::<Vec<_>>();

                                for (agent_id, display_name) in &promoted_items {
                                    let mut entry =
                                        ContextMenuEntry::new(display_name.clone());

                                    let icon_path = registry_store_ref
                                        .as_ref()
                                        .and_then(|store| store.agent(agent_id.0.as_str()))
                                        .and_then(|a| a.icon_path().cloned());

                                    if let Some(icon_path) = icon_path {
                                        entry = entry.custom_icon_svg(icon_path);
                                    } else {
                                        entry = entry.icon(IconName::Sparkle);
                                    }

                                    entry = entry
                                        .icon_color(Color::Muted)
                                        .disabled(is_via_collab)
                                        .handler({
                                            let workspace = workspace.clone();
                                            let agent_id = agent_id.clone();
                                            move |window, cx| {
                                                let fs = <dyn fs::Fs>::global(cx);
                                                let agent_id_string =
                                                    agent_id.to_string();
                                                settings::update_settings_file(
                                                    fs,
                                                    cx,
                                                    move |settings, _| {
                                                        let agent_servers = settings
                                                            .agent_servers
                                                            .get_or_insert_default();
                                                        agent_servers.entry(agent_id_string).or_insert_with(|| {
                                                            settings::CustomAgentServerSettings::Registry {
                                                                default_mode: None,
                                                                default_model: None,
                                                                env: Default::default(),
                                                                favorite_models: Vec::new(),
                                                                default_config_options: Default::default(),
                                                                favorite_config_option_values: Default::default(),
                                                            }
                                                        });
                                                    },
                                                );

                                                if let Some(workspace) = workspace.upgrade() {
                                                    workspace.update(cx, |workspace, cx| {
                                                        if let Some(panel) =
                                                            workspace.panel::<AgentPanel>(cx)
                                                        {
                                                            panel.update(cx, |panel, cx| {
                                                                panel.new_agent_thread(
                                                                    AgentType::Custom {
                                                                        name: agent_id.0.clone(),
                                                                    },
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    });
                                                }
                                            }
                                        });

                                    menu = menu.item(entry);
                                }

                                menu
                            })
                            .item(
                                ContextMenuEntry::new("Add More Agents")
                                    .icon(IconName::Plus)
                                    .icon_color(Color::Muted)
                                    .handler({
                                        move |window, cx| {
                                            window.dispatch_action(
                                                Box::new(zed_actions::AcpRegistry),
                                                cx,
                                            )
                                        }
                                    }),
                            )
                    }))
                }
            });

        let is_thread_loading = self
            .active_thread_view()
            .map(|thread| thread.read(cx).is_loading())
            .unwrap_or(false);

        let has_custom_icon = selected_agent_custom_icon.is_some();

        let selected_agent = div()
            .id("selected_agent_icon")
            .when_some(selected_agent_custom_icon, |this, icon_path| {
                this.px_1()
                    .child(Icon::from_external_svg(icon_path).color(Color::Muted))
            })
            .when(!has_custom_icon, |this| {
                this.when_some(self.selected_agent.icon(), |this, icon| {
                    this.px_1().child(Icon::new(icon).color(Color::Muted))
                })
            })
            .tooltip(move |_, cx| {
                Tooltip::with_meta(selected_agent_label.clone(), None, "Selected Agent", cx)
            });

        let selected_agent = if is_thread_loading {
            selected_agent
                .with_animation(
                    "pulsating-icon",
                    Animation::new(Duration::from_secs(1))
                        .repeat()
                        .with_easing(pulsating_between(0.2, 0.6)),
                    |icon, delta| icon.opacity(delta),
                )
                .into_any_element()
        } else {
            selected_agent.into_any_element()
        };

        let show_history_menu = self.history_kind_for_selected_agent(cx).is_some();

        h_flex()
            .id("agent-panel-toolbar")
            .h(Tab::container_height(cx))
            .max_w_full()
            .flex_none()
            .justify_between()
            .gap_2()
            .bg(cx.theme().colors().tab_bar_background)
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .size_full()
                    .gap(DynamicSpacing::Base04.rems(cx))
                    .pl(DynamicSpacing::Base04.rems(cx))
                    .child(match &self.active_view {
                        ActiveView::History { .. } | ActiveView::Configuration => {
                            self.render_toolbar_back_button(cx).into_any_element()
                        }
                        _ => selected_agent.into_any_element(),
                    })
                    .child(self.render_title_view(window, cx)),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap(DynamicSpacing::Base02.rems(cx))
                    .pl(DynamicSpacing::Base04.rems(cx))
                    .pr(DynamicSpacing::Base06.rems(cx))
                    .child(new_thread_menu)
                    .when(show_history_menu, |this| {
                        this.child(self.render_recent_entries_menu(
                            IconName::MenuAltTemp,
                            Corner::TopRight,
                            cx,
                        ))
                    })
                    .child(self.render_panel_options_menu(window, cx)),
            )
    }

    fn should_render_trial_end_upsell(&self, cx: &mut Context<Self>) -> bool {
        if TrialEndUpsell::dismissed() {
            return false;
        }

        match &self.active_view {
            ActiveView::TextThread { .. } => {
                if LanguageModelRegistry::global(cx)
                    .read(cx)
                    .default_model()
                    .is_some_and(|model| {
                        model.provider.id() != language_model::ZED_CLOUD_PROVIDER_ID
                    })
                {
                    return false;
                }
            }
            ActiveView::Uninitialized
            | ActiveView::AgentThread { .. }
            | ActiveView::History { .. }
            | ActiveView::Configuration => return false,
        }

        let plan = self.user_store.read(cx).plan();
        let has_previous_trial = self.user_store.read(cx).trial_started_at().is_some();

        plan.is_some_and(|plan| plan == Plan::ZedFree) && has_previous_trial
    }

    fn should_render_onboarding(&self, cx: &mut Context<Self>) -> bool {
        if self.on_boarding_upsell_dismissed.load(Ordering::Acquire) {
            return false;
        }

        let user_store = self.user_store.read(cx);

        if user_store.plan().is_some_and(|plan| plan == Plan::ZedPro)
            && user_store
                .subscription_period()
                .and_then(|period| period.0.checked_add_days(chrono::Days::new(1)))
                .is_some_and(|date| date < chrono::Utc::now())
        {
            OnboardingUpsell::set_dismissed(true, cx);
            self.on_boarding_upsell_dismissed
                .store(true, Ordering::Release);
            return false;
        }

        match &self.active_view {
            ActiveView::Uninitialized | ActiveView::History { .. } | ActiveView::Configuration => {
                false
            }
            ActiveView::AgentThread { server_view, .. }
                if server_view.read(cx).as_native_thread(cx).is_none() =>
            {
                false
            }
            _ => {
                let history_is_empty = self.acp_history.read(cx).is_empty();

                let has_configured_non_zed_providers = LanguageModelRegistry::read_global(cx)
                    .visible_providers()
                    .iter()
                    .any(|provider| {
                        provider.is_authenticated(cx)
                            && provider.id() != language_model::ZED_CLOUD_PROVIDER_ID
                    });

                history_is_empty || !has_configured_non_zed_providers
            }
        }
    }

    fn render_onboarding(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !self.should_render_onboarding(cx) {
            return None;
        }

        let text_thread_view = matches!(&self.active_view, ActiveView::TextThread { .. });

        Some(
            div()
                .when(text_thread_view, |this| {
                    this.bg(cx.theme().colors().editor_background)
                })
                .child(self.onboarding.clone()),
        )
    }

    fn render_trial_end_upsell(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !self.should_render_trial_end_upsell(cx) {
            return None;
        }

        Some(
            v_flex()
                .absolute()
                .inset_0()
                .size_full()
                .bg(cx.theme().colors().panel_background)
                .opacity(0.85)
                .block_mouse_except_scroll()
                .child(EndTrialUpsell::new(Arc::new({
                    let this = cx.entity();
                    move |_, cx| {
                        this.update(cx, |_this, cx| {
                            TrialEndUpsell::set_dismissed(true, cx);
                            cx.notify();
                        });
                    }
                }))),
        )
    }

    fn emit_configuration_error_telemetry_if_needed(
        &mut self,
        configuration_error: Option<&ConfigurationError>,
    ) {
        let error_kind = configuration_error.map(|err| match err {
            ConfigurationError::NoProvider => "no_provider",
            ConfigurationError::ModelNotFound => "model_not_found",
            ConfigurationError::ProviderNotAuthenticated(_) => "provider_not_authenticated",
        });

        let error_kind_string = error_kind.map(String::from);

        if self.last_configuration_error_telemetry == error_kind_string {
            return;
        }

        self.last_configuration_error_telemetry = error_kind_string;

        if let Some(kind) = error_kind {
            let message = configuration_error
                .map(|err| err.to_string())
                .unwrap_or_default();

            telemetry::event!("Agent Panel Error Shown", kind = kind, message = message,);
        }
    }

    fn render_configuration_error(
        &self,
        border_bottom: bool,
        configuration_error: &ConfigurationError,
        focus_handle: &FocusHandle,
        cx: &mut App,
    ) -> impl IntoElement {
        let zed_provider_configured = AgentSettings::get_global(cx)
            .default_model
            .as_ref()
            .is_some_and(|selection| selection.provider.0.as_str() == "zed.dev");

        let callout = if zed_provider_configured {
            Callout::new()
                .icon(IconName::Warning)
                .severity(Severity::Warning)
                .when(border_bottom, |this| {
                    this.border_position(ui::BorderPosition::Bottom)
                })
                .title("Sign in to continue using Zed as your LLM provider.")
                .actions_slot(
                    Button::new("sign_in", "Sign In")
                        .style(ButtonStyle::Tinted(ui::TintColor::Warning))
                        .label_size(LabelSize::Small)
                        .on_click({
                            let workspace = self.workspace.clone();
                            move |_, _, cx| {
                                let Ok(client) =
                                    workspace.update(cx, |workspace, _| workspace.client().clone())
                                else {
                                    return;
                                };

                                cx.spawn(async move |cx| {
                                    client.sign_in_with_optional_connect(true, cx).await
                                })
                                .detach_and_log_err(cx);
                            }
                        }),
                )
        } else {
            Callout::new()
                .icon(IconName::Warning)
                .severity(Severity::Warning)
                .when(border_bottom, |this| {
                    this.border_position(ui::BorderPosition::Bottom)
                })
                .title(configuration_error.to_string())
                .actions_slot(
                    Button::new("settings", "Configure")
                        .style(ButtonStyle::Tinted(ui::TintColor::Warning))
                        .label_size(LabelSize::Small)
                        .key_binding(
                            KeyBinding::for_action_in(&OpenSettings, focus_handle, cx)
                                .map(|kb| kb.size(rems_from_px(12.))),
                        )
                        .on_click(|_event, window, cx| {
                            window.dispatch_action(OpenSettings.boxed_clone(), cx)
                        }),
                )
        };

        match configuration_error {
            ConfigurationError::ModelNotFound
            | ConfigurationError::ProviderNotAuthenticated(_)
            | ConfigurationError::NoProvider => callout.into_any_element(),
        }
    }

    fn render_text_thread(
        &self,
        text_thread_editor: &Entity<TextThreadEditor>,
        buffer_search_bar: &Entity<BufferSearchBar>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut registrar = buffer_search::DivRegistrar::new(
            |this, _, _cx| match &this.active_view {
                ActiveView::TextThread {
                    buffer_search_bar, ..
                } => Some(buffer_search_bar.clone()),
                _ => None,
            },
            cx,
        );
        BufferSearchBar::register(&mut registrar);
        registrar
            .into_div()
            .size_full()
            .relative()
            .map(|parent| {
                buffer_search_bar.update(cx, |buffer_search_bar, cx| {
                    if buffer_search_bar.is_dismissed() {
                        return parent;
                    }
                    parent.child(
                        div()
                            .p(DynamicSpacing::Base08.rems(cx))
                            .border_b_1()
                            .border_color(cx.theme().colors().border_variant)
                            .bg(cx.theme().colors().editor_background)
                            .child(buffer_search_bar.render(window, cx)),
                    )
                })
            })
            .child(text_thread_editor.clone())
            .child(self.render_drag_target(cx))
    }

    fn render_drag_target(&self, cx: &Context<Self>) -> Div {
        let is_local = self.project.read(cx).is_local();
        div()
            .invisible()
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .left_0()
            .bg(cx.theme().colors().drop_target_background)
            .drag_over::<DraggedTab>(|this, _, _, _| this.visible())
            .drag_over::<DraggedSelection>(|this, _, _, _| this.visible())
            .when(is_local, |this| {
                this.drag_over::<ExternalPaths>(|this, _, _, _| this.visible())
            })
            .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                let item = tab.pane.read(cx).item_for_index(tab.ix);
                let project_paths = item
                    .and_then(|item| item.project_path(cx))
                    .into_iter()
                    .collect::<Vec<_>>();
                this.handle_drop(project_paths, vec![], window, cx);
            }))
            .on_drop(
                cx.listener(move |this, selection: &DraggedSelection, window, cx| {
                    let project_paths = selection
                        .items()
                        .filter_map(|item| this.project.read(cx).path_for_entry(item.entry_id, cx))
                        .collect::<Vec<_>>();
                    this.handle_drop(project_paths, vec![], window, cx);
                }),
            )
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                let tasks = paths
                    .paths()
                    .iter()
                    .map(|path| {
                        Workspace::project_path_for_path(this.project.clone(), path, false, cx)
                    })
                    .collect::<Vec<_>>();
                cx.spawn_in(window, async move |this, cx| {
                    let mut paths = vec![];
                    let mut added_worktrees = vec![];
                    let opened_paths = futures::future::join_all(tasks).await;
                    for entry in opened_paths {
                        if let Some((worktree, project_path)) = entry.log_err() {
                            added_worktrees.push(worktree);
                            paths.push(project_path);
                        }
                    }
                    this.update_in(cx, |this, window, cx| {
                        this.handle_drop(paths, added_worktrees, window, cx);
                    })
                    .ok();
                })
                .detach();
            }))
    }

    fn handle_drop(
        &mut self,
        paths: Vec<ProjectPath>,
        added_worktrees: Vec<Entity<Worktree>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.active_view {
            ActiveView::AgentThread { server_view } => {
                server_view.update(cx, |thread_view, cx| {
                    thread_view.insert_dragged_files(paths, added_worktrees, window, cx);
                });
            }
            ActiveView::TextThread {
                text_thread_editor, ..
            } => {
                text_thread_editor.update(cx, |text_thread_editor, cx| {
                    TextThreadEditor::insert_dragged_files(
                        text_thread_editor,
                        paths,
                        added_worktrees,
                        window,
                        cx,
                    );
                });
            }
            ActiveView::Uninitialized | ActiveView::History { .. } | ActiveView::Configuration => {}
        }
    }

    fn render_workspace_trust_message(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        if !self.show_trust_workspace_message {
            return None;
        }

        let description = "To protect your system, third-party code—like MCP servers—won't run until you mark this workspace as safe.";

        Some(
            Callout::new()
                .icon(IconName::Warning)
                .severity(Severity::Warning)
                .border_position(ui::BorderPosition::Bottom)
                .title("You're in Restricted Mode")
                .description(description)
                .actions_slot(
                    Button::new("open-trust-modal", "Configure Project Trust")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Outlined)
                        .on_click({
                            cx.listener(move |this, _, window, cx| {
                                this.workspace
                                    .update(cx, |workspace, cx| {
                                        workspace
                                            .show_worktree_trust_security_modal(true, window, cx)
                                    })
                                    .log_err();
                            })
                        }),
                ),
        )
    }

    fn key_context(&self) -> KeyContext {
        let mut key_context = KeyContext::new_with_defaults();
        key_context.add("AgentPanel");
        match &self.active_view {
            ActiveView::AgentThread { .. } => key_context.add("acp_thread"),
            ActiveView::TextThread { .. } => key_context.add("text_thread"),
            ActiveView::Uninitialized | ActiveView::History { .. } | ActiveView::Configuration => {}
        }
        key_context
    }
}

impl AgentPanel {
    fn render_sidebar(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use acp_thread::ThreadStatus;

        let workspace = self.workspace.clone();

        let active_session_id = self
            .as_active_thread_view(cx)
            .map(|view| view.read(cx).id.clone());
        let server_view = self.as_active_server_view().cloned();

        let now = chrono::Utc::now();
        let cutoff = now - chrono::TimeDelta::days(3);
        let query = self.sessions_query.as_ref().trim().to_lowercase();

        let (history_revision, history_has_more_pages) = {
            let history = self.acp_history.read(cx);
            (history.revision(), history.has_more_pages())
        };
        let cache_key = SessionsSidebarCacheKey {
            history_revision,
            completed_epoch: self.completed_sessions_epoch,
            cutoff_day_bucket: cutoff.timestamp().div_euclid(86_400),
        };
        if self.sessions_sidebar_cache.key.as_ref() != Some(&cache_key) {
            let sessions = {
                let history = self.acp_history.read(cx);
                history.sessions().to_vec()
            };
            let completed_sessions: StdHashSet<&acp::SessionId> =
                self.completed_sessions.iter().collect();

            let mut active_history = Vec::new();
            let mut completed_history = Vec::new();
            for entry in sessions {
                let normalized_title = entry
                    .title
                    .as_ref()
                    .map(|t| t.as_ref())
                    .unwrap_or(DEFAULT_THREAD_TITLE)
                    .to_lowercase();
                let cached_entry = CachedSidebarSession {
                    info: entry,
                    normalized_title,
                };

                if completed_sessions.contains(&cached_entry.info.session_id) {
                    completed_history.push(cached_entry);
                    continue;
                }

                let is_active = cached_entry
                    .info
                    .updated_at
                    .as_ref()
                    .is_some_and(|updated| *updated >= cutoff)
                    || cached_entry.info.updated_at.is_none();
                if is_active {
                    active_history.push(cached_entry);
                } else {
                    completed_history.push(cached_entry);
                }
            }

            // Sort newest first (missing timestamps treated as newest).
            let sort_key = |e: &CachedSidebarSession| e.info.updated_at.unwrap_or(now);
            active_history.sort_by(|a, b| sort_key(b).cmp(&sort_key(a)));
            completed_history.sort_by(|a, b| sort_key(b).cmp(&sort_key(a)));

            self.sessions_sidebar_cache = SessionsSidebarCache {
                key: Some(cache_key),
                active_history,
                completed_history,
            };
        }

        let mut active_history: Vec<&CachedSidebarSession> = if query.is_empty() {
            self.sessions_sidebar_cache.active_history.iter().collect()
        } else {
            self.sessions_sidebar_cache
                .active_history
                .iter()
                .filter(|entry| entry.normalized_title.contains(&query))
                .collect()
        };
        let mut completed_history: Vec<&CachedSidebarSession> = if query.is_empty() {
            self.sessions_sidebar_cache.completed_history.iter().collect()
        } else {
            self.sessions_sidebar_cache
                .completed_history
                .iter()
                .filter(|entry| entry.normalized_title.contains(&query))
                .collect()
        };

        let should_cap_sidebar_sessions = query.is_empty() && !self.sessions_sidebar_show_all;
        let mut has_hidden_sessions = false;
        if should_cap_sidebar_sessions {
            let mut remaining = SESSIONS_SIDEBAR_INITIAL_LIMIT;
            let active_limit = active_history.len().min(remaining);
            remaining = remaining.saturating_sub(active_limit);
            let completed_limit = completed_history.len().min(remaining);

            has_hidden_sessions = active_history.len() > active_limit
                || completed_history.len() > completed_limit;
            active_history.truncate(active_limit);
            completed_history.truncate(completed_limit);
        }

        let pinned_sessions: StdHashSet<acp::SessionId> =
            self.pinned_sessions.iter().cloned().collect();
        let completed_sessions: StdHashSet<acp::SessionId> =
            self.completed_sessions.iter().cloned().collect();
        let last_seen_sessions: StdHashMap<acp::SessionId, i64> =
            self.last_seen_sessions.iter().cloned().collect();
        let show_load_more_dropdown = query.is_empty()
            && !self.sessions_sidebar_show_all
            && (history_has_more_pages || has_hidden_sessions);

        let create_resize_handle = || {
            div()
                .id("sessions-resize-handle")
                .absolute()
                .top(px(0.))
                .left(-SESSIONS_RESIZE_HANDLE_SIZE / 2.)
                .h_full()
                .w(SESSIONS_RESIZE_HANDLE_SIZE)
                .cursor_col_resize()
                .on_drag(DraggedSessionsSidebar, |_, _offset, _window, cx| {
                    cx.stop_propagation();
                    cx.new(|_cx| gpui::Empty)
                })
                .on_drag_move(cx.listener(
                    |panel, e: &gpui::DragMoveEvent<DraggedSessionsSidebar>, window, cx| {
                        panel.resize_sessions_sidebar_by_drag(e.event.position.x, window, cx);
                    },
                ))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|panel, e: &MouseUpEvent, _window, cx| {
                        if e.click_count == 2 {
                            panel.reset_sessions_sidebar_width(cx);
                            cx.stop_propagation();
                        }
                    }),
                )
                .occlude()
        };

        v_flex()
            .relative()
            .w(self.sessions_sidebar_width)
            .h_full()
            .flex_none()
            .border_l_1()
            .border_color(cx.theme().colors().border)
            .child(create_resize_handle())
            .child(
                v_flex()
                    .gap_2()
                    .p_2()
                    .child(
                        h_flex()
                            .id("agent-sessions-search")
                            .h(Tab::container_height(cx))
                            .w_full()
                            .py_1()
                            .px_2()
                            .gap_2()
                            .items_center()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().colors().border_variant)
                            .bg(cx.theme().colors().editor_background)
                            .child(
                                Icon::new(IconName::MagnifyingGlass)
                                    .color(Color::Muted)
                                    .size(IconSize::Small),
                            )
                            .child(self.sessions_query_editor.clone())
                            .on_click({
                                let focus = self.sessions_query_editor.focus_handle(cx);
                                move |_, window, cx| {
                                    focus.focus(window, cx);
                                    cx.stop_propagation();
                                }
                            }),
                    )
                    .child(
                        Button::new("agent-sessions-new-thread", "New Thread")
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::Small)
                            .full_width()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let agent = this.selected_agent.clone();
                                this.new_agent_thread(agent, window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .child("Agents")
                    .text_xs()
                    .text_color(cx.theme().colors().text_muted),
            )
            .children(active_history.into_iter().enumerate().map(|(ix, entry)| {
                let session_id = entry.info.session_id.clone();
                let title: SharedString = self
                    .override_title(&session_id)
                    .or_else(|| entry.info.title.clone())
                    .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());

                let is_active = active_session_id.as_ref() == Some(&session_id);
                let is_pinned = pinned_sessions.contains(&session_id);
                let is_completed = completed_sessions.contains(&session_id);
                let is_renaming = self.renaming_session.as_ref() == Some(&session_id);
                let rename_editor = self.rename_editor.clone();

                let is_generating = server_view
                    .as_ref()
                    .and_then(|server_view| server_view.read(cx).thread_view(&session_id))
                    .is_some_and(|view| view.read(cx).thread.read(cx).status() != ThreadStatus::Idle);

                let is_unread = !is_active
                    && !is_generating
                    && entry.info.updated_at.as_ref().is_some_and(|updated| {
                        last_seen_sessions
                            .get(&session_id)
                            .is_some_and(|ts| updated.timestamp() > *ts)
                    });

                let time_label = Self::format_relative_time(entry.info.updated_at, now);

                let bg_color = if is_active {
                    cx.theme().colors().element_selected
                } else {
                    cx.theme().colors().panel_background
                };

                let session_id_for_menu = session_id.clone();
                let title_for_menu = title.clone();

                div().w_full().child(
                    right_click_menu(("agent-session", ix))
                        .trigger({
                            let workspace = workspace.clone();
                            move |is_menu_active, _window, cx| {
                                div()
                                    .id(("agent-session", ix))
                                    .w_full()
                                    .px_2()
                                    .py_1()
                                    .bg(bg_color)
                                    .when(is_menu_active, |this| {
                                        this.bg(cx.theme().colors().element_hover)
                                    })
                                    .hover(|s| s.bg(cx.theme().colors().element_hover))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .w(px(14.))
                                                            .h(px(14.))
                                                            .flex_none()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(if is_generating {
                                                                SpinnerLabel::new()
                                                                    .size(LabelSize::Small)
                                                                    .color(Color::Muted)
                                                                    .into_any_element()
                                                            } else {
                                                                Icon::new(IconName::Chat)
                                                                    .color(Color::Muted)
                                                                    .size(IconSize::XSmall)
                                                                    .into_any_element()
                                                            }),
                                                    )
                                                    .when(is_pinned, |this| {
                                                        this.child(
                                                            Icon::new(IconName::Pin)
                                                                .color(Color::Muted)
                                                                .size(IconSize::XSmall),
                                                        )
                                                    })
                                                    .child(if is_renaming {
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .px_1()
                                                            .rounded_sm()
                                                            .border_1()
                                                            .border_color(
                                                                cx.theme().colors().border_focused,
                                                            )
                                                            .bg(cx.theme().colors().editor_background)
                                                            .child(rename_editor.clone())
                                                            .into_any_element()
                                                    } else {
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .overflow_hidden()
                                                            .child(
                                                                Label::new(title.clone())
                                                                    .size(LabelSize::XSmall)
                                                                    .single_line()
                                                                    .truncate(),
                                                            )
                                                            .into_any_element()
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .flex_none()
                                                    .ml_auto()
                                                    .when(is_unread, |this| {
                                                        this.child(
                                                            div()
                                                                .w(px(6.))
                                                                .h(px(6.))
                                                                .rounded_full()
                                                                .bg(gpui::rgba(0x8B5CF6FF)),
                                                        )
                                                    })
                                                    .child(
                                                        Label::new(time_label.clone())
                                                            .size(LabelSize::XSmall)
                                                            .color(Color::Muted),
                                                    ),
                                            ),
                                    )
                                    .cursor_pointer()
                                    .when(is_renaming, |this| {
                                        let rename_focus = rename_editor.focus_handle(cx);
                                        this.on_click(move |_, window, cx| {
                                            rename_focus.focus(window, cx);
                                            cx.stop_propagation();
                                        })
                                    })
                                    .when(!is_renaming, |this| {
                                        this.on_click({
                                            let workspace = workspace.clone();
                                            let session_id = session_id.clone();
                                            move |_, window, cx| {
                                                if let Some(workspace) = workspace.upgrade() {
                                                    workspace.update(cx, |workspace, cx| {
                                                        if let Some(panel) =
                                                            workspace.panel::<AgentPanel>(cx)
                                                        {
                                                            panel.update(cx, |panel, cx| {
                                                                panel.activate_session(
                                                                    session_id.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    });
                                                }
                                            }
                                        })
                                    })
                            }
                        })
                        .menu({
                            let workspace = workspace.clone();
                            move |window, cx| {
                                let workspace = workspace.clone();
                                let session_id_for_menu = session_id_for_menu.clone();
                                let title_for_menu = title_for_menu.clone();
                                ContextMenu::build(
                                    window,
                                    cx,
                                    move |menu, _window, _cx| {
                                        menu.item(
                                            ContextMenuEntry::new(if is_pinned {
                                                "Unpin"
                                            } else {
                                                "Pin"
                                            })
                                            .icon(IconName::Pin)
                                            .icon_color(Color::Muted)
                                            .handler({
                                                let workspace = workspace.clone();
                                                let session_id = session_id_for_menu.clone();
                                                move |_window, cx| {
                                                    if let Some(workspace) = workspace.upgrade() {
                                                        workspace.update(cx, |workspace, cx| {
                                                            if let Some(panel) =
                                                                workspace.panel::<AgentPanel>(cx)
                                                            {
                                                                panel.update(cx, |panel, cx| {
                                                                    panel.toggle_pinned_session(
                                                                        session_id.clone(),
                                                                        cx,
                                                                    );
                                                                });
                                                            }
                                                        });
                                                    }
                                                }
                                            }),
                                        )
                                        .item(
                                            ContextMenuEntry::new("Rename")
                                                .icon(IconName::Pencil)
                                                .icon_color(Color::Muted)
                                                .handler({
                                                    let workspace = workspace.clone();
                                                    let session_id = session_id_for_menu.clone();
                                                    let title = title_for_menu.clone();
                                                    move |window, cx| {
                                                        if let Some(workspace) = workspace.upgrade() {
                                                            workspace.update(cx, |workspace, cx| {
                                                                if let Some(panel) =
                                                                    workspace.panel::<AgentPanel>(cx)
                                                                {
                                                                    panel.update(cx, |panel, cx| {
                                                                        panel.start_rename_session(
                                                                            session_id.clone(),
                                                                            title.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    });
                                                                }
                                                            });
                                                        }
                                                    }
                                                }),
                                        )
                                        .item(
                                            ContextMenuEntry::new("Duplicate")
                                                .icon(IconName::Copy)
                                                .icon_color(Color::Muted)
                                                .handler({
                                                    let workspace = workspace.clone();
                                                    let session_id = session_id_for_menu.clone();
                                                    move |window, cx| {
                                                        if let Some(workspace) = workspace.upgrade() {
                                                            workspace.update(cx, |workspace, cx| {
                                                                if let Some(panel) =
                                                                    workspace.panel::<AgentPanel>(cx)
                                                                {
                                                                    panel.update(cx, |panel, cx| {
                                                                        panel.duplicate_session(
                                                                            session_id.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    });
                                                                }
                                                            });
                                                        }
                                                    }
                                                }),
                                        )
                                        .separator()
                                        .item(
                                            ContextMenuEntry::new("Keep All")
                                                .icon(IconName::Check)
                                                .icon_color(Color::Muted)
                                                .handler({
                                                    let workspace = workspace.clone();
                                                    let session_id = session_id_for_menu.clone();
                                                    move |window, cx| {
                                                        if let Some(workspace) = workspace.upgrade() {
                                                            workspace.update(cx, |workspace, cx| {
                                                                if let Some(panel) =
                                                                    workspace.panel::<AgentPanel>(cx)
                                                                {
                                                                    panel.update(cx, |panel, cx| {
                                                                        panel.activate_session(
                                                                            session_id.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    });
                                                                    window.dispatch_action(
                                                                        KeepAll.boxed_clone(),
                                                                        cx,
                                                                    );
                                                                }
                                                            });
                                                        }
                                                    }
                                                }),
                                        )
                                        .item(
                                            ContextMenuEntry::new("Undo All")
                                                .icon(IconName::RotateCcw)
                                                .icon_color(Color::Muted)
                                                .handler({
                                                    let workspace = workspace.clone();
                                                    let session_id = session_id_for_menu.clone();
                                                    move |window, cx| {
                                                        if let Some(workspace) = workspace.upgrade() {
                                                            workspace.update(cx, |workspace, cx| {
                                                                if let Some(panel) =
                                                                    workspace.panel::<AgentPanel>(cx)
                                                                {
                                                                    panel.update(cx, |panel, cx| {
                                                                        panel.activate_session(
                                                                            session_id.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    });
                                                                    window.dispatch_action(
                                                                        RejectAll.boxed_clone(),
                                                                        cx,
                                                                    );
                                                                }
                                                            });
                                                        }
                                                    }
                                                }),
                                        )
                                        .separator()
                                        .item(
                                            ContextMenuEntry::new(if is_completed {
                                                "Uncomplete"
                                            } else {
                                                "Mark as Completed"
                                            })
                                            .icon(IconName::Check)
                                            .icon_color(Color::Muted)
                                            .handler({
                                                let workspace = workspace.clone();
                                                let session_id = session_id_for_menu.clone();
                                                move |_window, cx| {
                                                    if let Some(workspace) = workspace.upgrade() {
                                                        workspace.update(cx, |workspace, cx| {
                                                            if let Some(panel) =
                                                                workspace.panel::<AgentPanel>(cx)
                                                            {
                                                                panel.update(cx, |panel, cx| {
                                                                    panel.toggle_completed_session(
                                                                        session_id.clone(),
                                                                        cx,
                                                                    );
                                                                });
                                                            }
                                                        });
                                                    }
                                                }
                                            }),
                                        )
                                        .separator()
                                        .item(
                                            ContextMenuEntry::new("Delete")
                                                .icon(IconName::Trash)
                                                .icon_color(Color::Error)
                                                .handler({
                                                    let workspace = workspace.clone();
                                                    let session_id = session_id_for_menu.clone();
                                                    move |window, cx| {
                                                        if let Some(workspace) = workspace.upgrade() {
                                                            workspace.update(cx, |workspace, cx| {
                                                                if let Some(panel) =
                                                                    workspace.panel::<AgentPanel>(cx)
                                                                {
                                                                    panel.update(cx, |panel, cx| {
                                                                        panel.delete_session(
                                                                            session_id.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    });
                                                                }
                                                            });
                                                        }
                                                    }
                                            }),
                                        )
                                    },
                                )
                            }
                        }),
                )
            }))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .child("Completed")
                    .text_xs()
                    .text_color(cx.theme().colors().text_muted),
            )
            .when(completed_history.is_empty(), |this| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .child("No completed sessions")
                        .text_xs()
                        .text_color(cx.theme().colors().text_muted),
                )
            })
            .when(!completed_history.is_empty(), |this| {
                this.children(completed_history.into_iter().enumerate().map(|(ix, entry)| {
                    let session_id = entry.info.session_id.clone();
                    let title: SharedString = self
                        .override_title(&session_id)
                        .or_else(|| entry.info.title.clone())
                        .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());

                    let is_pinned = pinned_sessions.contains(&session_id);
                    let time_label = Self::format_relative_time(entry.info.updated_at, now);
                    let is_active = active_session_id.as_ref() == Some(&session_id);

                    let bg_color = if is_active {
                        cx.theme().colors().element_selected
                    } else {
                        cx.theme().colors().panel_background
                    };

                    let session_id_for_menu = session_id.clone();
                    let title_for_menu = title.clone();

                    div().w_full().child(
                        right_click_menu(("agent-session-completed", ix))
                            .trigger({
                                let workspace = workspace.clone();
                                move |is_menu_active, _window, cx| {
                                    div()
                                        .id(("agent-session-completed", ix))
                                        .w_full()
                                        .px_2()
                                        .py_1()
                                        .bg(bg_color)
                                        .when(is_menu_active, |this| {
                                            this.bg(cx.theme().colors().element_hover)
                                        })
                                        .hover(|s| s.bg(cx.theme().colors().element_hover))
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .justify_between()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            div()
                                                                .w(px(14.))
                                                                .h(px(14.))
                                                                .flex_none()
                                                                .items_center()
                                                                .justify_center()
                                                                .child(
                                                                    Icon::new(IconName::Chat)
                                                                        .color(Color::Muted)
                                                                        .size(IconSize::XSmall),
                                                                ),
                                                        )
                                                        .when(is_pinned, |this| {
                                                            this.child(
                                                                Icon::new(IconName::Pin)
                                                                    .color(Color::Muted)
                                                                    .size(IconSize::XSmall),
                                                            )
                                                        })
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .child(
                                                                    Label::new(title.clone())
                                                                        .size(LabelSize::XSmall)
                                                                        .single_line()
                                                                        .truncate(),
                                                                ),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .flex_none()
                                                        .ml_auto()
                                                        .child(
                                                            Label::new(time_label.clone())
                                                                .size(LabelSize::XSmall)
                                                                .color(Color::Muted),
                                                        ),
                                                ),
                                        )
                                        .cursor_pointer()
                                        .on_click({
                                            let workspace = workspace.clone();
                                            let session_id = session_id.clone();
                                            move |_, window, cx| {
                                                if let Some(workspace) = workspace.upgrade() {
                                                    workspace.update(cx, |workspace, cx| {
                                                        if let Some(panel) =
                                                            workspace.panel::<AgentPanel>(cx)
                                                        {
                                                            panel.update(cx, |panel, cx| {
                                                                panel.activate_session(
                                                                    session_id.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    });
                                                }
                                            }
                                        })
                                }
                            })
                            .menu({
                                let workspace = workspace.clone();
                                move |window, cx| {
                                    let workspace = workspace.clone();
                                    let session_id_for_menu = session_id_for_menu.clone();
                                    let title_for_menu = title_for_menu.clone();
                                    ContextMenu::build(
                                        window,
                                        cx,
                                        move |menu, _window, _cx| {
                                            menu.item(
                                                ContextMenuEntry::new(if is_pinned {
                                                    "Unpin"
                                                } else {
                                                    "Pin"
                                                })
                                                .icon(IconName::Pin)
                                                .icon_color(Color::Muted)
                                                .handler({
                                                    let workspace = workspace.clone();
                                                    let session_id = session_id_for_menu.clone();
                                                    move |_window, cx| {
                                                        if let Some(workspace) = workspace.upgrade() {
                                                            workspace.update(cx, |workspace, cx| {
                                                                if let Some(panel) =
                                                                    workspace.panel::<AgentPanel>(cx)
                                                                {
                                                                    panel.update(cx, |panel, cx| {
                                                                        panel.toggle_pinned_session(
                                                                            session_id.clone(),
                                                                            cx,
                                                                        );
                                                                    });
                                                                }
                                                            });
                                                        }
                                                    }
                                                }),
                                            )
                                            .item(
                                                ContextMenuEntry::new("Rename")
                                                    .icon(IconName::Pencil)
                                                    .icon_color(Color::Muted)
                                                    .handler({
                                                        let workspace = workspace.clone();
                                                        let session_id = session_id_for_menu.clone();
                                                        let title = title_for_menu.clone();
                                                        move |window, cx| {
                                                            if let Some(workspace) = workspace.upgrade() {
                                                                workspace.update(cx, |workspace, cx| {
                                                                    if let Some(panel) =
                                                                        workspace.panel::<AgentPanel>(cx)
                                                                    {
                                                                        panel.update(cx, |panel, cx| {
                                                                            panel.start_rename_session(
                                                                                session_id.clone(),
                                                                                title.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        });
                                                                    }
                                                                });
                                                            }
                                                        }
                                                    }),
                                            )
                                            .item(
                                                ContextMenuEntry::new("Duplicate")
                                                    .icon(IconName::Copy)
                                                    .icon_color(Color::Muted)
                                                    .handler({
                                                        let workspace = workspace.clone();
                                                        let session_id = session_id_for_menu.clone();
                                                        move |window, cx| {
                                                            if let Some(workspace) = workspace.upgrade() {
                                                                workspace.update(cx, |workspace, cx| {
                                                                    if let Some(panel) =
                                                                        workspace.panel::<AgentPanel>(cx)
                                                                    {
                                                                        panel.update(cx, |panel, cx| {
                                                                            panel.duplicate_session(
                                                                                session_id.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        });
                                                                    }
                                                                });
                                                            }
                                                        }
                                                    }),
                                            )
                                            .separator()
                                            .item(
                                                ContextMenuEntry::new("Uncomplete")
                                                    .icon(IconName::Check)
                                                    .icon_color(Color::Muted)
                                                    .handler({
                                                        let workspace = workspace.clone();
                                                        let session_id = session_id_for_menu.clone();
                                                        move |_window, cx| {
                                                            if let Some(workspace) = workspace.upgrade() {
                                                                workspace.update(cx, |workspace, cx| {
                                                                    if let Some(panel) =
                                                                        workspace.panel::<AgentPanel>(cx)
                                                                    {
                                                                        panel.update(cx, |panel, cx| {
                                                                            panel.toggle_completed_session(
                                                                                session_id.clone(),
                                                                                cx,
                                                                            );
                                                                        });
                                                                    }
                                                                });
                                                            }
                                                        }
                                                    }),
                                            )
                                            .separator()
                                            .item(
                                                ContextMenuEntry::new("Delete")
                                                    .icon(IconName::Trash)
                                                    .icon_color(Color::Error)
                                                    .handler({
                                                        let workspace = workspace.clone();
                                                        let session_id = session_id_for_menu.clone();
                                                        move |window, cx| {
                                                            if let Some(workspace) = workspace.upgrade() {
                                                                workspace.update(cx, |workspace, cx| {
                                                                    if let Some(panel) =
                                                                        workspace.panel::<AgentPanel>(cx)
                                                                    {
                                                                        panel.update(cx, |panel, cx| {
                                                                            panel.delete_session(
                                                                                session_id.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        });
                                                                    }
                                                                });
                                                            }
                                                        }
                                                    }),
                                            )
                                        },
                                    )
                                }
                            }),
                    )
                }))
            })
            .when(show_load_more_dropdown, |this| {
                let panel = cx.entity().downgrade();
                let should_refresh = history_has_more_pages;
                this.child(
                    div().px_2().py_1().child(
                        Button::new("agent-sessions-load-more", "Show More")
                            .style(ButtonStyle::Transparent)
                            .label_size(LabelSize::Small)
                            .icon(IconName::ChevronDown)
                            .icon_position(IconPosition::End)
                            .icon_color(Color::Muted)
                            .full_width()
                            .on_click(move |_event, _window, cx| {
                                if let Some(panel) = panel.upgrade() {
                                    panel.update(cx, |panel, cx| {
                                        panel.sessions_sidebar_show_all = true;
                                        if should_refresh {
                                            panel.acp_history.update(cx, |history, cx| {
                                                history.refresh_full_history(cx);
                                            });
                                        }
                                        cx.notify();
                                    });
                                }
                            }),
                    ),
                )
            })
    }
}

impl Render for AgentPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // WARNING: Changes to this element hierarchy can have
        // non-obvious implications to the layout of children.
        //
        // If you need to change it, please confirm:
        // - The message editor expands (cmd-option-esc) correctly
        // - When expanded, the buttons at the bottom of the panel are displayed correctly
        // - Font size works as expected and can be changed with cmd-+/cmd-
        // - Scrolling in all views works as expected
        // - Files can be dropped into the panel
        let content = v_flex()
            .relative()
            .size_full()
            .justify_between()
            .key_context(self.key_context())
            .on_action(cx.listener(|this, action: &NewThread, window, cx| {
                this.new_thread(action, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenHistory, window, cx| {
                this.open_history(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_configuration(window, cx);
            }))
            .on_action(cx.listener(Self::open_active_thread_as_markdown))
            .on_action(cx.listener(Self::deploy_rules_library))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::toggle_navigation_menu))
            .on_action(cx.listener(Self::toggle_options_menu))
            .on_action(cx.listener(Self::increase_font_size))
            .on_action(cx.listener(Self::decrease_font_size))
            .on_action(cx.listener(Self::reset_font_size))
            .on_action(cx.listener(Self::toggle_zoom))
            .on_action(cx.listener(|this, _: &ReauthenticateAgent, window, cx| {
                if let Some(thread_view) = this.active_thread_view() {
                    thread_view.update(cx, |thread_view, cx| thread_view.reauthenticate(window, cx))
                }
            }))
            .child(self.render_toolbar(window, cx))
            .children(self.render_workspace_trust_message(cx))
            .children(self.render_onboarding(window, cx))
            .map(|parent| {
                // Emit configuration error telemetry before entering the match to avoid borrow conflicts
                if matches!(&self.active_view, ActiveView::TextThread { .. }) {
                    let model_registry = LanguageModelRegistry::read_global(cx);
                    let configuration_error =
                        model_registry.configuration_error(model_registry.default_model(), cx);
                    self.emit_configuration_error_telemetry_if_needed(configuration_error.as_ref());
                }

                match &self.active_view {
                    ActiveView::Uninitialized => parent,
                    ActiveView::AgentThread { server_view, .. } => {
                        let this = cx.entity();
                        parent.child(
                            div()
                                .relative()
                                .size_full()
                                .child(
                                    gpui::canvas(
                                        move |bounds, _window, cx| {
                                            this.update(cx, |this, cx| {
                                                if this.bounds != bounds {
                                                    this.bounds = bounds;
                                                    cx.notify();
                                                }
                                            })
                                        },
                                        |_, _, _, _| {},
                                    )
                                    .absolute()
                                    .size_full(),
                                )
                                .child(
                                    h_flex()
                                        .size_full()
                                        .child(
                                            div()
                                                .relative()
                                                .size_full()
                                                .flex_1()
                                                .child(server_view.clone())
                                                .child(self.render_drag_target(cx)),
                                        )
                                        .child(self.render_sidebar(window, cx)),
                                ),
                        )
                    }
                    ActiveView::History { kind } => match kind {
                        HistoryKind::AgentThreads => parent.child(self.acp_history.clone()),
                        HistoryKind::TextThreads => parent.child(self.text_thread_history.clone()),
                    },
                    ActiveView::TextThread {
                        text_thread_editor,
                        buffer_search_bar,
                        ..
                    } => {
                        let model_registry = LanguageModelRegistry::read_global(cx);
                        let configuration_error =
                            model_registry.configuration_error(model_registry.default_model(), cx);

                        parent
                            .map(|this| {
                                if !self.should_render_onboarding(cx)
                                    && let Some(err) = configuration_error.as_ref()
                                {
                                    this.child(self.render_configuration_error(
                                        true,
                                        err,
                                        &self.focus_handle(cx),
                                        cx,
                                    ))
                                } else {
                                    this
                                }
                            })
                            .child(self.render_text_thread(
                                text_thread_editor,
                                buffer_search_bar,
                                window,
                                cx,
                            ))
                    }
                    ActiveView::Configuration => parent.children(self.configuration.clone()),
                }
            })
            .children(self.render_trial_end_upsell(window, cx));

        match self.active_view.which_font_size_used() {
            WhichFontSize::AgentFont => {
                WithRemSize::new(ThemeSettings::get_global(cx).agent_ui_font_size(cx))
                    .size_full()
                    .child(content)
                    .into_any()
            }
            _ => content.into_any(),
        }
    }
}

struct PromptLibraryInlineAssist {
    workspace: WeakEntity<Workspace>,
}

impl PromptLibraryInlineAssist {
    pub fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self { workspace }
    }
}

impl rules_library::InlineAssistDelegate for PromptLibraryInlineAssist {
    fn assist(
        &self,
        prompt_editor: &Entity<Editor>,
        initial_prompt: Option<String>,
        window: &mut Window,
        cx: &mut Context<RulesLibrary>,
    ) {
        InlineAssistant::update_global(cx, |assistant, cx| {
            let Some(workspace) = self.workspace.upgrade() else {
                return;
            };
            let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
                return;
            };
            let project = workspace.read(cx).project().downgrade();
            let panel = panel.read(cx);
            let thread_store = panel.thread_store().clone();
            let history = panel.history().downgrade();
            assistant.assist(
                prompt_editor,
                self.workspace.clone(),
                project,
                thread_store,
                None,
                history,
                initial_prompt,
                window,
                cx,
            );
        })
    }

    fn focus_agent_panel(
        &self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> bool {
        workspace.focus_panel::<AgentPanel>(window, cx).is_some()
    }
}

pub struct ConcreteAssistantPanelDelegate;

impl AgentPanelDelegate for ConcreteAssistantPanelDelegate {
    fn active_text_thread_editor(
        &self,
        workspace: &mut Workspace,
        _window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<TextThreadEditor>> {
        let panel = workspace.panel::<AgentPanel>(cx)?;
        panel.read(cx).active_text_thread_editor()
    }

    fn open_local_text_thread(
        &self,
        workspace: &mut Workspace,
        path: Arc<Path>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<()>> {
        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
            return Task::ready(Err(anyhow!("Agent panel not found")));
        };

        panel.update(cx, |panel, cx| {
            panel.open_saved_text_thread(path, window, cx)
        })
    }

    fn open_remote_text_thread(
        &self,
        _workspace: &mut Workspace,
        _text_thread_id: assistant_text_thread::TextThreadId,
        _window: &mut Window,
        _cx: &mut Context<Workspace>,
    ) -> Task<Result<Entity<TextThreadEditor>>> {
        Task::ready(Err(anyhow!("opening remote context not implemented")))
    }

    fn quote_selection(
        &self,
        workspace: &mut Workspace,
        selection_ranges: Vec<Range<Anchor>>,
        buffer: Entity<MultiBuffer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
            return;
        };

        if !panel.focus_handle(cx).contains_focused(window, cx) {
            workspace.toggle_panel_focus::<AgentPanel>(window, cx);
        }

        panel.update(cx, |_, cx| {
            // Wait to create a new context until the workspace is no longer
            // being updated.
            cx.defer_in(window, move |panel, window, cx| {
                if let Some(thread_view) = panel.active_thread_view() {
                    thread_view.update(cx, |thread_view, cx| {
                        thread_view.insert_selections(window, cx);
                    });
                } else if let Some(text_thread_editor) = panel.active_text_thread_editor() {
                    let snapshot = buffer.read(cx).snapshot(cx);
                    let selection_ranges = selection_ranges
                        .into_iter()
                        .map(|range| range.to_point(&snapshot))
                        .collect::<Vec<_>>();

                    text_thread_editor.update(cx, |text_thread_editor, cx| {
                        text_thread_editor.quote_ranges(selection_ranges, snapshot, window, cx)
                    });
                }
            });
        });
    }

    fn quote_terminal_text(
        &self,
        workspace: &mut Workspace,
        text: String,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
            return;
        };

        if !panel.focus_handle(cx).contains_focused(window, cx) {
            workspace.toggle_panel_focus::<AgentPanel>(window, cx);
        }

        panel.update(cx, |_, cx| {
            // Wait to create a new context until the workspace is no longer
            // being updated.
            cx.defer_in(window, move |panel, window, cx| {
                if let Some(thread_view) = panel.active_thread_view() {
                    thread_view.update(cx, |thread_view, cx| {
                        thread_view.insert_terminal_text(text, window, cx);
                    });
                } else if let Some(text_thread_editor) = panel.active_text_thread_editor() {
                    text_thread_editor.update(cx, |text_thread_editor, cx| {
                        text_thread_editor.quote_terminal_text(text, window, cx)
                    });
                }
            });
        });
    }
}

struct OnboardingUpsell;

impl Dismissable for OnboardingUpsell {
    const KEY: &'static str = "dismissed-trial-upsell";
}

struct TrialEndUpsell;

impl Dismissable for TrialEndUpsell {
    const KEY: &'static str = "dismissed-trial-end-upsell";
}

/// Test-only helper methods
#[cfg(any(test, feature = "test-support"))]
impl AgentPanel {
    /// Opens an external thread using an arbitrary AgentServer.
    ///
    /// This is a test-only helper that allows visual tests and integration tests
    /// to inject a stub server without modifying production code paths.
    /// Not compiled into production builds.
    pub fn open_external_thread_with_server(
        &mut self,
        server: Rc<dyn AgentServer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let project = self.project.clone();

        let ext_agent = ExternalAgent::Custom {
            name: server.name(),
        };

        self._external_thread(
            server, None, None, workspace, project, ext_agent, window, cx,
        );
    }

    /// Returns the currently active thread view, if any.
    ///
    /// This is a test-only accessor that exposes the private `active_thread_view()`
    /// method for test assertions. Not compiled into production builds.
    pub fn active_thread_view_for_tests(&self) -> Option<&Entity<ConnectionView>> {
        self.active_thread_view()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_view::tests::{StubAgentServer, init_test};
    use assistant_text_thread::TextThreadStore;
    use feature_flags::FeatureFlagAppExt;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn test_active_thread_serialize_and_load_round_trip(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        // --- Create a MultiWorkspace window with two workspaces ---
        let fs = FakeFs::new(cx.executor());
        let project_a = Project::test(fs.clone(), [], cx).await;
        let project_b = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let workspace_b = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project_b.clone(), window, cx)
            })
            .unwrap();

        workspace_a.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        workspace_b.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // --- Set up workspace A: width=300, with an active thread ---
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project_a.clone(), cx));
            cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx))
        });

        panel_a.update(cx, |panel, _cx| {
            panel.width = Some(px(300.0));
        });

        panel_a.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        panel_a.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_some(),
                "workspace A should have an active thread after connection"
            );
        });

        let agent_type_a = panel_a.read_with(cx, |panel, _cx| panel.selected_agent.clone());

        // --- Set up workspace B: ClaudeCode, width=400, no active thread ---
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project_b.clone(), cx));
            cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx))
        });

        panel_b.update(cx, |panel, _cx| {
            panel.width = Some(px(400.0));
            panel.selected_agent = AgentType::Custom {
                name: "claude-acp".into(),
            };
        });

        // --- Serialize both panels ---
        panel_a.update(cx, |panel, cx| panel.serialize(cx));
        panel_b.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        // --- Load fresh panels for each workspace and verify independent state ---
        let prompt_builder = Arc::new(prompt_store::PromptBuilder::new(None).unwrap());

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_a = AgentPanel::load(workspace_a.downgrade(), prompt_builder.clone(), async_cx)
            .await
            .expect("panel A load should succeed");
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_b = AgentPanel::load(workspace_b.downgrade(), prompt_builder.clone(), async_cx)
            .await
            .expect("panel B load should succeed");
        cx.run_until_parked();

        // Workspace A should restore width and agent type, but the thread
        // should NOT be restored because the stub agent never persisted it
        // to the database (the load-side validation skips missing threads).
        loaded_a.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.width,
                Some(px(300.0)),
                "workspace A width should be restored"
            );
            assert_eq!(
                panel.selected_agent, agent_type_a,
                "workspace A agent type should be restored"
            );
        });

        // Workspace B should restore its own width and agent type, with no thread
        loaded_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.width,
                Some(px(400.0)),
                "workspace B width should be restored"
            );
            assert_eq!(
                panel.selected_agent,
                AgentType::Custom {
                    name: "claude-acp".into()
                },
                "workspace B agent type should be restored"
            );
            assert!(
                panel.active_thread_view().is_none(),
                "workspace B should have no active thread"
            );
        });
    }

    // Simple regression test
    #[gpui::test]
    async fn test_new_text_thread_action_handler(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            let slash_command_registry =
                assistant_slash_command::SlashCommandRegistry::default_global(cx);
            slash_command_registry
                .register_command(assistant_slash_commands::DefaultSlashCommand, false);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace_a = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        workspace_a.update_in(cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel, window, cx);
        });

        cx.run_until_parked();

        workspace_a.update_in(cx, |_, window, cx| {
            window.dispatch_action(NewTextThread.boxed_clone(), cx);
        });

        cx.run_until_parked();
    }
}
