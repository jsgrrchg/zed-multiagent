mod agent_configuration;
pub(crate) mod agent_connection_store;
mod agent_diff;
mod agent_model_selector;
mod agent_panel;
mod agent_registry_ui;
mod branch_names;
mod buffer_codegen;
mod completion_provider;
mod composer_routing;
mod config_options;
pub(crate) mod connection_view;
mod context;
mod context_server_configuration;
mod entry_view_state;
mod external_source_prompt;
mod favorite_models;
mod inline_assistant;
mod inline_prompt_editor;
mod language_model_selector;
mod mention_set;
mod message_editor;
mod mode_selector;
mod model_selector;
mod model_selector_popover;
mod profile_selector;
mod project_group_builder;
pub mod sidebar;
mod slash_command;
mod slash_command_picker;
mod terminal_codegen;
mod terminal_inline_assistant;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod text_thread_editor;
mod text_thread_history;
mod thread_history;
mod thread_history_view;
mod thread_import;
mod threads_archive_view;
mod ui;

use std::rc::Rc;
use std::sync::Arc;

use ::ui::{
    ButtonCommon, Clickable, Color, ContextMenu, ContextMenuEntry, IconButton, IconName, IconSize,
    PopoverMenu, Tooltip, h_flex,
};
use agent_client_protocol as acp;
use agent_settings::{AgentProfileId, AgentSettings};
use assistant_slash_command::SlashCommandRegistry;
use client::Client;
use command_palette_hooks::CommandPaletteFilter;
use feature_flags::{AgentV2FeatureFlag, FeatureFlagAppExt as _};
use fs::Fs;
use gpui::{
    Action, App, Context, Entity, IntoElement, ParentElement, SharedString, Styled, Window, actions,
};
use itertools::Itertools;
use language::{
    LanguageRegistry,
    language_settings::{AllLanguageSettings, EditPredictionProvider},
};
use language_model::{
    ConfiguredModel, LanguageModelId, LanguageModelProviderId, LanguageModelRegistry,
};
use project::DisableAiSettings;
use project::ExternalAgentServerName;
use prompt_store::PromptBuilder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{LanguageModelSelection, Settings as _, SettingsStore};
use std::any::TypeId;
use workspace::{MultiWorkspace, ToggleWorkspaceSidebar, Workspace, multi_workspace_enabled};

use crate::agent_configuration::{ConfigureContextServerModal, ManageProfilesModal};
pub use crate::agent_panel::{
    AgentPanel, AgentPanelEvent, ConcreteAssistantPanelDelegate, WorktreeCreationStatus,
};
use crate::agent_registry_ui::AgentRegistryPage;
pub use crate::inline_assistant::InlineAssistant;
pub use agent_diff::{AgentDiffPane, AgentDiffToolbar};
use agent_servers::{CLAUDE_AGENT_NAME, CODEX_NAME, GEMINI_NAME};
pub(crate) use connection_view::ConnectionView;
pub use external_source_prompt::ExternalSourcePrompt;
pub(crate) use mode_selector::ModeSelector;
pub(crate) use model_selector::ModelSelector;
pub(crate) use model_selector_popover::ModelSelectorPopover;
pub use text_thread_editor::{AgentPanelDelegate, TextThreadEditor};
pub(crate) use thread_history::ThreadHistory;
pub(crate) use thread_history_view::*;
pub use thread_import::{AcpThreadImportOnboarding, ThreadImportModal};
use zed_actions;

pub const DEFAULT_THREAD_TITLE: &str = "New Thread";

