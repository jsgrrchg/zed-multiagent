use acp_thread::AgentSessionListRequest;
use agent::{DbThread, ThreadStore};
use agent_client_protocol as acp;
use chrono::Utc;
use collections::HashSet;
use db::kvp::Dismissable;
use fs::Fs;
use futures::FutureExt as _;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, MouseDownEvent,
    Render, SharedString, Task, WeakEntity, Window,
};
use notifications::status_toast::{StatusToast, ToastIcon};
use project::{AgentRegistryStore, AgentServerStore, ExternalAgentServerName};
use ui::{
    Checkbox, CommonAnimationExt as _, KeyBinding, ListItem, ListItemSpacing, Modal, ModalFooter,
    ModalHeader, Section, prelude::*,
};
use util::{ResultExt as _, path_list::PathList};
use workspace::{ModalView, MultiWorkspace, Workspace};

use crate::{Agent, DEFAULT_THREAD_TITLE, agent_connection_store::AgentConnectionStore};

pub struct AcpThreadImportOnboarding;

impl AcpThreadImportOnboarding {
    pub fn dismissed(cx: &App) -> bool {
        let _ = cx;
        <Self as Dismissable>::dismissed()
    }

    pub fn dismiss(cx: &mut App) {
        <Self as Dismissable>::set_dismissed(true, cx);
    }
}

impl Dismissable for AcpThreadImportOnboarding {
    const KEY: &'static str = "dismissed-acp-thread-import";
}

#[derive(Clone)]
struct AgentEntry {
    agent_id: ExternalAgentServerName,
    display_name: SharedString,
    icon_path: Option<SharedString>,
}

struct ImportedThread {
    session_id: acp::SessionId,
    thread: DbThread,
    folder_paths: PathList,
}

pub struct ThreadImportModal {
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    multi_workspace: WeakEntity<MultiWorkspace>,
    agent_entries: Vec<AgentEntry>,
    unchecked_agents: HashSet<ExternalAgentServerName>,
    selected_index: Option<usize>,
    is_importing: bool,
    last_error: Option<SharedString>,
}

impl ThreadImportModal {
    pub fn new(
        agent_server_store: Entity<AgentServerStore>,
        agent_registry_store: Entity<AgentRegistryStore>,
        workspace: WeakEntity<Workspace>,
        multi_workspace: WeakEntity<MultiWorkspace>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        AcpThreadImportOnboarding::dismiss(cx);

        let agent_entries = agent_server_store
            .read(cx)
            .external_agents()
            .map(|agent_id| {
                let display_name = agent_server_store
                    .read(cx)
                    .agent_display_name(agent_id)
                    .or_else(|| {
                        agent_registry_store
                            .read(cx)
                            .agent(agent_id.0.as_ref())
                            .map(|agent| agent.name().clone())
                    })
                    .unwrap_or_else(|| agent_id.0.clone());
                let icon_path = agent_server_store
                    .read(cx)
                    .agent_icon(agent_id)
                    .or_else(|| {
                        agent_registry_store
                            .read(cx)
                            .agent(agent_id.0.as_ref())
                            .and_then(|agent| agent.icon_path().cloned())
                    });

                AgentEntry {
                    agent_id: agent_id.clone(),
                    display_name,
                    icon_path,
                }
            })
            .collect::<Vec<_>>();

        Self {
            focus_handle: cx.focus_handle(),
            workspace,
            multi_workspace,
            agent_entries,
            unchecked_agents: HashSet::default(),
            selected_index: None,
            is_importing: false,
            last_error: None,
        }
    }

    fn selected_agent_ids(&self) -> Vec<ExternalAgentServerName> {
        self.agent_entries
            .iter()
            .filter(|entry| !self.unchecked_agents.contains(&entry.agent_id))
            .map(|entry| entry.agent_id.clone())
            .collect()
    }

    fn set_agent_checked(
        &mut self,
        agent_id: ExternalAgentServerName,
        state: ToggleState,
        cx: &mut Context<Self>,
    ) {
        match state {
            ToggleState::Selected => {
                self.unchecked_agents.remove(&agent_id);
            }
            ToggleState::Unselected | ToggleState::Indeterminate => {
                self.unchecked_agents.insert(agent_id);
            }
        }
        cx.notify();
    }

