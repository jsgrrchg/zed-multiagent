use std::{
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use acp_thread::{AcpThread, AgentSessionInfo, MentionUri, ThreadStatus};
use agent::{ContextServerRegistry, SharedThread, ThreadStore};
use agent_client_protocol as acp;
use agent_servers::{AgentServer, CLAUDE_AGENT_NAME, CODEX_NAME, GEMINI_NAME};
use collections::{HashMap, HashSet};
use db::kvp::{Dismissable, KEY_VALUE_STORE};
use itertools::Itertools;
use project::ExternalAgentServerName;
use serde::{Deserialize, Serialize};
use settings::{LanguageModelProviderSetting, LanguageModelSelection};

use feature_flags::{AgentV2FeatureFlag, FeatureFlagAppExt as _};
use zed_actions::agent::{
    ConflictContent, ReauthenticateAgent, ResolveConflictedFilesWithAgent,
    ResolveConflictsWithAgent, ReviewBranchDiff,
};

use crate::DEFAULT_THREAD_TITLE;
use crate::agent_diff::AgentDiff;
use crate::ui::{AcpOnboardingModal, HoldForDefault};
use crate::{
    AddContextServer, AgentDiffPane, ConnectionView, CopyThreadToClipboard, CycleStartThreadIn,
    Follow, InlineAssistant, LoadThreadFromClipboard, NewTextThread, NewThread,
    OpenActiveThreadAsMarkdown, OpenAgentDiff, OpenAgentPanel, OpenAgentWorkspace, OpenHistory,
    ResetTrialEndUpsell, ResetTrialUpsell, StartThreadIn, ToggleNavigationMenu,
    ToggleNewThreadMenu, ToggleOptionsMenu,
    agent_configuration::{AgentConfiguration, AssistantConfigurationEvent},
    connection_view::{
        AcpThreadViewEvent, AgentThreadItem, ThreadView, find_registered_agent_session_view,
        register_agent_session_view,
    },
    slash_command::SlashCommandCompletionProvider,
    text_thread_editor::{AgentPanelDelegate, TextThreadEditor, make_lsp_adapter_delegate},
    ui::EndTrialUpsell,
};
use crate::{
    Agent, AgentInitialContent, ExternalSourcePrompt, NewExternalAgentThread,
    NewNativeAgentThreadFromSummary,
};
use crate::{
    ExpandMessageEditor, ThreadHistoryView,
    text_thread_history::{TextThreadHistory, TextThreadHistoryEvent},
};
use crate::{ManageProfiles, ThreadHistoryViewEvent};
use crate::{ThreadHistory, agent_connection_store::AgentConnectionStore};
use agent_settings::AgentSettings;
use ai_onboarding::AgentPanelOnboarding;
use anyhow::{Context as _, Result, anyhow};
use assistant_slash_command::SlashCommandWorkingSet;
use assistant_text_thread::{TextThread, TextThreadEvent, TextThreadSummary};
use client::UserStore;
use cloud_api_types::Plan;
use editor::{Anchor, AnchorRangeExt as _, Editor, EditorEvent, MultiBuffer};
use extension::ExtensionEvents;
use extension_host::ExtensionStore;
use fs::Fs;
use git::repository::validate_worktree_directory;
use gpui::{
    Action, Animation, AnimationExt, AnyElement, AnyView, App, AsyncWindowContext, Axis,
    ClipboardItem, Corner, DismissEvent, DragMoveEvent, Entity, EntityId, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, KeyContext, MouseButton, Pixels, Subscription, Task,
    UpdateGlobal, WeakEntity, actions, deferred, prelude::*, pulsating_between,
};
use language::LanguageRegistry;
use language_model::{ConfigurationError, IconOrSvg, LanguageModelRegistry};
use project::project_settings::ProjectSettings;
use project::{Project, ProjectPath, Worktree};
use prompt_store::{PromptBuilder, PromptStore, UserPromptId};
use rules_library::{RulesLibrary, open_rules_library};
use search::{BufferSearchBar, buffer_search};
use settings::{Settings, update_settings_file};
use theme::ThemeSettings;
use ui::{
    Button, Callout, ContextMenu, ContextMenuEntry, DocumentationSide, IconButton, Indicator,
    KeyBinding, PopoverMenu, PopoverMenuHandle, SpinnerLabel, Tab, Tooltip, prelude::*,
    utils::WithRemSize,
};
use util::{ResultExt as _, debug_panic};
use workspace::{
    CollaboratorId, DraggedSelection, DraggedSidebar, DraggedTab, FocusWorkspaceSidebar, Member,
    MultiWorkspace, OpenResult, Pane, PaneAxis, PaneGroup, SIDEBAR_RESIZE_HANDLE_SIZE,
    ToggleWorkspaceSidebar, ToggleZoom, ToolbarItemView, Workspace, WorkspaceId,
    dock::{DockPosition, Panel, PanelEvent},
    multi_workspace_enabled, pane,
    pane::SplitMode,
};
use zed_actions::{
    DecreaseBufferFontSize, IncreaseBufferFontSize, ResetBufferFontSize,
    agent::{OpenAcpOnboardingModal, OpenSettings, ResetAgentZoom, ResetOnboarding},
    assistant::{FocusComposer, OpenRulesLibrary, Toggle, ToggleFocus},
};

const AGENT_PANEL_KEY: &str = "agent_panel";
const MIN_PANEL_WIDTH: Pixels = px(300.);
const RECENTLY_UPDATED_MENU_LIMIT: usize = 6;
const LAST_USED_AGENT_KEY: &str = "agent_panel__last_used_external_agent";

#[derive(Serialize, Deserialize)]
struct LastUsedAgent {
    agent_type: AgentType,
}

fn read_global_last_used_agent_type() -> Option<AgentType> {
    KEY_VALUE_STORE
        .read_kvp(LAST_USED_AGENT_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<LastUsedAgent>(&json).log_err())
        .map(|entry| entry.agent_type)
}

async fn write_global_last_used_agent_type(agent_type: AgentType) {
    if let Some(json) = serde_json::to_string(&LastUsedAgent { agent_type }).log_err() {
        KEY_VALUE_STORE
            .write_kvp(LAST_USED_AGENT_KEY.to_string(), json)
            .await
            .log_err();
    }
}

actions!(agent_panel, [SplitLeft, SplitRight, SplitUp, SplitDown]);

pub(crate) fn sidebar_is_open(window: &Window, cx: &App) -> bool {
    if !multi_workspace_enabled(cx) {
        return false;
    }
    workspace::workspace_sidebar_for_window::<crate::sidebar::Sidebar>(window, cx)
        .is_some_and(|sidebar| sidebar.read(cx).is_open())
}

fn find_or_create_sidebar_for_window(
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<crate::sidebar::Sidebar>> {
    let multi_workspace = window.root::<MultiWorkspace>().flatten()?;

    if let Some(sidebar) = workspace::workspace_sidebar_for_window(window, cx) {
        return Some(sidebar);
    }

    let sidebar = cx.new(|cx| crate::sidebar::Sidebar::new(multi_workspace, window, cx));
    workspace::register_workspace_sidebar_for_window(window, &sidebar, cx);
    Some(sidebar)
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
    items: Option<SerializedAgentItems>,
    #[serde(default)]
    open_agent_tabs: Vec<SerializedOpenAgentTab>,
    #[serde(default)]
    active_agent_tab: Option<SerializedAgentSessionKey>,
    #[serde(default)]
    last_active_thread: Option<SerializedActiveThread>,
    #[serde(default)]
    start_thread_in: Option<StartThreadIn>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
struct SerializedAgentSessionKey {
    session_id: String,
    agent_type: AgentType,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SerializedOpenAgentTab {
    session_id: String,
    agent_type: AgentType,
    title: Option<String>,
    cwd: Option<std::path::PathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SerializedActiveThread {
    session_id: String,
    agent_type: AgentType,
    title: Option<String>,
    cwd: Option<std::path::PathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(untagged)]
enum SerializedAgentItems {
    NoSplits(Vec<SerializedOpenAgentTab>),
    WithSplits(SerializedAgentPaneGroup),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
enum SerializedAgentPaneGroup {
    Pane(SerializedAgentPane),
    Group {
        axis: SerializedAxis,
        flexes: Option<Vec<f32>>,
        children: Vec<SerializedAgentPaneGroup>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SerializedAgentPane {
    active: bool,
    children: Vec<SerializedOpenAgentTab>,
    active_item: Option<SerializedAgentSessionKey>,
}

#[derive(Debug, Clone)]
struct SerializedAxis(Axis);

impl Serialize for SerializedAxis {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0 {
            Axis::Horizontal => serializer.serialize_str("horizontal"),
            Axis::Vertical => serializer.serialize_str("vertical"),
        }
    }
}

impl<'de> Deserialize<'de> for SerializedAxis {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let axis = String::deserialize(deserializer)?;
        match axis.as_str() {
            "horizontal" => Ok(Self(Axis::Horizontal)),
            "vertical" => Ok(Self(Axis::Vertical)),
            invalid => Err(serde::de::Error::custom(format!(
                "Invalid axis value: '{invalid}'"
            ))),
        }
    }
}

#[derive(Clone)]
struct RestoredPaneState {
    pane: Entity<Pane>,
    active_item: Option<AgentSessionKey>,
    active: bool,
}

fn collect_serialized_tabs(items: &SerializedAgentItems) -> Vec<&SerializedOpenAgentTab> {
    match items {
        SerializedAgentItems::NoSplits(children) => children.iter().collect(),
        SerializedAgentItems::WithSplits(group) => collect_serialized_tabs_from_group(group),
    }
}

fn collect_serialized_tabs_from_group(
    group: &SerializedAgentPaneGroup,
) -> Vec<&SerializedOpenAgentTab> {
    match group {
        SerializedAgentPaneGroup::Pane(pane) => pane.children.iter().collect(),
        SerializedAgentPaneGroup::Group { children, .. } => {
            let mut tabs = Vec::new();
            for child in children {
                tabs.extend(collect_serialized_tabs_from_group(child));
            }
            tabs
        }
    }
}

fn filter_serialized_items(
    items: &SerializedAgentItems,
    valid_keys: &HashSet<SerializedAgentSessionKey>,
) -> SerializedAgentItems {
    match items {
        SerializedAgentItems::NoSplits(children) => SerializedAgentItems::NoSplits(
            children
                .iter()
                .filter(|tab| {
                    valid_keys.contains(&SerializedAgentSessionKey {
                        session_id: tab.session_id.clone(),
                        agent_type: tab.agent_type.clone(),
                    })
                })
                .cloned()
                .collect(),
        ),
        SerializedAgentItems::WithSplits(group) => {
            SerializedAgentItems::WithSplits(filter_serialized_pane_group(group, valid_keys))
        }
    }
}

fn filter_serialized_pane_group(
    group: &SerializedAgentPaneGroup,
    valid_keys: &HashSet<SerializedAgentSessionKey>,
) -> SerializedAgentPaneGroup {
    match group {
        SerializedAgentPaneGroup::Pane(pane) => {
            let children = pane
                .children
                .iter()
                .filter(|tab| {
                    valid_keys.contains(&SerializedAgentSessionKey {
                        session_id: tab.session_id.clone(),
                        agent_type: tab.agent_type.clone(),
                    })
                })
                .cloned()
                .collect::<Vec<_>>();
            let active_item = pane
                .active_item
                .clone()
                .filter(|key| valid_keys.contains(key));

            SerializedAgentPaneGroup::Pane(SerializedAgentPane {
                active: pane.active,
                children,
                active_item,
            })
        }
        SerializedAgentPaneGroup::Group {
            axis,
            flexes,
            children,
        } => SerializedAgentPaneGroup::Group {
            axis: axis.clone(),
            flexes: flexes.clone(),
            children: children
                .iter()
                .map(|child| filter_serialized_pane_group(child, valid_keys))
                .collect(),
        },
    }
}

fn serialized_items_has_tabs(items: &SerializedAgentItems) -> bool {
    match items {
        SerializedAgentItems::NoSplits(children) => !children.is_empty(),
        SerializedAgentItems::WithSplits(group) => serialized_group_has_tabs(group),
    }
}

fn serialized_group_has_tabs(group: &SerializedAgentPaneGroup) -> bool {
    match group {
        SerializedAgentPaneGroup::Pane(pane) => !pane.children.is_empty(),
        SerializedAgentPaneGroup::Group { children, .. } => {
            children.iter().any(serialized_group_has_tabs)
        }
    }
}

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, window, cx: &mut Context<Workspace>| {
            workspace
                .register_action(|workspace, _: &OpenAgentWorkspace, window, cx| {
                    workspace.open_panel::<AgentPanel>(window, cx);
                    // Defer to avoid re-entrant borrow: workspace is mutably
                    // borrowed by this action handler, and the panel methods
                    // below need to read/update the workspace.
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        let panel = panel.downgrade();
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = panel.upgrade() {
                                panel.update(cx, |panel, cx| {
                                    panel.open_or_focus_workspace_agent_thread(window, cx);
                                });
                            }
                        });
                    }
                })
                .register_action(|workspace, _: &OpenAgentPanel, window, cx| {
                    workspace.open_panel::<AgentPanel>(window, cx);
                    let workspace_handle = cx.entity().downgrade();
                    window.defer(cx, move |window, cx| {
                        if let Some(workspace) = workspace_handle.upgrade() {
                            workspace.update(cx, |workspace, cx| {
                                workspace.focus_panel::<AgentPanel>(window, cx);
                            });
                        }
                    });
                })
                .register_action(|workspace, action: &NewThread, window, cx| {
                    // Defer: new_thread -> create_agent_thread ->
                    // open_pending_workspace_agent_thread accesses workspace.
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        let panel = panel.downgrade();
                        let action = action.clone();
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = panel.upgrade() {
                                panel.update(cx, |panel, cx| {
                                    panel.request_workspace_open_for_next_agent_thread();
                                    panel.new_thread(&action, window, cx);
                                });
                            }
                        });
                    }
                })
                .register_action(|_workspace, _: &FocusComposer, window, cx| {
                    // Defer: focus_composer may call panel methods that
                    // access workspace (restore_last_active_composer_in_workspace,
                    // new_thread, etc.).
                    let workspace_handle = cx.entity().downgrade();
                    window.defer(cx, move |window, cx| {
                        if let Some(workspace) = workspace_handle.upgrade() {
                            workspace.update(cx, |workspace, cx| {
                                crate::composer_routing::focus_composer(workspace, window, cx);
                            });
                        }
                    });
                })
                .register_action(
                    |workspace, action: &NewNativeAgentThreadFromSummary, window, cx| {
                        // Defer: same re-entrant borrow issue as NewThread.
                        if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                            let panel = panel.downgrade();
                            let action = action.clone();
                            window.defer(cx, move |window, cx| {
                                if let Some(panel) = panel.upgrade() {
                                    panel.update(cx, |panel, cx| {
                                        panel.request_workspace_open_for_next_agent_thread();
                                        panel.new_native_agent_thread_from_summary(
                                            &action, window, cx,
                                        );
                                    });
                                }
                            });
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
                    // Defer: open_active_text_thread_in_workspace does
                    // workspace.update().
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        let panel = panel.downgrade();
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = panel.upgrade() {
                                panel.update(cx, |panel, cx| {
                                    panel.new_text_thread(window, cx);
                                    panel.open_active_text_thread_in_workspace(window, cx);
                                });
                            }
                        });
                    }
                })
                .register_action(|workspace, action: &NewExternalAgentThread, window, cx| {
                    // Defer: external_thread -> create_agent_thread ->
                    // open_pending_workspace_agent_thread accesses workspace.
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        let panel = panel.downgrade();
                        let action = action.clone();
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = panel.upgrade() {
                                panel.update(cx, |panel, cx| {
                                    let initial_content =
                                        panel.take_active_draft_initial_content(cx);
                                    panel.request_workspace_open_for_next_agent_thread();
                                    panel.external_thread(
                                        action.agent.clone(),
                                        None,
                                        None,
                                        None,
                                        initial_content,
                                        true,
                                        window,
                                        cx,
                                    );
                                });
                            }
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
                        .and_then(|panel| panel.read(cx).active_connection_view(cx))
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
                            None,
                            None,
                            Some(AgentInitialContent::ContentBlock {
                                blocks: content_blocks,
                                auto_submit: true,
                            }),
                            true,
                            window,
                            cx,
                        );
                    });
                })
                .register_action(
                    |workspace, action: &ResolveConflictsWithAgent, window, cx| {
                        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let content_blocks = build_conflict_resolution_prompt(&action.conflicts);

                        workspace.focus_panel::<AgentPanel>(window, cx);

                        panel.update(cx, |panel, cx| {
                            panel.external_thread(
                                None,
                                None,
                                None,
                                None,
                                Some(AgentInitialContent::ContentBlock {
                                    blocks: content_blocks,
                                    auto_submit: true,
                                }),
                                true,
                                window,
                                cx,
                            );
                        });
                    },
                )
                .register_action(
                    |workspace, action: &ResolveConflictedFilesWithAgent, window, cx| {
                        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        let content_blocks =
                            build_conflicted_files_resolution_prompt(&action.conflicted_file_paths);

                        workspace.focus_panel::<AgentPanel>(window, cx);

                        panel.update(cx, |panel, cx| {
                            panel.external_thread(
                                None,
                                None,
                                None,
                                None,
                                Some(AgentInitialContent::ContentBlock {
                                    blocks: content_blocks,
                                    auto_submit: true,
                                }),
                                true,
                                window,
                                cx,
                            );
                        });
                    },
                )
                .register_action(|workspace, action: &StartThreadIn, _window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.set_start_thread_in(action, cx);
                        });
                    }
                })
                .register_action(|workspace, _: &CycleStartThreadIn, _window, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.cycle_start_thread_in(cx);
                        });
                    }
                })
                .register_action(|workspace, _: &ToggleWorkspaceSidebar, window, cx| {
                    if !multi_workspace_enabled(cx) {
                        return;
                    }
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        if let Some(sidebar) = panel.read(cx).sidebar.clone() {
                            let was_open = sidebar.read(cx).is_open();
                            sidebar.update(cx, |sidebar, cx| {
                                sidebar.toggle(window, cx);
                            });
                            // When closing the sidebar, restore focus to the active pane
                            // to avoid "zombie focus" on the now-hidden sidebar elements
                            if was_open {
                                let active_pane = workspace.active_pane().clone();
                                let pane_focus = active_pane.read(cx).focus_handle(cx);
                                window.focus(&pane_focus, cx);
                            }
                        }
                    }
                })
                .register_action(|workspace, _: &FocusWorkspaceSidebar, window, cx| {
                    if !multi_workspace_enabled(cx) {
                        return;
                    }
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        if let Some(sidebar) = panel.read(cx).sidebar.clone() {
                            sidebar.update(cx, |sidebar, cx| {
                                sidebar.focus_or_unfocus(workspace, window, cx);
                            });
                        }
                    }
                });

            if let Some(window) = window {
                cx.subscribe_in(
                    &cx.entity(),
                    window,
                    |workspace, _, event: &workspace::Event, window, cx| {
                        if !matches!(event, workspace::Event::ActiveItemChanged) {
                            return;
                        }

                        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                            return;
                        };

                        // Defer to avoid re-entrant borrow: workspace may still
                        // be mutably borrowed when this event fires (e.g. during
                        // pane deserialization), and sync_from_workspace_active_item
                        // needs to read the workspace.
                        let panel = panel.downgrade();
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = panel.upgrade() {
                                panel.update(cx, |panel, cx| {
                                    panel.sync_from_workspace_active_item(window, cx);
                                });
                            }
                        });
                    },
                )
                .detach();
            }
        },
    )
    .detach();
}

fn conflict_resource_block(conflict: &ConflictContent) -> acp::ContentBlock {
    let mention_uri = MentionUri::MergeConflict {
        file_path: conflict.file_path.clone(),
    };
    acp::ContentBlock::Resource(acp::EmbeddedResource::new(
        acp::EmbeddedResourceResource::TextResourceContents(acp::TextResourceContents::new(
            conflict.conflict_text.clone(),
            mention_uri.to_uri().to_string(),
        )),
    ))
}

fn build_conflict_resolution_prompt(conflicts: &[ConflictContent]) -> Vec<acp::ContentBlock> {
    if conflicts.is_empty() {
        return Vec::new();
    }

    let mut blocks = Vec::new();

    if conflicts.len() == 1 {
        let conflict = &conflicts[0];

        blocks.push(acp::ContentBlock::Text(acp::TextContent::new(
            "Please resolve the following merge conflict in ",
        )));
        let mention = MentionUri::File {
            abs_path: PathBuf::from(conflict.file_path.clone()),
        };
        blocks.push(acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
            mention.name(),
            mention.to_uri(),
        )));

        blocks.push(acp::ContentBlock::Text(acp::TextContent::new(
            indoc::formatdoc!(
                "\nThe conflict is between branch `{ours}` (ours) and `{theirs}` (theirs).

                Analyze both versions carefully and resolve the conflict by editing \
                the file directly. Choose the resolution that best preserves the intent \
                of both changes, or combine them if appropriate.

                ",
                ours = conflict.ours_branch_name,
                theirs = conflict.theirs_branch_name,
            ),
        )));
    } else {
        let n = conflicts.len();
        let unique_files: HashSet<&str> = conflicts.iter().map(|c| c.file_path.as_str()).collect();
        let ours = &conflicts[0].ours_branch_name;
        let theirs = &conflicts[0].theirs_branch_name;
        blocks.push(acp::ContentBlock::Text(acp::TextContent::new(
            indoc::formatdoc!(
                "Please resolve all {n} merge conflicts below.

                The conflicts are between branch `{ours}` (ours) and `{theirs}` (theirs).

                For each conflict, analyze both versions carefully and resolve them \
                by editing the file{suffix} directly. Choose resolutions that best preserve \
                the intent of both changes, or combine them if appropriate.

                ",
                suffix = if unique_files.len() > 1 { "s" } else { "" },
            ),
        )));
    }

    for conflict in conflicts {
        blocks.push(conflict_resource_block(conflict));
    }

    blocks
}

fn build_conflicted_files_resolution_prompt(
    conflicted_file_paths: &[String],
) -> Vec<acp::ContentBlock> {
    if conflicted_file_paths.is_empty() {
        return Vec::new();
    }

    let instruction = indoc::indoc!(
        "The following files have unresolved merge conflicts. Please open each \
         file, find the conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`), \
         and resolve every conflict by editing the files directly.

         Choose resolutions that best preserve the intent of both changes, \
         or combine them if appropriate.

         Files with conflicts:
         ",
    );

    let mut content = vec![acp::ContentBlock::Text(acp::TextContent::new(instruction))];
    for path in conflicted_file_paths {
        let mention = MentionUri::File {
            abs_path: PathBuf::from(path),
        };
        content.push(acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
            mention.name(),
            mention.to_uri(),
        )));
        content.push(acp::ContentBlock::Text(acp::TextContent::new("\n")));
    }
    content
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum History {
    AgentThreads {
        agent: Agent,
        view: Entity<ThreadHistoryView>,
    },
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
        history: History,
    },
    Configuration,
}

enum WhichFontSize {
    AgentFont,
    BufferFont,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AgentSessionKey {
    session_id: acp::SessionId,
    agent_type: AgentType,
}

#[derive(Clone)]
struct AgentSessionTab {
    agent_type: AgentType,
    key: Option<AgentSessionKey>,
    title: SharedString,
    server_view: Entity<ConnectionView>,
}

// TODO unify this with ExternalAgent
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize)]
pub enum AgentType {
    #[default]
    NativeAgent,
    TextThread,
    Custom {
        name: SharedString,
    },
}

// Custom impl handles legacy variant names from before the built-in agents were moved to
// the registry: "ClaudeAgent" -> Custom { name: "claude-acp" }, "Codex" -> Custom { name:
// "codex-acp" }, "Gemini" -> Custom { name: "gemini" }.
// Can be removed at some point in the future and go back to #[derive(Deserialize)].
impl<'de> Deserialize<'de> for AgentType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;

        if let Some(s) = value.as_str() {
            return match s {
                "NativeAgent" => Ok(Self::NativeAgent),
                "TextThread" => Ok(Self::TextThread),
                "ClaudeAgent" | "ClaudeCode" => Ok(Self::Custom {
                    name: CLAUDE_AGENT_NAME.into(),
                }),
                "Codex" => Ok(Self::Custom {
                    name: CODEX_NAME.into(),
                }),
                "Gemini" => Ok(Self::Custom {
                    name: GEMINI_NAME.into(),
                }),
                other => Err(serde::de::Error::unknown_variant(
                    other,
                    &[
                        "NativeAgent",
                        "TextThread",
                        "Custom",
                        "ClaudeAgent",
                        "ClaudeCode",
                        "Codex",
                        "Gemini",
                    ],
                )),
            };
        }

        if let Some(obj) = value.as_object() {
            if let Some(inner) = obj.get("Custom") {
                #[derive(Deserialize)]
                struct CustomFields {
                    name: SharedString,
                }
                let fields: CustomFields =
                    serde_json::from_value(inner.clone()).map_err(serde::de::Error::custom)?;
                return Ok(Self::Custom { name: fields.name });
            }
        }

        Err(serde::de::Error::custom(
            "expected a string variant or {\"Custom\": {\"name\": ...}}",
        ))
    }
}

impl AgentType {
    pub fn is_native(&self) -> bool {
        matches!(self, Self::NativeAgent)
    }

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

impl From<Agent> for AgentType {
    fn from(value: Agent) -> Self {
        match value {
            Agent::Custom { name } => Self::Custom { name },
            Agent::NativeAgent => Self::NativeAgent,
        }
    }
}

impl StartThreadIn {
    fn label(&self) -> SharedString {
        match self {
            Self::LocalProject => "Current Project".into(),
            Self::NewWorktree => "New Worktree".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum WorktreeCreationStatus {
    Creating,
    Error(SharedString),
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
    /// Pane group owned by the panel UI itself. This remains for panel-local restore and
    /// navigation, but interactive thread reopening should prefer workspace items.
    active_pane: Entity<Pane>,
    center: PaneGroup,
    workspace: WeakEntity<Workspace>,
    /// Workspace id is used as a database key
    workspace_id: Option<WorkspaceId>,
    user_store: Entity<UserStore>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    language_registry: Arc<LanguageRegistry>,
    text_thread_history: Entity<TextThreadHistory>,
    thread_store: Entity<ThreadStore>,
    text_thread_store: Entity<assistant_text_thread::TextThreadStore>,
    prompt_store: Option<Entity<PromptStore>>,
    connection_store: Entity<AgentConnectionStore>,
    context_server_registry: Entity<ContextServerRegistry>,
    configuration: Option<Entity<AgentConfiguration>>,
    configuration_subscription: Option<Subscription>,
    focus_handle: FocusHandle,
    active_view: ActiveView,
    previous_view: Option<ActiveView>,
    /// Control/navigation metadata for ACP tabs known to the panel. This is not the source of
    /// truth for where a thread is visually hosted; a tab may be represented in the workspace.
    open_agent_tabs: Vec<AgentSessionTab>,
    /// Tracks the currently selected ACP session from the panel's point of view so history,
    /// menus, and restore logic can target the correct thread even when it lives in workspace.
    active_agent_tab_key: Option<AgentSessionKey>,
    new_thread_menu_handle: PopoverMenuHandle<ContextMenu>,
    start_thread_in_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_panel_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_navigation_menu_handle: PopoverMenuHandle<ContextMenu>,
    agent_navigation_menu: Option<Entity<ContextMenu>>,
    _extension_subscription: Option<Subscription>,
    width: Option<Pixels>,
    height: Option<Pixels>,
    zoomed: bool,
    pending_serialization: Option<Task<Result<()>>>,
    onboarding: Entity<AgentPanelOnboarding>,
    selected_agent_type: AgentType,
    /// One-shot counter used to hand newly created/resumed ACP threads off to the workspace.
    /// This preserves the current async creation flow while keeping workspace-first ownership.
    pending_workspace_agent_tab_opens: usize,
    start_thread_in: StartThreadIn,
    worktree_creation_status: Option<WorktreeCreationStatus>,
    _project_subscription: Option<Subscription>,
    _thread_view_subscription: Option<Subscription>,
    _active_thread_focus_subscription: Option<Subscription>,
    _worktree_creation_task: Option<Task<()>>,
    show_trust_workspace_message: bool,
    last_configuration_error_telemetry: Option<String>,
    on_boarding_upsell_dismissed: AtomicBool,
    _active_view_observation: Option<Subscription>,
    pub(crate) sidebar: Option<Entity<crate::sidebar::Sidebar>>,
}

impl AgentPanel {
    fn active_workspace_agent_item(&self, cx: &App) -> Option<Entity<AgentThreadItem>> {
        self.workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).active_item_as::<AgentThreadItem>(cx))
    }

    fn active_workspace_text_thread_item(&self, cx: &App) -> Option<Entity<TextThreadEditor>> {
        self.workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).active_item_as::<TextThreadEditor>(cx))
    }

    fn find_workspace_agent_item_by_server_view_id(
        &self,
        server_view_id: EntityId,
        cx: &App,
    ) -> Option<Entity<AgentThreadItem>> {
        let workspace = self.workspace.upgrade()?;
        workspace.read(cx).panes().iter().find_map(|pane| {
            pane.read(cx).items().find_map(|item| {
                let item = item.downcast::<AgentThreadItem>()?;
                (item.read(cx).connection_view().entity_id() == server_view_id).then_some(item)
            })
        })
    }

    fn first_workspace_agent_item(&self, cx: &App) -> Option<Entity<AgentThreadItem>> {
        let workspace = self.workspace.upgrade()?;
        workspace.read(cx).panes().iter().find_map(|pane| {
            pane.read(cx)
                .items()
                .find_map(|item| item.downcast::<AgentThreadItem>())
        })
    }

    fn preferred_workspace_agent_connection_view(
        &self,
        cx: &App,
    ) -> Option<Entity<ConnectionView>> {
        self.active_connection_view_for_current_surface(cx)
            .or_else(|| {
                self.active_workspace_agent_item(cx)
                    .map(|item| item.read(cx).connection_view())
            })
            .or_else(|| {
                self.active_agent_tab_key.as_ref().and_then(|active_key| {
                    self.iter_agent_tabs().find_map(|tab| {
                        (tab.key.as_ref() == Some(active_key)).then(|| tab.server_view.clone())
                    })
                })
            })
            .or_else(|| {
                self.first_workspace_agent_item(cx)
                    .map(|item| item.read(cx).connection_view())
            })
            .or_else(|| {
                self.open_agent_tabs
                    .last()
                    .map(|tab| tab.server_view.clone())
            })
    }

    fn select_agent_thread_for_server_view(
        &mut self,
        server_view: &Entity<ConnectionView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let agent_type = self.agent_type_for_server_view(server_view, cx);
        self.selected_agent_type = agent_type.clone();
        self.active_agent_tab_key = Self::agent_tab_key_from_view(server_view, &agent_type, cx);

        if let Some(key) = self.active_agent_tab_key.clone()
            && self.open_agent_tab(&key, false, window, cx)
        {
            return;
        }

        let already_active = matches!(
            &self.active_view,
            ActiveView::AgentThread { server_view: active }
                if active.entity_id() == server_view.entity_id()
        );
        if !already_active {
            self.set_active_view(
                ActiveView::AgentThread {
                    server_view: server_view.clone(),
                },
                false,
                window,
                cx,
            );
        }
    }

    fn open_or_focus_workspace_agent_thread_for_view(
        &mut self,
        server_view: Entity<ConnectionView>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.select_agent_thread_for_server_view(&server_view, window, cx);

        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };

        if let Some(item) =
            self.find_workspace_agent_item_by_server_view_id(server_view.entity_id(), cx)
        {
            return workspace.update(cx, |workspace, cx| {
                workspace.activate_item(&item, true, focus, window, cx)
            });
        }

        if let Some((pane, item, _)) =
            self.find_agent_item_by_server_view_id(server_view.entity_id(), cx)
        {
            return workspace.update(cx, |workspace, cx| {
                let destination = workspace.active_pane().clone();
                let destination_index = destination.read(cx).items_len();
                workspace::move_item(
                    &pane,
                    &destination,
                    item.entity_id(),
                    destination_index,
                    focus,
                    window,
                    cx,
                );
                true
            });
        }