actions!(
    agent,
    [
        /// Opens the current agent workspace tab, or creates one if none exists.
        OpenAgentWorkspace,
        /// Opens and focuses the legacy agent panel.
        OpenAgentPanel,
        /// Creates a new text-based conversation thread.
        NewTextThread,
        /// Toggles the menu to create new agent threads.
        ToggleNewThreadMenu,
        /// Cycles through the options for where new threads start (current project or new worktree).
        CycleStartThreadIn,
        /// Toggles the navigation menu for switching between threads and views.
        ToggleNavigationMenu,
        /// Toggles the options menu for agent settings and preferences.
        ToggleOptionsMenu,
        /// Toggles the profile or mode selector for switching between agent profiles.
        ToggleProfileSelector,
        /// Cycles through available session modes.
        CycleModeSelector,
        /// Cycles through favorited models in the ACP model selector.
        CycleFavoriteModels,
        /// Expands the message editor to full size.
        ExpandMessageEditor,
        /// Removes all thread history.
        RemoveHistory,
        /// Opens the conversation history view.
        OpenHistory,
        /// Adds a context server to the configuration.
        AddContextServer,
        /// Removes the currently selected thread.
        RemoveSelectedThread,
        /// Starts a chat conversation with follow-up enabled.
        ChatWithFollow,
        /// Cycles to the next inline assist suggestion.
        CycleNextInlineAssist,
        /// Cycles to the previous inline assist suggestion.
        CyclePreviousInlineAssist,
        /// Moves focus up in the interface.
        FocusUp,
        /// Moves focus down in the interface.
        FocusDown,
        /// Moves focus left in the interface.
        FocusLeft,
        /// Moves focus right in the interface.
        FocusRight,
        /// Opens the active thread as a markdown file.
        OpenActiveThreadAsMarkdown,
        /// Opens the agent diff view to review changes.
        OpenAgentDiff,
        /// Copies the current thread to the clipboard as JSON for debugging.
        CopyThreadToClipboard,
        /// Loads a thread from the clipboard JSON for debugging.
        LoadThreadFromClipboard,
        /// Keeps the current suggestion or change.
        Keep,
        /// Rejects the current suggestion or change.
        Reject,
        /// Rejects all suggestions or changes.
        RejectAll,
        /// Undoes the most recent reject operation, restoring the rejected changes.
        UndoLastReject,
        /// Keeps all suggestions or changes.
        KeepAll,
        /// Allow this operation only this time.
        AllowOnce,
        /// Allow this operation and remember the choice.
        AllowAlways,
        /// Reject this operation only this time.
        RejectOnce,
        /// Follows the agent's suggestions.
        Follow,
        /// Resets the trial upsell notification.
        ResetTrialUpsell,
        /// Resets the trial end upsell notification.
        ResetTrialEndUpsell,
        /// Opens the "Add Context" menu in the message editor.
        OpenAddContextMenu,
        /// Continues the current thread.
        ContinueThread,
        /// Interrupts the current generation and sends the message immediately.
        SendImmediately,
        /// Sends the next queued message immediately.
        SendNextQueuedMessage,
        /// Removes the first message from the queue (the next one to be sent).
        RemoveFirstQueuedMessage,
        /// Edits the first message in the queue (the next one to be sent).
        EditFirstQueuedMessage,
        /// Clears all messages from the queue.
        ClearMessageQueue,
        /// Opens the permission granularity dropdown for the current tool call.
        OpenPermissionDropdown,
        /// Toggles thinking mode for models that support extended thinking.
        ToggleThinkingMode,
        /// Cycles through available thinking effort levels for the current model.
        CycleThinkingEffort,
        /// Toggles the thinking effort selector menu open or closed.
        ToggleThinkingEffortMenu,
        /// Toggles fast mode for models that support it.
        ToggleFastMode,
        /// Scroll the output by one page up.
        ScrollOutputPageUp,
        /// Scroll the output by one page down.
        ScrollOutputPageDown,
        /// Scroll the output up by three lines.
        ScrollOutputLineUp,
        /// Scroll the output down by three lines.
        ScrollOutputLineDown,
        /// Scroll the output to the top.
        ScrollOutputToTop,
        /// Scroll the output to the bottom.
        ScrollOutputToBottom,
        /// Scroll the output to the previous user message.
        ScrollOutputToPreviousMessage,
        /// Scroll the output to the next user message.
        ScrollOutputToNextMessage,
    ]
);

/// Action to authorize a tool call with a specific permission option.
/// This is used by the permission granularity dropdown to authorize tool calls.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct AuthorizeToolCall {
    /// The tool call ID to authorize.
    pub tool_call_id: String,
    /// The permission option ID to use.
    pub option_id: String,
    /// The kind of permission option (serialized as string).
    pub option_kind: String,
}

/// Action to select a permission granularity option from the dropdown.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct SelectPermissionGranularity {
    /// The tool call ID for which to select the granularity.
    pub tool_call_id: String,
    /// The index of the selected granularity option.
    pub index: usize,
}

/// Action to toggle a command pattern checkbox in the permission dropdown.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct ToggleCommandPattern {
    /// The tool call ID for which to toggle the pattern.
    pub tool_call_id: String,
    /// The index of the command pattern to toggle.
    pub pattern_index: usize,
}

/// Creates a new conversation thread, optionally based on an existing thread.
#[derive(Default, Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct NewThread;