    fn toggle_agent_checked(&mut self, agent_id: ExternalAgentServerName, cx: &mut Context<Self>) {
        if self.unchecked_agents.contains(&agent_id) {
            self.unchecked_agents.remove(&agent_id);
        } else {
            self.unchecked_agents.insert(agent_id);
        }
        cx.notify();
    }

    fn select_next(&mut self, _: &menu::SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_entries.is_empty() {
            return;
        }

        self.selected_index = Some(match self.selected_index {
            Some(ix) if ix + 1 >= self.agent_entries.len() => 0,
            Some(ix) => ix + 1,
            None => 0,
        });
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.agent_entries.is_empty() {
            return;
        }

        self.selected_index = Some(match self.selected_index {
            Some(0) => self.agent_entries.len() - 1,
            Some(ix) => ix - 1,
            None => self.agent_entries.len() - 1,
        });
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.selected_index
            && let Some(entry) = self.agent_entries.get(ix)
        {
            self.toggle_agent_checked(entry.agent_id.clone(), cx);
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn import_threads(
        &mut self,
        _: &menu::SecondaryConfirm,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_importing {
            return;
        }

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let selected_agent_ids = self.selected_agent_ids();
        if selected_agent_ids.is_empty() {
            return;
        }

        let stores = resolve_agent_connection_stores(&multi_workspace, cx);
        if stores.is_empty() {
            self.last_error = Some("No available ACP connections to import from.".into());
            cx.notify();
            return;
        }

        self.is_importing = true;
        self.last_error = None;
        cx.notify();

        let existing_sessions = ThreadStore::global(cx)
            .read(cx)
            .entries()
            .map(|entry| entry.id)
            .collect::<HashSet<_>>();
        let import_task = find_threads_to_import(selected_agent_ids, existing_sessions, stores, cx);
        let thread_store = ThreadStore::global(cx);

        cx.spawn(async move |this, cx| {
            let imported_threads = import_task.await?;
            let imported_count = imported_threads.len();

            for imported in imported_threads {
                let save_task = thread_store.update(cx, |store, cx| {
                    store.save_thread(
                        imported.session_id.clone(),
                        imported.thread,
                        imported.folder_paths,
                        cx,
                    )
                });
                save_task.await?;
            }

            this.update(cx, |this, cx| {
                this.is_importing = false;
                this.last_error = None;
                this.show_imported_threads_toast(imported_count, cx);
                cx.emit(DismissEvent);
            })
        })
        .detach_and_log_err(cx);
    }

    fn show_imported_threads_toast(&self, imported_count: usize, cx: &mut App) {
        let status_toast = if imported_count == 0 {
            StatusToast::new("No threads found to import.", cx, |this, _cx| {
                this.icon(ToastIcon::new(IconName::Info).color(Color::Muted))
                    .dismiss_button(true)
            })
        } else {
            let message = if imported_count == 1 {
                "Imported 1 thread.".to_string()
            } else {
                format!("Imported {imported_count} threads.")
            };
            StatusToast::new(message, cx, |this, _cx| {
                this.icon(ToastIcon::new(IconName::Check).color(Color::Success))
                    .dismiss_button(true)
            })
        };

        self.workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_status_toast(status_toast, cx);
            })
            .ok();
    }
}

impl EventEmitter<DismissEvent> for ThreadImportModal {}

impl Focusable for ThreadImportModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ThreadImportModal {}