        workspace.update(cx, |workspace, cx| {
            let item = cx.new(|cx| AgentThreadItem::new(server_view.clone(), cx));
            workspace.add_item_to_active_pane(Box::new(item), None, focus, window, cx);
            true
        })
    }

    pub(crate) fn open_active_agent_thread_in_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.active_connection_view_for_current_surface(cx)
            .map(|server_view| {
                self.open_or_focus_workspace_agent_thread_for_view(server_view, true, window, cx)
            })
            .unwrap_or(false)
    }

    pub(crate) fn request_workspace_open_for_next_agent_thread(&mut self) {
        self.pending_workspace_agent_tab_opens += 1;
    }

    fn open_pending_workspace_agent_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_workspace_agent_tab_opens == 0 {
            return;
        }

        self.pending_workspace_agent_tab_opens -= 1;
        self.open_active_agent_thread_in_workspace(window, cx);
    }

    pub(crate) fn open_active_text_thread_in_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(text_thread_editor) = self.active_text_thread_editor() else {
            return false;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };

        workspace.update(cx, |workspace, cx| {
            if workspace.activate_item(&text_thread_editor, true, true, window, cx) {
                return true;
            }

            workspace.add_item_to_active_pane(
                Box::new(text_thread_editor.clone()),
                None,
                true,
                window,
                cx,
            );
            true
        })
    }

    pub(crate) fn restore_last_active_composer_in_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_from_workspace_active_item(window, cx);
        self.open_active_text_thread_in_workspace(window, cx)
            || self.open_active_agent_thread_in_workspace(window, cx)
    }

    pub(crate) fn restore_last_active_composer_in_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_from_workspace_active_item(window, cx);
        self.focus_composer(window, cx)
    }

    pub(crate) fn open_or_focus_workspace_agent_thread(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(server_view) = self.preferred_workspace_agent_connection_view(cx) {
            self.open_or_focus_workspace_agent_thread_for_view(server_view, true, window, cx);
            return;
        }

        self.new_agent_thread(self.effective_agent_type(cx), window, cx);
        self.open_active_agent_thread_in_workspace(window, cx);
    }

    pub(crate) fn sync_from_workspace_active_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_item) = self.active_workspace_agent_item(cx) {
            let server_view = thread_item.read(cx).connection_view();
            self.select_agent_thread_for_server_view(&server_view, window, cx);
            return;
        }

        let Some(text_thread_editor) = self.active_workspace_text_thread_item(cx) else {
            return;
        };

        let already_active = self
            .active_text_thread_editor()
            .is_some_and(|active| active.entity_id() == text_thread_editor.entity_id());
        if !already_active {
            self.set_active_view(
                ActiveView::text_thread(
                    text_thread_editor,
                    self.language_registry.clone(),
                    window,
                    cx,
                ),
                false,
                window,
                cx,
            );
        }
    }

    fn handle_pane_event(
        &mut self,
        pane: &Entity<Pane>,
        event: &pane::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            pane::Event::ActivateItem { .. }
            | pane::Event::RemovedItem { .. }
            | pane::Event::ItemPinned
            | pane::Event::ItemUnpinned => {
                self.sync_active_agent_view_from_pane(false, window, cx);
                self.serialize(cx);
                cx.notify();
            }
            pane::Event::AddItem { item } => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        item.added_to_pane(workspace, pane.clone(), window, cx)
                    });
                }
                self.sync_active_agent_view_from_pane(false, window, cx);
                self.serialize(cx);
                cx.notify();
            }
            pane::Event::Remove { focus_on_pane } => {
                let pane_count_before_removal = self.center.panes().len();
                let _ = self.center.remove(pane, cx);
                if pane_count_before_removal == 1 {
                    self.zoomed = false;
                    self.center.first_pane().update(cx, |pane, cx| {
                        pane.set_zoomed(false, cx);
                    });
                    cx.emit(PanelEvent::Close);
                } else if let Some(focus_on_pane) =
                    focus_on_pane.as_ref().or_else(|| self.center.panes().pop())
                {
                    self.active_pane = focus_on_pane.clone();
                    focus_on_pane.focus_handle(cx).focus(window, cx);
                }
                self.sync_active_agent_view_from_pane(false, window, cx);
                cx.notify();
            }
            pane::Event::ZoomIn => {
                self.zoomed = true;
                for pane in self.center.panes() {
                    pane.update(cx, |pane, cx| pane.set_zoomed(true, cx));
                }
                cx.emit(PanelEvent::ZoomIn);
                cx.notify();
            }
            pane::Event::ZoomOut => {
                self.zoomed = false;
                for pane in self.center.panes() {
                    pane.update(cx, |pane, cx| pane.set_zoomed(false, cx));
                }
                cx.emit(PanelEvent::ZoomOut);
                cx.notify();
            }
            &pane::Event::Split { direction, mode } => {
                let keep_source_active = matches!(mode, SplitMode::EmptyPane)
                    && pane
                        .read(cx)
                        .active_item()
                        .and_then(|item| item.downcast::<AgentThreadItem>())
                        .is_some();
                let new_pane = new_agent_pane(
                    self.workspace.clone(),
                    self.project.clone(),
                    false,
                    window,
                    cx,
                );

                if matches!(mode, SplitMode::MovePane)
                    && let Some(item) =
                        pane.update(cx, |pane, cx| pane.take_active_item(window, cx))
                {
                    new_pane.update(cx, |pane, cx| {
                        pane.add_item(item, true, true, None, window, cx);
                    });
                }

                self.center.split(pane, &new_pane, direction, cx);
                if keep_source_active {
                    self.active_pane = pane.clone();
                    window.focus(&pane.focus_handle(cx), cx);
                } else {
                    self.active_pane = new_pane.clone();
                    window.focus(&new_pane.focus_handle(cx), cx);
                }
                self.sync_active_agent_view_from_pane(true, window, cx);
                self.serialize(cx);
                cx.notify();
            }
            pane::Event::Focus => {
                self.active_pane = pane.clone();
                self.sync_active_agent_view_from_pane(false, window, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn active_agent_item(&self, cx: &App) -> Option<Entity<AgentThreadItem>> {
        self.active_pane
            .read(cx)
            .active_item()
            .and_then(|item| item.downcast::<AgentThreadItem>())
    }

    fn pane_has_agent_item(&self, pane: &Entity<Pane>, cx: &App) -> bool {
        pane.read(cx)
            .items()
            .any(|item| item.downcast::<AgentThreadItem>().is_some())
    }

    fn active_connection_view_from_pane(&self, cx: &App) -> Option<Entity<ConnectionView>> {
        self.active_agent_item(cx)
            .map(|item| item.read(cx).connection_view())
    }

    fn active_connection_view_for_current_surface(
        &self,
        cx: &App,
    ) -> Option<Entity<ConnectionView>> {
        match &self.active_view {
            ActiveView::AgentThread { .. } => self.active_connection_view_from_pane(cx),
            ActiveView::History { .. } | ActiveView::Configuration => {
                self.previous_view.as_ref().and_then(|view| match view {
                    ActiveView::AgentThread { server_view } => Some(server_view.clone()),
                    _ => None,
                })
            }
            ActiveView::Uninitialized | ActiveView::TextThread { .. } => None,
        }
    }

    fn agent_type_for_server_view(
        &self,
        server_view: &Entity<ConnectionView>,
        cx: &App,
    ) -> AgentType {
        self.agent_tabs()
            .iter()
            .find(|tab| tab.server_view.entity_id() == server_view.entity_id())
            .map(|tab| tab.agent_type.clone())
            .unwrap_or_else(|| AgentType::from(server_view.read(cx).connection_key().clone()))
    }

    fn agent_tabs(&self) -> &[AgentSessionTab] {
        &self.open_agent_tabs
    }

    fn agent_tab(&self, index: usize) -> Option<&AgentSessionTab> {
        self.agent_tabs().get(index)
    }

    fn iter_agent_tabs(&self) -> impl Iterator<Item = &AgentSessionTab> {
        self.agent_tabs().iter()
    }

    fn connection_views_for_work_dir_updates(&self, cx: &App) -> Vec<Entity<ConnectionView>> {
        let mut seen = HashSet::default();
        let mut views = Vec::new();

        for tab in self.iter_agent_tabs() {
            if seen.insert(tab.server_view.entity_id()) {
                views.push(tab.server_view.clone());
            }
        }

        if let Some(server_view) = self.active_connection_view(cx)
            && seen.insert(server_view.entity_id())
        {
            views.push(server_view);
        }

        views
    }

    fn agent_tab_for_server_view_id(&self, server_view_id: EntityId) -> Option<&AgentSessionTab> {
        self.iter_agent_tabs()
            .find(|tab| tab.server_view.entity_id() == server_view_id)
    }

    fn agent_tab_for_server_view_id_mut(
        &mut self,
        server_view_id: EntityId,
    ) -> Option<&mut AgentSessionTab> {
        self.open_agent_tabs
            .iter_mut()
            .find(|tab| tab.server_view.entity_id() == server_view_id)
    }

    fn agent_tab_index_for_server_view_id(&self, server_view_id: EntityId) -> Option<usize> {
        self.iter_agent_tabs()
            .position(|tab| tab.server_view.entity_id() == server_view_id)
    }

    fn sync_active_agent_view_from_pane(
        &mut self,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_overlay = matches!(
            self.active_view,
            ActiveView::History { .. } | ActiveView::Configuration
        );
        let Some(server_view) = self.active_connection_view_from_pane(cx) else {
            if !is_overlay && !matches!(self.active_view, ActiveView::Uninitialized) {
                self.set_active_view(ActiveView::Uninitialized, focus, window, cx);
            }
            return;
        };

        let agent_type = self.agent_type_for_server_view(&server_view, cx);
        self.selected_agent_type = agent_type.clone();
        self.active_agent_tab_key = Self::agent_tab_key_from_view(&server_view, &agent_type, cx);

        if is_overlay {
            self.previous_view = Some(ActiveView::AgentThread { server_view });
            return;
        }

        let already_active = matches!(
            &self.active_view,
            ActiveView::AgentThread { server_view: active }
                if active.entity_id() == server_view.entity_id()
        );
        if already_active {
            self.refresh_agent_tab_state(&server_view, cx);
            return;
        }

        self.set_active_view(ActiveView::AgentThread { server_view }, focus, window, cx);
    }

    fn find_agent_item_by_session_key(
        &self,
        key: &AgentSessionKey,
        cx: &App,
    ) -> Option<(Entity<Pane>, Entity<AgentThreadItem>, usize)> {
        self.center.panes().iter().find_map(|pane| {
            pane.read(cx).items().enumerate().find_map(|(index, item)| {
                let item = item.downcast::<AgentThreadItem>()?;
                let connection_view = item.read(cx).connection_view();
                let agent_type = self.agent_type_for_server_view(&connection_view, cx);
                let item_key = Self::agent_tab_key_from_view(&connection_view, &agent_type, cx)?;
                (item_key == *key).then_some(((*pane).clone(), item, index))
            })
        })
    }

    fn find_agent_item_by_server_view_id(
        &self,
        server_view_id: EntityId,
        cx: &App,
    ) -> Option<(Entity<Pane>, Entity<AgentThreadItem>, usize)> {
        self.center.panes().iter().find_map(|pane| {
            pane.read(cx).items().enumerate().find_map(|(index, item)| {
                let item = item.downcast::<AgentThreadItem>()?;
                (item.read(cx).connection_view().entity_id() == server_view_id).then_some((
                    (*pane).clone(),
                    item,
                    index,
                ))
            })
        })
    }

    pub(crate) fn has_panel_agent_item_for_server_view_id(
        &self,
        server_view_id: EntityId,
        cx: &App,
    ) -> bool {
        self.find_agent_item_by_server_view_id(server_view_id, cx)
            .is_some()
    }

    fn activate_agent_item(
        &mut self,
        pane: &Entity<Pane>,
        index: usize,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.active_pane = pane.clone();
        pane.update(cx, |pane, cx| {
            pane.activate_item(index, true, focus, window, cx);
        });
        self.sync_active_agent_view_from_pane(focus, window, cx);
        true
    }

    fn insert_agent_item_in_active_pane(
        &mut self,
        item: Entity<AgentThreadItem>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.active_pane.clone();
        pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(item), true, focus, None, window, cx);
        });
        self.sync_active_agent_view_from_pane(focus, window, cx);
    }

    fn split_active_pane_in_direction(
        &mut self,
        direction: workspace::SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.active_view, ActiveView::AgentThread { .. })
            || self.active_agent_item(cx).is_none()
        {
            return;
        }

        let source_pane = self.active_pane.clone();
        let source_item_count = source_pane.read(cx).items_len();
        let new_pane = new_agent_pane(
            self.workspace.clone(),
            self.project.clone(),
            false,
            window,
            cx,
        );

        if source_item_count <= 1 {
            self.center
                .split(&source_pane, &new_pane, direction.opposite(), cx);
            self.active_pane = source_pane.clone();
            window.focus(&source_pane.focus_handle(cx), cx);
        } else {
            let Some(item) = source_pane.update(cx, |pane, cx| pane.take_active_item(window, cx))
            else {
                return;
            };

            new_pane.update(cx, |pane, cx| {
                pane.add_item(item, true, true, None, window, cx);
            });
            self.center.split(&source_pane, &new_pane, direction, cx);
            self.active_pane = new_pane.clone();
            window.focus(&new_pane.focus_handle(cx), cx);
        }

        self.sync_active_agent_view_from_pane(true, window, cx);
        self.serialize(cx);
        cx.notify();
    }

    fn render_agent_panes(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let registrar = cx
            .try_global::<workspace::PaneSearchBarCallbacks>()
            .map(|callbacks| {
                (callbacks.wrap_div_with_search_actions)(div(), self.active_pane.clone())
            })
            .unwrap_or_else(div);

        self.workspace
            .update(cx, |workspace, cx| {
                registrar.size_full().child(self.center.render(
                    workspace.zoomed_item(),
                    &workspace::PaneRenderContext {
                        follower_states: &HashMap::default(),
                        active_call: workspace.active_call(),
                        active_pane: &self.active_pane,
                        app_state: workspace.app_state(),
                        project: workspace.project(),
                        workspace: &workspace.weak_handle(),
                    },
                    window,
                    cx,
                ))
            })
            .map(IntoElement::into_any_element)
            .unwrap_or_else(|_| div().size_full().into_any_element())
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    fn agent_tab_element_id(server_view: &Entity<ConnectionView>) -> String {
        format!("agent-tab-view-{}", server_view.entity_id().as_u64())
    }

    fn agent_type_label(&self, agent_type: &AgentType, cx: &App) -> SharedString {
        match agent_type {
            AgentType::Custom { name } => self.external_agent_display_name(name, cx),
            AgentType::NativeAgent | AgentType::TextThread => agent_type.label(),
        }
    }

    fn external_agent_display_name(&self, name: &SharedString, cx: &App) -> SharedString {
        self.project
            .read(cx)
            .agent_server_store()
            .read(cx)
            .agent_display_name(&ExternalAgentServerName(name.clone()))
            .or_else(|| {
                project::AgentRegistryStore::try_global(cx).and_then(|store| {
                    store
                        .read(cx)
                        .agent(name.as_ref())
                        .map(|agent| agent.name().clone())
                })
            })
            .unwrap_or_else(|| name.clone())
    }

    fn agent_type_icon(
        &self,
        agent_type: &AgentType,
        cx: &App,
    ) -> (Option<SharedString>, IconName) {
        let custom_icon = match agent_type {
            AgentType::Custom { name } => self
                .project
                .read(cx)
                .agent_server_store()
                .read(cx)
                .agent_icon(&ExternalAgentServerName(name.clone()))
                .or_else(|| {
                    project::AgentRegistryStore::try_global(cx).and_then(|store| {
                        store
                            .read(cx)
                            .agent(name.as_ref())
                            .and_then(|agent| agent.icon_path().cloned())
                    })
                }),
            AgentType::NativeAgent | AgentType::TextThread => None,
        };

        (custom_icon, agent_type.icon().unwrap_or(IconName::ZedAgent))
    }

    fn text_thread_tab_icon(&self, cx: &App) -> (Option<SharedString>, IconName) {
        match LanguageModelRegistry::read_global(cx)
            .default_model()
            .map(|default| default.provider.icon())
        {
            Some(IconOrSvg::Svg(path)) => (Some(path), IconName::ZedAgent),
            Some(IconOrSvg::Icon(icon)) => (None, icon),
            None => (None, IconName::ZedAgent),
        }
    }

    fn agent_tab_title(server_view: &Entity<ConnectionView>, cx: &App) -> SharedString {
        server_view.read(cx).item_tab_title(cx)
    }

    fn agent_tab_cwd(server_view: &Entity<ConnectionView>, cx: &App) -> Option<PathBuf> {
        server_view.read(cx).item_cwd(cx)
    }

    fn serialized_key(key: &AgentSessionKey) -> SerializedAgentSessionKey {
        SerializedAgentSessionKey {
            session_id: key.session_id.0.to_string(),
            agent_type: key.agent_type.clone(),
        }
    }

    fn runtime_key(key: &SerializedAgentSessionKey) -> AgentSessionKey {
        AgentSessionKey {
            session_id: acp::SessionId::new(key.session_id.clone()),
            agent_type: key.agent_type.clone(),
        }
    }

    fn agent_tab_key_from_view(
        server_view: &Entity<ConnectionView>,
        agent_type: &AgentType,
        cx: &App,
    ) -> Option<AgentSessionKey> {
        server_view
            .read(cx)
            .item_session_id(cx)
            .map(|session_id| AgentSessionKey {
                session_id,
                agent_type: agent_type.clone(),
            })
    }

    fn active_agent_type(&self, cx: &App) -> Option<AgentType> {
        match &self.active_view {
            ActiveView::AgentThread { .. }
            | ActiveView::History { .. }
            | ActiveView::Configuration => self
                .active_connection_view_for_current_surface(cx)
                .map(|server_view| self.agent_type_for_server_view(&server_view, cx)),
            ActiveView::Uninitialized | ActiveView::TextThread { .. } => None,
        }
    }

    fn active_agent_tab_key_even_in_overlay(&self, cx: &App) -> Option<AgentSessionKey> {
        self.active_agent_tab_key.clone().or_else(|| {
            let server_view = self.active_connection_view_for_current_surface(cx)?;
            let agent_type = self.agent_type_for_server_view(&server_view, cx);
            Self::agent_tab_key_from_view(&server_view, &agent_type, cx)
        })
    }

    fn effective_agent_type(&self, cx: &App) -> AgentType {
        self.active_agent_type(cx)
            .unwrap_or_else(|| self.selected_agent_type.clone())
    }

    fn serialized_open_agent_tab_for_server_view(
        &self,
        server_view: &Entity<ConnectionView>,
        cx: &App,
    ) -> Option<SerializedOpenAgentTab> {
        let agent_type = self.agent_type_for_server_view(server_view, cx);
        let key = Self::agent_tab_key_from_view(server_view, &agent_type, cx)?;
        let title = Self::agent_tab_title(server_view, cx);

        Some(SerializedOpenAgentTab {
            session_id: key.session_id.0.to_string(),
            agent_type: key.agent_type,
            title: (title.as_ref() != DEFAULT_THREAD_TITLE).then(|| title.to_string()),
            cwd: Self::agent_tab_cwd(server_view, cx),
        })
    }

    fn serialize_pane_group(&self, cx: &mut App) -> SerializedAgentPaneGroup {
        self.build_serialized_pane_group(&self.center.root, cx)
    }

    fn build_serialized_pane_group(
        &self,
        member: &Member,
        cx: &mut App,
    ) -> SerializedAgentPaneGroup {
        match member {
            Member::Axis(PaneAxis {
                axis,
                members,
                flexes,
                bounding_boxes: _,
            }) => SerializedAgentPaneGroup::Group {
                axis: SerializedAxis(*axis),
                children: members
                    .iter()
                    .map(|child| self.build_serialized_pane_group(child, cx))
                    .collect(),
                flexes: Some(flexes.lock().clone()),
            },
            Member::Pane(pane) => SerializedAgentPaneGroup::Pane(self.serialize_pane(pane, cx)),
        }
    }

    fn serialize_pane(&self, pane: &Entity<Pane>, cx: &mut App) -> SerializedAgentPane {
        let pane_state = pane.read(cx);
        let children = pane_state
            .items()
            .filter_map(|item| item.downcast::<AgentThreadItem>())
            .filter_map(|item| {
                let server_view = item.read(cx).connection_view();
                self.serialized_open_agent_tab_for_server_view(&server_view, cx)
            })
            .collect::<Vec<_>>();
        let active_item = pane_state
            .active_item()
            .and_then(|item| item.downcast::<AgentThreadItem>())
            .and_then(|item| {
                let server_view = item.read(cx).connection_view();
                let agent_type = self.agent_type_for_server_view(&server_view, cx);
                Self::agent_tab_key_from_view(&server_view, &agent_type, cx)
            })
            .map(|key| Self::serialized_key(&key));

        SerializedAgentPane {
            active: pane == &self.active_pane,
            children,
            active_item,
        }
    }

    fn pane_item_index_for_session_key(
        &self,
        pane: &Entity<Pane>,
        key: &AgentSessionKey,
        cx: &App,
    ) -> Option<usize> {
        pane.read(cx).items().enumerate().find_map(|(index, item)| {
            let item = item.downcast::<AgentThreadItem>()?;
            let connection_view = item.read(cx).connection_view();
            let agent_type = self.agent_type_for_server_view(&connection_view, cx);
            let item_key = Self::agent_tab_key_from_view(&connection_view, &agent_type, cx)?;
            (item_key == *key).then_some(index)
        })
    }

    fn restore_pane_items(
        &mut self,
        pane: &Entity<Pane>,
        children: &[SerializedOpenAgentTab],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_pane = pane.clone();
        for tab in children {
            let session_id = acp::SessionId::new(tab.session_id.clone());
            let Some(agent) = Self::agent_from_type(&tab.agent_type) else {
                continue;
            };
            self.restore_panel_agent_thread(
                agent,
                session_id,
                tab.cwd.clone(),
                tab.title.clone().map(SharedString::from),
                false,
                window,
                cx,
            );
        }
    }

    fn restore_serialized_pane_group(
        &mut self,
        serialized: &SerializedAgentPaneGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Member, Vec<RestoredPaneState>)> {
        match serialized {
            SerializedAgentPaneGroup::Group {
                axis,
                flexes,
                children,
            } => {
                let mut members = Vec::new();
                let mut restored_panes = Vec::new();
                for child in children {
                    if let Some((member, mut child_states)) =
                        self.restore_serialized_pane_group(child, window, cx)
                    {
                        members.push(member);
                        restored_panes.append(&mut child_states);
                    }
                }

                if members.is_empty() {
                    return None;
                }

                let root = if members.len() == 1 {
                    members.remove(0)
                } else {
                    Member::Axis(PaneAxis::load(axis.0, members, flexes.clone()))
                };

                Some((root, restored_panes))
            }
            SerializedAgentPaneGroup::Pane(serialized_pane) => {
                let pane = new_agent_pane(
                    self.workspace.clone(),
                    self.project.clone(),
                    self.zoomed,
                    window,
                    cx,
                );
                let active_item = serialized_pane.active_item.as_ref().map(Self::runtime_key);
                self.restore_pane_items(&pane, &serialized_pane.children, window, cx);

                Some((
                    Member::Pane(pane.clone()),
                    vec![RestoredPaneState {
                        pane,
                        active_item,
                        active: serialized_pane.active,
                    }],
                ))
            }
        }
    }

    fn restore_serialized_items(
        &mut self,
        items: &SerializedAgentItems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match items {
            SerializedAgentItems::NoSplits(children) => {
                let pane = self.center.first_pane();
                self.restore_pane_items(&pane, children, window, cx);
                self.active_pane = pane;
                self.sync_active_agent_view_from_pane(false, window, cx);
                true
            }
            SerializedAgentItems::WithSplits(serialized_group) => {
                let Some((root, restored_panes)) =
                    self.restore_serialized_pane_group(serialized_group, window, cx)
                else {
                    return false;
                };

                self.center = PaneGroup::with_root(root);
                let fallback_pane = self.center.first_pane();
                let active_pane = restored_panes
                    .iter()
                    .find(|pane| pane.active && self.pane_has_agent_item(&pane.pane, cx))
                    .or_else(|| {
                        restored_panes
                            .iter()
                            .find(|pane| self.pane_has_agent_item(&pane.pane, cx))
                    })
                    .map(|pane| pane.pane.clone())
                    .unwrap_or_else(|| fallback_pane.clone());
                self.active_pane = active_pane.clone();

                for restored in &restored_panes {
                    let Some(active_item) = restored.active_item.as_ref() else {
                        continue;
                    };
                    let Some(index) =
                        self.pane_item_index_for_session_key(&restored.pane, active_item, cx)
                    else {
                        continue;
                    };
                    restored.pane.update(cx, |pane, cx| {
                        pane.activate_item(index, false, false, window, cx);
                    });
                }

                if let Some(active_item) = restored_panes
                    .iter()
                    .find(|pane| pane.pane == active_pane)
                    .and_then(|pane| pane.active_item.as_ref())
                    .cloned()
                {
                    let _ = self.open_agent_tab(&active_item, false, window, cx);
                } else {
                    self.sync_active_agent_view_from_pane(false, window, cx);
                }

                true
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    fn agent_tab_display_title(&self, tab: &AgentSessionTab, cx: &App) -> SharedString {
        let base_title = if !tab.title.is_empty() && tab.title.as_ref() != DEFAULT_THREAD_TITLE {
            tab.title.clone()
        } else if let Some(key) = tab.key.as_ref() {
            format!(
                "{} ({})",
                self.agent_type_label(&tab.agent_type, cx),
                Self::session_suffix(&key.session_id),
            )
            .into()
        } else {
            self.agent_type_label(&tab.agent_type, cx)
        };

        base_title
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    fn session_suffix(session_id: &acp::SessionId) -> String {
        let value = session_id.0.as_ref();
        let suffix = value
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();

        if suffix.is_empty() {
            value.to_string()
        } else {
            suffix
        }
    }

    fn agent_tab_is_generating(tab: &AgentSessionTab, cx: &App) -> bool {
        tab.server_view
            .read(cx)
            .active_thread()
            .is_some_and(|thread_view| {
                thread_view.read(cx).thread.read(cx).status() == ThreadStatus::Generating
            })
    }

    fn refresh_agent_tab_state(
        &mut self,
        server_view: &Entity<ConnectionView>,
        cx: &mut Context<Self>,
    ) {
        let is_active_server_view = self
            .active_connection_view_for_current_surface(cx)
            .is_some_and(|active| active.entity_id() == server_view.entity_id());
        let selected_agent_type = self.selected_agent_type.clone();
        let mut active_tab_key = None;
        let mut active_agent_type = None;

        {
            let Some(tab) = self.agent_tab_for_server_view_id_mut(server_view.entity_id()) else {
                return;
            };

            if tab.key.is_none() {
                tab.key = Self::agent_tab_key_from_view(server_view, &tab.agent_type, cx);
            }
            tab.title = Self::agent_tab_title(server_view, cx);

            if is_active_server_view {
                active_tab_key = tab.key.clone();
                if selected_agent_type != tab.agent_type {
                    active_agent_type = Some(tab.agent_type.clone());
                }
            }
        }

        if is_active_server_view {
            self.active_agent_tab_key = active_tab_key;
            if let Some(agent_type) = active_agent_type {
                self.selected_agent_type = agent_type;
            }
        }

        if let Some(session_id) = server_view.read(cx).item_session_id(cx) {
            let agent = server_view.read(cx).connection_key().clone();
            register_agent_session_view(self.workspace_id, &agent, &session_id, server_view, cx);
        }
    }

    fn register_agent_tab(
        &mut self,
        server_view: Entity<ConnectionView>,
        agent_type: AgentType,
        initial_key: Option<AgentSessionKey>,
        cx: &App,
    ) {
        if let Some(tab) = self.agent_tab_for_server_view_id_mut(server_view.entity_id()) {
            tab.agent_type = agent_type;
            tab.key = initial_key
                .or_else(|| Self::agent_tab_key_from_view(&server_view, &tab.agent_type, cx));
            tab.title = Self::agent_tab_title(&server_view, cx);
            return;
        }

        self.open_agent_tabs.push(AgentSessionTab {
            key: initial_key
                .or_else(|| Self::agent_tab_key_from_view(&server_view, &agent_type, cx)),
            title: Self::agent_tab_title(&server_view, cx),
            agent_type,
            server_view,
        });
    }

    fn open_agent_tab(
        &mut self,
        key: &AgentSessionKey,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((pane, _item, index)) = self.find_agent_item_by_session_key(key, cx) else {
            return false;
        };

        self.selected_agent_type = key.agent_type.clone();
        self.active_agent_tab_key = Some(key.clone());
        self.activate_agent_item(&pane, index, focus, window, cx)
    }

    fn serialized_open_agent_tabs(&self, cx: &App) -> Vec<SerializedOpenAgentTab> {
        self.iter_agent_tabs()
            .filter(|tab| {
                self.has_panel_agent_item_for_server_view_id(tab.server_view.entity_id(), cx)
            })
            .filter_map(|tab| {
                let key = tab.key.clone().or_else(|| {
                    Self::agent_tab_key_from_view(&tab.server_view, &tab.agent_type, cx)
                })?;
                let title = tab
                    .title
                    .as_ref()
                    .ne(DEFAULT_THREAD_TITLE)
                    .then(|| tab.title.to_string());

                Some(SerializedOpenAgentTab {
                    session_id: key.session_id.0.to_string(),
                    agent_type: key.agent_type,
                    title,
                    cwd: Self::agent_tab_cwd(&tab.server_view, cx),
                })
            })
            .collect()
    }

    fn is_orphan_agent_tab(tab: &AgentSessionTab) -> bool {
        tab.key.is_none()
    }

    fn orphaned_agent_tab_connection_key(tab: &AgentSessionTab) -> Option<Agent> {
        Self::is_orphan_agent_tab(tab)
            .then(|| Self::agent_from_type(&tab.agent_type))
            .flatten()
    }

    fn has_other_open_tab_for_agent(
        &self,
        agent: &Agent,
        excluding_server_view_id: EntityId,
    ) -> bool {
        self.iter_agent_tabs().any(|tab| {
            tab.server_view.entity_id() != excluding_server_view_id
                && Self::agent_from_type(&tab.agent_type).as_ref() == Some(agent)
        })
    }

    fn should_invalidate_connection_on_tab_close(tab: &AgentSessionTab) -> bool {
        Self::is_orphan_agent_tab(tab)
    }

    fn invalidate_orphaned_tab_connection(
        &mut self,
        tab: &AgentSessionTab,
        cx: &mut Context<Self>,
    ) -> bool {
        if !Self::should_invalidate_connection_on_tab_close(tab) {
            return false;
        }

        Self::orphaned_agent_tab_connection_key(tab).is_some_and(|agent| {
            if self.has_other_open_tab_for_agent(&agent, tab.server_view.entity_id()) {
                return false;
            }

            self.connection_store
                .update(cx, |store, cx| store.invalidate_connection(&agent, cx))
        })
    }

    fn close_agent_tab_by_server_view_id(
        &mut self,
        server_view_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((pane, item, _)) = self.find_agent_item_by_server_view_id(server_view_id, cx)
        else {
            return;
        };

        let Some(index) = self.agent_tab_index_for_server_view_id(server_view_id) else {
            return;
        };

        let Some(tab) = self.agent_tab(index).cloned() else {
            return;
        };

        if Self::agent_tab_is_generating(&tab, cx) {
            Self::show_deferred_toast(
                &self.workspace,
                "Stop the thread before closing this tab",
                cx,
            );
            return;
        }

        let was_active_tab = self
            .active_connection_view_for_current_surface(cx)
            .is_some_and(|server_view| tab.server_view.entity_id() == server_view.entity_id())
            || self
                .active_agent_tab_key
                .as_ref()
                .zip(tab.key.as_ref())
                .is_some_and(|(active_key, tab_key)| active_key == tab_key);

        self.invalidate_orphaned_tab_connection(&tab, cx);
        pane.update(cx, |pane, cx| {
            pane.remove_item(item.entity_id(), false, true, window, cx);
        });
        self.open_agent_tabs.remove(index);
        self.sync_active_agent_view_from_pane(was_active_tab, window, cx);

        self.sync_agent_diff_workspace_threads(window, cx);
        self.serialize(cx);
        cx.emit(if was_active_tab {
            AgentPanelEvent::ActiveViewChanged
        } else {
            AgentPanelEvent::BackgroundThreadChanged
        });
        cx.notify();
    }

    fn serialize(&mut self, cx: &mut App) {
        let Some(workspace_id) = self.workspace_id else {
            return;
        };

        let width = self.width;
        let selected_agent_type = self.selected_agent_type.clone();
        let start_thread_in = Some(self.start_thread_in);
        let items = Some(SerializedAgentItems::WithSplits(
            self.serialize_pane_group(cx),
        ));
        let open_agent_tabs = self.serialized_open_agent_tabs(cx);
        let active_agent_tab = self
            .active_agent_tab_key_even_in_overlay(cx)
            .filter(|key| self.find_agent_item_by_session_key(key, cx).is_some())
            .map(|key| Self::serialized_key(&key));

        let last_active_thread = self
            .active_connection_view_for_current_surface(cx)
            .filter(|server_view| {
                self.has_panel_agent_item_for_server_view_id(server_view.entity_id(), cx)
            })
            .and_then(|server_view| {
                let agent_type = self.agent_type_for_server_view(&server_view, cx);
                let thread = server_view
                    .read(cx)
                    .active_thread()?
                    .read(cx)
                    .thread
                    .clone();
                let thread = thread.read(cx);
                let title = thread.title();

                Some(SerializedActiveThread {
                    session_id: thread.session_id().0.to_string(),
                    agent_type,
                    title: title
                        .filter(|title| title.as_ref() != DEFAULT_THREAD_TITLE)
                        .map(|title| title.to_string()),
                    cwd: None,
                })
            });

        self.pending_serialization = Some(cx.background_spawn(async move {
            save_serialized_panel(
                workspace_id,
                SerializedAgentPanel {
                    width,
                    selected_agent: Some(selected_agent_type),
                    items,
                    open_agent_tabs,
                    active_agent_tab,
                    last_active_thread,
                    start_thread_in,
                },
            )
            .await?;
            anyhow::Ok(())
        }));
    }

    async fn can_restore_serialized_session(
        workspace: &WeakEntity<Workspace>,
        agent_type: &AgentType,
        session_id: &acp::SessionId,
        cx: &mut AsyncWindowContext,
    ) -> bool {
        let workspace_id = workspace
            .read_with(cx, |workspace, _| workspace.database_id())
            .ok()
            .flatten();
        let live_session_registered = cx
            .update(|_window, cx| {
                let workspace_id = workspace_id?;
                let agent = Self::agent_from_type(agent_type)?;
                Some(
                    find_registered_agent_session_view(Some(workspace_id), &agent, session_id, cx)
                        .is_some(),
                )
            })
            .ok()
            .flatten()
            .unwrap_or(false);

        if live_session_registered {
            return true;
        }

        if agent_type.is_native() {
            let load_result = cx.update(|_window, cx| {
                let thread_store = ThreadStore::global(cx);
                thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx))
            });

            return match load_result {
                Ok(task) => task.await.ok().flatten().is_some(),
                Err(_) => false,
            };
        }

        let Some(agent) = Self::agent_from_type(agent_type) else {
            return false;
        };

        let Some(thread_store) = cx
            .update(|_window, cx| ThreadStore::try_global(cx))
            .ok()
            .flatten()
        else {
            return false;
        };

        let Ok((project, fs, agent_server_store)) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace.project().clone(),
                workspace.app_state().fs.clone(),
                workspace.project().read(cx).agent_server_store().clone(),
            )
        }) else {
            return false;
        };

        let server = agent.server(fs, thread_store);
        let connect_task = cx.update(|_window, cx| {
            server.connect(
                agent_servers::AgentServerDelegate::new(agent_server_store, None),
                project,
                cx,
            )
        });

        let Ok(connection) = (match connect_task {
            Ok(task) => task.await,
            Err(_) => return false,
        }) else {
            return false;
        };

        let Some(session_list) = cx
            .update(|_window, cx| connection.session_list(cx))
            .ok()
            .flatten()
        else {
            return false;
        };

        let mut cursor = None;
        loop {
            let request = acp_thread::AgentSessionListRequest {
                cursor: cursor.clone(),
                ..Default::default()
            };
            let list_task = cx.update(|_window, cx| session_list.list_sessions(request, cx));
            let Ok(response) = (match list_task {
                Ok(task) => task.await,
                Err(_) => return false,
            }) else {
                return false;
            };

            if response
                .sessions
                .iter()
                .any(|session| &session.session_id == session_id)
            {
                return true;
            }

            match response.next_cursor {
                Some(next_cursor) if cursor.as_ref() != Some(&next_cursor) => {
                    cursor = Some(next_cursor);
                }
                _ => return false,
            }
        }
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

            let (serialized_panel, global_last_used_agent_type) = cx
                .background_spawn(async move {
                    (
                        workspace_id
                            .and_then(read_serialized_panel)
                            .or_else(read_legacy_serialized_panel),
                        read_global_last_used_agent_type(),
                    )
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

            let mut restored_agent_tabs = Vec::new();
            let mut restored_active_agent_tab = None;
            let mut last_active_thread = None;
            let mut restored_items = None;

            if let Some(serialized_panel) = serialized_panel.as_ref() {
                let has_authoritative_panel_items = serialized_panel.items.is_some();

                if let Some(items) = serialized_panel.items.clone() {
                    let mut valid_keys = HashSet::default();
                    for tab in collect_serialized_tabs(&items) {
                        let session_id = acp::SessionId::new(tab.session_id.clone());
                        let should_restore = Self::can_restore_serialized_session(
                            &workspace,
                            &tab.agent_type,
                            &session_id,
                            cx,
                        )
                        .await;

                        if should_restore {
                            valid_keys.insert(SerializedAgentSessionKey {
                                session_id: tab.session_id.clone(),
                                agent_type: tab.agent_type.clone(),
                            });
                        } else {
                            log::warn!(
                                "serialized tab {} could not be restored, skipping restoration",
                                tab.session_id
                            );
                        }
                    }

                    let filtered_items = filter_serialized_items(&items, &valid_keys);
                    if serialized_items_has_tabs(&filtered_items) {
                        restored_items = Some(filtered_items);
                    }
                }

                if !has_authoritative_panel_items {
                    for tab in &serialized_panel.open_agent_tabs {
                        let session_id = acp::SessionId::new(tab.session_id.clone());
                        let should_restore = Self::can_restore_serialized_session(
                            &workspace,
                            &tab.agent_type,
                            &session_id,
                            cx,
                        )
                        .await;

                        if should_restore {
                            restored_agent_tabs.push(tab.clone());
                        } else {
                            log::warn!(
                                "serialized tab {} could not be restored, skipping restoration",
                                tab.session_id
                            );
                        }
                    }

                    restored_active_agent_tab =
                        serialized_panel.active_agent_tab.clone().filter(|active| {
                            restored_agent_tabs.iter().any(|tab| {
                                tab.session_id == active.session_id
                                    && tab.agent_type == active.agent_type
                            })
                        });

                    if restored_agent_tabs.is_empty() {
                        last_active_thread = if let Some(thread_info) =
                            serialized_panel.last_active_thread.clone()
                        {
                            let session_id = acp::SessionId::new(thread_info.session_id.clone());
                            if Self::can_restore_serialized_session(
                                &workspace,
                                &thread_info.agent_type,
                                &session_id,
                                cx,
                            )
                            .await
                            {
                                Some(thread_info)
                            } else {
                                log::warn!(
                                    "last active thread {} could not be restored, skipping restoration",
                                    thread_info.session_id
                                );
                                None
                            }
                        } else {
                            None
                        };
                    }
                }
            }

            let panel = workspace.update_in(cx, |workspace, window, cx| {
                let panel =
                    cx.new(|cx| Self::new(workspace, text_thread_store, prompt_store, window, cx));

                panel.update(cx, |panel, cx| {
                    let global_fallback = global_last_used_agent_type
                        .clone()
                        .filter(|agent_type| {
                            !panel.project.read(cx).is_via_collab() || agent_type.is_native()
                        });

                    if let Some(serialized_panel) = &serialized_panel {
                        panel.width = serialized_panel.width.map(|w| w.round());
                        if let Some(selected_agent) = serialized_panel.selected_agent.clone() {
                            panel.selected_agent_type = selected_agent;
                        } else if let Some(agent_type) = global_fallback.clone() {
                            panel.selected_agent_type = agent_type;
                        }
                        if let Some(start_thread_in) = serialized_panel.start_thread_in {
                            let is_worktree_flag_enabled =
                                cx.has_flag::<AgentV2FeatureFlag>();
                            let is_valid = match &start_thread_in {
                                StartThreadIn::LocalProject => true,
                                StartThreadIn::NewWorktree => {
                                    let project = panel.project.read(cx);
                                    is_worktree_flag_enabled && !project.is_via_collab()
                                }
                            };
                            if is_valid {
                                panel.start_thread_in = start_thread_in;
                            } else {
                                log::info!(
                                    "deserialized start_thread_in {:?} is no longer valid, falling back to LocalProject",
                                    start_thread_in,
                                );
                            }
                        }
                    } else if let Some(agent_type) = global_fallback {
                        panel.selected_agent_type = agent_type;
                    }
                    cx.notify();
                });

                if let Some(restored_items) = &restored_items {
                    panel.update(cx, |panel, cx| {
                        panel.restore_serialized_items(restored_items, window, cx);
                    });
                } else if !restored_agent_tabs.is_empty() {
                    let active_key = restored_active_agent_tab.clone();
                    let tabs_to_restore = restored_agent_tabs.clone();

                    panel.update(cx, |panel, cx| {
                        for tab in tabs_to_restore {
                            let session_id = acp::SessionId::new(tab.session_id.clone());
                            let agent_type = tab.agent_type.clone();
                            let Some(agent) = Self::agent_from_type(&agent_type) else {
                                continue;
                            };
                            panel.restore_panel_agent_thread(
                                agent,
                                session_id,
                                tab.cwd.clone(),
                                tab.title.clone().map(SharedString::from),
                                false,
                                window,
                                cx,
                            );
                        }

                        if let Some(active_key) = active_key {
                            panel.active_agent_tab_key = Some(AgentSessionKey {
                                session_id: acp::SessionId::new(active_key.session_id.clone()),
                                agent_type: active_key.agent_type.clone(),
                            });
                            panel.selected_agent_type = active_key.agent_type.clone();
                            let _ = panel.open_agent_tab(
                                &AgentSessionKey {
                                    session_id: acp::SessionId::new(active_key.session_id),
                                    agent_type: active_key.agent_type,
                                },
                                false,
                                window,
                                cx,
                            );
                        }
                    });
                } else if let Some(thread_info) = last_active_thread {
                    let agent_type = thread_info.agent_type.clone();
                    panel.update(cx, |panel, cx| {
                        panel.selected_agent_type = agent_type;
                        if let Some(agent) = Self::agent_from_type(&panel.selected_agent_type) {
                            panel.restore_panel_agent_thread(
                                agent,
                                thread_info.session_id.into(),
                                thread_info.cwd,
                                thread_info.title.map(SharedString::from),
                                false,
                                window,
                                cx,
                            );
                        }
                    });
                } else {
                    panel.update(cx, |panel, cx| {
                        panel.show_or_create_empty_draft(window, cx);
                    });
                }
                panel
            })?;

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
        let text_thread_history =
            cx.new(|cx| TextThreadHistory::new(text_thread_store.clone(), window, cx));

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
        let pane = new_agent_pane(workspace.clone(), project.clone(), false, window, cx);
        let center = PaneGroup::new(pane.clone());

        let weak_panel = cx.entity().downgrade();

        window.defer(cx, move |window, cx| {
            let panel = weak_panel.clone();
            let agent_navigation_menu =
                ContextMenu::build_persistent(window, cx, move |mut menu, window, cx| {
                    if let Some(panel) = panel.upgrade() {
                        if let Some(history) = panel
                            .update(cx, |panel, cx| panel.history_for_selected_agent(window, cx))
                        {
                            let view_all_label = match history {
                                History::AgentThreads { .. } => "View All",
                                History::TextThreads => "View All Text Threads",
                            };
                            menu = Self::populate_recently_updated_menu_section(
                                menu, panel, history, cx,
                            );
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

        let connection_store = cx.new(|cx| {
            let mut store = AgentConnectionStore::new(project.clone(), cx);
            // Register the native agent right away, so that it is available for
            // the inline assistant etc.
            store.request_connection(
                Agent::NativeAgent,
                Agent::NativeAgent.server(fs.clone(), thread_store.clone()),
                cx,
            );
            store
        });
        let project_subscription = cx.subscribe_in(
            &project,
            window,
            |this, _project, event, _window, cx| match event {
                project::Event::WorktreeAdded(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreeOrderChanged => {
                    this.update_thread_work_dirs(cx);
                }
                _ => {}
            },
        );
        let mut panel = Self {
            active_pane: pane,
            center,
            workspace_id,
            active_view,
            workspace,
            user_store,
            project: project.clone(),
            fs: fs.clone(),
            language_registry,
            text_thread_store,
            prompt_store,
            connection_store,
            configuration: None,
            configuration_subscription: None,
            focus_handle: cx.focus_handle(),
            context_server_registry,
            previous_view: None,
            open_agent_tabs: Vec::new(),
            active_agent_tab_key: None,
            new_thread_menu_handle: PopoverMenuHandle::default(),
            start_thread_in_menu_handle: PopoverMenuHandle::default(),
            agent_panel_menu_handle: PopoverMenuHandle::default(),
            agent_navigation_menu_handle: PopoverMenuHandle::default(),
            agent_navigation_menu: None,
            _extension_subscription: extension_subscription,
            width: None,
            height: None,
            zoomed: false,
            pending_serialization: None,
            onboarding,
            text_thread_history,
            thread_store,
            selected_agent_type: AgentType::default(),
            pending_workspace_agent_tab_opens: 0,
            start_thread_in: StartThreadIn::default(),
            worktree_creation_status: None,
            _project_subscription: Some(project_subscription),
            _thread_view_subscription: None,
            _active_thread_focus_subscription: None,
            _worktree_creation_task: None,
            show_trust_workspace_message: false,
            last_configuration_error_telemetry: None,
            on_boarding_upsell_dismissed: AtomicBool::new(OnboardingUpsell::dismissed()),
            _active_view_observation: None,
            sidebar: None,
        };

        // Initial sync of agent servers from extensions
        panel.sync_agent_servers_from_extensions(cx);

        cx.defer_in(window, move |this, window, cx| {
            this.sidebar = find_or_create_sidebar_for_window(window, cx);
            cx.notify();
        });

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

    pub(crate) fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let restoring_from_overlay = matches!(
            self.active_view,
            ActiveView::Configuration | ActiveView::History { .. }
        );
        if restoring_from_overlay {
            if let Some(previous_view) = self.previous_view.take() {
                self.set_active_view(previous_view, false, window, cx);
                cx.notify();
            }
        }
        let needs_deferred_refocus = restoring_from_overlay
            && !matches!(
                self.active_view,
                ActiveView::Configuration | ActiveView::History { .. }
            );

        match &self.active_view {
            ActiveView::AgentThread { server_view } => {
                if let Some(thread_view) = server_view.read(cx).active_thread() {
                    let composer_focus = thread_view.read(cx).message_editor.focus_handle(cx);
                    composer_focus.focus(window, cx);
                    window.defer(cx, move |window, cx| {
                        composer_focus.focus(window, cx);
                    });
                } else {
                    server_view.focus_handle(cx).focus(window, cx);
                }
                if needs_deferred_refocus {
                    cx.defer_in(window, |this, window, cx| {
                        let _ = this.focus_composer(window, cx);
                    });
                }
                true
            }
            ActiveView::TextThread {
                text_thread_editor, ..
            } => {
                text_thread_editor.focus_handle(cx).focus(window, cx);
                if needs_deferred_refocus {
                    cx.defer_in(window, |this, window, cx| {
                        let _ = this.focus_composer(window, cx);
                    });
                }
                true
            }
            ActiveView::Uninitialized | ActiveView::History { .. } | ActiveView::Configuration => {
                false
            }
        }
    }

    pub fn thread_store(&self) -> &Entity<ThreadStore> {
        &self.thread_store
    }

    pub fn connection_store(&self) -> &Entity<AgentConnectionStore> {
        &self.connection_store
    }

    pub fn open_thread(
        &mut self,
        session_id: acp::SessionId,
        cwd: Option<PathBuf>,
        title: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_agent_thread_in_workspace(
            Agent::NativeAgent,
            session_id,
            cwd,
            title,
            true,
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

    pub fn active_connection_view(&self, cx: &App) -> Option<Entity<ConnectionView>> {
        self.active_connection_view_for_current_surface(cx)
    }

    pub fn new_thread(&mut self, _action: &NewThread, window: &mut Window, cx: &mut Context<Self>) {
        self.new_agent_thread(self.effective_agent_type(cx), window, cx);
    }

    fn take_active_draft_initial_content(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AgentInitialContent> {
        self.active_thread_view(cx).and_then(|thread_view| {
            thread_view.update(cx, |thread_view, cx| {
                let draft_blocks = thread_view
                    .thread
                    .read(cx)
                    .draft_prompt()
                    .map(|draft| draft.to_vec())
                    .filter(|draft| !draft.is_empty());

                let draft_blocks = draft_blocks.or_else(|| {
                    let text = thread_view.message_editor.read(cx).text(cx);
                    if text.trim().is_empty() {
                        None
                    } else {
                        Some(vec![acp::ContentBlock::Text(acp::TextContent::new(text))])
                    }
                });

                draft_blocks.map(|blocks| AgentInitialContent::ContentBlock {
                    blocks,
                    auto_submit: false,
                })
            })
        })
    }

    fn new_native_agent_thread_from_summary(
        &mut self,
        action: &NewNativeAgentThreadFromSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session_id = action.from_session_id.clone();

        let Some(history) = self
            .connection_store
            .read(cx)
            .entry(&Agent::NativeAgent)
            .and_then(|e| e.read(cx).history().cloned())
        else {
            debug_panic!("Native agent is not registered");
            return;
        };

        cx.spawn_in(window, async move |this, cx| {
            this.update_in(cx, |this, window, cx| {
                let thread = history
                    .read(cx)
                    .session_for_id(&session_id)
                    .context("Session not found")?;

                this.external_thread(
                    Some(Agent::NativeAgent),
                    None,
                    None,
                    None,
                    Some(AgentInitialContent::ThreadSummary {
                        session_id: thread.session_id,
                        title: thread.title,
                    }),
                    true,
                    window,
                    cx,
                );
                anyhow::Ok(())
            })
        })
        .detach_and_log_err(cx);
    }

    fn new_text_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        telemetry::event!("Agent Thread Started", agent = "zed-text");

        let context = self
            .text_thread_store
            .update(cx, |context_store, cx| context_store.create(cx));
        let lsp_adapter_delegate = make_lsp_adapter_delegate(&self.project, cx)
            .log_err()
            .flatten();
        let (agent_icon_from_external_svg, agent_icon) = self.text_thread_tab_icon(cx);

        let text_thread_editor = cx.new(|cx| {
            let mut editor = TextThreadEditor::for_text_thread(
                context,
                self.fs.clone(),
                self.workspace.clone(),
                self.project.clone(),
                lsp_adapter_delegate,
                agent_icon,
                agent_icon_from_external_svg.clone(),
                window,
                cx,
            );
            editor.insert_default_prompt(window, cx);
            editor
        });

        if self.selected_agent_type != AgentType::TextThread {
            self.selected_agent_type = AgentType::TextThread;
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
        agent_choice: Option<crate::Agent>,
        resume_session_id: Option<acp::SessionId>,
        cwd: Option<PathBuf>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let project = self.project.clone();
        let fs = self.fs.clone();
        let thread_store = self.thread_store.clone();
        let agent = agent_choice.unwrap_or_else(|| {
            if self.project.read(cx).is_via_collab() {
                Agent::NativeAgent
            } else {
                Self::agent_from_type(&self.selected_agent_type).unwrap_or(Agent::NativeAgent)
            }
        });

        let server = agent.server(fs, thread_store);
        self.create_agent_thread(
            server,
            resume_session_id,
            cwd,
            title,
            initial_content,
            workspace,
            project,
            agent,
            focus,
            window,
            cx,
        );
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
        let Some(thread_view) = self.active_connection_view(cx) else {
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

    fn has_history_for_selected_agent(&self, cx: &App) -> bool {
        match self.effective_agent_type(cx) {
            AgentType::TextThread | AgentType::NativeAgent => true,
            AgentType::Custom { name } => {
                let agent = Agent::Custom { name };
                self.connection_store
                    .read(cx)
                    .entry(&agent)
                    .map_or(false, |entry| entry.read(cx).history().is_some())
            }
        }
    }

    fn history_for_selected_agent(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<History> {
        match self.effective_agent_type(cx) {
            AgentType::TextThread => Some(History::TextThreads),
            AgentType::NativeAgent => {
                let history =
                    cx.new(|cx| ThreadHistory::from_thread_store(self.thread_store.clone(), cx));
                history.update(cx, |history, cx| history.refresh_full_history(cx));

                Some(History::AgentThreads {
                    agent: Agent::NativeAgent,
                    view: self.create_thread_history_view(Agent::NativeAgent, history, window, cx),
                })
            }
            AgentType::Custom { name } => {
                let agent = Agent::Custom { name };
                let history = self
                    .connection_store
                    .read(cx)
                    .entry(&agent)?
                    .read(cx)
                    .history()?
                    .clone();
                Some(History::AgentThreads {
                    agent: agent.clone(),
                    view: self.create_thread_history_view(agent, history, window, cx),
                })
            }
        }
    }

    fn create_thread_history_view(
        &self,
        agent: Agent,
        history: Entity<ThreadHistory>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ThreadHistoryView> {
        let view = cx.new(|cx| ThreadHistoryView::new(agent.clone(), history.clone(), window, cx));
        cx.subscribe_in(
            &view,
            window,
            move |this, _, event, window, cx| match event {
                ThreadHistoryViewEvent::Open { agent, entry } => {
                    this.open_history_entry_in_workspace(agent.clone(), entry, true, window, cx);
                }
            },
        )
        .detach();
        view
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(history) = self.history_for_selected_agent(window, cx) else {
            return;
        };

        if let ActiveView::History {
            history: active_history,
        } = &self.active_view
        {
            if active_history == &history {
                if let Some(previous_view) = self.previous_view.take() {
                    self.set_active_view(previous_view, true, window, cx);
                }
                return;
            }
        }

        self.set_active_view(ActiveView::History { history }, true, window, cx);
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
        let (agent_icon_from_external_svg, agent_icon) = self.text_thread_tab_icon(cx);
        let editor = cx.new(|cx| {
            TextThreadEditor::for_text_thread(
                text_thread,
                self.fs.clone(),
                self.workspace.clone(),
                self.project.clone(),
                lsp_adapter_delegate,
                agent_icon,
                agent_icon_from_external_svg.clone(),
                window,
                cx,
            )
        });

        if self.selected_agent_type != AgentType::TextThread {
            self.selected_agent_type = AgentType::TextThread;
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
        if !self.has_history_for_selected_agent(cx) {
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
                self.connection_store.clone(),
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
            && let Some(thread_view) = self.active_connection_view(cx)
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

            this.update_in(cx, |this, window, cx| {
                this.open_thread(session_id, None, Some(title), window, cx);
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
                                speed: None,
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

    pub fn as_active_server_view(&self, cx: &App) -> Option<Entity<ConnectionView>> {
        self.active_connection_view_for_current_surface(cx)
    }

    pub fn as_active_thread_view(&self, cx: &App) -> Option<Entity<ThreadView>> {
        let server_view = self.active_connection_view_for_current_surface(cx)?;
        server_view.read(cx).active_thread().cloned()
    }

    pub fn active_agent_thread(&self, cx: &App) -> Option<Entity<AcpThread>> {
        self.active_connection_view_for_current_surface(cx)
            .and_then(|server_view| {
                server_view
                    .read(cx)
                    .active_thread()
                    .map(|thread_view| thread_view.read(cx).thread.clone())
            })
    }

    fn active_agent_thread_for_agent_diff(
        &self,
        cx: &App,
    ) -> Option<(AgentType, Entity<AcpThread>)> {
        let server_view = self.active_connection_view_for_current_surface(cx)?;
        let agent_type = self.agent_type_for_server_view(&server_view, cx);
        let thread = server_view
            .read(cx)
            .active_thread()
            .map(|thread_view| thread_view.read(cx).thread.clone())?;

        Some((agent_type, thread))
    }

    fn sync_agent_diff_workspace_threads(&self, window: &mut Window, cx: &mut App) {
        let threads = self
            .iter_agent_tabs()
            .filter_map(|tab| {
                tab.server_view.read(cx).active_thread().map(|thread_view| {
                    (tab.agent_type.clone(), thread_view.read(cx).thread.clone())
                })
            })
            .collect::<Vec<_>>();

        AgentDiff::sync_workspace_threads(
            &self.workspace,
            threads,
            self.active_agent_thread_for_agent_diff(cx),
            window,
            cx,
        );
    }

    pub fn is_background_thread(
        &self,
        session_id: &acp::SessionId,
        agent_type: &AgentType,
        cx: &App,
    ) -> bool {
        let active_key = self
            .active_connection_view_for_current_surface(cx)
            .and_then(|server_view| {
                let active_agent_type = self.agent_type_for_server_view(&server_view, cx);
                Self::agent_tab_key_from_view(&server_view, &active_agent_type, cx)
            });

        self.iter_agent_tabs().any(|tab| {
            let Some(key) = tab.key.as_ref() else {
                return false;
            };

            key.session_id == *session_id
                && key.agent_type == *agent_type
                && active_key.as_ref() != Some(key)
        })
    }

    pub fn parent_threads(&self, cx: &App) -> Vec<(AgentType, Entity<ThreadView>)> {
        self.iter_agent_tabs()
            .filter_map(|tab| {
                tab.server_view
                    .read(cx)
                    .parent_thread(cx)
                    .map(|thread_view| (tab.agent_type.clone(), thread_view))
            })
            .collect()
    }

    pub(crate) fn active_native_agent_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        self.active_connection_view_for_current_surface(cx)
            .and_then(|server_view| server_view.read(cx).as_native_thread(cx))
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
        let was_in_agent_history = matches!(
            self.active_view,
            ActiveView::History {
                history: History::AgentThreads { .. }
            }
        );
        let current_is_uninitialized = matches!(self.active_view, ActiveView::Uninitialized);
        let current_is_history = matches!(self.active_view, ActiveView::History { .. });
        let new_is_history = matches!(new_view, ActiveView::History { .. });

        let current_is_config = matches!(self.active_view, ActiveView::Configuration);
        let new_is_config = matches!(new_view, ActiveView::Configuration);

        let current_is_overlay = current_is_history || current_is_config;
        let new_is_overlay = new_is_history || new_is_config;

        if current_is_uninitialized || (current_is_overlay && !new_is_overlay) {
            self.active_view = new_view;
        } else if !current_is_overlay && new_is_overlay {
            self.previous_view = Some(std::mem::replace(&mut self.active_view, new_view));
        } else {
            let _ = std::mem::replace(&mut self.active_view, new_view);
        }

        if let ActiveView::AgentThread { server_view } = &self.active_view {
            let server_view = server_view.clone();
            self.refresh_agent_tab_state(&server_view, cx);
            self.sync_agent_diff_workspace_threads(window, cx);
        }

        // Keep the toolbar's selected agent in sync with the active thread's agent.
        if let ActiveView::AgentThread { server_view } = &self.active_view {
            let thread_agent = server_view.read(cx).connection_key().clone();
            if self.selected_agent != thread_agent {
                self.selected_agent = thread_agent;
                self.serialize(cx);
            }
        }

        // Subscribe to the active ThreadView's events (e.g. FirstSendRequested)
        // so the panel can intercept the first send for worktree creation.
        // Re-subscribe whenever the ConnectionView changes, since the inner
        // ThreadView may have been replaced (e.g. navigating between threads).
        self._active_view_observation = match &self.active_view {
            ActiveView::AgentThread { server_view } => {
                self._thread_view_subscription =
                    Self::subscribe_to_active_thread_view(server_view, window, cx);
                let focus_handle = server_view.focus_handle(cx);
                self._active_thread_focus_subscription =
                    Some(cx.on_focus_in(&focus_handle, window, |_this, _window, cx| {
                        cx.emit(AgentPanelEvent::ThreadFocused);
                        cx.notify();
                    }));
                Some(
                    cx.observe_in(server_view, window, |this, server_view, window, cx| {
                        this._thread_view_subscription =
                            Self::subscribe_to_active_thread_view(&server_view, window, cx);
                        this.sync_agent_diff_workspace_threads(window, cx);
                        cx.emit(AgentPanelEvent::ActiveViewChanged);
                        this.serialize(cx);
                        cx.notify();
                    }),
                )
            }
            _ => {
                self._thread_view_subscription = None;
                self._active_thread_focus_subscription = None;
                None
            }
        };

        if let ActiveView::History { history } = &self.active_view {
            if !was_in_agent_history && let History::AgentThreads { view, .. } = history {
                view.update(cx, |view, cx| {
                    view.history()
                        .update(cx, |history, cx| history.refresh_full_history(cx))
                });
            }
        }

        if focus {
            self.focus_handle(cx).focus(window, cx);
        }
        self.serialize(cx);
        cx.emit(AgentPanelEvent::ActiveViewChanged);
    }

    fn populate_recently_updated_menu_section(
        mut menu: ContextMenu,
        panel: Entity<Self>,
        history: History,
        cx: &mut Context<ContextMenu>,
    ) -> ContextMenu {
        match history {
            History::AgentThreads { agent, view } => {
                let entries = view
                    .read(cx)
                    .history()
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
                        let agent = agent.clone();
                        let entry = entry.clone();
                        move |window, cx| {
                            let entry = entry.clone();
                            let agent = agent.clone();
                            panel
                                .update(cx, move |this, cx| {
                                    this.open_history_entry_in_workspace(
                                        agent.clone(),
                                        &entry,
                                        true,
                                        window,
                                        cx,
                                    );
                                })
                                .ok();
                        }
                    });
                }
            }
            History::TextThreads => {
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

    fn subscribe_to_active_thread_view(
        server_view: &Entity<ConnectionView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        server_view.read(cx).active_thread().cloned().map(|tv| {
            cx.subscribe_in(
                &tv,
                window,
                |this, view, event: &AcpThreadViewEvent, window, cx| match event {
                    AcpThreadViewEvent::FirstSendRequested { content } => {
                        this.handle_first_send_requested(view.clone(), content.clone(), window, cx);
                    }
                },
            )
        })
    }

    pub fn start_thread_in(&self) -> &StartThreadIn {
        &self.start_thread_in
    }

    fn set_start_thread_in(&mut self, action: &StartThreadIn, cx: &mut Context<Self>) {
        if matches!(action, StartThreadIn::NewWorktree) && !cx.has_flag::<AgentV2FeatureFlag>() {
            return;
        }

        let new_target = match *action {
            StartThreadIn::LocalProject => StartThreadIn::LocalProject,
            StartThreadIn::NewWorktree => {
                if !self.project_has_git_repository(cx) {
                    log::error!(
                        "set_start_thread_in: cannot use NewWorktree without a git repository"
                    );
                    return;
                }
                if self.project.read(cx).is_via_collab() {
                    log::error!("set_start_thread_in: cannot use NewWorktree in a collab project");
                    return;
                }
                StartThreadIn::NewWorktree
            }
        };
        self.start_thread_in = new_target;
        self.serialize(cx);
        cx.notify();
    }

    fn cycle_start_thread_in(&mut self, cx: &mut Context<Self>) {
        let next = match self.start_thread_in {
            StartThreadIn::LocalProject => StartThreadIn::NewWorktree,
            StartThreadIn::NewWorktree => StartThreadIn::LocalProject,
        };
        self.set_start_thread_in(&next, cx);
    }

    fn reset_start_thread_in_to_default(&mut self, cx: &mut Context<Self>) {
        use settings::{NewThreadLocation, Settings};
        let default = AgentSettings::get_global(cx).new_thread_location;
        let start_thread_in = match default {
            NewThreadLocation::LocalProject => StartThreadIn::LocalProject,
            NewThreadLocation::NewWorktree => StartThreadIn::NewWorktree,
        };
        if self.start_thread_in != start_thread_in {
            self.start_thread_in = start_thread_in;
            self.serialize(cx);
            cx.notify();
        }
    }

    fn agent_from_type(agent_type: &AgentType) -> Option<Agent> {
        match agent_type {
            AgentType::NativeAgent => Some(Agent::NativeAgent),
            AgentType::Custom { name } => Some(Agent::Custom { name: name.clone() }),
            AgentType::TextThread => None,
        }
    }

    pub(crate) fn open_history_entry_in_workspace(
        &mut self,
        agent: Agent,
        entry: &AgentSessionInfo,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_agent_thread_in_workspace(
            agent,
            entry.session_id.clone(),
            entry.cwd.clone(),
            entry.title.clone(),
            focus,
            window,
            cx,
        );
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

    pub fn new_agent_thread_with_external_source_prompt(
        &mut self,
        external_source_prompt: Option<ExternalSourcePrompt>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_workspace_open_for_next_agent_thread();
        self.external_thread(
            None,
            None,
            None,
            None,
            external_source_prompt.map(AgentInitialContent::from),
            true,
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
        self.reset_start_thread_in_to_default(cx);
        self.new_agent_thread_inner(agent, true, window, cx);
    }

    fn new_agent_thread_inner(
        &mut self,
        agent: AgentType,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial_content = self.take_active_draft_initial_content(cx);
        match agent {
            AgentType::TextThread => {
                window.dispatch_action(NewTextThread.boxed_clone(), cx);
            }
            AgentType::NativeAgent => self.external_thread(
                Some(crate::Agent::NativeAgent),
                None,
                None,
                None,
                initial_content,
                focus,
                window,
                cx,
            ),
            AgentType::Custom { name } => self.external_thread(
                Some(crate::Agent::Custom { name }),
                None,
                None,
                None,
                initial_content,
                focus,
                window,
                cx,
            ),
        }
    }

    /// Canonical interactive reopen path for ACP sessions.
    /// Historical/recent/sidebar/mention reopen should all come through here so an existing
    /// session is reused and focused as a workspace item instead of being re-hosted in the panel.
    pub(crate) fn load_agent_thread_in_workspace(
        &mut self,
        agent: Agent,
        session_id: acp::SessionId,
        cwd: Option<PathBuf>,
        title: Option<SharedString>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let agent_type = AgentType::from(agent.clone());
        let key = AgentSessionKey {
            session_id: session_id.clone(),
            agent_type: agent_type.clone(),
        };

        if let Some(server_view) =
            find_registered_agent_session_view(self.workspace_id, &agent, &session_id, cx)
        {
            self.register_agent_tab(
                server_view.clone(),
                agent_type.clone(),
                Some(key.clone()),
                cx,
            );
            self.selected_agent_type = agent_type;
            self.active_agent_tab_key = Some(key);
            self.open_or_focus_workspace_agent_thread_for_view(server_view, focus, window, cx);
            return;
        }

        self.request_workspace_open_for_next_agent_thread();
        self.external_thread(
            Some(agent),
            Some(session_id),
            cwd,
            title,
            None,
            focus,
            window,
            cx,
        );
    }

    fn restore_panel_agent_thread(
        &mut self,
        agent: Agent,
        session_id: acp::SessionId,
        cwd: Option<PathBuf>,
        title: Option<SharedString>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Restore is the only remaining code path that intentionally rehydrates panel-local ACP
        // items. Interactive reopen paths should use `load_agent_thread_in_workspace`.
        let agent_type = AgentType::from(agent.clone());
        let key = AgentSessionKey {
            session_id: session_id.clone(),
            agent_type: agent_type.clone(),
        };
        if self.open_agent_tab(&key, focus, window, cx) {
            return;
        }

        if let Some(server_view) =
            find_registered_agent_session_view(self.workspace_id, &agent, &session_id, cx)
        {
            self.register_agent_tab(server_view.clone(), agent_type, Some(key.clone()), cx);

            if self
                .find_agent_item_by_server_view_id(server_view.entity_id(), cx)
                .is_some()
            {
                let _ = self.open_agent_tab(&key, focus, window, cx);
                return;
            }

            let item = cx.new(|cx| AgentThreadItem::new(server_view, cx));
            self.insert_agent_item_in_active_pane(item, focus, window, cx);
            return;
        }

        self.external_thread(
            Some(agent),
            Some(session_id),
            cwd,
            title,
            None,
            focus,
            window,
            cx,
        );
    }

    pub(crate) fn create_agent_thread(
        &mut self,
        server: Rc<dyn AgentServer>,
        resume_session_id: Option<acp::SessionId>,
        cwd: Option<PathBuf>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        ext_agent: Agent,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected_agent = AgentType::from(ext_agent.clone());
        if self.selected_agent_type != selected_agent {
            self.selected_agent_type = selected_agent.clone();
            self.serialize(cx);
        }
        cx.background_spawn({
            let agent_type = selected_agent.clone();
            async move {
                write_global_last_used_agent_type(agent_type).await;
            }
        })
        .detach();
        let thread_store = server
            .clone()
            .downcast::<agent::NativeAgentServer>()
            .is_some()
            .then(|| self.thread_store.clone());
        let active_tab_key = resume_session_id.clone().map(|session_id| AgentSessionKey {
            session_id,
            agent_type: selected_agent.clone(),
        });

        let connection_store = self.connection_store.clone();
        let connection_key = ext_agent.clone();

        let server_view = cx.new(|cx| {
            crate::ConnectionView::new(
                server,
                connection_store,
                connection_key,
                resume_session_id.clone(),
                cwd,
                title,
                initial_content,
                workspace.clone(),
                project,
                thread_store,
                self.prompt_store.clone(),
                window,
                cx,
            )
        });

        if let Some(session_id) = resume_session_id.as_ref() {
            register_agent_session_view(
                self.workspace_id,
                &ext_agent,
                session_id,
                &server_view,
                cx,
            );
        }

        self.register_agent_tab(
            server_view.clone(),
            selected_agent.clone(),
            active_tab_key.clone(),
            cx,
        );
        self.active_agent_tab_key = active_tab_key;
        let item = cx.new(|cx| AgentThreadItem::new(server_view.clone(), cx));
        self.insert_agent_item_in_active_pane(item, focus, window, cx);
        self.open_pending_workspace_agent_thread(window, cx);

        cx.observe_in(&server_view, window, |this, server_view, window, cx| {
            // Auto-close tabs that failed before establishing a session (orphaned tabs).
            // Unsupported errors are kept alive because they show an actionable upgrade prompt.
            if server_view.read(cx).is_permanent_load_error() {
                if let Some(tab) = this.agent_tab_for_server_view_id(server_view.entity_id()) {
                    if Self::orphaned_agent_tab_connection_key(tab).is_some() {
                        let server_view_id = server_view.entity_id();
                        this.close_agent_tab_by_server_view_id(server_view_id, window, cx);
                        return;
                    }
                }
            }

            this.refresh_agent_tab_state(&server_view, cx);
            this.sync_agent_diff_workspace_threads(window, cx);
            let is_active = this
                .active_connection_view_from_pane(cx)
                .is_some_and(|active| active.entity_id() == server_view.entity_id());
            cx.emit(if is_active {
                AgentPanelEvent::ActiveViewChanged
            } else {
                AgentPanelEvent::BackgroundThreadChanged
            });
            this.serialize(cx);
            cx.notify();
        })
        .detach();
    }

    fn active_thread_has_messages(&self, cx: &App) -> bool {
        self.active_agent_thread(cx)
            .is_some_and(|thread| !thread.read(cx).entries().is_empty())
    }

    fn update_thread_work_dirs(&mut self, cx: &mut Context<Self>) {
        let new_work_dirs = self.project.read(cx).default_path_list(cx);

        for server_view in self.connection_views_for_work_dir_updates(cx) {
            server_view.update(cx, |server_view, cx| {
                server_view.set_work_dirs(new_work_dirs.clone(), cx);
            });
        }
    }

    fn handle_first_send_requested(
        &mut self,
        thread_view: Entity<ThreadView>,
        content: Vec<acp::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.start_thread_in == StartThreadIn::NewWorktree {
            self.handle_worktree_creation_requested(content, window, cx);
        } else {
            cx.defer_in(window, move |_this, window, cx| {
                thread_view.update(cx, |thread_view, cx| {
                    let editor = thread_view.message_editor.clone();
                    thread_view.send_impl(editor, window, cx);
                });
            });
        }
    }

    // TODO: The mapping from workspace root paths to git repositories needs a
    // unified approach across the codebase: this method, `sidebar::is_root_repo`,
    // thread persistence (which PathList is saved to the database), and thread
    // querying (which PathList is used to read threads back). All of these need
    // to agree on how repos are resolved for a given workspace, especially in
    // multi-root and nested-repo configurations.
    /// Partitions the project's visible worktrees into git-backed repositories
    /// and plain (non-git) paths. Git repos will have worktrees created for
    /// them; non-git paths are carried over to the new workspace as-is.
    ///
    /// When multiple worktrees map to the same repository, the most specific
    /// match wins (deepest work directory path), with a deterministic
    /// tie-break on entity id. Each repository appears at most once.
    fn classify_worktrees(
        &self,
        cx: &App,
    ) -> (Vec<Entity<project::git_store::Repository>>, Vec<PathBuf>) {
        let project = &self.project;
        let repositories = project.read(cx).repositories(cx).clone();
        let mut git_repos: Vec<Entity<project::git_store::Repository>> = Vec::new();
        let mut non_git_paths: Vec<PathBuf> = Vec::new();
        let mut seen_repo_ids = std::collections::HashSet::new();

        for worktree in project.read(cx).visible_worktrees(cx) {
            let wt_path = worktree.read(cx).abs_path();

            let matching_repo = repositories
                .iter()
                .filter_map(|(id, repo)| {
                    let work_dir = repo.read(cx).work_directory_abs_path.clone();
                    if wt_path.starts_with(work_dir.as_ref()) {
                        Some((*id, repo.clone(), work_dir.as_ref().components().count()))
                    } else {
                        None
                    }
                })
                .max_by(
                    |(left_id, _left_repo, left_depth), (right_id, _right_repo, right_depth)| {
                        left_depth
                            .cmp(right_depth)
                            .then_with(|| left_id.cmp(right_id))
                    },
                );

            if let Some((id, repo, _)) = matching_repo {
                if seen_repo_ids.insert(id) {
                    git_repos.push(repo);
                }
            } else {
                non_git_paths.push(wt_path.to_path_buf());
            }
        }

        (git_repos, non_git_paths)
    }

    /// Kicks off an async git-worktree creation for each repository. Returns:
    ///
    /// - `creation_infos`: a vec of `(repo, new_path, receiver)` tuples—the
    ///   receiver resolves once the git worktree command finishes.
    /// - `path_remapping`: `(old_work_dir, new_worktree_path)` pairs used
    ///   later to remap open editor tabs into the new workspace.
    fn start_worktree_creations(
        git_repos: &[Entity<project::git_store::Repository>],
        branch_name: &str,
        worktree_directory_setting: &str,
        cx: &mut Context<Self>,
    ) -> Result<(
        Vec<(
            Entity<project::git_store::Repository>,
            PathBuf,
            futures::channel::oneshot::Receiver<Result<()>>,
        )>,
        Vec<(PathBuf, PathBuf)>,
    )> {
        let mut creation_infos = Vec::new();
        let mut path_remapping = Vec::new();

        for repo in git_repos {
            let (work_dir, new_path, receiver) = repo.update(cx, |repo, _cx| {
                let original_repo = repo.original_repo_abs_path.clone();
                let directory =
                    validate_worktree_directory(&original_repo, worktree_directory_setting)?;
                let new_path = directory.join(branch_name);
                let receiver = repo.create_worktree(branch_name.to_string(), directory, None);
                let work_dir = repo.work_directory_abs_path.clone();
                anyhow::Ok((work_dir, new_path, receiver))
            })?;
            path_remapping.push((work_dir.to_path_buf(), new_path.clone()));
            creation_infos.push((repo.clone(), new_path, receiver));
        }

        Ok((creation_infos, path_remapping))
    }

    /// Waits for every in-flight worktree creation to complete. If any
    /// creation fails, all successfully-created worktrees are rolled back
    /// (removed) so the project isn't left in a half-migrated state.
    async fn await_and_rollback_on_failure(
        creation_infos: Vec<(
            Entity<project::git_store::Repository>,
            PathBuf,
            futures::channel::oneshot::Receiver<Result<()>>,
        )>,
        fs: Arc<dyn Fs>,
        cx: &mut AsyncWindowContext,
    ) -> Result<Vec<PathBuf>> {
        let mut created_paths: Vec<PathBuf> = Vec::new();
        let mut repos_and_paths: Vec<(Entity<project::git_store::Repository>, PathBuf)> =
            Vec::new();
        let mut first_error: Option<anyhow::Error> = None;

        for (repo, new_path, receiver) in creation_infos {
            repos_and_paths.push((repo.clone(), new_path.clone()));
            match receiver.await {
                Ok(Ok(())) => {
                    created_paths.push(new_path);
                }
                Ok(Err(err)) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
                Err(_canceled) => {
                    if first_error.is_none() {
                        first_error = Some(anyhow!("Worktree creation was canceled"));
                    }
                }
            }
        }

        let Some(err) = first_error else {
            return Ok(created_paths);
        };

        // Rollback all attempted worktrees (both successful and failed)
        let mut rollback_futures = Vec::new();
        for (rollback_repo, rollback_path) in &repos_and_paths {
            let receiver = cx
                .update(|_, cx| {
                    rollback_repo.update(cx, |repo, _cx| {
                        repo.remove_worktree(rollback_path.clone(), true)
                    })
                })
                .ok();

            rollback_futures.push((rollback_path.clone(), receiver));
        }

        let mut rollback_failures: Vec<String> = Vec::new();
        for (path, receiver_opt) in rollback_futures {
            let mut git_remove_failed = false;

            if let Some(receiver) = receiver_opt {
                match receiver.await {
                    Ok(Ok(())) => {}
                    Ok(Err(rollback_err)) => {
                        log::error!(
                            "git worktree remove failed for {}: {rollback_err}",
                            path.display()
                        );
                        git_remove_failed = true;
                    }
                    Err(canceled) => {
                        log::error!(
                            "git worktree remove failed for {}: {canceled}",
                            path.display()
                        );
                        git_remove_failed = true;
                    }
                }
            } else {
                log::error!(
                    "failed to dispatch git worktree remove for {}",
                    path.display()
                );
                git_remove_failed = true;
            }

            // `git worktree remove` normally removes this directory, but since
            // `git worktree remove` failed (or wasn't dispatched), manually rm the directory.
            if git_remove_failed {
                if let Err(fs_err) = fs
                    .remove_dir(
                        &path,
                        fs::RemoveOptions {
                            recursive: true,
                            ignore_if_not_exists: true,
                        },
                    )
                    .await
                {
                    let msg = format!("{}: failed to remove directory: {fs_err}", path.display());
                    log::error!("{}", msg);
                    rollback_failures.push(msg);
                }
            }
        }
        let mut error_message = format!("Failed to create worktree: {err}");
        if !rollback_failures.is_empty() {
            error_message.push_str("\n\nFailed to clean up: ");
            error_message.push_str(&rollback_failures.join(", "));
        }
        Err(anyhow!(error_message))
    }

    fn set_worktree_creation_error(
        &mut self,
        message: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.worktree_creation_status = Some(WorktreeCreationStatus::Error(message));
        if matches!(self.active_view, ActiveView::Uninitialized) {
            let selected_agent_type = self.selected_agent_type.clone();
            self.new_agent_thread(selected_agent_type, window, cx);
        }
        cx.notify();
    }

    fn handle_worktree_creation_requested(
        &mut self,
        content: Vec<acp::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.worktree_creation_status,
            Some(WorktreeCreationStatus::Creating)
        ) {
            return;
        }

        self.worktree_creation_status = Some(WorktreeCreationStatus::Creating);
        cx.notify();

        let (git_repos, non_git_paths) = self.classify_worktrees(cx);

        if git_repos.is_empty() {
            self.set_worktree_creation_error(
                "No git repositories found in the project".into(),
                window,
                cx,
            );
            return;
        }

        // Kick off branch listing as early as possible so it can run
        // concurrently with the remaining synchronous setup work.
        let branch_receivers: Vec<_> = git_repos
            .iter()
            .map(|repo| repo.update(cx, |repo, _cx| repo.branches()))
            .collect();

        let worktree_directory_setting = ProjectSettings::get_global(cx)
            .git
            .worktree_directory
            .clone();

        let (dock_structure, open_file_paths) = self
            .workspace
            .upgrade()
            .map(|workspace| {
                let dock_structure = workspace.read(cx).capture_dock_state(window, cx);
                let open_file_paths = workspace.read(cx).open_item_abs_paths(cx);
                (dock_structure, open_file_paths)
            })
            .unwrap_or_default();

        let workspace = self.workspace.clone();
        let window_handle = window
            .window_handle()
            .downcast::<workspace::MultiWorkspace>();

        let task = cx.spawn_in(window, async move |this, cx| {
            // Await the branch listings we kicked off earlier.
            let mut existing_branches = Vec::new();
            for result in futures::future::join_all(branch_receivers).await {
                match result {
                    Ok(Ok(branches)) => {
                        for branch in branches {
                            existing_branches.push(branch.name().to_string());
                        }
                    }
                    Ok(Err(err)) => {
                        Err::<(), _>(err).log_err();
                    }
                    Err(_) => {}
                }
            }

            let existing_branch_refs: Vec<&str> =
                existing_branches.iter().map(|s| s.as_str()).collect();
            let mut rng = rand::rng();
            let branch_name =
                match crate::branch_names::generate_branch_name(&existing_branch_refs, &mut rng) {
                    Some(name) => name,
                    None => {
                        this.update_in(cx, |this, window, cx| {
                            this.set_worktree_creation_error(
                                "Failed to generate a branch name: all typewriter names are taken"
                                    .into(),
                                window,
                                cx,
                            );
                        })?;
                        return anyhow::Ok(());
                    }
                };

            let (creation_infos, path_remapping) = match this.update_in(cx, |_this, _window, cx| {
                Self::start_worktree_creations(
                    &git_repos,
                    &branch_name,
                    &worktree_directory_setting,
                    cx,
                )
            }) {
                Ok(Ok(result)) => result,
                Ok(Err(err)) | Err(err) => {
                    this.update_in(cx, |this, window, cx| {
                        this.set_worktree_creation_error(
                            format!("Failed to validate worktree directory: {err}").into(),
                            window,
                            cx,
                        );
                    })
                    .log_err();
                    return anyhow::Ok(());
                }
            };

            let fs = cx.update(|_, cx| <dyn Fs>::global(cx))?;

            let created_paths = match Self::await_and_rollback_on_failure(creation_infos, fs, cx)
                .await
            {
                Ok(paths) => paths,
                Err(err) => {
                    this.update_in(cx, |this, window, cx| {
                        this.set_worktree_creation_error(format!("{err}").into(), window, cx);
                    })?;
                    return anyhow::Ok(());
                }
            };

            let mut all_paths = created_paths;
            let has_non_git = !non_git_paths.is_empty();
            all_paths.extend(non_git_paths.iter().cloned());

            let app_state = match workspace.upgrade() {
                Some(workspace) => cx.update(|_, cx| workspace.read(cx).app_state().clone())?,
                None => {
                    this.update_in(cx, |this, window, cx| {
                        this.set_worktree_creation_error(
                            "Workspace no longer available".into(),
                            window,
                            cx,
                        );
                    })?;
                    return anyhow::Ok(());
                }
            };

            let this_for_error = this.clone();
            if let Err(err) = Self::setup_new_workspace(
                this,
                all_paths,
                app_state,
                window_handle,
                dock_structure,
                open_file_paths,
                path_remapping,
                non_git_paths,
                has_non_git,
                content,
                cx,
            )
            .await
            {
                this_for_error
                    .update_in(cx, |this, window, cx| {
                        this.set_worktree_creation_error(
                            format!("Failed to set up workspace: {err}").into(),
                            window,
                            cx,
                        );
                    })
                    .log_err();
            }
            anyhow::Ok(())
        });

        self._worktree_creation_task = Some(cx.background_spawn(async move {
            task.await.log_err();
        }));
    }

    async fn setup_new_workspace(
        this: WeakEntity<Self>,
        all_paths: Vec<PathBuf>,
        app_state: Arc<workspace::AppState>,
        window_handle: Option<gpui::WindowHandle<workspace::MultiWorkspace>>,
        dock_structure: workspace::DockStructure,
        open_file_paths: Vec<PathBuf>,
        path_remapping: Vec<(PathBuf, PathBuf)>,
        non_git_paths: Vec<PathBuf>,
        has_non_git: bool,
        content: Vec<acp::ContentBlock>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let init: Option<
            Box<dyn FnOnce(&mut Workspace, &mut Window, &mut gpui::Context<Workspace>) + Send>,
        > = Some(Box::new(move |workspace, window, cx| {
            workspace.set_dock_structure(dock_structure, window, cx);
        }));

        let OpenResult {
            window: new_window_handle,
            workspace: new_workspace,
            ..
        } = cx
            .update(|_window, cx| {
                Workspace::new_local(all_paths, app_state, window_handle, None, init, false, cx)
            })?
            .await?;

        let panels_task = new_workspace.update(cx, |workspace, _cx| workspace.take_panels_task());
        if let Some(task) = panels_task {
            task.await.log_err();
        }

        new_workspace
            .update(cx, |workspace, cx| {
                workspace.project().read(cx).wait_for_initial_scan(cx)
            })
            .await;

        new_workspace
            .update(cx, |workspace, cx| {
                let repos = workspace
                    .project()
                    .read(cx)
                    .repositories(cx)
                    .values()
                    .cloned()
                    .collect::<Vec<_>>();

                let tasks = repos
                    .into_iter()
                    .map(|repo| repo.update(cx, |repo, _| repo.barrier()));
                futures::future::join_all(tasks)
            })
            .await;

        let initial_content = AgentInitialContent::ContentBlock {
            blocks: content,
            auto_submit: true,
        };

        new_window_handle.update(cx, |_multi_workspace, window, cx| {
            new_workspace.update(cx, |workspace, cx| {
                if has_non_git {
                    let toast_id = workspace::notifications::NotificationId::unique::<AgentPanel>();
                    workspace.show_toast(
                        workspace::Toast::new(
                            toast_id,
                            "Some project folders are not git repositories. \
                             They were included as-is without creating a worktree.",
                        ),
                        cx,
                    );
                }

                let remapped_paths: Vec<PathBuf> = open_file_paths
                    .iter()
                    .filter_map(|original_path| {
                        let best_match = path_remapping
                            .iter()
                            .filter_map(|(old_root, new_root)| {
                                original_path.strip_prefix(old_root).ok().map(|relative| {
                                    (old_root.components().count(), new_root.join(relative))
                                })
                            })
                            .max_by_key(|(depth, _)| *depth);

                        if let Some((_, remapped_path)) = best_match {
                            return Some(remapped_path);
                        }

                        for non_git in &non_git_paths {
                            if original_path.starts_with(non_git) {
                                return Some(original_path.clone());
                            }
                        }
                        None
                    })
                    .collect();

                if !remapped_paths.is_empty() {
                    workspace
                        .open_paths(
                            remapped_paths,
                            workspace::OpenOptions::default(),
                            None,
                            window,
                            cx,
                        )
                        .detach();
                }

                workspace.focus_panel::<AgentPanel>(window, cx);
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.external_thread(
                            None,
                            None,
                            None,
                            None,
                            Some(initial_content),
                            true,
                            window,
                            cx,
                        );
                    });
                }
            });
        })?;

        new_window_handle.update(cx, |multi_workspace, window, cx| {
            multi_workspace.activate(new_workspace.clone(), window, cx);

            new_workspace.update(cx, |workspace, cx| {
                workspace.run_create_worktree_tasks(window, cx);
            })
        })?;

        this.update_in(cx, |this, window, cx| {
            this.worktree_creation_status = None;

            if let Some(thread_view) = this.as_active_thread_view(cx) {
                thread_view.update(cx, |thread_view, cx| {
                    thread_view
                        .message_editor
                        .update(cx, |editor, cx| editor.clear(window, cx));
                });
            }

            cx.notify();
        })?;

        anyhow::Ok(())
    }
}

impl Focusable for AgentPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.active_view {
            ActiveView::Uninitialized => self.focus_handle.clone(),
            ActiveView::AgentThread { server_view, .. } => server_view.focus_handle(cx),
            ActiveView::History { history: kind } => match kind {
                History::AgentThreads { view, .. } => view.read(cx).focus_handle(cx),
                History::TextThreads => self.text_thread_history.focus_handle(cx),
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
    ThreadFocused,
    BackgroundThreadChanged,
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

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => Some(MIN_PANEL_WIDTH),
            DockPosition::Bottom => None,
        }
    }

    fn supports_flexible_size(&self) -> bool {
        true
    }

    fn has_flexible_size(&self, _window: &Window, cx: &App) -> bool {
        AgentSettings::get_global(cx).flexible
    }

    fn set_flexible_size(&mut self, flexible: bool, _window: &mut Window, cx: &mut Context<Self>) {
        settings::update_settings_file(self.fs.clone(), cx, move |settings, _| {
            settings
                .agent
                .get_or_insert_default()
                .set_flexible_size(flexible);
        });
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        let _ = (active, window, cx);
    }

    fn remote_id() -> Option<proto::PanelId> {
        Some(proto::PanelId::AssistantPanel)
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        (self.enabled(cx) && AgentSettings::get_global(cx).button).then_some(IconName::ZedAssistant)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Open Agent Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(OpenAgentPanel)
    }

    fn button_context_menu_actions(
        &self,
        _window: &Window,
        _cx: &App,
    ) -> Vec<workspace::PanelButtonContextMenuAction> {
        vec![workspace::PanelButtonContextMenuAction::new(
            "Open Agent Panel",
            OpenAgentPanel.boxed_clone(),
        )]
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
        for pane in self.center.panes() {
            pane.update(cx, |pane, cx| {
                pane.set_zoomed(zoomed, cx);
            });
        }
        cx.notify();
    }

    fn pane(&self) -> Option<Entity<Pane>> {
        Some(self.active_pane.clone())
    }
}

fn new_agent_pane(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    zoomed: bool,
    window: &mut Window,
    cx: &mut Context<AgentPanel>,
) -> Entity<Pane> {
    let agent_panel = cx.entity();
    let panel_focus_handle = cx.focus_handle();
    let pane = cx.new(|cx| {
        let mut pane = Pane::new(
            workspace.clone(),
            project.clone(),
            Default::default(),
            None,
            NewThread::default().boxed_clone(),
            false,
            window,
            cx,
        );
        pane.set_zoomed(zoomed, cx);
        pane.set_can_navigate(false, cx);
        pane.display_nav_history_buttons(None);
        pane.set_should_display_tab_bar(|_, _| true);
        pane.set_zoom_out_on_close(false);
        let tab_bar_agent_panel = agent_panel.clone();
        pane.set_render_tab_bar_buttons(cx, move |pane, window, cx| {
            if !pane.has_focus(window, cx) && !pane.context_menu_focused(window, cx) {
                return (None, None);
            }

            let can_split = pane
                .active_item()
                .and_then(|item| item.downcast::<AgentThreadItem>())
                .is_some();
            let split_focus_handle = panel_focus_handle.clone();
            let uses_integrated_toolbar = tab_bar_agent_panel.read_with(cx, |agent_panel, cx| {
                agent_panel.should_use_integrated_pane_chrome(cx)
            });

            let right_children = h_flex()
                .gap(DynamicSpacing::Base04.rems(cx))
                .when(uses_integrated_toolbar, |this| {
                    this.child(
                        IconButton::new("agent-pane-new-thread", IconName::Plus)
                            .icon_size(IconSize::Small)
                            .tooltip(|_window, cx| {
                                Tooltip::for_action("New Thread", &NewThread, cx)
                            })
                            .on_click(|_, window, cx| {
                                window.dispatch_action(NewThread.boxed_clone(), cx);
                            }),
                    )
                    .child(
                        PopoverMenu::new("agent-pane-toolbar-menu")
                            .trigger_with_tooltip(
                                IconButton::new("agent-pane-toolbar-options", IconName::Ellipsis)
                                    .icon_size(IconSize::Small),
                                Tooltip::text("Agent Options"),
                            )
                            .anchor(Corner::TopRight)
                            .menu(|window, cx| {
                                Some(ContextMenu::build(window, cx, |menu, _, _| {
                                    menu.action("History", OpenHistory.boxed_clone())
                                        .action("Settings", OpenSettings.boxed_clone())
                                        .separator()
                                        .action("Rules", OpenRulesLibrary::default().boxed_clone())
                                        .action("Profiles", ManageProfiles::default().boxed_clone())
                                        .separator()
                                        .action(
                                            "Toggle Threads Sidebar",
                                            ToggleWorkspaceSidebar.boxed_clone(),
                                        )
                                }))
                            }),
                    )
                })
                .child(
                    PopoverMenu::new("agent-pane-tab-bar-split")
                        .trigger_with_tooltip(
                            IconButton::new("agent-pane-split", IconName::Split)
                                .icon_size(IconSize::Small)
                                .disabled(!can_split),
                            Tooltip::text("Split Pane"),
                        )
                        .anchor(Corner::TopRight)
                        .with_handle(pane.split_item_context_menu_handle.clone())
                        .menu(move |window, cx| {
                            ContextMenu::build(window, cx, |menu, _, _| {
                                menu.when(can_split, |menu| {
                                    menu.context(split_focus_handle.clone())
                                })
                                .action("Split Right", SplitRight.boxed_clone())
                                .action("Split Left", SplitLeft.boxed_clone())
                                .action("Split Up", SplitUp.boxed_clone())
                                .action("Split Down", SplitDown.boxed_clone())
                            })
                            .into()
                        }),
                )
                .child({
                    let zoomed = pane.is_zoomed();
                    IconButton::new("toggle_zoom", IconName::Maximize)
                        .icon_size(IconSize::Small)
                        .toggle_state(zoomed)
                        .selected_icon(IconName::Minimize)
                        .on_click(cx.listener(|pane, _, window, cx| {
                            pane.toggle_zoom(&ToggleZoom, window, cx);
                        }))
                        .tooltip(move |_window, cx| {
                            Tooltip::for_action(
                                if zoomed { "Zoom Out" } else { "Zoom In" },
                                &ToggleZoom,
                                cx,
                            )
                        })
                })
                .into_any_element()
                .into();

            (None, right_children)
        });

        let split_closure_agent_panel = agent_panel.downgrade();
        pane.set_can_split(Some(Arc::new(move |pane, dragged_item, _window, cx| {
            if let Some(tab) = dragged_item.downcast_ref::<DraggedTab>() {
                let is_current_pane = tab.pane == cx.entity();
                let Some(can_drag_away) = split_closure_agent_panel
                    .read_with(cx, |agent_panel, _| {
                        let current_panes = agent_panel.center.panes();
                        !current_panes.contains(&&tab.pane)
                            || current_panes.len() > 1
                            || is_current_pane
                            || pane.items_len() > 1
                    })
                    .ok()
                else {
                    return false;
                };

                if can_drag_away {
                    let item = if is_current_pane {
                        pane.item_for_index(tab.ix)
                    } else {
                        tab.pane.read(cx).item_for_index(tab.ix)
                    };

                    if let Some(item) = item {
                        return item.downcast::<AgentThreadItem>().is_some();
                    }
                }
            }

            false
        })));

        pane
    });

    cx.subscribe_in(&pane, window, AgentPanel::handle_pane_event)
        .detach();
    cx.observe(&pane, |_, _, cx| cx.notify()).detach();

    pane
}

impl AgentPanel {
    fn should_use_integrated_pane_chrome(&self, cx: &App) -> bool {
        matches!(self.active_view, ActiveView::AgentThread { .. })
            && self.center.panes().len() == 1
            && self.active_thread_has_messages(cx)
    }

    fn render_title_view(&self, _window: &mut Window, cx: &Context<Self>) -> AnyElement {
        const LOADING_SUMMARY_PLACEHOLDER: &str = "Loading Summary…";

        let content = match &self.active_view {
            ActiveView::AgentThread { server_view } => {
                let native_thread = server_view.read(cx).as_native_thread(cx);
                let is_generating_title = native_thread
                    .as_ref()
                    .is_some_and(|thread| thread.read(cx).is_generating_title());
                let title_generation_failed = native_thread
                    .as_ref()
                    .is_some_and(|thread| thread.read(cx).has_failed_title_generation());

                if let Some(title_editor) = server_view
                    .read(cx)
                    .parent_thread(cx)
                    .map(|r| r.read(cx).title_editor.clone())
                {
                    let editable_title = div()
                        .flex_1()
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
                        div()
                            .child(
                                Label::new(DEFAULT_THREAD_TITLE)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .with_animation(
                                "generating_title",
                                Animation::new(Duration::from_secs(2))
                                    .repeat()
                                    .with_easing(pulsating_between(0.4, 0.8)),
                                |div, delta| div.opacity(delta),
                            )
                            .into_any_element()
                    } else {
                        if title_generation_failed {
                            h_flex()
                                .w_full()
                                .gap_1()
                                .items_center()
                                .child(editable_title)
                                .child(
                                    IconButton::new("retry-thread-title", IconName::XCircle)
                                        .icon_color(Color::Error)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::text("Title generation failed. Retry"))
                                        .on_click({
                                            let server_view = server_view.clone();
                                            move |_event, _window, cx| {
                                                Self::handle_regenerate_thread_title(
                                                    server_view.clone(),
                                                    cx,
                                                );
                                            }
                                        }),
                                )
                                .into_any_element()
                        } else {
                            editable_title.w_full().into_any_element()
                        }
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
            ActiveView::History { history: kind } => {
                let title = match kind {
                    History::AgentThreads { .. } => "History",
                    History::TextThreads => "Text Thread History",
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
                    if !thread.is_generating_title() {
                        thread.generate_title(cx);
                        cx.notify();
                    }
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
                            .action("Toggle Threads Sidebar", Box::new(ToggleWorkspaceSidebar))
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

    fn project_has_git_repository(&self, cx: &App) -> bool {
        !self.project.read(cx).repositories(cx).is_empty()
    }

    fn render_start_thread_in_selector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use settings::{NewThreadLocation, Settings};

        let focus_handle = self.focus_handle(cx);
        let has_git_repo = self.project_has_git_repository(cx);
        let is_via_collab = self.project.read(cx).is_via_collab();
        let fs = self.fs.clone();

        let is_creating = matches!(
            self.worktree_creation_status,
            Some(WorktreeCreationStatus::Creating)
        );

        let current_target = self.start_thread_in;
        let trigger_label = self.start_thread_in.label();

        let new_thread_location = AgentSettings::get_global(cx).new_thread_location;
        let is_local_default = new_thread_location == NewThreadLocation::LocalProject;
        let is_new_worktree_default = new_thread_location == NewThreadLocation::NewWorktree;

        let icon = if self.start_thread_in_menu_handle.is_deployed() {
            IconName::ChevronUp
        } else {
            IconName::ChevronDown
        };

        let trigger_button = Button::new("thread-target-trigger", trigger_label)
            .end_icon(Icon::new(icon).size(IconSize::XSmall).color(Color::Muted))
            .disabled(is_creating);

        let dock_position = AgentSettings::get_global(cx).dock;
        let documentation_side = match dock_position {
            settings::DockPosition::Left => DocumentationSide::Right,
            settings::DockPosition::Bottom | settings::DockPosition::Right => {
                DocumentationSide::Left
            }
        };

        PopoverMenu::new("thread-target-selector")
            .trigger_with_tooltip(trigger_button, {
                move |_window, cx| {
                    Tooltip::for_action_in(
                        "Start Thread In…",
                        &CycleStartThreadIn,
                        &focus_handle,
                        cx,
                    )
                }
            })
            .menu(move |window, cx| {
                let is_local_selected = current_target == StartThreadIn::LocalProject;
                let is_new_worktree_selected = current_target == StartThreadIn::NewWorktree;
                let fs = fs.clone();

                Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                    let new_worktree_disabled = !has_git_repo || is_via_collab;

                    menu.header("Start Thread In…")
                        .item(
                            ContextMenuEntry::new("Current Project")
                                .toggleable(IconPosition::End, is_local_selected)
                                .documentation_aside(documentation_side, move |_| {
                                    HoldForDefault::new(is_local_default)
                                        .more_content(false)
                                        .into_any_element()
                                })
                                .handler({
                                    let fs = fs.clone();
                                    move |window, cx| {
                                        if window.modifiers().secondary() {
                                            update_settings_file(fs.clone(), cx, |settings, _| {
                                                settings
                                                    .agent
                                                    .get_or_insert_default()
                                                    .set_new_thread_location(
                                                        NewThreadLocation::LocalProject,
                                                    );
                                            });
                                        }
                                        window.dispatch_action(
                                            Box::new(StartThreadIn::LocalProject),
                                            cx,
                                        );
                                    }
                                }),
                        )
                        .item({
                            let entry = ContextMenuEntry::new("New Worktree")
                                .toggleable(IconPosition::End, is_new_worktree_selected)
                                .disabled(new_worktree_disabled)
                                .handler({
                                    let fs = fs.clone();
                                    move |window, cx| {
                                        if window.modifiers().secondary() {
                                            update_settings_file(fs.clone(), cx, |settings, _| {
                                                settings
                                                    .agent
                                                    .get_or_insert_default()
                                                    .set_new_thread_location(
                                                        NewThreadLocation::NewWorktree,
                                                    );
                                            });
                                        }
                                        window.dispatch_action(
                                            Box::new(StartThreadIn::NewWorktree),
                                            cx,
                                        );
                                    }
                                });

                            if new_worktree_disabled {
                                entry.documentation_aside(documentation_side, move |_| {
                                    let reason = if !has_git_repo {
                                        "No git repository found in this project."
                                    } else {
                                        "Not available for remote/collab projects yet."
                                    };
                                    Label::new(reason)
                                        .color(Color::Muted)
                                        .size(LabelSize::Small)
                                        .into_any_element()
                                })
                            } else {
                                entry.documentation_aside(documentation_side, move |_| {
                                    HoldForDefault::new(is_new_worktree_default)
                                        .more_content(false)
                                        .into_any_element()
                                })
                            }
                        })
                }))
            })
            .with_handle(self.start_thread_in_menu_handle.clone())
            .anchor(Corner::TopLeft)
            .offset(gpui::Point {
                x: px(1.0),
                y: px(1.0),
            })
    }

    fn sidebar_info(&self, cx: &App) -> Option<(AnyView, Pixels, bool)> {
        if !multi_workspace_enabled(cx) {
            return None;
        }
        let sidebar = self.sidebar.as_ref()?;
        let is_open = sidebar.read(cx).is_open();
        let width = sidebar.read(cx).width(cx);
        let view: AnyView = sidebar.clone().into();
        Some((view, width, is_open))
    }

    fn render_sidebar_toggle(&self, docked_right: bool, cx: &Context<Self>) -> Option<AnyElement> {
        if !multi_workspace_enabled(cx) {
            return None;
        }
        let sidebar = self.sidebar.as_ref()?;
        let sidebar_read = sidebar.read(cx);
        if sidebar_read.is_open() {
            return None;
        }
        let has_notifications = sidebar_read.has_notifications(cx);

        let icon = if docked_right {
            IconName::ThreadsSidebarRightClosed
        } else {
            IconName::ThreadsSidebarLeftClosed
        };

        Some(
            h_flex()
                .h_full()
                .px_1()
                .map(|this| {
                    if docked_right {
                        this.border_l_1()
                    } else {
                        this.border_r_1()
                    }
                })
                .border_color(cx.theme().colors().border_variant)
                .child(
                    IconButton::new("toggle-workspace-sidebar", icon)
                        .icon_size(IconSize::Small)
                        .when(has_notifications, |button| {
                            button
                                .indicator(Indicator::dot().color(Color::Accent))
                                .indicator_border_color(Some(
                                    cx.theme().colors().tab_bar_background,
                                ))
                        })
                        .tooltip(move |_, cx| {
                            Tooltip::for_action("Open Threads Sidebar", &ToggleWorkspaceSidebar, cx)
                        })
                        .on_click(|_, window, cx| {
                            window.dispatch_action(ToggleWorkspaceSidebar.boxed_clone(), cx);
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_sidebar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let (sidebar_view, sidebar_width, is_open) = self.sidebar_info(cx)?;
        if !is_open {
            return None;
        }

        let docked_right = agent_panel_dock_position(cx) == DockPosition::Right;
        let sidebar = self.sidebar.as_ref()?.downgrade();

        let resize_handle = deferred(
            div()
                .id("sidebar-resize-handle")
                .absolute()
                .when(docked_right, |this| {
                    this.left(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                })
                .when(!docked_right, |this| {
                    this.right(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                })
                .top(px(0.))
                .h_full()
                .w(SIDEBAR_RESIZE_HANDLE_SIZE)
                .cursor_col_resize()
                .on_drag(DraggedSidebar, |dragged, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| dragged.clone())
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, move |event, _, cx| {
                    if event.click_count == 2 {
                        sidebar
                            .update(cx, |sidebar, cx| {
                                sidebar.set_width(None, cx);
                            })
                            .ok();
                        cx.stop_propagation();
                    }
                })
                .occlude(),
        );

        Some(
            div()
                .id("sidebar-container")
                .relative()
                .h_full()
                .w(sidebar_width)
                .flex_shrink_0()
                .when(docked_right, |this| this.border_l_1())
                .when(!docked_right, |this| this.border_r_1())
                .border_color(cx.theme().colors().border)
                .child(sidebar_view)
                .child(resize_handle)
                .into_any_element(),
        )
    }

    fn render_toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let agent_server_store = self.project.read(cx).agent_server_store().clone();
        let focus_handle = self.focus_handle(cx);
        let docked_right = agent_panel_dock_position(cx) == DockPosition::Right;

        let effective_agent_type = self.effective_agent_type(cx);
        let selected_agent_label = self.agent_type_label(&effective_agent_type, cx);
        let (selected_agent_custom_icon, selected_agent_builtin_icon) =
            self.agent_type_icon(&effective_agent_type, cx);

        let active_thread = self.active_native_agent_thread(cx);

        let new_thread_menu_builder: Rc<
            dyn Fn(&mut Window, &mut App) -> Option<Entity<ContextMenu>>,
        > = {
            let selected_agent = effective_agent_type.clone();
            let is_agent_selected = move |agent_type: AgentType| selected_agent == agent_type;

            let workspace = self.workspace.clone();
            let is_via_collab = workspace
                .update(cx, |workspace, cx| {
                    workspace.project().read(cx).is_via_collab()
                })
                .unwrap_or_default();

            let focus_handle = focus_handle.clone();
            let agent_server_store = agent_server_store;

            Rc::new(move |window, cx| {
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
                                .handler(move |window, cx| {
                                    if let Some(workspace) = workspace.upgrade() {
                                        workspace.update(cx, |workspace, cx| {
                                            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                                                panel.update(cx, |panel, _cx| {
                                                    panel.selected_agent = Agent::NativeAgent;
                                                });
                                            }
                                        });
                                    }
                                    window.dispatch_action(
                                        Box::new(NewExternalAgentThread {
                                            agent: Some(Agent::NativeAgent),
                                        }),
                                        cx,
                                    );
                                }),
                        )
                        .item(
                            ContextMenuEntry::new("Text Thread")
                                .action(NewTextThread.boxed_clone())
                                .icon(IconName::TextThread)
                                .icon_color(Color::Muted)
                                .handler(move |window, cx| {
                                    window.dispatch_action(NewTextThread.boxed_clone(), cx);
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
                                                    if let Some(panel) = workspace.panel::<AgentPanel>(cx)
                                                    {
                                                        panel.update(cx, |panel, _cx| {
                                                            panel.selected_agent = Agent::Custom {
                                                                name: agent_id.0.clone(),
                                                            };
                                                        });
                                                    }
                                                });
                                            }
                                            window.dispatch_action(
                                                Box::new(NewExternalAgentThread {
                                                    agent: Some(Agent::Custom {
                                                        name: agent_id.0.clone(),
                                                    }),
                                                }),
                                                cx,
                                            );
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
                                .filter_map(|name| {
                                    let display_name = registry_store_ref
                                        .as_ref()
                                        .and_then(|store| store.agent(name.0.as_ref()))
                                        .map(|a| a.name().clone())?;
                                    Some((name.clone(), display_name))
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
                                            window.dispatch_action(
                                                Box::new(NewExternalAgentThread {
                                                    agent: Some(Agent::Custom {
                                                        name: agent_id.0.clone(),
                                                    }),
                                                }),
                                                cx,
                                            );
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
            })
        };

        let is_thread_loading = self
            .active_connection_view(cx)
            .map(|thread| thread.read(cx).is_loading())
            .unwrap_or(false);

        let has_custom_icon = selected_agent_custom_icon.is_some();
        let selected_agent_custom_icon_for_button = selected_agent_custom_icon.clone();
        let selected_agent_label_for_tooltip = selected_agent_label.clone();

        let selected_agent = div()
            .id("selected_agent_icon")
            .when_some(selected_agent_custom_icon, |this, icon_path| {
                this.px_1().child(
                    Icon::from_external_svg(icon_path)
                        .color(Color::Muted)
                        .size(IconSize::Small),
                )
            })
            .when(!has_custom_icon, |this| {
                this.px_1()
                    .child(Icon::new(selected_agent_builtin_icon).color(Color::Muted))
            })
            .tooltip(move |_, cx| {
                Tooltip::with_meta(
                    selected_agent_label_for_tooltip.clone(),
                    None,
                    "Selected Agent",
                    cx,
                )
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

        let show_history_menu = self.has_history_for_selected_agent(cx);
        let has_v2_flag = cx.has_flag::<AgentV2FeatureFlag>();
        let is_empty_state = !self.active_thread_has_messages(cx);

        let is_in_history_or_config = matches!(
            &self.active_view,
            ActiveView::History { .. } | ActiveView::Configuration
        );

        let is_text_thread = matches!(&self.active_view, ActiveView::TextThread { .. });

        let use_v2_empty_toolbar =
            has_v2_flag && is_empty_state && !is_in_history_or_config && !is_text_thread;

        let is_sidebar_open = self
            .sidebar
            .as_ref()
            .map(|s| s.read(cx).is_open())
            .unwrap_or(false);

        let base_container = h_flex()
            .id("agent-panel-toolbar")
            .h(Tab::container_height(cx))
            .max_w_full()
            .flex_none()
            .justify_between()
            .gap_2()
            .bg(cx.theme().colors().tab_bar_background)
            .border_b_1()
            .border_color(cx.theme().colors().border);

        let new_thread_menu_focus_handle = focus_handle.clone();
        let default_new_thread_menu_builder = new_thread_menu_builder.clone();
        let new_thread_menu = PopoverMenu::new("new_thread_menu")
            .trigger_with_tooltip(
                IconButton::new("new_thread_menu_btn", IconName::Plus).icon_size(IconSize::Small),
                {
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            "New Thread…",
                            &ToggleNewThreadMenu,
                            &new_thread_menu_focus_handle,
                            cx,
                        )
                    }
                },
            )
            .anchor(Corner::TopRight)
            .with_handle(self.new_thread_menu_handle.clone())
            .menu(move |window, cx| default_new_thread_menu_builder(window, cx));

        if use_v2_empty_toolbar {
            let (chevron_icon, icon_color, label_color) =
                if self.new_thread_menu_handle.is_deployed() {
                    (IconName::ChevronUp, Color::Accent, Color::Accent)
                } else {
                    (IconName::ChevronDown, Color::Muted, Color::Default)
                };

            let agent_icon = if let Some(icon_path) = selected_agent_custom_icon_for_button {
                Icon::from_external_svg(icon_path)
                    .size(IconSize::Small)
                    .color(icon_color)
            } else {
                Icon::new(selected_agent_builtin_icon)
                    .size(IconSize::Small)
                    .color(icon_color)
            };

            let agent_selector_button = Button::new("agent-selector-trigger", selected_agent_label)
                .start_icon(agent_icon)
                .color(label_color)
                .end_icon(
                    Icon::new(chevron_icon)
                        .color(icon_color)
                        .size(IconSize::XSmall),
                );

            let agent_selector_menu = PopoverMenu::new("new_thread_menu")
                .trigger_with_tooltip(agent_selector_button, {
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            "New Thread\u{2026}",
                            &ToggleNewThreadMenu,
                            &focus_handle,
                            cx,
                        )
                    }
                })
                .menu({
                    let builder = new_thread_menu_builder.clone();
                    move |window, cx| builder(window, cx)
                })
                .with_handle(self.new_thread_menu_handle.clone())
                .anchor(Corner::TopLeft)
                .offset(gpui::Point {
                    x: px(1.0),
                    y: px(1.0),
                });

            base_container
                .child(
                    h_flex()
                        .size_full()
                        .gap_1()
                        .when(is_sidebar_open || docked_right, |this| this.pl_1())
                        .when(!docked_right, |this| {
                            this.children(self.render_sidebar_toggle(false, cx))
                        })
                        .child(agent_selector_menu)
                        .child(self.render_start_thread_in_selector(cx)),
                )
                .child(
                    h_flex()
                        .h_full()
                        .flex_none()
                        .gap_1()
                        .pl_1()
                        .pr_1()
                        .when(show_history_menu && !has_v2_flag, |this| {
                            this.child(self.render_recent_entries_menu(
                                IconName::MenuAltTemp,
                                Corner::TopRight,
                                cx,
                            ))
                        })
                        .child(self.render_panel_options_menu(window, cx))
                        .when(docked_right, |this| {
                            this.children(self.render_sidebar_toggle(true, cx))
                        }),
                )
                .into_any_element()
        } else {
            base_container
                .child(
                    h_flex()
                        .size_full()
                        .map(|this| {
                            if is_sidebar_open || docked_right {
                                this.pl_1().gap_1()
                            } else {
                                this.pl_0().gap_0p5()
                            }
                        })
                        .when(!docked_right, |this| {
                            this.children(self.render_sidebar_toggle(false, cx))
                        })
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
                        .h_full()
                        .flex_none()
                        .gap_1()
                        .pl_1()
                        .pr_1()
                        .child(new_thread_menu)
                        .when(show_history_menu && !has_v2_flag, |this| {
                            this.child(self.render_recent_entries_menu(
                                IconName::MenuAltTemp,
                                Corner::TopRight,
                                cx,
                            ))
                        })
                        .child(self.render_panel_options_menu(window, cx))
                        .when(docked_right, |this| {
                            this.children(self.render_sidebar_toggle(true, cx))
                        }),
                )
                .into_any_element()
        }
    }

    fn render_worktree_creation_status(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let status = self.worktree_creation_status.as_ref()?;
        match status {
            WorktreeCreationStatus::Creating => Some(
                h_flex()
                    .w_full()
                    .px(DynamicSpacing::Base06.rems(cx))
                    .py(DynamicSpacing::Base02.rems(cx))
                    .gap_2()
                    .bg(cx.theme().colors().surface_background)
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(SpinnerLabel::new().size(LabelSize::Small))
                    .child(
                        Label::new("Creating worktree…")
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .into_any_element(),
            ),
            WorktreeCreationStatus::Error(message) => Some(
                h_flex()
                    .w_full()
                    .px(DynamicSpacing::Base06.rems(cx))
                    .py(DynamicSpacing::Base02.rems(cx))
                    .gap_2()
                    .bg(cx.theme().colors().surface_background)
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .child(
                        Label::new(message.clone())
                            .color(Color::Warning)
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .into_any_element(),
            ),
        }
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

        let has_configured_non_zed_providers = LanguageModelRegistry::read_global(cx)
            .visible_providers()
            .iter()
            .any(|provider| {
                provider.is_authenticated(cx)
                    && provider.id() != language_model::ZED_CLOUD_PROVIDER_ID
            });

        match &self.active_view {
            ActiveView::Uninitialized | ActiveView::History { .. } | ActiveView::Configuration => {
                false
            }
            ActiveView::AgentThread { server_view, .. }
                if server_view.read(cx).as_native_thread(cx).is_none() =>
            {
                false
            }
            ActiveView::AgentThread { server_view } => {
                let history_is_empty = server_view
                    .read(cx)
                    .history()
                    .is_none_or(|h| h.read(cx).is_empty());
                history_is_empty || !has_configured_non_zed_providers
            }
            ActiveView::TextThread { .. } => {
                let history_is_empty = self.text_thread_history.read(cx).is_empty();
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

    fn can_accept_workspace_agent_tab_drop(tab: &DraggedTab) -> bool {
        tab.item.downcast::<AgentThreadItem>().is_some()
    }

    fn restore_workspace_agent_tab(
        &mut self,
        tab: &DraggedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Self::can_accept_workspace_agent_tab_drop(tab) {
            return;
        }

        let target_pane = self.active_pane.clone();
        target_pane.update(cx, |pane, cx| {
            let insert_at = pane.items_len();
            pane.handle_tab_drop(tab, insert_at, false, window, cx);
        });
    }

    fn render_workspace_agent_tab_drop_target(&self, cx: &Context<Self>) -> Option<Div> {
        match self.active_view {
            ActiveView::AgentThread { .. } | ActiveView::TextThread { .. } => return None,
            ActiveView::Uninitialized | ActiveView::History { .. } | ActiveView::Configuration => {}
        }

        Some(
            div()
                .invisible()
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .left_0()
                .bg(cx.theme().colors().drop_target_background)
                .drag_over::<DraggedTab>(|this, tab, _, _| {
                    if Self::can_accept_workspace_agent_tab_drop(tab) {
                        this.visible()
                    } else {
                        this
                    }
                })
                .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                    this.restore_workspace_agent_tab(tab, window, cx);
                })),
        )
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
            .drag_over::<DraggedTab>(|this, tab, _, _| {
                if tab.item.downcast::<AgentThreadItem>().is_some() {
                    this
                } else {
                    this.visible()
                }
            })
            .drag_over::<DraggedSelection>(|this, _, _, _| this.visible())
            .when(is_local, |this| {
                this.drag_over::<ExternalPaths>(|this, _, _, _| this.visible())
            })
            .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                if tab.item.downcast::<AgentThreadItem>().is_some() {
                    return;
                }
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
        if multi_workspace_enabled(cx) {
            let sidebar = find_or_create_sidebar_for_window(window, cx);
            if self.sidebar != sidebar {
                self.sidebar = sidebar;
            }
        } else if self.sidebar.is_some() {
            self.sidebar = None;
        }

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
            .on_action(cx.listener(|this, _: &SplitLeft, window, cx| {
                this.split_active_pane_in_direction(workspace::SplitDirection::Left, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split_active_pane_in_direction(workspace::SplitDirection::Right, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitUp, window, cx| {
                this.split_active_pane_in_direction(workspace::SplitDirection::Up, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split_active_pane_in_direction(workspace::SplitDirection::Down, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReauthenticateAgent, window, cx| {
                if let Some(thread_view) = this.active_connection_view(cx) {
                    thread_view.update(cx, |thread_view, cx| thread_view.reauthenticate(window, cx))
                }
            }))
            .when(!self.should_use_integrated_pane_chrome(cx), |this| {
                this.child(self.render_toolbar(window, cx))
            })
            .children(self.render_worktree_creation_status(cx))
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
                    ActiveView::AgentThread { .. } => {
                        parent.child(self.render_agent_panes(window, cx))
                    }
                    ActiveView::History { history: kind } => match kind {
                        History::AgentThreads { view, .. } => parent.child(view.clone()),
                        History::TextThreads => parent.child(self.text_thread_history.clone()),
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
            .children(self.render_workspace_agent_tab_drop_target(cx))
            .children(self.render_trial_end_upsell(window, cx));

        let sidebar = self.render_sidebar(cx);
        let has_sidebar = sidebar.is_some();
        let docked_right = agent_panel_dock_position(cx) == DockPosition::Right;

        let panel = h_flex()
            .size_full()
            .when(has_sidebar, |this| {
                this.on_drag_move(cx.listener(
                    move |this, e: &DragMoveEvent<DraggedSidebar>, _window, cx| {
                        if let Some(sidebar) = &this.sidebar {
                            let width = if docked_right {
                                e.bounds.right() - e.event.position.x
                            } else {
                                e.event.position.x
                            };
                            sidebar.update(cx, |sidebar, cx| {
                                sidebar.set_width(Some(width), cx);
                            });
                        }
                    },
                ))
            })
            .map(|this| {
                if docked_right {
                    this.child(content).children(sidebar)
                } else {
                    this.children(sidebar).child(content)
                }
            });

        match self.active_view.which_font_size_used() {
            WhichFontSize::AgentFont => {
                WithRemSize::new(ThemeSettings::get_global(cx).agent_ui_font_size(cx))
                    .size_full()
                    .child(panel)
                    .into_any()
            }
            _ => panel.into_any(),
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
            let Some(history) = panel
                .read(cx)
                .connection_store()
                .read(cx)
                .entry(&crate::Agent::NativeAgent)
                .and_then(|s| s.read(cx).history())
            else {
                log::error!("No connection entry found for native agent");
                return;
            };
            let project = workspace.read(cx).project().downgrade();
            let panel = panel.read(cx);
            let thread_store = panel.thread_store().clone();
            assistant.assist(
                prompt_editor,
                self.workspace.clone(),
                project,
                thread_store,
                None,
                history.downgrade(),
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
                if let Some(thread_view) = panel.active_connection_view(cx) {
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
                if let Some(thread_view) = panel.active_connection_view(cx) {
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
    pub fn test_new(
        workspace: &Workspace,
        text_thread_store: Entity<assistant_text_thread::TextThreadStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(workspace, text_thread_store, None, window, cx)
    }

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

        let ext_agent = Agent::Custom {
            name: server.name(),
        };

        self.create_agent_thread(
            server, None, None, None, None, workspace, project, ext_agent, true, window, cx,
        );
    }

    /// Returns the currently active thread view, if any.
    ///
    /// This is a test-only accessor that exposes the private `active_thread_view()`
    /// method for test assertions. Not compiled into production builds.
    pub fn active_thread_view_for_tests(&self, cx: &App) -> Option<Entity<ConnectionView>> {
        self.active_connection_view(cx)
    }

    pub fn open_agent_tab_session_ids_for_tests(&self) -> Vec<acp::SessionId> {
        self.iter_agent_tabs()
            .filter_map(|tab| tab.key.as_ref().map(|key| key.session_id.clone()))
            .collect()
    }

    pub fn close_agent_tab_for_tests(
        &mut self,
        session_id: &acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server_view_id) = self
            .iter_agent_tabs()
            .find(|tab| {
                tab.key
                    .as_ref()
                    .is_some_and(|key| &key.session_id == session_id)
            })
            .map(|tab| tab.server_view.entity_id())
        else {
            return;
        };

        self.close_agent_tab_by_server_view_id(server_view_id, window, cx);
    }

    /// Sets the start_thread_in value directly, bypassing validation.
    ///
    /// This is a test-only helper for visual tests that need to show specific
    /// start_thread_in states without requiring a real git repository.
    pub fn set_start_thread_in_for_tests(&mut self, target: StartThreadIn, cx: &mut Context<Self>) {
        self.start_thread_in = target;
        cx.notify();
    }

    /// Returns the current worktree creation status.
    ///
    /// This is a test-only helper for visual tests.
    pub fn worktree_creation_status_for_tests(&self) -> Option<&WorktreeCreationStatus> {
        self.worktree_creation_status.as_ref()
    }

    /// Sets the worktree creation status directly.
    ///
    /// This is a test-only helper for visual tests that need to show the
    /// "Creating worktree…" spinner or error banners.
    pub fn set_worktree_creation_status_for_tests(
        &mut self,
        status: Option<WorktreeCreationStatus>,
        cx: &mut Context<Self>,
    ) {
        self.worktree_creation_status = status;
        cx.notify();
    }

    /// Opens the history view.
    ///
    /// This is a test-only helper that exposes the private `open_history()`
    /// method for visual tests.
    pub fn open_history_for_tests(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_history(window, cx);
    }

    /// Opens the start_thread_in selector popover menu.
    ///
    /// This is a test-only helper for visual tests.
    pub fn open_start_thread_in_menu_for_tests(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_thread_in_menu_handle.show(window, cx);
    }

    /// Dismisses the start_thread_in dropdown menu.
    ///
    /// This is a test-only helper for visual tests.
    pub fn close_start_thread_in_menu_for_tests(&mut self, cx: &mut Context<Self>) {
        self.start_thread_in_menu_handle.hide(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Keep;
    use crate::agent_diff::{AgentDiff, AgentThreadKey};
    use crate::connection_view::tests::{StubAgentServer, init_test};
    use crate::test_support::{
        active_session_id, open_thread_with_connection, open_thread_with_custom_connection,
        send_message,
    };
    use acp_thread::{AgentSessionInfo, StubAgentConnection, ThreadStatus};
    use agent_servers::{AgentServerDelegate, CODEX_ID};
    use assistant_text_thread::TextThreadStore;
    use chrono::{TimeZone as _, Utc};
    use editor::{Editor, MultiBufferOffset};
    use feature_flags::FeatureFlagAppExt;
    use fs::FakeFs;
    use futures::future;
    use gpui::{App, SharedString, Task, TestAppContext, VisualTestContext};
    use language::Point;
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use std::any::Any;
    use std::sync::atomic::AtomicUsize;
    use util::path;
    use workspace::MultiWorkspace;
    use zed_actions::{agent::AddSelectionToThread, assistant::FocusComposer};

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

        let agent_type_a = panel_a.read_with(cx, |panel, _cx| panel.selected_agent_type.clone());

        // --- Set up workspace B: ClaudeCode, width=400, no active thread ---
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project_b.clone(), cx));
            cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx))
        });

        panel_b.update(cx, |panel, _cx| {
            panel.width = Some(px(400.0));
            panel.selected_agent_type = AgentType::Custom {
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

        // Workspace A should restore its thread, width, and agent type
        loaded_a.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.width,
                Some(px(300.0)),
                "workspace A width should be restored"
            );
            assert_eq!(
                panel.selected_agent_type, agent_type_a,
                "workspace A agent type should be restored"
            );
            assert!(
                panel.active_connection_view(cx).is_some(),
                "workspace A should have its active thread restored"
            );
        });

        // Workspace B should restore its own agent type and seed an empty draft.
        loaded_b.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.width,
                Some(px(400.0)),
                "workspace B width should be restored"
            );
            assert_eq!(
                panel.selected_agent_type,
                AgentType::Custom {
                    name: "claude-acp".into()
                },
                "workspace B agent type should be restored"
            );
            assert!(
                panel.active_conversation_view().is_some(),
                "workspace B should show an empty draft"
            );
            assert!(
                panel.active_thread_is_draft(cx),
                "workspace B should seed a draft in an empty workspace"
            );
        });
    }

    #[gpui::test]
    async fn test_serialization_persists_all_open_agent_tabs(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace_id = panel
            .read_with(&cx, |panel, _cx| panel.workspace_id)
            .expect("workspace id should be set for serialization");

        let connection_a = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_a, &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.update(&mut cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let serialized =
            read_serialized_panel(workspace_id).expect("serialized panel should be present");

        assert_eq!(serialized.open_agent_tabs.len(), 2);
        assert!(
            serialized
                .open_agent_tabs
                .iter()
                .any(|tab| tab.session_id == session_id_a.0.to_string()),
            "serialized tabs should include thread A"
        );
        assert!(
            serialized
                .open_agent_tabs
                .iter()
                .any(|tab| tab.session_id == session_id_b.0.to_string()),
            "serialized tabs should include thread B"
        );

        let active_key = serialized
            .active_agent_tab
            .expect("serialized panel should record the active tab");
        assert_eq!(active_key.session_id, session_id_b.0.to_string());
    }

    #[gpui::test]
    async fn test_serialization_excludes_workspace_owned_agent_tabs_from_panel_state(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace_id = panel
            .read_with(&cx, |panel, _cx| panel.workspace_id)
            .expect("workspace id should be set for serialization");

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_or_focus_workspace_agent_thread(window, cx);
        });
        cx.run_until_parked();

        panel.update(&mut cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let serialized =
            read_serialized_panel(workspace_id).expect("serialized panel should be present");

        assert_eq!(
            serialized.open_agent_tabs.len(),
            1,
            "panel serialization should keep only panel-resident tabs",
        );
        assert_eq!(
            serialized.open_agent_tabs[0].session_id,
            session_id_a.0.to_string(),
            "the tab that stayed in the panel should still be serialized",
        );
        assert!(
            serialized
                .open_agent_tabs
                .iter()
                .all(|tab| tab.session_id != session_id_b.0.to_string()),
            "workspace-owned sessions must not be duplicated in panel open tabs",
        );
        assert!(
            serialized.active_agent_tab.is_none(),
            "a workspace-owned foreground thread must not be serialized as the panel active tab",
        );
        assert!(
            serialized.last_active_thread.is_none(),
            "a workspace-owned foreground thread must not be serialized as the panel last active thread",
        );

        let items = serialized
            .items
            .as_ref()
            .expect("panel items should still be serialized");
        let serialized_panel_tabs = collect_serialized_tabs(items);
        assert_eq!(
            serialized_panel_tabs.len(),
            1,
            "panel items should retain exactly the panel-resident thread",
        );
        assert_eq!(
            serialized_panel_tabs[0].session_id,
            session_id_a.0.to_string(),
            "panel layout should still point to the thread that remained in the panel",
        );
    }

    #[gpui::test]
    async fn test_load_restores_open_tabs_order_and_active_tab(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel.read_with(&cx, |panel, _cx| panel.workspace.clone());

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_agent_type = AgentType::NativeAgent;
            panel.restore_panel_agent_thread(
                Agent::Custom {
                    name: SharedString::new_static("Test"),
                },
                session_id_a.clone(),
                None,
                None,
                true,
                window,
                cx,
            );
        });

        panel.update(&mut cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let prompt_builder = Arc::new(prompt_store::PromptBuilder::new(None).unwrap());
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel = AgentPanel::load(workspace, prompt_builder, async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        loaded_panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.open_agent_tab_session_ids_for_tests(),
                vec![session_id_a.clone(), session_id_b.clone()],
                "restored tabs should preserve serialized order",
            );
            assert_eq!(
                panel.selected_agent_type,
                AgentType::Custom {
                    name: SharedString::new_static("Test"),
                },
                "restored panel should keep the active tab agent selected",
            );
        });

        assert_eq!(
            active_session_id(&loaded_panel, &cx),
            session_id_a,
            "restored panel should reactivate the serialized active tab",
        );
    }

    #[gpui::test]
    async fn test_load_does_not_restore_open_agent_tabs_when_panel_items_exist(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel.read_with(&cx, |panel, _cx| panel.workspace.clone());
        let workspace_id = panel
            .read_with(&cx, |panel, _cx| panel.workspace_id)
            .expect("workspace id should be set for serialization");

        save_serialized_panel(
            workspace_id,
            SerializedAgentPanel {
                width: None,
                selected_agent: Some(AgentType::Custom {
                    name: SharedString::new_static("Test"),
                }),
                items: Some(SerializedAgentItems::NoSplits(Vec::new())),
                open_agent_tabs: vec![SerializedOpenAgentTab {
                    session_id: "workspace-owned-session".into(),
                    agent_type: AgentType::Custom {
                        name: SharedString::new_static("Test"),
                    },
                    title: Some("Workspace-owned thread".into()),
                    cwd: None,
                }],
                active_agent_tab: Some(SerializedAgentSessionKey {
                    session_id: "workspace-owned-session".into(),
                    agent_type: AgentType::Custom {
                        name: SharedString::new_static("Test"),
                    },
                }),
                last_active_thread: Some(SerializedActiveThread {
                    session_id: "workspace-owned-session".into(),
                    agent_type: AgentType::Custom {
                        name: SharedString::new_static("Test"),
                    },
                    title: Some("Workspace-owned thread".into()),
                    cwd: None,
                }),
                start_thread_in: Some(StartThreadIn::LocalProject),
            },
        )
        .await
        .expect("serialized panel should be written");

        let prompt_builder = Arc::new(prompt_store::PromptBuilder::new(None).unwrap());
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel = AgentPanel::load(workspace, prompt_builder, async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        loaded_panel.read_with(&cx, |panel, cx| {
            assert!(
                panel.open_agent_tabs.is_empty(),
                "panel-owned items should be the only restoration source when serialized items exist",
            );
            assert!(
                panel.active_connection_view(cx).is_none(),
                "the panel should stay empty instead of reclaiming a workspace-owned session",
            );
        });
    }

    #[gpui::test]
    async fn test_restart_restores_panel_and_workspace_agent_threads_to_their_surfaces(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            workspace::register_serializable_item::<AgentThreadItem>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let app_state = workspace.read_with(cx, |workspace, _cx| workspace.app_state().clone());

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let (workspace_id, panel_session_id, workspace_session_id) = {
            let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
                let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
                let panel =
                    cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                panel
            });

            open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
            let panel_session_id = active_session_id(&panel, &cx);

            open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
            let workspace_session_id = active_session_id(&panel, &cx);

            panel.update_in(&mut cx, |panel, window, cx| {
                panel.open_or_focus_workspace_agent_thread(window, cx);
            });
            cx.run_until_parked();

            let workspace_id = panel
                .read_with(&cx, |panel, _cx| panel.workspace_id)
                .expect("workspace id should be set for serialization");
            let workspace_pane =
                workspace.read_with(&cx, |workspace, _cx| workspace.active_pane().clone());
            let workspace_item_entity_id = workspace_pane.read_with(&cx, |pane, _cx| {
                pane.active_item()
                    .expect("workspace should host the moved agent tab")
                    .item_id()
            });

            panel.update(&mut cx, |panel, cx| panel.serialize(cx));
            cx.run_until_parked();

            workspace.update_in(&mut cx, |workspace, window, cx| {
                workspace.remove_panel::<AgentPanel>(&panel, window, cx);
                workspace_pane.update(cx, |pane, cx| {
                    pane.remove_item(workspace_item_entity_id, false, false, window, cx);
                });
            });
            cx.run_until_parked();

            (workspace_id, panel_session_id, workspace_session_id)
        };

        let restored_window = cx
            .update(|_window, cx| {
                workspace::open_workspace_by_id(workspace_id, app_state, None, cx)
            })
            .await
            .expect("workspace reopen should succeed");
        cx.run_until_parked();

        let restored_workspace = restored_window
            .read_with(&cx, |multi_workspace: &workspace::MultiWorkspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .expect("restored window should expose its workspace");

        let prompt_builder = Arc::new(prompt_store::PromptBuilder::new(None).unwrap());
        let async_cx = restored_window
            .update(
                &mut cx,
                |_multi_workspace: &mut workspace::MultiWorkspace, window, cx| window.to_async(cx),
            )
            .expect("restored window should stay alive");
        let loaded_panel =
            AgentPanel::load(restored_workspace.downgrade(), prompt_builder, async_cx)
                .await
                .expect("panel load should succeed");
        restored_workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(loaded_panel.clone(), window, cx);
        });
        cx.run_until_parked();

        loaded_panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.open_agent_tab_session_ids_for_tests(),
                vec![panel_session_id.clone()],
                "the panel should restore only the thread that remained in the panel",
            );
        });
        assert_eq!(
            active_session_id(&loaded_panel, &cx),
            panel_session_id,
            "the restored panel should reactivate its panel-owned thread",
        );

        let restored_workspace_sessions = restored_workspace.read_with(&cx, |workspace, cx| {
            workspace
                .panes()
                .iter()
                .flat_map(|pane| {
                    pane.read(cx).items().filter_map(|item| {
                        let item = item.downcast::<AgentThreadItem>()?;
                        item.read(cx).connection_view().read(cx).item_session_id(cx)
                    })
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(
            restored_workspace_sessions,
            vec![workspace_session_id.clone()],
            "the workspace should restore only the thread that was moved into the workspace",
        );

        loaded_panel.read_with(&cx, |panel, _cx| {
            assert!(
                !panel
                    .open_agent_tab_session_ids_for_tests()
                    .contains(&workspace_session_id),
                "the workspace-owned session must not be duplicated in the restored panel",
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

    #[gpui::test]
    async fn test_focus_composer_action_restores_panel_foreground_thread(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("panel should belong to a workspace");

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_history_for_tests(window, cx);
        });

        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(FocusComposer.boxed_clone(), cx);
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                matches!(panel.active_view, ActiveView::AgentThread { .. }),
                "focus composer should restore the foreground thread from history",
            );
        });

        let _thread_view = panel
            .read_with(&cx, |panel, cx| panel.as_active_thread_view(cx))
            .expect("expected the panel to restore an active thread view");
    }

    #[gpui::test]
    async fn test_focus_composer_action_prefers_active_workspace_composer(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("panel should belong to a workspace");

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);

        let connection_view = panel
            .read_with(&cx, |panel, cx| panel.active_connection_view(cx))
            .expect("expected an active connection view");
        let thread_item =
            cx.update(|_window, cx| cx.new(|cx| AgentThreadItem::new(connection_view, cx)));

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(thread_item.clone()),
                None,
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(FocusComposer.boxed_clone(), cx);
        });
        cx.run_until_parked();

        assert!(
            cx.update(|window, cx| { thread_item.focus_handle(cx).contains_focused(window, cx) })
        );
    }

    #[gpui::test]
    async fn test_add_selection_to_workspace_agent_thread_does_not_reenter_workspace(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("panel should belong to a workspace");
        let project = panel.read_with(&cx, |panel, _cx| panel.project.clone());

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);

        let connection_view = panel
            .read_with(&cx, |panel, cx| panel.active_connection_view(cx))
            .expect("expected an active connection view");
        let thread_item =
            cx.update(|_window, cx| cx.new(|cx| AgentThreadItem::new(connection_view.clone(), cx)));

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(thread_item.clone()),
                None,
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let buffer = project.update(&mut cx, |project, cx| {
            project.create_local_buffer("let a = 10 + 10;", None, false, cx)
        });

        workspace.update_in(&mut cx, |workspace, window, cx| {
            let editor = cx.new(|cx| {
                let mut editor =
                    Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx);

                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([MultiBufferOffset(8)..MultiBufferOffset(15)]);
                });

                editor
            });

            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        });
        cx.run_until_parked();

        workspace.update_in(&mut cx, |_, window, cx| {
            window.dispatch_action(AddSelectionToThread.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let thread_view = connection_view
            .read_with(&cx, |connection_view, _cx| {
                connection_view.active_thread().cloned()
            })
            .expect("connection view should keep an active thread");

        thread_view.read_with(&cx, |thread_view, cx| {
            assert_eq!(thread_view.message_editor.read(cx).text(cx), "selection ");
        });
    }

    /// Extracts the text from a Text content block, panicking if it's not Text.
    fn expect_text_block(block: &acp::ContentBlock) -> &str {
        match block {
            acp::ContentBlock::Text(t) => t.text.as_str(),
            other => panic!("expected Text block, got {:?}", other),
        }
    }

    /// Extracts the (text_content, uri) from a Resource content block, panicking
    /// if it's not a TextResourceContents resource.
    fn expect_resource_block(block: &acp::ContentBlock) -> (&str, &str) {
        match block {
            acp::ContentBlock::Resource(r) => match &r.resource {
                acp::EmbeddedResourceResource::TextResourceContents(t) => {
                    (t.text.as_str(), t.uri.as_str())
                }
                other => panic!("expected TextResourceContents, got {:?}", other),
            },
            other => panic!("expected Resource block, got {:?}", other),
        }
    }

    #[test]
    fn test_build_conflict_resolution_prompt_single_conflict() {
        let conflicts = vec![ConflictContent {
            file_path: "src/main.rs".to_string(),
            conflict_text: "<<<<<<< HEAD\nlet x = 1;\n=======\nlet x = 2;\n>>>>>>> feature"
                .to_string(),
            ours_branch_name: "HEAD".to_string(),
            theirs_branch_name: "feature".to_string(),
        }];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 2 Text blocks + 1 ResourceLink + 1 Resource for the conflict
        assert_eq!(
            blocks.len(),
            4,
            "expected 2 text + 1 resource link + 1 resource block"
        );

        let intro_text = expect_text_block(&blocks[0]);
        assert!(
            intro_text.contains("Please resolve the following merge conflict in"),
            "prompt should include single-conflict intro text"
        );

        match &blocks[1] {
            acp::ContentBlock::ResourceLink(link) => {
                assert!(
                    link.uri.contains("file://"),
                    "resource link URI should use file scheme"
                );
                assert!(
                    link.uri.contains("main.rs"),
                    "resource link URI should reference file path"
                );
            }
            other => panic!("expected ResourceLink block, got {:?}", other),
        }

        let body_text = expect_text_block(&blocks[2]);
        assert!(
            body_text.contains("`HEAD` (ours)"),
            "prompt should mention ours branch"
        );
        assert!(
            body_text.contains("`feature` (theirs)"),
            "prompt should mention theirs branch"
        );
        assert!(
            body_text.contains("editing the file directly"),
            "prompt should instruct the agent to edit the file"
        );

        let (resource_text, resource_uri) = expect_resource_block(&blocks[3]);
        assert!(
            resource_text.contains("<<<<<<< HEAD"),
            "resource should contain the conflict text"
        );
        assert!(
            resource_uri.contains("merge-conflict"),
            "resource URI should use the merge-conflict scheme"
        );
        assert!(
            resource_uri.contains("main.rs"),
            "resource URI should reference the file path"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_multiple_conflicts_same_file() {
        let conflicts = vec![
            ConflictContent {
                file_path: "src/lib.rs".to_string(),
                conflict_text: "<<<<<<< main\nfn a() {}\n=======\nfn a_v2() {}\n>>>>>>> dev"
                    .to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
            ConflictContent {
                file_path: "src/lib.rs".to_string(),
                conflict_text: "<<<<<<< main\nfn b() {}\n=======\nfn b_v2() {}\n>>>>>>> dev"
                    .to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
        ];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 1 Text instruction + 2 Resource blocks
        assert_eq!(blocks.len(), 3, "expected 1 text + 2 resource blocks");

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("all 2 merge conflicts"),
            "prompt should mention the total count"
        );
        assert!(
            text.contains("`main` (ours)"),
            "prompt should mention ours branch"
        );
        assert!(
            text.contains("`dev` (theirs)"),
            "prompt should mention theirs branch"
        );
        // Single file, so "file" not "files"
        assert!(
            text.contains("file directly"),
            "single file should use singular 'file'"
        );

        let (resource_a, _) = expect_resource_block(&blocks[1]);
        let (resource_b, _) = expect_resource_block(&blocks[2]);
        assert!(
            resource_a.contains("fn a()"),
            "first resource should contain first conflict"
        );
        assert!(
            resource_b.contains("fn b()"),
            "second resource should contain second conflict"
        );
    }

    #[test]
    fn test_build_conflict_resolution_prompt_multiple_conflicts_different_files() {
        let conflicts = vec![
            ConflictContent {
                file_path: "src/a.rs".to_string(),
                conflict_text: "<<<<<<< main\nA\n=======\nB\n>>>>>>> dev".to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
            ConflictContent {
                file_path: "src/b.rs".to_string(),
                conflict_text: "<<<<<<< main\nC\n=======\nD\n>>>>>>> dev".to_string(),
                ours_branch_name: "main".to_string(),
                theirs_branch_name: "dev".to_string(),
            },
        ];

        let blocks = build_conflict_resolution_prompt(&conflicts);
        // 1 Text instruction + 2 Resource blocks
        assert_eq!(blocks.len(), 3, "expected 1 text + 2 resource blocks");

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("files directly"),
            "multiple files should use plural 'files'"
        );

        let (_, uri_a) = expect_resource_block(&blocks[1]);
        let (_, uri_b) = expect_resource_block(&blocks[2]);
        assert!(
            uri_a.contains("a.rs"),
            "first resource URI should reference a.rs"
        );
        assert!(
            uri_b.contains("b.rs"),
            "second resource URI should reference b.rs"
        );
    }

    #[test]
    fn test_build_conflicted_files_resolution_prompt_file_paths_only() {
        let file_paths = vec![
            "src/main.rs".to_string(),
            "src/lib.rs".to_string(),
            "tests/integration.rs".to_string(),
        ];

        let blocks = build_conflicted_files_resolution_prompt(&file_paths);
        // 1 instruction Text block + (ResourceLink + newline Text) per file
        assert_eq!(
            blocks.len(),
            1 + (file_paths.len() * 2),
            "expected instruction text plus resource links and separators"
        );

        let text = expect_text_block(&blocks[0]);
        assert!(
            text.contains("unresolved merge conflicts"),
            "prompt should describe the task"
        );
        assert!(
            text.contains("conflict markers"),
            "prompt should mention conflict markers"
        );

        for (index, path) in file_paths.iter().enumerate() {
            let link_index = 1 + (index * 2);
            let newline_index = link_index + 1;

            match &blocks[link_index] {
                acp::ContentBlock::ResourceLink(link) => {
                    assert!(
                        link.uri.contains("file://"),
                        "resource link URI should use file scheme"
                    );
                    assert!(
                        link.uri.contains(path),
                        "resource link URI should reference file path: {path}"
                    );
                }
                other => panic!(
                    "expected ResourceLink block at index {}, got {:?}",
                    link_index, other
                ),
            }

            let separator = expect_text_block(&blocks[newline_index]);
            assert_eq!(
                separator, "\n",
                "expected newline separator after each file"
            );
        }
    }

    #[test]
    fn test_build_conflict_resolution_prompt_empty_conflicts() {
        let blocks = build_conflict_resolution_prompt(&[]);
        assert!(
            blocks.is_empty(),
            "empty conflicts should produce no blocks, got {} blocks",
            blocks.len()
        );
    }

    #[test]
    fn test_build_conflicted_files_resolution_prompt_empty_paths() {
        let blocks = build_conflicted_files_resolution_prompt(&[]);
        assert!(
            blocks.is_empty(),
            "empty paths should produce no blocks, got {} blocks",
            blocks.len()
        );
    }

    #[test]
    fn test_conflict_resource_block_structure() {
        let conflict = ConflictContent {
            file_path: "src/utils.rs".to_string(),
            conflict_text: "<<<<<<< HEAD\nold code\n=======\nnew code\n>>>>>>> branch".to_string(),
            ours_branch_name: "HEAD".to_string(),
            theirs_branch_name: "branch".to_string(),
        };

        let block = conflict_resource_block(&conflict);
        let (text, uri) = expect_resource_block(&block);

        assert_eq!(
            text, conflict.conflict_text,
            "resource text should be the raw conflict"
        );
        assert!(
            uri.starts_with("zed:///agent/merge-conflict"),
            "URI should use the zed merge-conflict scheme, got: {uri}"
        );
        assert!(uri.contains("utils.rs"), "URI should encode the file path");
    }

    async fn setup_panel(cx: &mut TestAppContext) -> (Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx))
        });

        (panel, cx)
    }

    fn native_thread_key(session_id: &acp::SessionId) -> AgentThreadKey {
        AgentThreadKey {
            agent_type: AgentType::NativeAgent,
            session_id: session_id.clone(),
        }
    }

    fn agent_diff_workspace_state(
        panel: &Entity<AgentPanel>,
        cx: &mut VisualTestContext,
    ) -> (Vec<AgentThreadKey>, Option<AgentThreadKey>) {
        let workspace = panel.read_with(cx, |panel, _cx| panel.workspace.clone());

        cx.update(|_, cx| {
            let agent_diff = AgentDiff::global_for_test(cx);
            agent_diff.read_with(cx, |agent_diff, _cx| {
                (
                    agent_diff.tracked_thread_keys_for_workspace(&workspace),
                    agent_diff.active_thread_key_for_workspace(&workspace),
                )
            })
        })
    }

    fn make_db_thread(title: &str) -> agent::DbThread {
        agent::DbThread {
            title: title.to_string().into(),
            messages: Vec::new(),
            updated_at: Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
            detailed_summary: None,
            initial_project_snapshot: None,
            cumulative_token_usage: Default::default(),
            request_token_usage: Default::default(),
            model: None,
            profile: None,
            imported: false,
            subagent_context: None,
            speed: None,
            thinking_enabled: false,
            thinking_effort: None,
            draft_prompt: None,
            ui_scroll_position: None,
        }
    }

    struct CountingFailingAgentServer {
        connect_attempts: Arc<AtomicUsize>,
        name: SharedString,
    }

    impl CountingFailingAgentServer {
        fn new(name: impl Into<SharedString>, connect_attempts: Arc<AtomicUsize>) -> Self {
            Self {
                connect_attempts,
                name: name.into(),
            }
        }
    }

    impl AgentServer for CountingFailingAgentServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::AiOpenAi
        }

        fn name(&self) -> SharedString {
            self.name.clone()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<gpui::Result<Rc<dyn acp_thread::AgentConnection>>> {
            self.connect_attempts.fetch_add(1, Ordering::SeqCst);
            Task::ready(Err(anyhow!("boom")))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    struct PendingAgentServer;

    impl AgentServer for PendingAgentServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::Ai
        }

        fn name(&self) -> SharedString {
            "Pending".into()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            cx: &mut App,
        ) -> Task<gpui::Result<Rc<dyn acp_thread::AgentConnection>>> {
            cx.foreground_executor().spawn(async move {
                future::pending::<gpui::Result<Rc<dyn acp_thread::AgentConnection>>>().await
            })
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[gpui::test]
    async fn test_open_tabs_persist_when_navigating_away(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);

        // Send a chunk to keep thread A generating (don't end the turn).
        cx.update(|_, cx| {
            connection_a.send_update(
                session_id_a.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("chunk".into())),
                cx,
            );
        });
        cx.run_until_parked();

        // Verify thread A is generating.
        panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            assert_eq!(thread.read(cx).status(), ThreadStatus::Generating);
            assert_eq!(
                panel.open_agent_tab_session_ids_for_tests(),
                vec![session_id_a.clone()]
            );
        });

        // Open a new thread B — thread A should remain open as an inactive tab.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);

        panel.read_with(&cx, |panel, _cx| {
            let open_tabs = panel.open_agent_tab_session_ids_for_tests();
            assert!(
                open_tabs.contains(&session_id_a),
                "thread A should still be present in open tabs"
            );
            assert_eq!(open_tabs.len(), 2, "both thread tabs should remain open");
        });
    }

    #[gpui::test]
    async fn test_agent_diff_tracked_threads_follow_tab_open_close(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        let (tracked_threads, active_thread) = agent_diff_workspace_state(&panel, &mut cx);
        assert_eq!(
            tracked_threads,
            vec![native_thread_key(&session_id_a)],
            "opening the first tab should register exactly one tracked ACP thread",
        );
        assert_eq!(
            active_thread,
            Some(native_thread_key(&session_id_a)),
            "the first open tab should become the AgentDiff foreground thread",
        );

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        let (tracked_threads, active_thread) = agent_diff_workspace_state(&panel, &mut cx);
        assert_eq!(
            tracked_threads,
            vec![
                native_thread_key(&session_id_a),
                native_thread_key(&session_id_b)
            ],
            "opening a second tab should keep both ACP threads tracked in AgentDiff order",
        );
        assert_eq!(
            active_thread,
            Some(native_thread_key(&session_id_b)),
            "the newest active tab should become the AgentDiff foreground thread",
        );

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_agent_tab_for_tests(&session_id_a, window, cx);
        });

        let (tracked_threads, active_thread) = agent_diff_workspace_state(&panel, &mut cx);
        assert_eq!(
            tracked_threads,
            vec![native_thread_key(&session_id_b)],
            "closing an inactive tab should remove only that tracked thread from AgentDiff",
        );
        assert_eq!(
            active_thread,
            Some(native_thread_key(&session_id_b)),
            "closing an inactive tab must not disturb the foreground AgentDiff thread",
        );
    }

    #[gpui::test]
    async fn test_idle_thread_stays_open_when_navigating_away(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connection_a = StubAgentConnection::new();
        connection_a.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        open_thread_with_connection(&panel, connection_a, &mut cx);
        send_message(&panel, &mut cx);

        let weak_view_a = panel.read_with(&cx, |panel, cx| {
            panel.active_connection_view(cx).unwrap().downgrade()
        });

        // Thread A should be idle (auto-completed via set_next_prompt_updates).
        panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            assert_eq!(thread.read(cx).status(), ThreadStatus::Idle);
        });

        // Open a new thread B — thread A should stay open as an inactive tab.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);

        panel.read_with(&cx, |panel, _cx| {
            let open_tabs = panel.open_agent_tab_session_ids_for_tests();
            assert!(
                !open_tabs.is_empty(),
                "idle thread A should remain present in open tabs"
            );
        });

        assert!(
            weak_view_a.upgrade().is_some(),
            "idle ConnectionView should remain alive while its tab stays open"
        );
    }

    #[gpui::test]
    async fn test_worktree_changes_refresh_work_dirs_for_idle_background_threads(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        let project = Project::test(fs.clone(), [path!("/project_a").as_ref()], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx))
        });

        let connection_a = StubAgentConnection::new();
        connection_a.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("Response".into()),
        )]);
        open_thread_with_connection(&panel, connection_a, &mut cx);
        send_message(&panel, &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        let initial_a_paths = panel.read_with(&cx, |panel, cx| {
            panel
                .active_agent_thread(cx)
                .unwrap()
                .read(cx)
                .work_dirs()
                .unwrap()
                .ordered_paths()
                .cloned()
                .collect::<Vec<_>>()
        });
        assert_eq!(initial_a_paths, vec![PathBuf::from("/project_a")]);

        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        let thread_a: Entity<AcpThread> = panel.read_with(&cx, |panel, cx| {
            let server_view = panel
                .iter_agent_tabs()
                .find(|tab| {
                    tab.server_view.read(cx).item_session_id(cx) == Some(session_id_a.clone())
                })
                .unwrap()
                .server_view
                .clone();
            server_view
                .read(cx)
                .thread_view(&session_id_a)
                .unwrap()
                .read(cx)
                .thread
                .clone()
        });

        let thread_b: Entity<AcpThread> =
            panel.read_with(&cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
        assert_eq!(
            thread_b.read_with(&cx, |thread, _| thread.session_id().clone()),
            session_id_b
        );

        fs.insert_tree("/project_b", json!({ "other.txt": "" }))
            .await;
        let (new_worktree, _) = project
            .update(&mut cx, |project, cx| {
                project.find_or_create_worktree("/project_b", true, cx)
            })
            .await
            .unwrap();
        cx.read(|cx| new_worktree.read(cx).as_local().unwrap().scan_complete())
            .await;
        cx.run_until_parked();

        let mut updated_a_paths = thread_a.read_with(&cx, |thread, _| {
            thread
                .work_dirs()
                .unwrap()
                .ordered_paths()
                .cloned()
                .collect::<Vec<_>>()
        });
        updated_a_paths.sort();
        assert_eq!(
            updated_a_paths,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "idle background thread should refresh its work_dirs when worktrees change",
        );

        let mut updated_b_paths = thread_b.read_with(&cx, |thread, _| {
            thread
                .work_dirs()
                .unwrap()
                .ordered_paths()
                .cloned()
                .collect::<Vec<_>>()
        });
        updated_b_paths.sort();
        assert_eq!(
            updated_b_paths,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "active thread should also refresh its work_dirs when worktrees change",
        );
    }

    #[gpui::test]
    async fn test_reopening_same_agent_after_failed_start_creates_new_attempt(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let connect_attempts = Arc::new(AtomicUsize::new(0));
        let server = Rc::new(CountingFailingAgentServer::new(
            "Codex CLI",
            connect_attempts.clone(),
        ));

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_external_thread_with_server(server.clone(), window, cx);
        });

        let first_view = panel
            .read_with(&cx, |panel, cx| panel.active_thread_view_for_tests(cx))
            .expect("first failed attempt should create a connection view");

        cx.run_until_parked();

        first_view.read_with(&cx, |view, _cx| {
            assert!(
                view.is_permanent_load_error(),
                "first attempt should end in a permanent load error",
            );
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.open_agent_tabs.is_empty(),
                "failed orphan tab should be closed after the load error",
            );
            assert!(
                matches!(panel.active_view, ActiveView::Uninitialized),
                "closing the failed tab should leave the panel uninitialized",
            );
        });

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel
                    .connection_store()
                    .read(cx)
                    .entry(&Agent::Custom {
                        name: SharedString::from("Codex CLI"),
                    })
                    .is_none(),
                "auto-closing the failed orphan tab should leave no cached connection entry",
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_external_thread_with_server(server.clone(), window, cx);
        });

        let second_view = panel
            .read_with(&cx, |panel, cx| panel.active_thread_view_for_tests(cx))
            .expect("reopening the same agent should create a new connection view");

        assert_ne!(
            first_view.entity_id(),
            second_view.entity_id(),
            "reopening should not reuse the failed connection view",
        );

        cx.run_until_parked();

        second_view.read_with(&cx, |view, _cx| {
            assert!(
                view.is_permanent_load_error(),
                "second attempt should also surface the load error",
            );
        });

        assert_eq!(
            connect_attempts.load(Ordering::SeqCst),
            2,
            "reopening the same agent should trigger a fresh connect attempt",
        );
    }

    #[gpui::test]
    async fn test_open_tab_reactivated_via_load(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel.read_with(&cx, |panel, _cx| panel.workspace.clone());

        let connection_a = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);

        // Keep thread A generating.
        cx.update(|_, cx| {
            connection_a.send_update(
                session_id_a.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new("chunk".into())),
                cx,
            );
        });
        cx.run_until_parked();

        // Open thread B — thread A remains open as an inactive tab.
        let connection_b = StubAgentConnection::new();
        open_thread_with_connection(&panel, connection_b, &mut cx);

        let session_id_b = active_session_id(&panel, &cx);

        panel.read_with(&cx, |panel, _cx| {
            let open_tabs = panel.open_agent_tab_session_ids_for_tests();
            assert!(open_tabs.contains(&session_id_a));
            assert!(open_tabs.contains(&session_id_b));
        });

        // Force the panel's selected agent out of sync, then reactivate thread A via its
        // explicit agent key. The existing tab should still be reused.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_agent_type = AgentType::NativeAgent;
            panel.restore_panel_agent_thread(
                Agent::Custom {
                    name: SharedString::new_static("Test"),
                },
                session_id_a.clone(),
                None,
                None,
                true,
                window,
                cx,
            );
        });

        // Thread A should now be the active view while both tabs stay open.
        let active_session = active_session_id(&panel, &cx);
        assert_eq!(
            active_session, session_id_a,
            "thread A should be the active thread after reactivation"
        );

        panel.read_with(&cx, |panel, _cx| {
            let open_tabs = panel.open_agent_tab_session_ids_for_tests();
            assert!(
                open_tabs.contains(&session_id_a),
                "reactivated thread A should still be present in open tabs"
            );
            assert!(
                open_tabs.contains(&session_id_b),
                "thread B should remain present as another open tab"
            );
            assert_eq!(
                panel.selected_agent_type,
                AgentType::Custom {
                    name: SharedString::new_static("Test"),
                },
                "reactivating via load_agent_thread should restore the thread's actual agent",
            );
        });

        cx.update(|_, cx| {
            assert_eq!(
                AgentDiff::active_thread_session_id_for_workspace(&workspace, cx),
                Some(session_id_a.clone()),
                "AgentDiff should track the reactivated tab's thread",
            );
        });
    }

    #[gpui::test]
    async fn test_workspace_agent_tab_can_return_to_panel(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id = active_session_id(&panel, &cx);

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("workspace should still exist");
        let panel_pane = panel.read_with(&cx, |panel, _cx| panel.active_pane.clone());
        let workspace_pane =
            workspace.read_with(&cx, |workspace, _cx| workspace.active_pane().clone());

        workspace_pane.update_in(&mut cx, |workspace_pane, window, cx| {
            let dragged_tab = panel_pane.read_with(cx, |pane, _cx| DraggedTab {
                pane: panel_pane.clone(),
                item: pane
                    .active_item()
                    .expect("panel should have an active agent thread item")
                    .boxed_clone(),
                ix: pane.active_item_index(),
                detail: 0,
                is_active: true,
            });

            workspace_pane.handle_tab_drop(
                &dragged_tab,
                workspace_pane.items_len(),
                false,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                matches!(panel.active_view, ActiveView::Uninitialized),
                "moving the thread tab out of the panel should leave it uninitialized",
            );
        });

        let dragged_tab = workspace_pane.read_with(&cx, |pane, _cx| DraggedTab {
            pane: workspace_pane.clone(),
            item: pane
                .active_item()
                .expect("workspace should now host the agent thread item")
                .boxed_clone(),
            ix: pane.active_item_index(),
            detail: 0,
            is_active: true,
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.restore_workspace_agent_tab(&dragged_tab, window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            active_session_id(&panel, &cx),
            session_id,
            "dropping the workspace tab back should reactivate the same agent thread",
        );

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                !matches!(panel.active_view, ActiveView::Uninitialized),
                "returning the thread tab should restore a visible panel view",
            );
        });
    }

    #[gpui::test]
    async fn test_open_agent_workspace_moves_thread_item_instead_of_cloning_view(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id = active_session_id(&panel, &cx);

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("workspace should still exist");
        let panel_pane = panel.read_with(&cx, |panel, _cx| panel.active_pane.clone());
        let workspace_pane =
            workspace.read_with(&cx, |workspace, _cx| workspace.active_pane().clone());

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_or_focus_workspace_agent_thread(window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            panel_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            0,
            "opening the workspace tab should move the item out of the panel pane",
        );
        assert_eq!(
            workspace_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            1,
            "the workspace should host the moved agent tab exactly once",
        );

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                matches!(panel.active_view, ActiveView::Uninitialized),
                "after moving the thread to the workspace, the panel should not keep rendering it",
            );
        });

        let workspace_item_session = workspace_pane.read_with(&cx, |pane, cx| {
            pane.active_item()
                .and_then(|item| item.downcast::<AgentThreadItem>())
                .map(|item| item.read(cx).connection_view())
                .and_then(|connection_view| connection_view.read(cx).item_session_id(cx))
        });
        assert_eq!(
            workspace_item_session,
            Some(session_id),
            "the workspace tab should reference the original thread session",
        );
    }

    #[gpui::test]
    async fn test_history_entry_opens_existing_session_in_workspace_instead_of_panel(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id = active_session_id(&panel, &cx);

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("workspace should still exist");
        let panel_pane = panel.read_with(&cx, |panel, _cx| panel.active_pane.clone());
        let workspace_pane =
            workspace.read_with(&cx, |workspace, _cx| workspace.active_pane().clone());

        let entry = AgentSessionInfo::new(session_id.clone());
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_history_entry_in_workspace(
                Agent::Custom {
                    name: SharedString::new_static("Test"),
                },
                &entry,
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        assert_eq!(
            panel_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            0,
            "opening a history entry should move the existing session out of the panel pane",
        );
        assert_eq!(
            workspace_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            1,
            "the workspace should host the history-opened agent tab exactly once",
        );

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                matches!(panel.active_view, ActiveView::Uninitialized),
                "after opening a history entry into the workspace, the panel should stop rendering the thread",
            );
        });

        let workspace_item_session = workspace_pane.read_with(&cx, |pane, cx| {
            pane.active_item()
                .and_then(|item| item.downcast::<AgentThreadItem>())
                .map(|item| item.read(cx).connection_view())
                .and_then(|connection_view| connection_view.read(cx).item_session_id(cx))
        });
        assert_eq!(
            workspace_item_session,
            Some(session_id),
            "the workspace tab opened from history should reference the original thread session",
        );
    }

    #[gpui::test]
    async fn test_history_entry_focuses_existing_workspace_item_without_duplication(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("workspace should still exist");
        let panel_pane = panel.read_with(&cx, |panel, _cx| panel.active_pane.clone());
        let workspace_pane =
            workspace.read_with(&cx, |workspace, _cx| workspace.active_pane().clone());

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_or_focus_workspace_agent_thread(window, cx);
        });
        cx.run_until_parked();

        let workspace_item_a = workspace_pane.read_with(&cx, |pane, _cx| {
            pane.active_item()
                .expect("workspace should host thread A")
                .item_id()
        });

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_or_focus_workspace_agent_thread(window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            workspace_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            2,
            "the workspace should contain both moved sessions before focusing history",
        );

        let entry = AgentSessionInfo::new(session_id_a.clone());
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_history_entry_in_workspace(
                Agent::Custom {
                    name: SharedString::new_static("Test"),
                },
                &entry,
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        assert_eq!(
            workspace_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            2,
            "focusing an already-open workspace history item should not duplicate tabs",
        );
        assert_eq!(
            panel_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            0,
            "reopening a workspace-owned history item should not recreate a panel-hosted copy",
        );

        let (active_workspace_session, active_workspace_item_id) =
            workspace_pane.read_with(&cx, |pane, cx| {
                let item = pane
                    .active_item()
                    .and_then(|item| item.downcast::<AgentThreadItem>())
                    .expect("workspace should keep an active agent item");
                let session_id = item
                    .read(cx)
                    .connection_view()
                    .read(cx)
                    .item_session_id(cx)
                    .expect("active workspace item should expose its session id");
                (session_id, item.entity_id())
            });

        assert_eq!(
            active_workspace_session, session_id_a,
            "history reopening should focus the existing workspace item for the requested session",
        );
        assert_eq!(
            active_workspace_item_id, workspace_item_a,
            "history reopening should reuse the original workspace item instead of cloning it",
        );

        let workspace_sessions = workspace_pane.read_with(&cx, |pane, cx| {
            pane.items()
                .filter_map(|item| {
                    let item = item.downcast::<AgentThreadItem>()?;
                    item.read(cx).connection_view().read(cx).item_session_id(cx)
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            workspace_sessions,
            vec![session_id_a, session_id_b],
            "the workspace should keep the original two sessions after focusing history",
        );
    }

    #[gpui::test]
    async fn test_recent_empty_state_entry_opens_workspace_thread_without_panel_duplicate(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel
            .read_with(&cx, |panel, _cx| panel.workspace.upgrade())
            .expect("workspace should still exist");
        let panel_pane = panel.read_with(&cx, |panel, _cx| panel.active_pane.clone());
        let workspace_pane =
            workspace.read_with(&cx, |workspace, _cx| workspace.active_pane().clone());

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_or_focus_workspace_agent_thread(window, cx);
        });
        cx.run_until_parked();

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        let recent_entry = AgentSessionInfo::new(session_id_a.clone());
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_history_entry_in_workspace(
                Agent::Custom {
                    name: SharedString::new_static("Test"),
                },
                &recent_entry,
                true,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        assert_eq!(
            workspace_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            1,
            "clicking Recent should focus the existing workspace thread instead of cloning it",
        );
        assert_eq!(
            panel_pane.read_with(&cx, |pane, _cx| pane.items_len()),
            1,
            "clicking Recent should not create a duplicate panel-hosted copy of the reopened thread",
        );

        let active_workspace_session = workspace_pane.read_with(&cx, |pane, cx| {
            pane.active_item()
                .and_then(|item| item.downcast::<AgentThreadItem>())
                .and_then(|item| item.read(cx).connection_view().read(cx).item_session_id(cx))
        });
        assert_eq!(
            active_workspace_session,
            Some(session_id_a),
            "clicking Recent should focus the workspace thread referenced by the entry",
        );

        let active_panel_session = panel_pane.read_with(&cx, |pane, cx| {
            pane.active_item()
                .and_then(|item| item.downcast::<AgentThreadItem>())
                .and_then(|item| item.read(cx).connection_view().read(cx).item_session_id(cx))
        });
        assert_eq!(
            active_panel_session,
            Some(session_id_b),
            "reopening from the Recent path should leave the current panel-hosted thread in place",
        );
    }

    #[gpui::test]
    async fn test_native_history_uses_thread_store_without_live_connection_entry(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;
        cx.run_until_parked();

        let thread_store = panel.read_with(&cx, |panel, _cx| panel.thread_store.clone());
        let session_id = acp::SessionId::new("native-history-session");
        let save_task = thread_store.update(&mut cx, |store, cx| {
            store.save_thread(
                session_id.clone(),
                make_db_thread("Native history thread"),
                util::path_list::PathList::default(),
                cx,
            )
        });
        save_task.await.expect("thread should be saved");
        cx.run_until_parked();

        let stored_sessions = thread_store.read_with(&cx, |store, _cx| {
            store
                .entries()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            stored_sessions,
            vec![session_id.clone()],
            "the saved native thread should be present in ThreadStore before opening history",
        );

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel
                    .connection_store()
                    .read(cx)
                    .entry(&Agent::NativeAgent)
                    .is_none(),
                "the native history test should not rely on a live native connection entry",
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_agent_type = AgentType::NativeAgent;
            panel.open_history_for_tests(window, cx);
        });
        cx.run_until_parked();

        let history_view = panel.read_with(&cx, |panel, _cx| match &panel.active_view {
            ActiveView::History {
                history: History::AgentThreads { view, .. },
            } => view.clone(),
            _ => panic!("expected the panel to open native history"),
        });

        history_view.read_with(&cx, |view, cx| {
            let sessions = view.history().read(cx).sessions().to_vec();
            assert_eq!(
                sessions.len(),
                1,
                "native history should expose the saved thread"
            );
            assert_eq!(
                sessions[0].session_id, session_id,
                "native history should be sourced from ThreadStore even without a connection entry",
            );
        });
    }

    #[gpui::test]
    async fn test_workspace_agent_tab_consumes_same_pane_file_tab_drop(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                "src": {
                    "main.rs": "fn main() {}\n"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let buffer_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("project/src/main.rs", cx)
            })
            .expect("project path should exist");

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .expect("workspace should exist");

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_or_focus_workspace_agent_thread(window, cx);
        });
        cx.run_until_parked();

        let workspace_pane =
            workspace.read_with(&cx, |workspace, _cx| workspace.active_pane().clone());

        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_buffer(buffer_path.clone(), cx)
            })
            .await
            .expect("buffer should open");
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        workspace_pane.update_in(&mut cx, |pane, window, cx| {
            assert_eq!(
                pane.items_len(),
                2,
                "pane should contain agent tab and editor tab"
            );
            assert!(
                pane.item_for_index(0)
                    .and_then(|item| item.downcast::<AgentThreadItem>())
                    .is_some(),
                "agent thread item should remain the first tab",
            );
            assert!(
                pane.item_for_index(1)
                    .and_then(|item| item.downcast::<Editor>())
                    .is_some(),
                "editor should be the second tab before the drop",
            );

            pane.activate_item(0, true, true, window, cx);

            let dragged_tab = DraggedTab {
                pane: workspace_pane.clone(),
                item: pane
                    .item_for_index(1)
                    .expect("editor tab should exist")
                    .boxed_clone(),
                ix: 1,
                detail: 0,
                is_active: false,
            };

            pane.handle_tab_drop(&dragged_tab, pane.active_item_index(), true, window, cx);
        });
        cx.run_until_parked();

        workspace_pane.read_with(&cx, |pane, cx| {
            assert_eq!(pane.items_len(), 2, "drop should not move or close tabs");
            assert_eq!(
                pane.active_item_index(),
                0,
                "agent tab should stay active after consuming the drop",
            );
            assert!(
                pane.item_for_index(0)
                    .and_then(|item| item.downcast::<AgentThreadItem>())
                    .is_some(),
                "agent thread item should still be the first tab after the drop",
            );
            assert!(
                pane.item_for_index(1)
                    .and_then(|item| item.downcast::<Editor>())
                    .is_some(),
                "editor tab should remain in place after the drop",
            );

            let session_id = pane
                .item_for_index(0)
                .and_then(|item| item.downcast::<AgentThreadItem>())
                .map(|item| item.read(cx).connection_view())
                .and_then(|connection_view| connection_view.read(cx).item_session_id(cx));
            assert!(
                session_id.is_some(),
                "agent tab should still resolve to the thread"
            );
        });
    }

    #[gpui::test]
    async fn test_closing_active_tab_activates_neighbor(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_agent_tab_for_tests(&session_id_b, window, cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            let open_tabs = panel.open_agent_tab_session_ids_for_tests();
            assert_eq!(open_tabs, vec![session_id_a.clone()]);
        });

        assert_eq!(
            active_session_id(&panel, &cx),
            session_id_a,
            "closing the active tab should activate the remaining neighbor",
        );
    }

    #[gpui::test]
    async fn test_active_tab_stays_foreground_while_history_or_settings_are_open(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_history_for_tests(window, cx);
        });

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel.is_background_thread(&session_id_a, &AgentType::NativeAgent, cx),
                "the inactive tab should stay marked as background while history is open",
            );
            assert!(
                !panel.is_background_thread(&session_id_b, &AgentType::NativeAgent, cx),
                "the active underlying tab should stay foreground while history is open",
            );
        });

        let (tracked_threads, active_thread) = agent_diff_workspace_state(&panel, &mut cx);
        assert_eq!(
            tracked_threads,
            vec![
                native_thread_key(&session_id_a),
                native_thread_key(&session_id_b)
            ],
            "opening history should not clear AgentDiff tracked ACP threads",
        );
        assert_eq!(
            active_thread,
            Some(native_thread_key(&session_id_b)),
            "opening history should preserve the underlying foreground AgentDiff thread",
        );

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_configuration(window, cx);
        });

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel.is_background_thread(&session_id_a, &AgentType::NativeAgent, cx),
                "the inactive tab should stay marked as background while settings are open",
            );
            assert!(
                !panel.is_background_thread(&session_id_b, &AgentType::NativeAgent, cx),
                "the active underlying tab should stay foreground while settings are open",
            );
        });

        let (tracked_threads, active_thread) = agent_diff_workspace_state(&panel, &mut cx);
        assert_eq!(
            tracked_threads,
            vec![
                native_thread_key(&session_id_a),
                native_thread_key(&session_id_b)
            ],
            "opening settings should not clear AgentDiff tracked ACP threads",
        );
        assert_eq!(
            active_thread,
            Some(native_thread_key(&session_id_b)),
            "opening settings should preserve the underlying foreground AgentDiff thread",
        );
    }

    #[gpui::test]
    async fn test_load_restores_agent_diff_workspace_threads(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let workspace = panel.read_with(&cx, |panel, _cx| panel.workspace.clone());

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.update(&mut cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        let prompt_builder = Arc::new(prompt_store::PromptBuilder::new(None).unwrap());
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel = AgentPanel::load(workspace, prompt_builder, async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        let (tracked_threads, active_thread) = agent_diff_workspace_state(&loaded_panel, &mut cx);
        assert_eq!(
            tracked_threads,
            vec![
                native_thread_key(&session_id_a),
                native_thread_key(&session_id_b)
            ],
            "loading a serialized panel should rebuild the full tracked ACP thread set in AgentDiff",
        );
        assert_eq!(
            active_thread,
            Some(native_thread_key(&session_id_b)),
            "loading a serialized panel should restore the AgentDiff foreground thread",
        );
    }

    #[gpui::test]
    async fn test_same_agent_tabs_get_distinct_fallback_titles(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.read_with(&cx, |panel, cx| {
            let titles = panel
                .open_agent_tabs
                .iter()
                .map(|tab| panel.agent_tab_display_title(tab, cx))
                .collect::<Vec<_>>();

            assert_eq!(titles.len(), 2, "expected two open agent tabs");
            assert_ne!(
                titles[0], titles[1],
                "same-agent untitled tabs should use distinct fallback labels",
            );
            assert_eq!(
                titles[0],
                SharedString::from(format!(
                    "Agent ({})",
                    session_id_a
                        .0
                        .as_ref()
                        .chars()
                        .rev()
                        .take(6)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<String>()
                )),
            );
            assert_eq!(
                titles[1],
                SharedString::from(format!(
                    "Agent ({})",
                    session_id_b
                        .0
                        .as_ref()
                        .chars()
                        .rev()
                        .take(6)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<String>()
                )),
            );
        });
    }

    #[gpui::test]
    async fn test_closing_last_tab_returns_to_uninitialized(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id = active_session_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_agent_tab_for_tests(&session_id, window, cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            assert!(panel.open_agent_tabs.is_empty());
            assert!(matches!(panel.active_view, ActiveView::Uninitialized));
        });
    }

    #[gpui::test]
    async fn test_closing_valid_tab_keeps_cached_connection(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id = active_session_id(&panel, &cx);

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel
                    .connection_store()
                    .read(cx)
                    .entry(&Agent::NativeAgent)
                    .is_some(),
                "a connected native thread should reuse the cached native connection",
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_agent_tab_for_tests(&session_id, window, cx);
        });

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel
                    .connection_store()
                    .read(cx)
                    .entry(&Agent::NativeAgent)
                    .is_some(),
                "closing a tab with a stable session must not invalidate the cached connection",
            );
            assert!(panel.open_agent_tabs.is_empty());
            assert!(matches!(panel.active_view, ActiveView::Uninitialized));
        });
    }

    #[gpui::test]
    async fn test_closing_orphan_tab_invalidates_cached_connection(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_external_thread_with_server(Rc::new(PendingAgentServer), window, cx);
        });

        let orphan_agent = Agent::Custom {
            name: SharedString::from("Pending"),
        };

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel
                    .connection_store()
                    .read(cx)
                    .entry(&orphan_agent)
                    .is_some(),
                "opening an orphan tab should create a cached connection entry",
            );
            assert!(
                panel.open_agent_tabs.iter().any(|tab| {
                    tab.agent_type
                        == AgentType::Custom {
                            name: SharedString::from("Pending"),
                        }
                        && tab.key.is_none()
                }),
                "the pending tab should still be orphaned before manual close",
            );
        });

        let server_view_id = panel.read_with(&cx, |panel, cx| {
            panel
                .active_connection_view(cx)
                .expect("expected active connection view for orphan tab")
                .entity_id()
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_agent_tab_by_server_view_id(server_view_id, window, cx);
        });

        panel.read_with(&cx, |panel, cx| {
            assert!(
                panel
                    .connection_store()
                    .read(cx)
                    .entry(&orphan_agent)
                    .is_none(),
                "closing an orphan tab should invalidate its cached connection entry",
            );
            assert!(panel.open_agent_tabs.is_empty());
            assert!(matches!(panel.active_view, ActiveView::Uninitialized));
        });
    }

    #[gpui::test]
    async fn test_closing_inactive_tab_keeps_active_thread(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.close_agent_tab_for_tests(&session_id_a, window, cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.open_agent_tab_session_ids_for_tests(),
                vec![session_id_b.clone()],
            );
        });

        assert_eq!(
            active_session_id(&panel, &cx),
            session_id_b,
            "closing an inactive tab should keep the current active thread selected",
        );
    }

    #[gpui::test]
    async fn test_clicking_inactive_tab_reactivates_it(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);
        assert_ne!(session_id_a, session_id_b);

        cx.run_until_parked();

        let tab_selector = panel.read_with(&cx, |panel, _cx| {
            let first_tab = panel
                .open_agent_tabs
                .first()
                .expect("expected the first agent tab to exist");
            let tab_id = AgentPanel::agent_tab_element_id(&first_tab.server_view);
            Box::leak(format!("TAB-{tab_id}").into_boxed_str())
        });

        let tab_bounds = cx
            .debug_bounds(tab_selector)
            .expect("expected the first tab to be rendered");
        cx.simulate_click(tab_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            active_session_id(&panel, &cx),
            session_id_a,
            "clicking an inactive tab should reactivate its thread",
        );
    }

    #[gpui::test]
    async fn test_message_editor_resize_drag_stays_scoped_to_the_dragged_thread(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_panel(cx).await;

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        cx.dispatch_action(SplitRight);
        cx.run_until_parked();

        let (thread_view_a, thread_view_b) = panel.read_with(&cx, |panel, cx| {
            let open_thread_views = panel
                .open_agent_tabs
                .iter()
                .map(|tab| {
                    let thread_view = tab
                        .server_view
                        .read(cx)
                        .active_thread()
                        .cloned()
                        .expect("expected an active thread view");
                    (thread_view.read(cx).id.clone(), thread_view)
                })
                .collect::<Vec<_>>();

            let thread_view_a = open_thread_views
                .iter()
                .find(|(session_id, _)| *session_id == session_id_a)
                .map(|(_, thread_view)| thread_view.clone())
                .expect("expected the first thread view to stay open after splitting");
            let thread_view_b = open_thread_views
                .iter()
                .find(|(session_id, _)| *session_id == session_id_b)
                .map(|(_, thread_view)| thread_view.clone())
                .expect("expected the second thread view to move into the split pane");

            (thread_view_a, thread_view_b)
        });

        let owner_a = thread_view_a.entity_id();
        let drag_start_y = gpui::px(200.);
        let drag_end_y = drag_start_y - gpui::px(40.);

        cx.update(|_, cx| {
            thread_view_a.update(cx, |view, _| {
                view.message_editor_resize.conversation_height = Some(gpui::px(400.));
                view.message_editor_resize.body_height = Some(gpui::px(180.));
                view.message_editor_resize.drag_start_height = Some(gpui::px(180.));
                view.message_editor_resize.drag_start_y = Some(drag_start_y);
            });
            thread_view_b.update(cx, |view, _| {
                view.message_editor_resize.conversation_height = Some(gpui::px(400.));
                view.message_editor_resize.body_height = Some(gpui::px(180.));
                view.message_editor_resize.drag_start_height = Some(gpui::px(180.));
                view.message_editor_resize.drag_start_y = Some(drag_start_y);
            });
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            thread_view_a.update(cx, |view, cx| {
                view.resize_message_editor_from_drag_for_test(owner_a, drag_end_y, cx);
            });
            thread_view_b.update(cx, |view, cx| {
                view.resize_message_editor_from_drag_for_test(owner_a, drag_end_y, cx);
            });
        });

        thread_view_a.read_with(&cx, |view, _| {
            assert_eq!(
                view.manual_message_editor_height(),
                Some(gpui::px(220.)),
                "dragging the first resize handle should resize the first thread",
            );
        });
        thread_view_b.read_with(&cx, |view, _| {
            assert_eq!(
                view.manual_message_editor_height(),
                None,
                "dragging one thread's resize handle must not resize another visible thread",
            );
        });
    }

    #[gpui::test]
    async fn test_inline_review_persists_when_switching_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<agent_settings::AgentSettings>(None).clone();
                agent_settings.single_file_review = true;
                store.override_global(agent_settings);
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"file1": "abc\ndef\nghi"}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let buffer_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("test/file1", cx)
            })
            .unwrap();

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);
        let thread_a = panel.read_with(&cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
        let action_log_a = thread_a.read_with(&cx, |thread, _cx| thread.action_log().clone());

        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_buffer(buffer_path.clone(), cx)
            })
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi",
            "inline diff should be visible for the first tab",
        );

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);
        assert_ne!(session_id_a, session_id_b);

        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi",
            "switching tabs should keep background inline diffs visible",
        );

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.activate_item(&editor, true, true, window, cx);
        });
        workspace.update(&mut cx, |_, cx| {
            cx.dispatch_action(&Keep);
        });
        cx.run_until_parked();

        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "abc\ndEf\nghi",
            "keeping from the editor should still resolve the background tab's diff",
        );
        assert!(
            action_log_a
                .read_with(&cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "the reviewed diff should be cleared from the original thread",
        );
        cx.update(|_, cx| {
            assert_eq!(
                AgentDiff::active_thread_session_id_for_workspace(&workspace.downgrade(), cx),
                Some(session_id_b),
                "active review thread should still be the foreground tab",
            );
        });
    }

    #[gpui::test]
    async fn test_inline_review_keeps_diffs_for_different_files_across_tabs(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<agent_settings::AgentSettings>(None).clone();
                agent_settings.single_file_review = true;
                store.override_global(agent_settings);
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            json!({
                "file1": "abc\ndef\nghi",
                "file2": "jkl\nmno\npqr"
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let buffer_path1 = project
            .read_with(cx, |project, cx| {
                project.find_project_path("test/file1", cx)
            })
            .unwrap();
        let buffer_path2 = project
            .read_with(cx, |project, cx| {
                project.find_project_path("test/file2", cx)
            })
            .unwrap();

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let thread_a = panel.read_with(&cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
        let action_log_a = thread_a.read_with(&cx, |thread, _cx| thread.action_log().clone());

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);
        let thread_b = panel.read_with(&cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
        let action_log_b = thread_b.read_with(&cx, |thread, _cx| thread.action_log().clone());

        let buffer1 = project
            .update(&mut cx, |project, cx| {
                project.open_buffer(buffer_path1.clone(), cx)
            })
            .await
            .unwrap();
        let buffer2 = project
            .update(&mut cx, |project, cx| {
                project.open_buffer(buffer_path2.clone(), cx)
            })
            .await
            .unwrap();
        let editor1 = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer1.clone(), Some(project.clone()), window, cx)
        });
        let editor2 = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer2.clone(), Some(project.clone()), window, cx)
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor1.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(Box::new(editor2.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer1.clone(), cx));
            buffer1.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer1.clone(), cx));

            action_log_b.update(cx, |log, cx| log.buffer_read(buffer2.clone(), cx));
            buffer2.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(0, 1), "J")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer2.clone(), cx));
        });
        cx.run_until_parked();

        assert_eq!(
            editor1.read_with(&cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi",
            "the first file should keep its inline diff while another thread is active",
        );
        assert_eq!(
            editor2.read_with(&cx, |editor, cx| editor.text(cx)),
            "jkl\nJkl\nmno\npqr",
            "the second file should show the active thread's inline diff",
        );

        cx.update(|_, cx| {
            assert_eq!(
                AgentDiff::active_thread_session_id_for_workspace(&workspace.downgrade(), cx),
                Some(session_id_b),
            );
        });
    }

    #[gpui::test]
    async fn test_inline_review_selected_source_persists_when_switching_tabs(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<agent_settings::AgentSettings>(None).clone();
                agent_settings.single_file_review = true;
                store.override_global(agent_settings);
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"file1": "abc\ndef\nghi"}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let buffer_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("test/file1", cx)
            })
            .unwrap();

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_a = active_session_id(&panel, &cx);
        let thread_a = panel.read_with(&cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
        let action_log_a = thread_a.read_with(&cx, |thread, _cx| thread.action_log().clone());

        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let session_id_b = active_session_id(&panel, &cx);
        let thread_b = panel.read_with(&cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
        let action_log_b = thread_b.read_with(&cx, |thread, _cx| thread.action_log().clone());

        let buffer = project
            .update(&mut cx, |project, cx| {
                project.open_buffer(buffer_path.clone(), cx)
            })
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));

            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(0, 1), "A")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            AgentDiff::global_for_test(cx).update(cx, |agent_diff, cx| {
                agent_diff.select_review_source_for_editor(
                    &editor.downgrade(),
                    &AgentThreadKey {
                        agent_type: AgentType::NativeAgent,
                        session_id: session_id_b.clone(),
                    },
                    cx,
                );
            });
        });

        cx.update(|_, cx| {
            let selected_thread = AgentDiff::global_for_test(cx)
                .read(cx)
                .selected_review_thread_for_editor(&editor.downgrade(), cx)
                .expect("expected an explicitly selected source");
            assert_eq!(selected_thread.read(cx).session_id(), &session_id_b);
        });

        let tab_selector = panel.read_with(&cx, |panel, _cx| {
            let first_tab = panel
                .open_agent_tabs
                .first()
                .expect("expected the first agent tab to exist");
            let tab_id = AgentPanel::agent_tab_element_id(&first_tab.server_view);
            Box::leak(format!("TAB-{tab_id}").into_boxed_str())
        });

        let tab_bounds = cx
            .debug_bounds(tab_selector)
            .expect("expected the first tab to be rendered");
        cx.simulate_click(tab_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            active_session_id(&panel, &cx),
            session_id_a,
            "clicking the inactive tab should switch the active thread",
        );

        cx.update(|_, cx| {
            let selected_thread = AgentDiff::global_for_test(cx)
                .read(cx)
                .selected_review_thread_for_editor(&editor.downgrade(), cx)
                .expect("switching tabs should preserve the selected inline source");
            assert_eq!(selected_thread.read(cx).session_id(), &session_id_b);
        });

        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.activate_item(&editor, true, true, window, cx);
        });
        workspace.update(&mut cx, |_, cx| {
            cx.dispatch_action(&crate::Reject);
        });
        cx.run_until_parked();

        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi",
            "reject should still target the selected inline source after switching tabs",
        );
        assert!(
            !action_log_a
                .read_with(&cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "thread A should keep its change after rejecting thread B",
        );
        assert!(
            action_log_b
                .read_with(&cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "thread B should be cleared because it stayed selected across tab switches",
        );
    }

    #[gpui::test]
    async fn test_thread_target_local_project(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": {
                    "main.rs": "fn main() {}"
                }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Wait for the project to discover the git repository.
        cx.run_until_parked();

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        cx.run_until_parked();

        // Default thread target should be LocalProject.
        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                *panel.start_thread_in(),
                StartThreadIn::LocalProject,
                "default thread target should be LocalProject"
            );
        });

        // Start a new thread with the default LocalProject target.
        // Use StubAgentServer so the thread connects immediately in tests.
        panel.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        // MultiWorkspace should still have exactly one workspace (no worktree created).
        multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                assert_eq!(
                    multi_workspace.workspaces().len(),
                    1,
                    "LocalProject should not create a new workspace"
                );
            })
            .unwrap();

        // The thread should be active in the panel.
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.active_agent_thread(cx).is_some(),
                "a thread should be running in the current workspace"
            );
        });

        // The thread target should still be LocalProject (unchanged).
        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                *panel.start_thread_in(),
                StartThreadIn::LocalProject,
                "thread target should remain LocalProject"
            );
        });

        // No worktree creation status should be set.
        panel.read_with(cx, |panel, _cx| {
            assert!(
                panel.worktree_creation_status.is_none(),
                "no worktree creation should have occurred"
            );
        });
    }

    #[gpui::test]
    async fn test_thread_target_serialization_round_trip(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": {
                    "main.rs": "fn main() {}"
                }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Wait for the project to discover the git repository.
        cx.run_until_parked();

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        cx.run_until_parked();

        // Default should be LocalProject.
        panel.read_with(cx, |panel, _cx| {
            assert_eq!(*panel.start_thread_in(), StartThreadIn::LocalProject);
        });

        // Change thread target to NewWorktree.
        panel.update(cx, |panel, cx| {
            panel.set_start_thread_in(&StartThreadIn::NewWorktree, cx);
        });

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                *panel.start_thread_in(),
                StartThreadIn::NewWorktree,
                "thread target should be NewWorktree after set_thread_target"
            );
        });

        // Let serialization complete.
        cx.run_until_parked();

        // Load a fresh panel from the serialized data.
        let prompt_builder = Arc::new(prompt_store::PromptBuilder::new(None).unwrap());
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_panel =
            AgentPanel::load(workspace.downgrade(), prompt_builder.clone(), async_cx)
                .await
                .expect("panel load should succeed");
        cx.run_until_parked();

        loaded_panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                *panel.start_thread_in(),
                StartThreadIn::NewWorktree,
                "thread target should survive serialization round-trip"
            );
        });
    }

    #[gpui::test]
    async fn test_set_active_blocked_during_worktree_creation(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": {
                    "main.rs": "fn main() {}"
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let text_thread_store = cx.new(|cx| TextThreadStore::fake(project.clone(), cx));
            let panel =
                cx.new(|cx| AgentPanel::new(workspace, text_thread_store, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        cx.run_until_parked();

        // Simulate worktree creation in progress and reset to Uninitialized
        panel.update_in(cx, |panel, window, cx| {
            panel.worktree_creation_status = Some(WorktreeCreationStatus::Creating);
            panel.active_view = ActiveView::Uninitialized;
            Panel::set_active(panel, true, window, cx);
            assert!(
                matches!(panel.active_view, ActiveView::Uninitialized),
                "set_active should not create a thread while worktree is being created"
            );
        });

        // Clear the creation status and use open_external_thread_with_server
        // (which bypasses new_agent_thread) to verify the panel can transition
        // out of Uninitialized. We can't call set_active directly because
        // new_agent_thread requires full agent server infrastructure.
        panel.update_in(cx, |panel, window, cx| {
            panel.worktree_creation_status = None;
            panel.active_view = ActiveView::Uninitialized;
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert!(
                !matches!(panel.active_view, ActiveView::Uninitialized),
                "panel should transition out of Uninitialized once worktree creation is cleared"
            );
        });
    }

    #[test]
    fn test_deserialize_legacy_agent_type_variants() {
        assert_eq!(
            serde_json::from_str::<AgentType>(r#""ClaudeAgent""#).unwrap(),
            AgentType::Custom {
                name: CLAUDE_AGENT_NAME.into(),
            },
        );
        assert_eq!(
            serde_json::from_str::<AgentType>(r#""ClaudeCode""#).unwrap(),
            AgentType::Custom {
                name: CLAUDE_AGENT_NAME.into(),
            },
        );
        assert_eq!(
            serde_json::from_str::<AgentType>(r#""Codex""#).unwrap(),
            AgentType::Custom {
                name: CODEX_NAME.into(),
            },
        );
        assert_eq!(
            serde_json::from_str::<AgentType>(r#""Gemini""#).unwrap(),
            AgentType::Custom {
                name: GEMINI_NAME.into(),
            },
        );
    }

    #[test]
    fn test_deserialize_current_agent_type_variants() {
        assert_eq!(
            serde_json::from_str::<AgentType>(r#""NativeAgent""#).unwrap(),
            AgentType::NativeAgent,
        );
        assert_eq!(
            serde_json::from_str::<AgentType>(r#""TextThread""#).unwrap(),
            AgentType::TextThread,
        );
        assert_eq!(
            serde_json::from_str::<AgentType>(r#"{"Custom":{"name":"my-agent"}}"#).unwrap(),
            AgentType::Custom {
                name: "my-agent".into(),
            },
        );
    }

    #[test]
    fn test_deserialize_legacy_serialized_panel() {
        let json = serde_json::json!({
            "width": 300.0,
            "selected_agent": "ClaudeAgent",
            "last_active_thread": {
                "session_id": "test-session",
                "agent_type": "Codex",
            },
        });

        let panel: SerializedAgentPanel = serde_json::from_value(json).unwrap();
        assert_eq!(
            panel.selected_agent,
            Some(AgentType::Custom {
                name: CLAUDE_AGENT_NAME.into(),
            }),
        );
        let thread = panel.last_active_thread.unwrap();
        assert_eq!(
            thread.agent_type,
            AgentType::Custom {
                name: CODEX_NAME.into(),
            },
        );
    }
    #[gpui::test]
    async fn test_work_dirs_update_when_worktrees_change(cx: &mut TestAppContext) {
        use crate::thread_metadata_store::ThreadMetadataStore;

        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        // Set up a project with one worktree.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project_a", json!({ "file.txt": "" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project_a")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, None, window, cx))
        });

        // Open thread A and send a message. With empty next_prompt_updates it
        // stays generating, so opening B will move A to background_threads.
        let connection_a = StubAgentConnection::new().with_agent_id("agent-a".into());
        open_thread_with_custom_connection(&panel, connection_a.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_a = active_session_id(&panel, &cx);

        // Open thread C — thread A (generating) moves to background.
        // Thread C completes immediately (idle), then opening B moves C to background too.
        let connection_c = StubAgentConnection::new().with_agent_id("agent-c".into());
        connection_c.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("done".into()),
        )]);
        open_thread_with_custom_connection(&panel, connection_c.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_c = active_session_id(&panel, &cx);

        // Open thread B — thread C (idle, non-loadable) is retained in background.
        let connection_b = StubAgentConnection::new().with_agent_id("agent-b".into());
        open_thread_with_custom_connection(&panel, connection_b.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session_id_b = active_session_id(&panel, &cx);

        let metadata_store = cx.update(|_, cx| ThreadMetadataStore::global(cx));

        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.background_threads.contains_key(&session_id_a),
                "Thread A should be in background_threads"
            );
            assert!(
                panel.background_threads.contains_key(&session_id_c),
                "Thread C should be in background_threads"
            );
        });

        // Verify initial work_dirs for thread B contain only /project_a.
        let initial_b_paths = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        assert_eq!(
            initial_b_paths.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread B should initially have only /project_a"
        );

        // Now add a second worktree to the project.
        fs.insert_tree("/project_b", json!({ "other.txt": "" }))
            .await;
        let (new_tree, _) = project
            .update(&mut cx, |project, cx| {
                project.find_or_create_worktree("/project_b", true, cx)
            })
            .await
            .unwrap();
        cx.read(|cx| new_tree.read(cx).as_local().unwrap().scan_complete())
            .await;
        cx.run_until_parked();

        // Verify thread B's (active) work_dirs now include both worktrees.
        let updated_b_paths = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        let mut b_paths_sorted = updated_b_paths.ordered_paths().cloned().collect::<Vec<_>>();
        b_paths_sorted.sort();
        assert_eq!(
            b_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread B work_dirs should include both worktrees after adding /project_b"
        );

        // Verify thread A's (background) work_dirs are also updated.
        let updated_a_paths = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.background_threads.get(&session_id_a).unwrap();
            let root_thread = bg_view.read(cx).root_thread(cx).unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        let mut a_paths_sorted = updated_a_paths.ordered_paths().cloned().collect::<Vec<_>>();
        a_paths_sorted.sort();
        assert_eq!(
            a_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread A work_dirs should include both worktrees after adding /project_b"
        );

        // Verify thread idle C was also updated.
        let updated_c_paths = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.background_threads.get(&session_id_c).unwrap();
            let root_thread = bg_view.read(cx).root_thread(cx).unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        let mut c_paths_sorted = updated_c_paths.ordered_paths().cloned().collect::<Vec<_>>();
        c_paths_sorted.sort();
        assert_eq!(
            c_paths_sorted,
            vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
            "Thread C (idle background) work_dirs should include both worktrees after adding /project_b"
        );

        // Verify the metadata store reflects the new paths for running threads only.
        cx.run_until_parked();
        for (label, session_id) in [("thread B", &session_id_b), ("thread A", &session_id_a)] {
            let metadata_paths = metadata_store.read_with(&cx, |store, _cx| {
                let metadata = store
                    .entry(session_id)
                    .unwrap_or_else(|| panic!("{label} thread metadata should exist"));
                metadata.folder_paths().clone()
            });
            let mut sorted = metadata_paths.ordered_paths().cloned().collect::<Vec<_>>();
            sorted.sort();
            assert_eq!(
                sorted,
                vec![PathBuf::from("/project_a"), PathBuf::from("/project_b")],
                "{label} thread metadata folder_paths should include both worktrees"
            );
        }

        // Now remove a worktree and verify work_dirs shrink.
        let worktree_b_id = new_tree.read_with(&cx, |tree, _| tree.id());
        project.update(&mut cx, |project, cx| {
            project.remove_worktree(worktree_b_id, cx);
        });
        cx.run_until_parked();

        let after_remove_b = panel.read_with(&cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread.read(cx).work_dirs().cloned().unwrap()
        });
        assert_eq!(
            after_remove_b.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread B work_dirs should revert to only /project_a after removing /project_b"
        );

        let after_remove_a = panel.read_with(&cx, |panel, cx| {
            let bg_view = panel.background_threads.get(&session_id_a).unwrap();
            let root_thread = bg_view.read(cx).root_thread(cx).unwrap();
            root_thread
                .read(cx)
                .thread
                .read(cx)
                .work_dirs()
                .cloned()
                .unwrap()
        });
        assert_eq!(
            after_remove_a.ordered_paths().collect::<Vec<_>>(),
            vec![&PathBuf::from("/project_a")],
            "Thread A work_dirs should revert to only /project_a after removing /project_b"
        );
    }

    #[gpui::test]
    async fn test_new_workspace_inherits_global_last_used_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            // Use an isolated DB so parallel tests can't overwrite our global key.
            cx.set_global(db::AppDatabase::test_new());
        });

        let custom_agent = Agent::Custom {
            id: "my-preferred-agent".into(),
        };

        // Write a known agent to the global KVP to simulate a user who has
        // previously used this agent in another workspace.
        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        write_global_last_used_agent(kvp, custom_agent.clone()).await;

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        // Load the panel via `load()`, which reads the global fallback
        // asynchronously when no per-workspace state exists.
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let panel = AgentPanel::load(workspace.downgrade(), async_cx)
            .await
            .expect("panel load should succeed");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "new workspace should inherit the global last-used agent"
            );
        });
    }

    #[gpui::test]
    async fn test_workspaces_maintain_independent_agent_selection(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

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

        let agent_a = Agent::Custom {
            id: "agent-alpha".into(),
        };
        let agent_b = Agent::Custom {
            id: "agent-beta".into(),
        };

        // Set up workspace A with agent_a
        let panel_a = workspace_a.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, None, window, cx))
        });
        panel_a.update(cx, |panel, _cx| {
            panel.selected_agent = agent_a.clone();
        });

        // Set up workspace B with agent_b
        let panel_b = workspace_b.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, None, window, cx))
        });
        panel_b.update(cx, |panel, _cx| {
            panel.selected_agent = agent_b.clone();
        });

        // Serialize both panels
        panel_a.update(cx, |panel, cx| panel.serialize(cx));
        panel_b.update(cx, |panel, cx| panel.serialize(cx));
        cx.run_until_parked();

        // Load fresh panels from serialized state and verify independence
        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_a = AgentPanel::load(workspace_a.downgrade(), async_cx)
            .await
            .expect("panel A load should succeed");
        cx.run_until_parked();

        let async_cx = cx.update(|window, cx| window.to_async(cx));
        let loaded_b = AgentPanel::load(workspace_b.downgrade(), async_cx)
            .await
            .expect("panel B load should succeed");
        cx.run_until_parked();

        loaded_a.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_a,
                "workspace A should restore agent-alpha, not agent-beta"
            );
        });

        loaded_b.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, agent_b,
                "workspace B should restore agent-beta, not agent-alpha"
            );
        });
    }

    #[gpui::test]
    async fn test_new_thread_uses_workspace_selected_agent(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Set selected_agent to a custom agent
        panel.update(cx, |panel, _cx| {
            panel.selected_agent = custom_agent.clone();
        });

        // Call new_thread, which internally calls external_thread(None, ...)
        // This resolves the agent from self.selected_agent
        panel.update_in(cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });

        panel.read_with(cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "selected_agent should remain the custom agent after new_thread"
            );
            assert!(
                panel.active_conversation_view().is_some(),
                "a thread should have been created"
            );
        });
    }

    #[gpui::test]
    async fn test_rollback_all_succeed_returns_ok(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let path_a = PathBuf::from("/worktrees/branch/project_a");
        let path_b = PathBuf::from("/worktrees/branch/project_b");

        let (sender_a, receiver_a) = futures::channel::oneshot::channel::<Result<()>>();
        let (sender_b, receiver_b) = futures::channel::oneshot::channel::<Result<()>>();
        sender_a.send(Ok(())).unwrap();
        sender_b.send(Ok(())).unwrap();

        let creation_infos = vec![
            (repository.clone(), path_a.clone(), receiver_a),
            (repository.clone(), path_b.clone(), receiver_b),
        ];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    AgentPanel::await_and_rollback_on_failure(creation_infos, fs_clone, cx).await
                })
            })
            .unwrap()
            .await;

        let paths = result.expect("all succeed should return Ok");
        assert_eq!(paths, vec![path_a, path_b]);
    }

    #[gpui::test]
    async fn test_rollback_on_failure_attempts_all_worktrees(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        // Actually create a worktree so it exists in FakeFs for rollback to find.
        let success_path = PathBuf::from("/worktrees/branch/project");
        cx.update(|cx| {
            repository.update(cx, |repo, _| {
                repo.create_worktree(
                    git::repository::CreateWorktreeTarget::NewBranch {
                        branch_name: "branch".to_string(),
                        base_sha: None,
                    },
                    success_path.clone(),
                )
            })
        })
        .await
        .unwrap()
        .unwrap();
        cx.executor().run_until_parked();

        // Verify the worktree directory exists before rollback.
        assert!(
            fs.is_dir(&success_path).await,
            "worktree directory should exist before rollback"
        );

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        // Build creation_infos: one success, one failure.
        let failed_path = PathBuf::from("/worktrees/branch/failed_project");

        let (sender_ok, receiver_ok) = futures::channel::oneshot::channel::<Result<()>>();
        let (sender_err, receiver_err) = futures::channel::oneshot::channel::<Result<()>>();
        sender_ok.send(Ok(())).unwrap();
        sender_err
            .send(Err(anyhow!("branch already exists")))
            .unwrap();

        let creation_infos = vec![
            (repository.clone(), success_path.clone(), receiver_ok),
            (repository.clone(), failed_path.clone(), receiver_err),
        ];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    AgentPanel::await_and_rollback_on_failure(creation_infos, fs_clone, cx).await
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_err(),
            "should return error when any creation fails"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("branch already exists"),
            "error should mention the original failure: {err_msg}"
        );

        // The successful worktree should have been rolled back by git.
        cx.executor().run_until_parked();
        assert!(
            !fs.is_dir(&success_path).await,
            "successful worktree directory should be removed by rollback"
        );
    }

    #[gpui::test]
    async fn test_rollback_on_canceled_receiver(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let path = PathBuf::from("/worktrees/branch/project");

        // Drop the sender to simulate a canceled receiver.
        let (_sender, receiver) = futures::channel::oneshot::channel::<Result<()>>();
        drop(_sender);

        let creation_infos = vec![(repository.clone(), path.clone(), receiver)];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    AgentPanel::await_and_rollback_on_failure(creation_infos, fs_clone, cx).await
                })
            })
            .unwrap()
            .await;

        assert!(
            result.is_err(),
            "should return error when receiver is canceled"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("canceled"),
            "error should mention cancellation: {err_msg}"
        );
    }

    #[gpui::test]
    async fn test_rollback_cleans_up_orphan_directories(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });

        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        cx.executor().run_until_parked();

        let repository = project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        // Simulate the orphan state: create_dir_all was called but git
        // worktree add failed, leaving a directory with leftover files.
        let orphan_path = PathBuf::from("/worktrees/branch/orphan_project");
        fs.insert_tree(
            "/worktrees/branch/orphan_project",
            json!({ "leftover.txt": "junk" }),
        )
        .await;

        assert!(
            fs.is_dir(&orphan_path).await,
            "orphan dir should exist before rollback"
        );

        let (sender, receiver) = futures::channel::oneshot::channel::<Result<()>>();
        sender.send(Err(anyhow!("hook failed"))).unwrap();

        let creation_infos = vec![(repository.clone(), orphan_path.clone(), receiver)];

        let fs_clone = fs.clone();
        let result = multi_workspace
            .update(cx, |_, window, cx| {
                window.spawn(cx, async move |cx| {
                    AgentPanel::await_and_rollback_on_failure(creation_infos, fs_clone, cx).await
                })
            })
            .unwrap()
            .await;

        cx.executor().run_until_parked();

        assert!(result.is_err());
        assert!(
            !fs.is_dir(&orphan_path).await,
            "orphan worktree directory should be removed by filesystem cleanup"
        );
    }

    #[gpui::test]
    async fn test_worktree_creation_for_remote_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let app_state = cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);

            let app_state = workspace::AppState::test(cx);
            workspace::init(app_state.clone(), cx);
            app_state
        });

        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        // Set up the remote server side with a git repo.
        let server_fs = FakeFs::new(server_cx.executor());
        server_fs
            .insert_tree(
                "/project",
                json!({
                    ".git": {},
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }),
            )
            .await;
        server_fs.set_branch_name(Path::new("/project/.git"), Some("main"));

        // Create a mock remote connection.
        let (opts, server_session, _) = remote::RemoteClient::fake_server(cx, server_cx);

        server_cx.update(remote_server::HeadlessProject::init);
        let server_executor = server_cx.executor();
        let _headless = server_cx.new(|cx| {
            remote_server::HeadlessProject::new(
                remote_server::HeadlessAppState {
                    session: server_session,
                    fs: server_fs.clone(),
                    http_client: Arc::new(http_client::BlockedHttpClient),
                    node_runtime: node_runtime::NodeRuntime::unavailable(),
                    languages: Arc::new(language::LanguageRegistry::new(server_executor.clone())),
                    extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                    startup_time: Instant::now(),
                },
                false,
                cx,
            )
        });

        // Connect the client side and build a remote project.
        // Use a separate Client to avoid double-registering proto handlers
        // (Workspace::test_new creates its own WorkspaceStore from the
        // project's client).
        let remote_client = remote::RemoteClient::connect_mock(opts, cx).await;
        let project = cx.update(|cx| {
            let project_client = client::Client::new(
                Arc::new(clock::FakeSystemClock::new()),
                http_client::FakeHttpClient::with_404_response(),
                cx,
            );
            let user_store = cx.new(|cx| client::UserStore::new(project_client.clone(), cx));
            project::Project::remote(
                remote_client,
                project_client,
                node_runtime::NodeRuntime::unavailable(),
                user_store,
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });

        // Open the remote path as a worktree in the project.
        let worktree_path = Path::new("/project");
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(worktree_path, true, cx)
            })
            .await
            .expect("should be able to open remote worktree");
        cx.run_until_parked();

        // Verify the project is indeed remote.
        project.read_with(cx, |project, cx| {
            assert!(!project.is_local(), "project should be remote, not local");
            assert!(
                project.remote_connection_options(cx).is_some(),
                "project should have remote connection options"
            );
        });

        // Create the workspace and agent panel.
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.open_sidebar(cx);
            })
            .unwrap();

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });

        // Register a callback so new workspaces also get an AgentPanel.
        cx.update(|cx| {
            cx.observe_new(
                |workspace: &mut Workspace,
                 window: Option<&mut Window>,
                 cx: &mut Context<Workspace>| {
                    if let Some(window) = window {
                        let panel = cx.new(|cx| AgentPanel::new(workspace, None, window, cx));
                        workspace.add_panel(panel, window, cx);
                    }
                },
            )
            .detach();
        });

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        cx.run_until_parked();

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        cx.run_until_parked();

        // Open a thread.
        panel.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        // Set start_thread_in to LinkedWorktree to bypass git worktree
        // creation and directly test workspace opening for a known path.
        let linked_path = PathBuf::from("/project");
        panel.update_in(cx, |panel, window, cx| {
            panel.set_start_thread_in(
                &StartThreadIn::LinkedWorktree {
                    path: linked_path.clone(),
                    display_name: "project".to_string(),
                },
                window,
                cx,
            );
        });

        // Trigger worktree creation.
        let content = vec![acp::ContentBlock::Text(acp::TextContent::new(
            "Hello from remote test",
        ))];
        panel.update_in(cx, |panel, window, cx| {
            panel.handle_worktree_requested(
                content,
                WorktreeCreationArgs::Linked {
                    worktree_path: linked_path,
                },
                window,
                cx,
            );
        });

        // The refactored code uses `find_or_create_workspace`, which
        // finds the existing remote workspace (matching paths + host)
        // and reuses it instead of creating a new connection.
        cx.run_until_parked();

        // The task should have completed: the existing workspace was
        // found and reused.
        panel.read_with(cx, |panel, _cx| {
            assert!(
                panel.worktree_creation_status.is_none(),
                "worktree creation should have completed, but status is: {:?}",
                panel.worktree_creation_status
            );
        });

        // The existing remote workspace was reused — no new workspace
        // should have been created.
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                let project = workspace.read(cx).project().clone();
                assert!(
                    !project.read(cx).is_local(),
                    "workspace project should still be remote, not local"
                );
                assert_eq!(
                    multi_workspace.workspaces().count(),
                    1,
                    "existing remote workspace should be reused, not a new one created"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_selected_agent_syncs_when_navigating_between_threads(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_panel(cx).await;

        let custom_agent = Agent::Custom {
            id: "my-custom-agent".into(),
        };

        // Create a draft thread with the custom agent.
        panel.update(&mut cx, |panel, _cx| {
            panel.selected_agent = custom_agent.clone();
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.new_thread(&NewThread, window, cx);
        });
        let draft_id = panel.read_with(&cx, |panel, _cx| {
            assert_eq!(panel.selected_agent, custom_agent);
            panel
                .active_draft_id()
                .expect("should have an active draft")
        });

        // Open a different thread (stub agent) — this navigates away from the draft.
        let connection = StubAgentConnection::new();
        let stub_agent = Agent::Custom { id: "Test".into() };
        open_thread_with_connection(&panel, connection.clone(), &mut cx);
        let other_session_id = active_session_id(&panel, &cx);

        // Send a message so the thread is retained when we navigate away.
        connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new("response".into()),
        )]);
        send_message(&panel, &mut cx);
        cx.run_until_parked();

        panel.read_with(&cx, |panel, _cx| {
            assert_ne!(
                panel.selected_agent, custom_agent,
                "selected_agent should have changed to the stub agent"
            );
        });

        // Navigate back to the draft thread.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate_draft(draft_id, true, window, cx);
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, custom_agent,
                "selected_agent should sync back to the draft's agent"
            );
        });

        // Navigate to the other thread via load_agent_thread (simulating history click).
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.load_agent_thread(
                stub_agent.clone(),
                other_session_id,
                None,
                None,
                true,
                window,
                cx,
            );
        });

        panel.read_with(&cx, |panel, _cx| {
            assert_eq!(
                panel.selected_agent, stub_agent,
                "selected_agent should sync to the loaded thread's agent"
            );
        });
    }

    #[gpui::test]
    async fn test_classify_worktrees_skips_non_git_root_with_nested_repo(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/repo_a",
            json!({
                ".git": {},
                "src": { "main.rs": "" }
            }),
        )
        .await;
        fs.insert_tree(
            "/repo_b",
            json!({
                ".git": {},
                "src": { "lib.rs": "" }
            }),
        )
        .await;
        // `plain_dir` is NOT a git repo, but contains a nested git repo.
        fs.insert_tree(
            "/plain_dir",
            json!({
                "nested_repo": {
                    ".git": {},
                    "src": { "lib.rs": "" }
                }
            }),
        )
        .await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/repo_a"),
                Path::new("/repo_b"),
                Path::new("/plain_dir"),
            ],
            cx,
        )
        .await;

        // Let the worktree scanner discover all `.git` directories.
        cx.executor().run_until_parked();

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| AgentPanel::new(workspace, None, window, cx))
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            let (git_repos, non_git_paths) = panel.classify_worktrees(cx);

            let git_work_dirs: Vec<PathBuf> = git_repos
                .iter()
                .map(|repo| repo.read(cx).work_directory_abs_path.to_path_buf())
                .collect();

            assert_eq!(
                git_repos.len(),
                2,
                "only repo_a and repo_b should be classified as git repos, \
                 but got: {git_work_dirs:?}"
            );
            assert!(
                git_work_dirs.contains(&PathBuf::from("/repo_a")),
                "repo_a should be in git_repos: {git_work_dirs:?}"
            );
            assert!(
                git_work_dirs.contains(&PathBuf::from("/repo_b")),
                "repo_b should be in git_repos: {git_work_dirs:?}"
            );

            assert_eq!(
                non_git_paths,
                vec![PathBuf::from("/plain_dir")],
                "plain_dir should be classified as a non-git path \
                 (not matched to nested_repo inside it)"
            );
        });
    }
    #[gpui::test]
    async fn test_vim_search_does_not_steal_focus_from_agent_panel(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            vim::init(cx);
            search::init(cx);

            // Enable vim mode
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |s| s.vim_mode = Some(true));
            });

            // Load vim keybindings
            let mut vim_key_bindings =
                settings::KeymapFile::load_asset_allow_partial_failure("keymaps/vim.json", cx)
                    .unwrap();
            for key_binding in &mut vim_key_bindings {
                key_binding.set_meta(settings::KeybindSource::Vim.meta());
            }
            cx.bind_keys(vim_key_bindings);
        });

        // Create a project with a file so we have a buffer in the center pane.
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "hello world" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        // Open a file in the center pane.
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![PathBuf::from("/project/file.txt")],
                    workspace::OpenOptions::default(),
                    None,
                    window,
                    cx,
                )
            })
            .await;
        cx.run_until_parked();

        // Add a BufferSearchBar to the center pane's toolbar, as a real
        // workspace would have.
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    let search_bar = cx.new(|cx| search::BufferSearchBar::new(None, window, cx));
                    toolbar.add_item(search_bar, window, cx);
                });
            });
        });

        // Create the agent panel and add it to the workspace.
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        // Open a thread so the panel has an active editor.
        open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);

        // Focus the agent panel.
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();

        // Verify the agent panel has focus.
        workspace.update_in(&mut cx, |_, window, cx| {
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Agent panel should be focused before pressing '/'"
            );
        });

        // Press '/' — the vim search keybinding.
        cx.simulate_keystrokes("/");

        // Focus should remain on the agent panel.
        workspace.update_in(&mut cx, |_, window, cx| {
            assert!(
                panel.read(cx).focus_handle(cx).contains_focused(window, cx),
                "Focus should remain on the agent panel after pressing '/'"
            );
        });
    }

    /// Connection that tracks closed sessions and detects prompts against
    /// sessions that no longer exist, used to reproduce session disassociation.
    #[derive(Clone, Default)]
    struct DisassociationTrackingConnection {
        next_session_number: Arc<Mutex<usize>>,
        sessions: Arc<Mutex<HashSet<acp::SessionId>>>,
        closed_sessions: Arc<Mutex<Vec<acp::SessionId>>>,
        missing_prompt_sessions: Arc<Mutex<Vec<acp::SessionId>>>,
    }

    impl DisassociationTrackingConnection {
        fn new() -> Self {
            Self::default()
        }

        fn create_session(
            self: Rc<Self>,
            session_id: acp::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Entity<AcpThread> {
            self.sessions.lock().insert(session_id.clone());

            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            cx.new(|cx| {
                AcpThread::new(
                    None,
                    title,
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    session_id,
                    watch::Receiver::constant(
                        acp::PromptCapabilities::new()
                            .image(true)
                            .audio(true)
                            .embedded_context(true),
                    ),
                    cx,
                )
            })
        }
    }

    impl AgentConnection for DisassociationTrackingConnection {
        fn agent_id(&self) -> AgentId {
            agent::ZED_AGENT_ID.clone()
        }

        fn telemetry_id(&self) -> SharedString {
            "disassociation-tracking-test".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let session_id = {
                let mut next_session_number = self.next_session_number.lock();
                let session_id = acp::SessionId::new(format!(
                    "disassociation-tracking-session-{}",
                    *next_session_number
                ));
                *next_session_number += 1;
                session_id
            };
            let thread = self.create_session(session_id, project, work_dirs, None, cx);
            Task::ready(Ok(thread))
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        fn load_session(
            self: Rc<Self>,
            session_id: acp::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<Result<Entity<AcpThread>>> {
            let thread = self.create_session(session_id, project, work_dirs, title, cx);
            thread.update(cx, |thread, cx| {
                thread
                    .handle_session_update(
                        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                            "Restored user message".into(),
                        )),
                        cx,
                    )
                    .expect("restored user message should be applied");
                thread
                    .handle_session_update(
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            "Restored assistant message".into(),
                        )),
                        cx,
                    )
                    .expect("restored assistant message should be applied");
            });
            Task::ready(Ok(thread))
        }

        fn supports_close_session(&self) -> bool {
            true
        }

        fn close_session(
            self: Rc<Self>,
            session_id: &acp::SessionId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            self.sessions.lock().remove(session_id);
            self.closed_sessions.lock().push(session_id.clone());
            Task::ready(Ok(()))
        }

        fn auth_methods(&self) -> &[acp::AuthMethod] {
            &[]
        }

        fn authenticate(&self, _method_id: acp::AuthMethodId, _cx: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _id: UserMessageId,
            params: acp::PromptRequest,
            _cx: &mut App,
        ) -> Task<Result<acp::PromptResponse>> {
            if !self.sessions.lock().contains(&params.session_id) {
                self.missing_prompt_sessions.lock().push(params.session_id);
                return Task::ready(Err(anyhow!("Session not found")));
            }

            Task::ready(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp::SessionId, _cx: &mut App) {}

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    async fn setup_workspace_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, None, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });

        (workspace, panel, cx)
    }

    /// Reproduces the retained-thread reset race:
    ///
    /// 1. Thread A is active and Connected.
    /// 2. User switches to thread B → A goes to retained_threads.
    /// 3. A thread_error is set on retained A's thread view.
    /// 4. AgentServersUpdated fires → retained A's handle_agent_servers_updated
    ///    sees has_thread_error=true → calls reset() → close_all_sessions →
    ///    session X removed, state = Loading.
    /// 5. User reopens thread X via open_thread → load_agent_thread checks
    ///    retained A's has_session → returns false (state is Loading) →
    ///    creates new ConversationView C.
    /// 6. Both A's reload task and C's load task complete → both call
    ///    load_session(X) → both get Connected with session X.
    /// 7. A is eventually cleaned up → on_release → close_all_sessions →
    ///    removes session X.
    /// 8. C sends → "Session not found".
    #[gpui::test]
    async fn test_retained_thread_reset_race_disassociates_session(cx: &mut TestAppContext) {
        let (_workspace, panel, mut cx) = setup_workspace_panel(cx).await;
        cx.run_until_parked();

        let connection = DisassociationTrackingConnection::new();
        panel.update(&mut cx, |panel, cx| {
            panel.connection_store.update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(StubAgentServer::new(connection.clone())),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        // Step 1: Open thread A and send a message.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::Stub),
                None,
                None,
                None,
                None,
                true,
                "agent_panel",
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        let session_id_a = active_session_id(&panel, &cx);
        let _thread_id_a = active_thread_id(&panel, &cx);

        // Step 2: Open thread B → A goes to retained_threads.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.external_thread(
                Some(Agent::Stub),
                None,
                None,
                None,
                None,
                true,
                "agent_panel",
                window,
                cx,
            );
        });
        cx.run_until_parked();
        send_message(&panel, &mut cx);

        // Confirm A is retained.
        panel.read_with(&cx, |panel, _cx| {
            assert!(
                panel.retained_threads.contains_key(&_thread_id_a),
                "thread A should be in retained_threads after switching to B"
            );
        });

        // Step 3: Set a thread_error on retained A's active thread view.
        // This simulates an API error that occurred before the user switched
        // away, or a transient failure.
        let retained_conversation_a = panel.read_with(&cx, |panel, _cx| {
            panel
                .retained_threads
                .get(&_thread_id_a)
                .expect("thread A should be retained")
                .clone()
        });
        retained_conversation_a.update(&mut cx, |conversation, cx| {
            if let Some(thread_view) = conversation.active_thread() {
                thread_view.update(cx, |view, cx| {
                    view.handle_thread_error(
                        crate::conversation_view::ThreadError::Other {
                            message: "simulated error".into(),
                            acp_error_code: None,
                        },
                        cx,
                    );
                });
            }
        });

        // Confirm the thread error is set.
        retained_conversation_a.read_with(&cx, |conversation, cx| {
            let connected = conversation.as_connected().expect("should be connected");
            assert!(
                connected.has_thread_error(cx),
                "retained A should have a thread error"
            );
        });

        // Step 4: Emit AgentServersUpdated → retained A's
        // handle_agent_servers_updated sees has_thread_error=true,
        // calls reset(), which closes session X and sets state=Loading.
        //
        // Critically, we do NOT call run_until_parked between the emit
        // and open_thread. The emit's synchronous effects (event delivery
        // → reset() → close_all_sessions → state=Loading) happen during
        // the update's flush_effects. But the async reload task spawned
        // by initial_state has NOT been polled yet.
        panel.update(&mut cx, |panel, cx| {
            panel.project.update(cx, |project, cx| {
                project
                    .agent_server_store()
                    .update(cx, |_store, cx| cx.emit(project::AgentServersUpdated));
            });
        });
        // After this update returns, the retained ConversationView is in
        // Loading state (reset ran synchronously), but its async reload
        // task hasn't executed yet.

        // Step 5: Immediately open thread X via open_thread, BEFORE
        // the retained view's async reload completes. load_agent_thread
        // checks retained A's has_session → returns false (state is
        // Loading) → creates a NEW ConversationView C for session X.
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_thread(session_id_a.clone(), None, None, window, cx);
        });

        // NOW settle everything: both async tasks (A's reload and C's load)
        // complete, both register session X.
        cx.run_until_parked();

        // Verify session A is the active session via C.
        panel.read_with(&cx, |panel, cx| {
            let active_session = panel
                .active_agent_thread(cx)
                .map(|t| t.read(cx).session_id().clone());
            assert_eq!(
                active_session,
                Some(session_id_a.clone()),
                "session A should be the active session after open_thread"
            );
        });

        // Step 6: Force the retained ConversationView A to be dropped
        // while the active view (C) still has the same session.
        // We can't use remove_thread because C shares the same ThreadId
        // and remove_thread would kill the active view too. Instead,
        // directly remove from retained_threads and drop the handle
        // so on_release → close_all_sessions fires only on A.
        drop(retained_conversation_a);
        panel.update(&mut cx, |panel, _cx| {
            panel.retained_threads.remove(&_thread_id_a);
        });
        cx.run_until_parked();

        // The key assertion: sending messages on the ACTIVE view (C)
        // must succeed. If the session was disassociated by A's cleanup,
        // this will fail with "Session not found".
        send_message(&panel, &mut cx);
        send_message(&panel, &mut cx);

        let missing = connection.missing_prompt_sessions.lock().clone();
        assert!(
            missing.is_empty(),
            "session should not be disassociated after retained thread reset race, \
             got missing prompt sessions: {:?}",
            missing
        );

        panel.read_with(&cx, |panel, cx| {
            let active_view = panel
                .active_conversation_view()
                .expect("conversation should remain open");
            let connected = active_view
                .read(cx)
                .as_connected()
                .expect("conversation should be connected");
            assert!(
                !connected.has_thread_error(cx),
                "conversation should not have a thread error"
            );
        });
    }
}