/// Creates a new external agent conversation thread.
#[derive(Default, Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct NewExternalAgentThread {
    /// Which agent to use for the conversation.
    agent: Option<Agent>,
}

#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct NewNativeAgentThreadFromSummary {
    from_session_id: agent_client_protocol::SessionId,
}

// TODO unify this with AgentType
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    NativeAgent,
    Custom { name: SharedString },
}

// Custom impl handles legacy variant names from before the built-in agents were moved to
// the registry: "claude_code" -> Custom { name: "claude-acp" }, "codex" -> Custom { name:
// "codex-acp" }, "gemini" -> Custom { name: "gemini" }.
// Can be removed at some point in the future and go back to #[derive(Deserialize)].
impl<'de> serde::Deserialize<'de> for Agent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;

        if let Some(s) = value.as_str() {
            return match s {
                "native_agent" => Ok(Self::NativeAgent),
                "claude_code" | "claude_agent" => Ok(Self::Custom {
                    name: CLAUDE_AGENT_NAME.into(),
                }),
                "codex" => Ok(Self::Custom {
                    name: CODEX_NAME.into(),
                }),
                "gemini" => Ok(Self::Custom {
                    name: GEMINI_NAME.into(),
                }),
                other => Err(serde::de::Error::unknown_variant(
                    other,
                    &[
                        "native_agent",
                        "custom",
                        "claude_agent",
                        "claude_code",
                        "codex",
                        "gemini",
                    ],
                )),
            };
        }

        if let Some(obj) = value.as_object() {
            if let Some(inner) = obj.get("custom") {
                #[derive(serde::Deserialize)]
                struct CustomFields {
                    name: SharedString,
                }
                let fields: CustomFields =
                    serde_json::from_value(inner.clone()).map_err(serde::de::Error::custom)?;
                return Ok(Self::Custom { name: fields.name });
            }
        }

        Err(serde::de::Error::custom(
            "expected a string variant or {\"custom\": {\"name\": ...}}",
        ))
    }
}

impl Agent {
    pub fn server(
        &self,
        fs: Arc<dyn fs::Fs>,
        thread_store: Entity<agent::ThreadStore>,
    ) -> Rc<dyn agent_servers::AgentServer> {
        match self {
            Self::NativeAgent => Rc::new(agent::NativeAgentServer::new(fs, thread_store)),
            Self::Custom { name } => Rc::new(agent_servers::CustomAgentServer::new(name.clone())),
        }
    }
}

/// Sets where new threads will run.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Action,
)]
#[action(namespace = agent)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum StartThreadIn {
    #[default]
    LocalProject,
    NewWorktree,
}

/// Content to initialize new external agent with.
pub enum AgentInitialContent {
    ThreadSummary {
        session_id: acp::SessionId,
        title: Option<SharedString>,
    },
    ContentBlock {
        blocks: Vec<agent_client_protocol::ContentBlock>,
        auto_submit: bool,
    },
    FromExternalSource(ExternalSourcePrompt),
}

impl From<ExternalSourcePrompt> for AgentInitialContent {
    fn from(prompt: ExternalSourcePrompt) -> Self {
        Self::FromExternalSource(prompt)
    }
}

/// Opens the profile management interface for configuring agent tools and settings.
#[derive(PartialEq, Clone, Default, Debug, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct ManageProfiles {
    #[serde(default)]
    pub customize_tools: Option<AgentProfileId>,
}

impl ManageProfiles {
    pub fn customize_tools(profile_id: AgentProfileId) -> Self {
        Self {
            customize_tools: Some(profile_id),
        }
    }
}

#[derive(Clone)]
pub(crate) enum ModelUsageContext {
    InlineAssistant,
}

impl ModelUsageContext {
    pub fn configured_model(&self, cx: &App) -> Option<ConfiguredModel> {
        match self {
            Self::InlineAssistant => {
                LanguageModelRegistry::read_global(cx).inline_assistant_model()
            }
        }
    }
}