impl Render for ThreadImportModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_agents = !self.agent_entries.is_empty();
        let _disabled_import_thread = self.is_importing
            || !has_agents
            || self.unchecked_agents.len() == self.agent_entries.len();

        let agent_rows = self
            .agent_entries
            .iter()
            .enumerate()
            .map(|(ix, entry)| {
                let is_checked = !self.unchecked_agents.contains(&entry.agent_id);
                let is_focused = self.selected_index == Some(ix);

                ListItem::new(("thread-import-agent", ix))
                    .toggle_state(is_focused)
                    .spacing(ListItemSpacing::Sparse)
                    .disabled(self.is_importing)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .when(!is_checked, |this| this.opacity(0.6))
                            .child(if let Some(icon_path) = entry.icon_path.clone() {
                                Icon::from_external_svg(icon_path)
                                    .color(Color::Muted)
                                    .size(IconSize::Small)
                            } else {
                                Icon::new(IconName::Sparkle)
                                    .color(Color::Muted)
                                    .size(IconSize::Small)
                            })
                            .child(Label::new(entry.display_name.clone())),
                    )
                    .end_slot(
                        Checkbox::new(
                            ("thread-import-agent-checkbox", ix),
                            if is_checked {
                                ToggleState::Selected
                            } else {
                                ToggleState::Unselected
                            },
                        )
                        .on_click({
                            let agent_id = entry.agent_id.clone();
                            cx.listener(move |this, state: &ToggleState, _window, cx| {
                                this.set_agent_checked(agent_id.clone(), *state, cx);
                            })
                        }),
                    )
                    .on_click({
                        let agent_id = entry.agent_id.clone();
                        cx.listener(move |this, _event, _window, cx| {
                            this.toggle_agent_checked(agent_id.clone(), cx);
                        })
                    })
            })
            .collect::<Vec<_>>();

        let has_agents = !self.agent_entries.is_empty();
        let import_disabled = self.is_importing
            || !has_agents
            || self.unchecked_agents.len() == self.agent_entries.len();

        let import_button = Button::new(
            "import-threads",
            if self.is_importing {
                "Importing..."
            } else {
                "Import Threads"
            },
        )
        .disabled(import_disabled)
        .key_binding(
            KeyBinding::for_action(&menu::SecondaryConfirm, cx)
                .map(|kb| kb.size(rems_from_px(12.))),
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.import_threads(&menu::SecondaryConfirm, window, cx);
        }));

        let footer_end = h_flex()
            .gap_2()
            .items_center()
            .when(self.is_importing, |this| {
                this.child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
            })
            .child(import_button);
        v_flex()
            .id("thread-import-modal")
            .key_context("ThreadImportModal")
            .w(rems(34.))
            .elevation_3(cx)
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::import_threads))
            .on_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.focus_handle.focus(window, cx);
            }))
            .child(
                Modal::new("import-threads", None)
                    .header(
                        ModalHeader::new()
                            .headline("Import ACP Threads")
                            .description(
                                "Pull thread metadata from your configured ACP agents so those conversations show up in Zed's sidebar.",
                            )
                            .show_dismiss_button(true),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .id("thread-import-agent-list")
                                .max_h(rems_from_px(320.))
                                .pb_1()
                                .overflow_y_scroll()
                                .when(has_agents, |this| this.children(agent_rows))
                                .when(!has_agents, |this| {
                                    this.child(
                                        Label::new("No ACP agents available.")
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                }),
                        ),
                    )
                    .footer(
                        ModalFooter::new()
                            .when_some(self.last_error.clone(), |this, error| {
                                this.start_slot(
                                    Label::new(error)
                                        .size(LabelSize::Small)
                                        .color(Color::Error)
                                        .truncate(),
                                )
                            })
                            .end_slot(footer_end),
                    ),
            )
    }
}

fn resolve_agent_connection_stores(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &App,
) -> Vec<Entity<AgentConnectionStore>> {
    let mut stores = Vec::new();
    let mut included_local_store = false;

    for workspace in multi_workspace.read(cx).workspaces() {
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);

        let include_store = if project.is_remote() {
            true
        } else if project.is_local() && !included_local_store {
            included_local_store = true;
            true
        } else {
            false
        };

        if !include_store {
            continue;
        }

        if let Some(panel) = workspace.panel::<crate::AgentPanel>(cx) {
            stores.push(panel.read(cx).connection_store().clone());
        }
    }

    stores
}

