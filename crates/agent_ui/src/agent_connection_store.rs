use std::rc::Rc;

use acp_thread::{AgentConnection, LoadError};
use agent_servers::{AgentServer, AgentServerDelegate};
use anyhow::Result;
use collections::HashMap;
use futures::{FutureExt, future::Shared};
use gpui::{App, AppContext, Context, Entity, EventEmitter, SharedString, Subscription, Task};
use project::{AgentServerStore, AgentServersUpdated, Project};
use watch::Receiver;

use crate::{Agent, ThreadHistory};
use project::ExternalAgentServerName;

pub enum AgentConnectionEntry {
    Connecting {
        connect_task: Shared<Task<Result<AgentConnectedState, LoadError>>>,
    },
    Connected(AgentConnectedState),
    Error {
        error: LoadError,
    },
}

#[derive(Clone)]
pub struct AgentConnectedState {
    pub connection: Rc<dyn AgentConnection>,
    pub history: Entity<ThreadHistory>,
    pub supports_history: bool,
}

impl AgentConnectionEntry {
    pub fn wait_for_connection(&self) -> Shared<Task<Result<AgentConnectedState, LoadError>>> {
        match self {
            AgentConnectionEntry::Connecting { connect_task } => connect_task.clone(),
            AgentConnectionEntry::Connected(state) => Task::ready(Ok(state.clone())).shared(),
            AgentConnectionEntry::Error { error } => Task::ready(Err(error.clone())).shared(),
        }
    }