/// Initializes the `agent` crate.
pub fn init(
    fs: Arc<dyn Fs>,
    client: Arc<Client>,
    prompt_builder: Arc<PromptBuilder>,
    language_registry: Arc<LanguageRegistry>,
    is_eval: bool,
    cx: &mut App,
) {
    agent::ThreadStore::init_global(cx);
    assistant_text_thread::init(client, cx);
    rules_library::init(cx);
    if !is_eval {
        // Initializing the language model from the user settings messes with the eval, so we only initialize them when
        // we're not running inside of the eval.
        init_language_model_settings(cx);
    }
    assistant_slash_command::init(cx);
    agent_panel::init(cx);
    context_server_configuration::init(language_registry.clone(), fs.clone(), cx);
    TextThreadEditor::init(cx);
    workspace::register_serializable_item::<connection_view::AgentThreadItem>(cx);

    register_slash_commands(cx);
    inline_assistant::init(fs.clone(), prompt_builder.clone(), cx);
    terminal_inline_assistant::init(fs.clone(), prompt_builder, cx);
    cx.set_global(workspace::PaneTabBarButtonCallbacks {
        render_buttons: render_workspace_agent_tab_bar_buttons,
    });
    cx.observe_new(move |workspace, window, cx| {
        ConfigureContextServerModal::register(workspace, language_registry.clone(), window, cx)
    })
    .detach();
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(
            move |workspace: &mut Workspace,
                  _: &zed_actions::AcpRegistry,
                  window: &mut Window,
                  cx: &mut Context<Workspace>| {
                let existing = workspace
                    .active_pane()
                    .read(cx)
                    .items()
                    .find_map(|item| item.downcast::<AgentRegistryPage>());

                if let Some(existing) = existing {
                    existing.update(cx, |_, cx| {
                        project::AgentRegistryStore::global(cx)
                            .update(cx, |store, cx| store.refresh(cx));
                    });
                    workspace.activate_item(&existing, true, true, window, cx);
                } else {
                    let registry_page = AgentRegistryPage::new(workspace, window, cx);
                    workspace.add_item_to_active_pane(
                        Box::new(registry_page),
                        None,
                        true,
                        window,
                        cx,
                    );
                }
            },
        );
    })
    .detach();
    cx.observe_new(ManageProfilesModal::register).detach();

    // Update command palette filter based on AI settings
    update_command_palette_filter(cx);

    // Watch for settings changes
    cx.observe_global::<SettingsStore>(|app_cx| {
        // When settings change, update the command palette filter
        update_command_palette_filter(app_cx);
    })
    .detach();

    cx.on_flags_ready(|_, cx| {
        update_command_palette_filter(cx);
    })
    .detach();
}

fn render_workspace_agent_tab_bar_buttons(
    _pane: &mut workspace::Pane,
    window: &mut Window,
    cx: &mut Context<workspace::Pane>,
) -> (Option<gpui::AnyElement>, Option<gpui::AnyElement>) {
    if !AgentSettings::get_global(cx).enabled(cx) {
        return (None, None);
    }

    let pane_id = cx.entity_id().as_u64();
    let agent_menu_id = format!("workspace-agent-menu-{pane_id}");
    let agent_button_id = format!("workspace-agent-button-{pane_id}");
    let new_thread_button_id = format!("workspace-agent-new-thread-{pane_id}");
    let sidebar_button_id = format!("workspace-agent-sidebar-{pane_id}");
    let options_menu_id = format!("workspace-agent-options-menu-{pane_id}");
    let options_button_id = format!("workspace-agent-options-button-{pane_id}");

    let show_sidebar_button = multi_workspace_enabled(cx);
    let sidebar_icon = if crate::agent_panel::sidebar_is_open(window, cx) {
        IconName::ThreadsSidebarLeftOpen
    } else {
        IconName::ThreadsSidebarLeftClosed
    };

    let right_children = h_flex()
        .gap_1()
        .child(
            PopoverMenu::new(agent_menu_id)
                .trigger_with_tooltip(
                    IconButton::new(agent_button_id, IconName::ZedAssistant)
                        .icon_size(IconSize::Small),
                    Tooltip::text("Agent"),
                )
                .menu(|window, cx| {
                    Some(ContextMenu::build(window, cx, |menu, _, _| {
                        menu.action("Open Agent Workspace", OpenAgentWorkspace.boxed_clone())
                            .action("New Agent Thread", NewThread.boxed_clone())
                            .action("New Text Thread", NewTextThread.boxed_clone())
                            .separator()
                            .action("History", OpenHistory.boxed_clone())
                            .action("Settings", zed_actions::agent::OpenSettings.boxed_clone())
                    }))
                }),
        )
        .child(
            PopoverMenu::new(format!("workspace-agent-new-thread-menu-{pane_id}"))
                .trigger_with_tooltip(
                    IconButton::new(new_thread_button_id, IconName::Plus)
                        .icon_size(IconSize::Small),
                    |_window, cx| Tooltip::for_action("New Agent Thread", &NewThread, cx),
                )
                .menu(build_workspace_new_thread_menu),
        );
    let right_children = if show_sidebar_button {
        right_children.child(
            IconButton::new(sidebar_button_id, sidebar_icon)
                .icon_size(IconSize::Small)
                .tooltip(|_window, cx| {
                    Tooltip::for_action("Toggle Threads Sidebar", &ToggleWorkspaceSidebar, cx)
                })
                .on_click(|_, window: &mut Window, cx| {
                    window.dispatch_action(ToggleWorkspaceSidebar.boxed_clone(), cx);
                }),
        )
    } else {
        right_children
    };
    let right_children = right_children
        .child(
            PopoverMenu::new(options_menu_id)
                .trigger_with_tooltip(
                    IconButton::new(options_button_id, IconName::Ellipsis)
                        .icon_size(IconSize::Small),
                    Tooltip::text("Agent Options"),
                )
                .menu(move |window, cx| {
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        menu = menu
                            .action("History", OpenHistory.boxed_clone())
                            .action("Settings", zed_actions::agent::OpenSettings.boxed_clone())
                            .separator()
                            .action(
                                "Rules",
                                zed_actions::assistant::OpenRulesLibrary::default().boxed_clone(),
                            )
                            .action("Profiles", ManageProfiles::default().boxed_clone())
                            .separator()
                            .action("Add More Agents", Box::new(zed_actions::AcpRegistry));

                        if show_sidebar_button {
                            menu = menu.separator().action(
                                "Toggle Threads Sidebar",
                                ToggleWorkspaceSidebar.boxed_clone(),
                            );
                        }

                        menu
                    }))
                }),
        )
        .into_any_element()
        .into();

    (None, right_children)
}