fn find_threads_to_import(
    agent_ids: Vec<ExternalAgentServerName>,
    existing_sessions: HashSet<acp::SessionId>,
    stores: Vec<Entity<AgentConnectionStore>>,
    cx: &mut App,
) -> Task<anyhow::Result<Vec<ImportedThread>>> {
    let mut wait_for_connection_tasks = Vec::new();

    for store in stores {
        for agent_id in agent_ids.clone() {
            let agent = Agent::Custom {
                name: agent_id.clone().into(),
            };
            let server = agent.server(<dyn Fs>::global(cx), ThreadStore::global(cx));
            let entry = store.update(cx, |store, cx| store.request_connection(agent, server, cx));
            wait_for_connection_tasks.push(
                entry
                    .read(cx)
                    .wait_for_connection()
                    .map(|state| (agent_id, state)),
            );
        }
    }

    let mut session_list_tasks = Vec::new();
    cx.spawn(async move |cx| {
        let results = futures::future::join_all(wait_for_connection_tasks).await;
        for (agent_id, result) in results {
            let Some(state) = result.log_err() else {
                continue;
            };
            let Some(list) = cx.update(|cx| state.connection.session_list(cx)) else {
                continue;
            };
            let task = cx.update(|cx| {
                list.list_sessions(AgentSessionListRequest::default(), cx)
                    .map(|response| (agent_id, response))
            });
            session_list_tasks.push(task);
        }

        let mut sessions_by_agent = Vec::new();
        let results = futures::future::join_all(session_list_tasks).await;
        for (agent_id, result) in results {
            let Some(response) = result.log_err() else {
                continue;
            };
            sessions_by_agent.push((agent_id, response.sessions));
        }

        Ok(collect_importable_threads(
            sessions_by_agent,
            existing_sessions,
        ))
    })
}

fn collect_importable_threads(
    sessions_by_agent: Vec<(ExternalAgentServerName, Vec<acp_thread::AgentSessionInfo>)>,
    mut existing_sessions: HashSet<acp::SessionId>,
) -> Vec<ImportedThread> {
    let mut imports = Vec::new();

    for (_agent_id, sessions) in sessions_by_agent {
        for session in sessions {
            if !existing_sessions.insert(session.session_id.clone()) {
                continue;
            }

            let folder_paths = session
                .cwd
                .as_ref()
                .map(|cwd| PathList::new(&[cwd]))
                .unwrap_or_default();
            let updated_at = session.updated_at.unwrap_or_else(Utc::now);

            imports.push(ImportedThread {
                session_id: session.session_id,
                thread: DbThread {
                    title: session
                        .title
                        .unwrap_or_else(|| SharedString::from(DEFAULT_THREAD_TITLE)),
                    messages: Vec::new(),
                    updated_at,
                    detailed_summary: None,
                    initial_project_snapshot: None,
                    cumulative_token_usage: Default::default(),
                    request_token_usage: Default::default(),
                    model: None,
                    profile: None,
                    imported: true,
                    subagent_context: None,
                    speed: None,
                    thinking_enabled: false,
                    thinking_effort: None,
                    draft_prompt: None,
                    ui_scroll_position: None,
                },
                folder_paths,
            });
        }
    }

    imports
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::path::PathBuf;

    fn make_session(
        session_id: &str,
        title: Option<&str>,
        cwd: Option<&str>,
    ) -> acp_thread::AgentSessionInfo {
        acp_thread::AgentSessionInfo {
            session_id: acp::SessionId::new(session_id),
            cwd: cwd.map(PathBuf::from),
            title: title.map(|title| SharedString::from(title.to_string())),
            updated_at: Some(Utc::now()),
            created_at: None,
            meta: None,
        }
    }

    #[test]
    fn test_collect_importable_threads_skips_existing_sessions() {
        let existing = HashSet::from_iter([acp::SessionId::new("existing")]);
        let sessions = vec![(
            ExternalAgentServerName::from("gemini"),
            vec![
                make_session("existing", Some("Old"), Some("/project")),
                make_session("new", Some("New"), Some("/project")),
            ],
        )];

        let result = collect_importable_threads(sessions, existing);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].session_id.0.as_ref(), "new");
        assert_eq!(result[0].thread.title.as_ref(), "New");
    }

    #[test]
    fn test_collect_importable_threads_marks_threads_as_imported() {
        let result = collect_importable_threads(
            vec![(
                ExternalAgentServerName::from("gemini"),
                vec![make_session("one", Some("Thread"), Some("/project"))],
            )],
            HashSet::default(),
        );

        assert_eq!(result.len(), 1);
        assert!(result[0].thread.imported);
    }

    #[test]
    fn test_collect_importable_threads_uses_cwd_for_folder_paths() {
        let result = collect_importable_threads(
            vec![(
                ExternalAgentServerName::from("gemini"),
                vec![make_session("one", Some("Thread"), Some("/project"))],
            )],
            HashSet::default(),
        );

        assert_eq!(result[0].folder_paths.paths(), &[PathBuf::from("/project")]);
    }
}