    pub fn history(&self) -> Option<&Entity<ThreadHistory>> {
        match self {
            AgentConnectionEntry::Connected(state) => {
                if state.supports_history {
                    Some(&state.history)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn status(&self) -> AgentConnectionStatus {
        match self {
            AgentConnectionEntry::Connecting { .. } => AgentConnectionStatus::Connecting,
            AgentConnectionEntry::Connected(_) => AgentConnectionStatus::Connected,
            AgentConnectionEntry::Error { .. } => AgentConnectionStatus::Disconnected,
        }
    }
}

pub enum AgentConnectionEntryEvent {
    NewVersionAvailable(SharedString),
}

impl EventEmitter<AgentConnectionEntryEvent> for AgentConnectionEntry {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
}

pub struct AgentConnectionStore {
    project: Entity<Project>,
    entries: HashMap<Agent, Entity<AgentConnectionEntry>>,
    _subscriptions: Vec<Subscription>,
}

impl AgentConnectionStore {
    pub fn new(project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let agent_server_store = project.read(cx).agent_server_store().clone();
        let subscription = cx.subscribe(&agent_server_store, Self::handle_agent_servers_updated);
        Self {
            project,
            entries: HashMap::default(),
            _subscriptions: vec![subscription],
        }
    }

    pub fn entry(&self, key: &Agent) -> Option<&Entity<AgentConnectionEntry>> {
        self.entries.get(key)
    }

    pub fn connection_status(&self, key: &Agent, cx: &App) -> AgentConnectionStatus {
        self.entries
            .get(key)
            .map(|entry| entry.read(cx).status())
            .unwrap_or(AgentConnectionStatus::Disconnected)
    }

    pub fn restart_connection(
        &mut self,
        key: Agent,
        server: Rc<dyn AgentServer>,
        cx: &mut Context<Self>,
    ) -> Entity<AgentConnectionEntry> {
        if let Some(entry) = self.entries.get(&key)
            && matches!(entry.read(cx), AgentConnectionEntry::Connecting { .. })
        {
            return entry.clone();
        }

        self.entries.remove(&key);
        self.request_connection(key, server, cx)
    }

    pub fn invalidate_connection(&mut self, key: &Agent, cx: &mut Context<Self>) -> bool {
        self.invalidate_connection_if(key, |_| true, cx)
    }

    pub fn request_connection(
        &mut self,
        key: Agent,
        server: Rc<dyn AgentServer>,
        cx: &mut Context<Self>,
    ) -> Entity<AgentConnectionEntry> {
        self.entries.get(&key).cloned().unwrap_or_else(|| {
            let (mut new_version_rx, connect_task) = self.start_connection(server.clone(), cx);
            let connect_task = connect_task.shared();

            let entry = cx.new(|_cx| AgentConnectionEntry::Connecting {
                connect_task: connect_task.clone(),
            });

            self.entries.insert(key.clone(), entry.clone());
            cx.notify();

            cx.spawn({
                let key = key.clone();
                let entry = entry.clone();
                async move |this, cx| match connect_task.await {
                    Ok(connected_state) => {
                        entry.update(cx, |entry, cx| {
                            if let AgentConnectionEntry::Connecting { .. } = entry {
                                *entry = AgentConnectionEntry::Connected(connected_state);
                                cx.notify();
                            }
                        });
                        this.update(cx, |_this, cx| cx.notify()).ok();
                    }
                    Err(error) => {
                        entry.update(cx, |entry, cx| {
                            if let AgentConnectionEntry::Connecting { .. } = entry {
                                *entry = AgentConnectionEntry::Error { error };
                                cx.notify();
                            }
                        });
                        this.update(cx, |this, cx| {
                            this.invalidate_connection_if_entry(&key, &entry, cx);
                        })
                        .ok();
                    }
                }
            })
            .detach();

            cx.spawn({
                let entry = entry.clone();
                async move |this, cx| {
                    while let Ok(version) = new_version_rx.recv().await {
                        if let Some(version) = version {
                            entry.update(cx, |_entry, cx| {
                                cx.emit(AgentConnectionEntryEvent::NewVersionAvailable(
                                    version.clone().into(),
                                ));
                            });
                            this.update(cx, |this, cx| {
                                this.invalidate_connection_if_entry(&key, &entry, cx);
                            })
                            .ok();
                        }
                    }
                }
            })
            .detach();

            entry
        })
    }

    fn handle_agent_servers_updated(
        &mut self,
        store: Entity<AgentServerStore>,
        _: &AgentServersUpdated,
        cx: &mut Context<Self>,
    ) {
        let store = store.read(cx);
        let initial_entry_count = self.entries.len();
        self.entries.retain(|key, _| match key {
            Agent::NativeAgent => true,
            Agent::Custom { name } => store
                .external_agents
                .contains_key(&ExternalAgentServerName(name.clone())),
        });
        if self.entries.len() != initial_entry_count {
            cx.notify();
        }
    }

    fn start_connection(
        &self,
        server: Rc<dyn AgentServer>,
        cx: &mut Context<Self>,
    ) -> (
        Receiver<Option<String>>,
        Task<Result<AgentConnectedState, LoadError>>,
    ) {
        let (new_version_tx, new_version_rx) = watch::channel::<Option<String>>(None);

        let agent_server_store = self.project.read(cx).agent_server_store().clone();
        let delegate = AgentServerDelegate::new(agent_server_store, Some(new_version_tx));

        let connect_task = server.connect(delegate, self.project.clone(), cx);
        let connect_task = cx.spawn(async move |_this, cx| match connect_task.await {
            Ok(connection) => cx.update(|cx| {
                let session_list = connection.session_list(cx);
                let supports_history = session_list.is_some();
                let history = cx.new(|cx| ThreadHistory::new(session_list, cx));
                Ok(AgentConnectedState {
                    connection,
                    history,
                    supports_history,
                })
            }),
            Err(err) => match err.downcast::<LoadError>() {
                Ok(load_error) => Err(load_error),
                Err(err) => Err(LoadError::Other(SharedString::from(err.to_string()))),
            },
        });
        (new_version_rx, connect_task)
    }

    fn invalidate_connection_if_entry(
        &mut self,
        key: &Agent,
        entry: &Entity<AgentConnectionEntry>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.invalidate_connection_if(
            key,
            |current_entry| current_entry.entity_id() == entry.entity_id(),
            cx,
        )
    }

    fn invalidate_connection_if(
        &mut self,
        key: &Agent,
        should_invalidate: impl FnOnce(&Entity<AgentConnectionEntry>) -> bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let should_remove = self.entries.get(key).is_some_and(should_invalidate);
        if should_remove {
            self.entries.remove(key);
            cx.notify();
        }
        should_remove
    }
}