fn build_workspace_new_thread_menu(
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<ContextMenu>> {
    let multi_workspace = window.root::<MultiWorkspace>().flatten()?;
    let workspace = multi_workspace.read(cx).workspace().clone();
    let is_via_collab = workspace.read(cx).project().read(cx).is_via_collab();
    let agent_server_store = workspace
        .read(cx)
        .project()
        .read(cx)
        .agent_server_store()
        .clone();

    Some(ContextMenu::build(window, cx, move |menu, _window, cx| {
        let registry_store = project::AgentRegistryStore::try_global(cx);
        let registry_store_ref = registry_store.as_ref().map(|store| store.read(cx));

        struct AgentMenuItem {
            id: ExternalAgentServerName,
            display_name: SharedString,
        }

        let agent_server_store = agent_server_store.read(cx);
        let agent_items = agent_server_store
            .external_agents()
            .map(|name| {
                let display_name = agent_server_store
                    .agent_display_name(name)
                    .or_else(|| {
                        registry_store_ref
                            .as_ref()
                            .and_then(|store| store.agent(name.0.as_ref()))
                            .map(|agent| agent.name().clone())
                    })
                    .unwrap_or_else(|| name.0.clone());
                AgentMenuItem {
                    id: name.clone(),
                    display_name,
                }
            })
            .sorted_unstable_by_key(|item| item.display_name.to_lowercase())
            .collect::<Vec<_>>();

        let previous_built_in_ids: &[ExternalAgentServerName] = &[
            CLAUDE_AGENT_NAME.into(),
            CODEX_NAME.into(),
            GEMINI_NAME.into(),
        ];
        let promoted_items = previous_built_in_ids
            .iter()
            .filter(|id| !agent_server_store.external_agents.contains_key(*id))
            .filter_map(|name| {
                let display_name = registry_store_ref
                    .as_ref()
                    .and_then(|store| store.agent(name.0.as_ref()))
                    .map(|agent| agent.name().clone())?;
                Some((name.clone(), display_name))
            })
            .sorted_unstable_by_key(|(_, display_name)| display_name.to_lowercase())
            .collect::<Vec<_>>();

        let mut menu = menu
            .item(
                ContextMenuEntry::new("Zed Agent")
                    .icon(IconName::ZedAgent)
                    .icon_color(Color::Muted)
                    .handler(move |window, cx| {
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
            .header("External Agents");

        for item in &agent_items {
            let mut entry = ContextMenuEntry::new(item.display_name.clone());

            let icon_path = agent_server_store.agent_icon(&item.id).or_else(|| {
                registry_store_ref
                    .as_ref()
                    .and_then(|store| store.agent(item.id.0.as_str()))
                    .and_then(|agent| agent.icon_path().cloned())
            });

            entry = if let Some(icon_path) = icon_path {
                entry.custom_icon_svg(icon_path)
            } else {
                entry.icon(IconName::Sparkle)
            };

            menu = menu.item(
                entry
                    .icon_color(Color::Muted)
                    .disabled(is_via_collab)
                    .handler({
                        let agent_id = item.id.clone();
                        move |window, cx| {
                            window.dispatch_action(
                                Box::new(NewExternalAgentThread {
                                    agent: Some(Agent::Custom {
                                        name: agent_id.0.clone(),
                                    }),
                                }),
                                cx,
                            );
                        }
                    }),
            );
        }

        for (agent_id, display_name) in &promoted_items {
            let mut entry = ContextMenuEntry::new(display_name.clone());

            let icon_path = registry_store_ref
                .as_ref()
                .and_then(|store| store.agent(agent_id.0.as_str()))
                .and_then(|agent| agent.icon_path().cloned());

            entry = if let Some(icon_path) = icon_path {
                entry.custom_icon_svg(icon_path)
            } else {
                entry.icon(IconName::Sparkle)
            };

            menu = menu.item(
                entry
                    .icon_color(Color::Muted)
                    .disabled(is_via_collab)
                    .handler({
                        let agent_id = agent_id.clone();
                        move |window, cx| {
                            let fs = <dyn fs::Fs>::global(cx);
                            let agent_id_string = agent_id.to_string();
                            settings::update_settings_file(fs, cx, move |settings, _| {
                                let agent_servers = settings.agent_servers.get_or_insert_default();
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
                            });
                            window.dispatch_action(
                                Box::new(NewExternalAgentThread {
                                    agent: Some(Agent::Custom {
                                        name: agent_id.0.clone(),
                                    }),
                                }),
                                cx,
                            );
                        }
                    }),
            );
        }

        menu.item(
            ContextMenuEntry::new("Add More Agents")
                .icon(IconName::Plus)
                .icon_color(Color::Muted)
                .handler(|window, cx| {
                    window.dispatch_action(Box::new(zed_actions::AcpRegistry), cx)
                }),
        )
    }))
}

fn update_command_palette_filter(cx: &mut App) {
    let disable_ai = DisableAiSettings::get_global(cx).disable_ai;
    let agent_enabled = AgentSettings::get_global(cx).enabled;
    let agent_v2_enabled = cx.has_flag::<AgentV2FeatureFlag>();
    let edit_prediction_provider = AllLanguageSettings::get_global(cx)
        .edit_predictions
        .provider;

    CommandPaletteFilter::update_global(cx, |filter, _| {
        use editor::actions::{
            AcceptEditPrediction, AcceptNextLineEditPrediction, AcceptNextWordEditPrediction,
            NextEditPrediction, PreviousEditPrediction, ShowEditPrediction, ToggleEditPrediction,
        };
        let edit_prediction_actions = [
            TypeId::of::<AcceptEditPrediction>(),
            TypeId::of::<AcceptNextWordEditPrediction>(),
            TypeId::of::<AcceptNextLineEditPrediction>(),
            TypeId::of::<AcceptEditPrediction>(),
            TypeId::of::<ShowEditPrediction>(),
            TypeId::of::<NextEditPrediction>(),
            TypeId::of::<PreviousEditPrediction>(),
            TypeId::of::<ToggleEditPrediction>(),
        ];

        if disable_ai {
            filter.hide_namespace("agent");
            filter.hide_namespace("agents");
            filter.hide_namespace("assistant");
            filter.hide_namespace("copilot");
            filter.hide_namespace("zed_predict_onboarding");
            filter.hide_namespace("edit_prediction");

            filter.hide_action_types(&edit_prediction_actions);
            filter.hide_action_types(&[TypeId::of::<zed_actions::OpenZedPredictOnboarding>()]);
        } else {
            if agent_enabled {
                filter.show_namespace("agent");
                filter.show_namespace("agents");
                filter.show_namespace("assistant");
            } else {
                filter.hide_namespace("agent");
                filter.hide_namespace("agents");
                filter.hide_namespace("assistant");
            }

            match edit_prediction_provider {
                EditPredictionProvider::None => {
                    filter.hide_namespace("edit_prediction");
                    filter.hide_namespace("copilot");
                    filter.hide_action_types(&edit_prediction_actions);
                }
                EditPredictionProvider::Copilot => {
                    filter.show_namespace("edit_prediction");
                    filter.show_namespace("copilot");
                    filter.show_action_types(edit_prediction_actions.iter());
                }
                EditPredictionProvider::Zed
                | EditPredictionProvider::Codestral
                | EditPredictionProvider::Ollama
                | EditPredictionProvider::OpenAiCompatibleApi
                | EditPredictionProvider::Mercury
                | EditPredictionProvider::Experimental(_) => {
                    filter.show_namespace("edit_prediction");
                    filter.hide_namespace("copilot");
                    filter.show_action_types(edit_prediction_actions.iter());
                }
            }

            filter.show_namespace("zed_predict_onboarding");
            filter.show_action_types(&[TypeId::of::<zed_actions::OpenZedPredictOnboarding>()]);
        }

        if agent_v2_enabled {
            filter.show_namespace("multi_workspace");
        } else {
            filter.hide_namespace("multi_workspace");
        }
    });
}

fn init_language_model_settings(cx: &mut App) {
    update_active_language_model_from_settings(cx);

    cx.observe_global::<SettingsStore>(update_active_language_model_from_settings)
        .detach();
    cx.subscribe(
        &LanguageModelRegistry::global(cx),
        |_, event: &language_model::Event, cx| match event {
            language_model::Event::ProviderStateChanged(_)
            | language_model::Event::AddedProvider(_)
            | language_model::Event::RemovedProvider(_)
            | language_model::Event::ProvidersChanged => {
                update_active_language_model_from_settings(cx);
            }
            _ => {}
        },
    )
    .detach();
}

fn update_active_language_model_from_settings(cx: &mut App) {
    let settings = AgentSettings::get_global(cx);

    fn to_selected_model(selection: &LanguageModelSelection) -> language_model::SelectedModel {
        language_model::SelectedModel {
            provider: LanguageModelProviderId::from(selection.provider.0.clone()),
            model: LanguageModelId::from(selection.model.clone()),
        }
    }

    let default = settings.default_model.as_ref().map(to_selected_model);
    let inline_assistant = settings
        .inline_assistant_model
        .as_ref()
        .map(to_selected_model);
    let commit_message = settings
        .commit_message_model
        .as_ref()
        .map(to_selected_model);
    let thread_summary = settings
        .thread_summary_model
        .as_ref()
        .map(to_selected_model);
    let inline_alternatives = settings
        .inline_alternatives
        .iter()
        .map(to_selected_model)
        .collect::<Vec<_>>();

    LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
        registry.select_default_model(default.as_ref(), cx);
        registry.select_inline_assistant_model(inline_assistant.as_ref(), cx);
        registry.select_commit_message_model(commit_message.as_ref(), cx);
        registry.select_thread_summary_model(thread_summary.as_ref(), cx);
        registry.select_inline_alternative_models(inline_alternatives, cx);
    });
}

fn register_slash_commands(cx: &mut App) {
    let slash_command_registry = SlashCommandRegistry::global(cx);

    slash_command_registry.register_command(assistant_slash_commands::FileSlashCommand, true);
    slash_command_registry.register_command(assistant_slash_commands::DeltaSlashCommand, true);
    slash_command_registry.register_command(assistant_slash_commands::OutlineSlashCommand, true);
    slash_command_registry.register_command(assistant_slash_commands::TabSlashCommand, true);
    slash_command_registry.register_command(assistant_slash_commands::PromptSlashCommand, true);
    slash_command_registry.register_command(assistant_slash_commands::SelectionCommand, true);
    slash_command_registry.register_command(assistant_slash_commands::DefaultSlashCommand, false);
    slash_command_registry.register_command(assistant_slash_commands::NowSlashCommand, false);
    slash_command_registry
        .register_command(assistant_slash_commands::DiagnosticsSlashCommand, true);
    slash_command_registry.register_command(assistant_slash_commands::FetchSlashCommand, true);

    cx.observe_flag::<assistant_slash_commands::StreamingExampleSlashCommandFeatureFlag, _>({
        move |is_enabled, _cx| {
            if is_enabled {
                slash_command_registry.register_command(
                    assistant_slash_commands::StreamingExampleSlashCommand,
                    false,
                );
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_settings::{AgentProfileId, AgentSettings};
    use command_palette_hooks::CommandPaletteFilter;
    use editor::actions::AcceptEditPrediction;
    use gpui::{BorrowAppContext, TestAppContext, px};
    use project::DisableAiSettings;
    use settings::{
        DefaultAgentView, DockPosition, NotifyWhenAgentWaiting, PlaySoundWhenAgentDone, Settings,
        SettingsStore,
    };

    #[gpui::test]
    fn test_agent_command_palette_visibility(cx: &mut TestAppContext) {
        // Init settings
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            command_palette_hooks::init(cx);
            AgentSettings::register(cx);
            DisableAiSettings::register(cx);
            AllLanguageSettings::register(cx);
        });

        let agent_settings = AgentSettings {
            enabled: true,
            button: true,
            dock: DockPosition::Right,
            default_width: px(300.),
            default_height: px(600.),
            default_model: None,
            inline_assistant_model: None,
            inline_assistant_use_streaming_tools: false,
            commit_message_model: None,
            thread_summary_model: None,
            inline_alternatives: vec![],
            favorite_models: vec![],
            default_profile: AgentProfileId::default(),
            default_view: DefaultAgentView::Thread,
            profiles: Default::default(),

            notify_when_agent_waiting: NotifyWhenAgentWaiting::default(),
            play_sound_when_agent_done: PlaySoundWhenAgentDone::Never,
            single_file_review: false,
            model_parameters: vec![],
            enable_feedback: false,
            expand_edit_card: true,
            expand_terminal_card: true,
            thinking_display: Default::default(),
            cancel_generation_on_terminal_stop: true,
            use_modifier_to_send: true,
            message_editor_min_lines: 1,
            tool_permissions: Default::default(),
            show_turn_stats: false,
            show_merge_conflict_indicator: true,
            new_thread_location: Default::default(),
            focus_composer_routing: Default::default(),
            focus_composer_fallback: Default::default(),
        };

        cx.update(|cx| {
            AgentSettings::override_global(agent_settings.clone(), cx);
            DisableAiSettings::override_global(DisableAiSettings { disable_ai: false }, cx);

            // Initial update
            update_command_palette_filter(cx);
        });

        // Assert visible
        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                !filter.is_hidden(&NewThread),
                "NewThread should be visible by default"
            );
            assert!(
                !filter.is_hidden(&text_thread_editor::CopyCode),
                "CopyCode should be visible when agent is enabled"
            );
        });

        // Disable agent
        cx.update(|cx| {
            let mut new_settings = agent_settings.clone();
            new_settings.enabled = false;
            AgentSettings::override_global(new_settings, cx);

            // Trigger update
            update_command_palette_filter(cx);
        });

        // Assert hidden
        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                filter.is_hidden(&NewThread),
                "NewThread should be hidden when agent is disabled"
            );
            assert!(
                filter.is_hidden(&text_thread_editor::CopyCode),
                "CopyCode should be hidden when agent is disabled"
            );
        });

        // Test EditPredictionProvider
        // Enable EditPredictionProvider::Copilot
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |s| {
                    s.project
                        .all_languages
                        .edit_predictions
                        .get_or_insert(Default::default())
                        .provider = Some(EditPredictionProvider::Copilot);
                });
            });
            update_command_palette_filter(cx);
        });

        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                !filter.is_hidden(&AcceptEditPrediction),
                "EditPrediction should be visible when provider is Copilot"
            );
        });

        // Disable EditPredictionProvider (None)
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |s| {
                    s.project
                        .all_languages
                        .edit_predictions
                        .get_or_insert(Default::default())
                        .provider = Some(EditPredictionProvider::None);
                });
            });
            update_command_palette_filter(cx);
        });

        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                filter.is_hidden(&AcceptEditPrediction),
                "EditPrediction should be hidden when provider is None"
            );
        });
    }

    #[test]
    fn test_deserialize_legacy_external_agent_variants() {
        assert_eq!(
            serde_json::from_str::<Agent>(r#""claude_code""#).unwrap(),
            Agent::Custom {
                name: CLAUDE_AGENT_NAME.into(),
            },
        );
        assert_eq!(
            serde_json::from_str::<Agent>(r#""codex""#).unwrap(),
            Agent::Custom {
                name: CODEX_NAME.into(),
            },
        );
        assert_eq!(
            serde_json::from_str::<Agent>(r#""gemini""#).unwrap(),
            Agent::Custom {
                name: GEMINI_NAME.into(),
            },
        );
    }

    #[test]
    fn test_deserialize_current_external_agent_variants() {
        assert_eq!(
            serde_json::from_str::<Agent>(r#""native_agent""#).unwrap(),
            Agent::NativeAgent,
        );
        assert_eq!(
            serde_json::from_str::<Agent>(r#"{"custom":{"name":"my-agent"}}"#).unwrap(),
            Agent::Custom {
                name: "my-agent".into(),
            },
        );
    }
}
