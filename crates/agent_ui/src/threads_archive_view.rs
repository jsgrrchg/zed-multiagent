use std::sync::Arc;

use crate::{
    AcpThreadImportOnboarding, Agent, ThreadImportModal,
    agent_connection_store::AgentConnectionStore, thread_history::ThreadHistory,
};
use acp_thread::AgentSessionInfo;
use agent::ThreadStore;
use chrono::{DateTime, Datelike as _, Local, NaiveDate, TimeDelta, Utc};
use editor::Editor;
use fs::Fs;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, ListState, Render,
    SharedString, Subscription, Task, WeakEntity, Window, list, prelude::*, px,
};
use itertools::Itertools as _;
use menu::{Confirm, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use project::{AgentRegistryStore, AgentServerStore, ExternalAgentServerName};
use theme::ActiveTheme;
use ui::{
    ButtonLike, CommonAnimationExt, ContextMenu, ContextMenuEntry, HighlightedLabel, ListItem,
    PopoverMenu, PopoverMenuHandle, Tab, TintColor, Tooltip, WithScrollbar, prelude::*,
};
use util::ResultExt as _;
use workspace::{MultiWorkspace, Workspace};
use zed_actions::editor::{MoveDown, MoveUp};

#[derive(Clone)]
enum ArchiveListItem {
    BucketSeparator(TimeBucket),
    Entry {
        session: AgentSessionInfo,
        highlight_positions: Vec<usize>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimeBucket {
    Today,
    Yesterday,
    ThisWeek,
    PastWeek,
    Older,
}

impl TimeBucket {
    fn from_dates(reference: NaiveDate, date: NaiveDate) -> Self {
        if date == reference {
            return TimeBucket::Today;
        }
        if date == reference - TimeDelta::days(1) {
            return TimeBucket::Yesterday;
        }
        let week = date.iso_week();
        if reference.iso_week() == week {
            return TimeBucket::ThisWeek;
        }
        let last_week = (reference - TimeDelta::days(7)).iso_week();
        if week == last_week {
            return TimeBucket::PastWeek;
        }
        TimeBucket::Older
    }

    fn label(&self) -> &'static str {
        match self {
            TimeBucket::Today => "Today",
            TimeBucket::Yesterday => "Yesterday",
            TimeBucket::ThisWeek => "This Week",
            TimeBucket::PastWeek => "Past Week",
            TimeBucket::Older => "Older",
        }
    }
}

fn fuzzy_match_positions(query: &str, text: &str) -> Option<Vec<usize>> {
    let mut positions = Vec::new();
    let mut query_chars = query.chars().peekable();
    for (byte_idx, candidate_char) in text.char_indices() {
        if let Some(&query_char) = query_chars.peek() {
            if candidate_char.eq_ignore_ascii_case(&query_char) {
                positions.push(byte_idx);
                query_chars.next();
            }
        } else {
            break;
        }
    }
    if query_chars.peek().is_none() {
        Some(positions)
    } else {
        None
    }
}

fn archive_empty_state_message(
    has_history: bool,
    is_empty: bool,
    has_query: bool,
) -> Option<&'static str> {
    if !is_empty {
        None
    } else if !has_history {
        Some("This agent does not support viewing archived threads.")
    } else if has_query {
        Some("No threads match your search.")
    } else {
        Some("No archived threads yet.")
    }
}

pub fn format_history_entry_timestamp(entry_time: DateTime<Utc>) -> String {
    let now = Utc::now();
    let duration = now.signed_duration_since(entry_time);

    let minutes = duration.num_minutes();
    let hours = duration.num_hours();
    let days = duration.num_days();
    let weeks = days / 7;
    let months = days / 30;

    if minutes < 60 {
        format!("{}m", minutes.max(1))
    } else if hours < 24 {
        format!("{}h", hours.max(1))
    } else if days < 7 {
        format!("{}d", days.max(1))
    } else if weeks < 4 {
        format!("{}w", weeks.max(1))
    } else {
        format!("{}mo", months.max(1))
    }
}

pub enum ThreadsArchiveViewEvent {
    Close,
    OpenThread {
        agent: Agent,
        session_info: AgentSessionInfo,
    },
}

impl EventEmitter<ThreadsArchiveViewEvent> for ThreadsArchiveView {}

pub struct ThreadsArchiveView {
    agent_connection_store: Entity<AgentConnectionStore>,
    agent_server_store: Entity<AgentServerStore>,
    agent_registry_store: WeakEntity<AgentRegistryStore>,
    thread_store: Entity<ThreadStore>,
    fs: Arc<dyn Fs>,
    history: Option<Entity<ThreadHistory>>,
    _history_subscription: Subscription,
    selected_agent: Agent,
    focus_handle: FocusHandle,
    list_state: ListState,
    items: Vec<ArchiveListItem>,
    selection: Option<usize>,
    filter_editor: Entity<Editor>,
    _subscriptions: Vec<gpui::Subscription>,
    selected_agent_menu: PopoverMenuHandle<ContextMenu>,
    _refresh_history_task: Task<()>,
    is_loading: bool,
    workspace: WeakEntity<Workspace>,
    multi_workspace: WeakEntity<MultiWorkspace>,
}

impl ThreadsArchiveView {
    pub fn new(
        agent_connection_store: Entity<AgentConnectionStore>,
        agent_server_store: Entity<AgentServerStore>,
        agent_registry_store: WeakEntity<AgentRegistryStore>,
        thread_store: Entity<ThreadStore>,
        fs: Arc<dyn Fs>,
        workspace: WeakEntity<Workspace>,
        multi_workspace: WeakEntity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search archive…", window, cx);
            editor
        });

        let filter_editor_subscription =
            cx.subscribe(&filter_editor, |this: &mut Self, _, event, cx| {
                if let editor::EditorEvent::BufferEdited = event {
                    this.update_items(cx);
                }
            });

        let mut this = Self {
            agent_connection_store,
            agent_server_store,
            agent_registry_store,
            thread_store,
            fs,
            history: None,
            _history_subscription: Subscription::new(|| {}),
            selected_agent: Agent::NativeAgent,
            focus_handle,
            list_state: ListState::new(0, gpui::ListAlignment::Top, px(1000.)),
            items: Vec::new(),
            selection: None,
            filter_editor,
            _subscriptions: vec![filter_editor_subscription],
            selected_agent_menu: PopoverMenuHandle::default(),
            _refresh_history_task: Task::ready(()),
            is_loading: true,
            workspace,
            multi_workspace,
        };
        this.set_selected_agent(Agent::NativeAgent, window, cx);
        this
    }

    fn set_selected_agent(&mut self, agent: Agent, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_agent = agent.clone();
        self.is_loading = true;
        self.history = None;
        self.items.clear();
        self.selection = None;
        self.list_state.reset(0);
        self.reset_filter_editor_text(window, cx);

        let server = agent.server(self.fs.clone(), self.thread_store.clone());
        let connection = self
            .agent_connection_store
            .update(cx, |store, cx| store.request_connection(agent, server, cx));

        let task = connection.read(cx).wait_for_connection();
        self._refresh_history_task = cx.spawn(async move |this, cx| {
            if let Some(state) = task.await.log_err() {
                let history = if state.supports_history {
                    Some(state.history)
                } else {
                    None
                };
                this.update(cx, |this, cx| this.set_history(history, cx))
                    .ok();
            }
        });

        cx.notify();
    }

    fn set_history(&mut self, history: Option<Entity<ThreadHistory>>, cx: &mut Context<Self>) {
        self._history_subscription = Subscription::new(|| {});
        if let Some(history) = history.as_ref() {
            self._history_subscription = cx.observe(history, |this, _, cx| {
                this.update_items(cx);
            });
            history.update(cx, |history, cx| {
                history.refresh_full_history(cx);
            });
        }
        self.history = history;
        self.is_loading = false;
        self.update_items(cx);
        cx.notify();
    }

    fn update_items(&mut self, cx: &mut Context<Self>) {
        let Some(history) = self.history.as_ref() else {
            return;
        };

        let sessions = history.read(cx).sessions().to_vec();
        let query = self.filter_editor.read(cx).text(cx).to_lowercase();
        let today = Local::now().naive_local().date();

        let mut items = Vec::with_capacity(sessions.len() + 5);
        let mut current_bucket: Option<TimeBucket> = None;

        for session in sessions {
            let highlight_positions = if !query.is_empty() {
                let title = session.title.as_ref().map(|t| t.as_ref()).unwrap_or("");
                match fuzzy_match_positions(&query, title) {
                    Some(positions) => positions,
                    None => continue,
                }
            } else {
                Vec::new()
            };

            let entry_bucket = session
                .updated_at
                .map(|timestamp| {
                    let entry_date = timestamp.with_timezone(&Local).naive_local().date();
                    TimeBucket::from_dates(today, entry_date)
                })
                .unwrap_or(TimeBucket::Older);

            if Some(entry_bucket) != current_bucket {
                current_bucket = Some(entry_bucket);
                items.push(ArchiveListItem::BucketSeparator(entry_bucket));
            }

            items.push(ArchiveListItem::Entry {
                session,
                highlight_positions,
            });
        }

        self.list_state.reset(items.len());
        self.items = items;
        cx.notify();
    }

    fn reset_filter_editor_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_editor.update(cx, |editor, cx| {
            editor.set_text("", window, cx);
        });
    }

    pub fn is_filter_editor_focused(&self, window: &Window, cx: &App) -> bool {
        self.filter_editor
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_filter_editor_text(window, cx);
        cx.emit(ThreadsArchiveViewEvent::Close);
    }

    fn open_thread(
        &mut self,
        session_info: AgentSessionInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        self.reset_filter_editor_text(window, cx);
        cx.emit(ThreadsArchiveViewEvent::OpenThread {
            agent: self.selected_agent.clone(),
            session_info,
        });
    }

    fn should_offer_thread_import(&self, cx: &App) -> bool {
        self.agent_server_store
            .read(cx)
            .external_agents()
            .next()
            .is_some()
    }

    fn show_thread_import_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(agent_registry_store) = self.agent_registry_store.upgrade() else {
            return;
        };

        let agent_server_store = self.agent_server_store.clone();
        let workspace_handle = workspace.downgrade();
        let multi_workspace = self.multi_workspace.clone();

        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                ThreadImportModal::new(
                    agent_server_store.clone(),
                    agent_registry_store.clone(),
                    workspace_handle.clone(),
                    multi_workspace.clone(),
                    window,
                    cx,
                )
            });
        });
    }

    fn render_import_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let description = (!AcpThreadImportOnboarding::dismissed(cx)).then_some(
            "Import ACP threads into Zed's sidebar so you can reopen them from the same place as local threads.",
        );

        v_flex()
            .w_full()
            .p_1p5()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .when_some(description, |this, text| {
                this.child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
            })
            .child(
                Button::new("import-acp-threads", "Import ACP Threads")
                    .full_width()
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Outlined)
                    .start_icon(
                        Icon::new(IconName::ThreadImport)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_thread_import_modal(window, cx);
                    })),
            )
    }

    fn is_selectable_item(&self, ix: usize) -> bool {
        matches!(self.items.get(ix), Some(ArchiveListItem::Entry { .. }))
    }

    fn find_next_selectable(&self, start: usize) -> Option<usize> {
        (start..self.items.len()).find(|&i| self.is_selectable_item(i))
    }

    fn find_previous_selectable(&self, start: usize) -> Option<usize> {
        (0..=start).rev().find(|&i| self.is_selectable_item(i))
    }

    fn editor_move_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        self.select_next(&SelectNext, window, cx);
    }

    fn editor_move_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        self.select_previous(&SelectPrevious, window, cx);
    }

    fn select_next(&mut self, _: &SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.selection {
            Some(ix) => self.find_next_selectable(ix + 1),
            None => self.find_next_selectable(0),
        };
        if let Some(next) = next {
            self.selection = Some(next);
            self.list_state.scroll_to_reveal_item(next);
            cx.notify();
        }
    }

    fn select_previous(
        &mut self,
        _: &SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prev = match self.selection {
            Some(ix) if ix > 0 => self.find_previous_selectable(ix - 1),
            None => {
                let last = self.items.len().saturating_sub(1);
                self.find_previous_selectable(last)
            }
            _ => return,
        };
        if let Some(prev) = prev {
            self.selection = Some(prev);
            self.list_state.scroll_to_reveal_item(prev);
            cx.notify();
        }
    }

    fn select_first(&mut self, _: &SelectFirst, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(first) = self.find_next_selectable(0) {
            self.selection = Some(first);
            self.list_state.scroll_to_reveal_item(first);
            cx.notify();
        }
    }

    fn select_last(&mut self, _: &SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        let last = self.items.len().saturating_sub(1);
        if let Some(last) = self.find_previous_selectable(last) {
            self.selection = Some(last);
            self.list_state.scroll_to_reveal_item(last);
            cx.notify();
        }
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.selection else { return };
        let Some(ArchiveListItem::Entry { session, .. }) = self.items.get(ix) else {
            return;
        };
        self.open_thread(session.clone(), window, cx);
    }

    fn render_list_entry(
        &mut self,
        ix: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(item) = self.items.get(ix) else {
            return div().into_any_element();
        };

        match item {
            ArchiveListItem::BucketSeparator(bucket) => div()
                .w_full()
                .px_2()
                .pt_3()
                .pb_1()
                .child(
                    Label::new(bucket.label())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
            ArchiveListItem::Entry {
                session,
                highlight_positions,
            } => {
                let is_selected = self.selection == Some(ix);
                let title: SharedString =
                    session.title.clone().unwrap_or_else(|| "Untitled".into());
                let session_info = session.clone();
                let highlight_positions = highlight_positions.clone();

                let timestamp = session
                    .created_at
                    .or(session.updated_at)
                    .map(format_history_entry_timestamp);

                let id = SharedString::from(format!("archive-entry-{}", ix));

                let title_label = if highlight_positions.is_empty() {
                    Label::new(title)
                        .size(LabelSize::Small)
                        .truncate()
                        .into_any_element()
                } else {
                    HighlightedLabel::new(title, highlight_positions)
                        .size(LabelSize::Small)
                        .truncate()
                        .into_any_element()
                };

                ListItem::new(id)
                    .toggle_state(is_selected)
                    .child(
                        h_flex()
                            .min_w_0()
                            .w_full()
                            .py_1()
                            .pl_0p5()
                            .pr_1p5()
                            .gap_2()
                            .justify_between()
                            .child(title_label)
                            .when_some(timestamp, |this, ts| {
                                this.child(
                                    Label::new(ts).size(LabelSize::Small).color(Color::Muted),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_thread(session_info.clone(), window, cx);
                    }))
                    .into_any_element()
            }
        }
    }

    fn render_agent_picker(&self, cx: &mut Context<Self>) -> PopoverMenu<ContextMenu> {
        let agent_server_store = self.agent_server_store.clone();

        let (chevron_icon, icon_color) = if self.selected_agent_menu.is_deployed() {
            (IconName::ChevronUp, Color::Accent)
        } else {
            (IconName::ChevronDown, Color::Muted)
        };

        let selected_agent_icon = if let Agent::Custom { name } = &self.selected_agent {
            let store = agent_server_store.read(cx);
            let icon = store.agent_icon(&ExternalAgentServerName(name.clone()));

            if let Some(icon) = icon {
                Icon::from_external_svg(icon)
            } else {
                Icon::new(IconName::Sparkle)
            }
            .color(Color::Muted)
            .size(IconSize::Small)
        } else {
            Icon::new(IconName::ZedAgent)
                .color(Color::Muted)
                .size(IconSize::Small)
        };

        let this = cx.weak_entity();

        PopoverMenu::new("agent_history_menu")
            .trigger(
                ButtonLike::new("selected_agent")
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .child(
                        h_flex().gap_1().child(selected_agent_icon).child(
                            Icon::new(chevron_icon)
                                .color(icon_color)
                                .size(IconSize::XSmall),
                        ),
                    ),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |menu, _window, cx| {
                    menu.item(
                        ContextMenuEntry::new("Zed Agent")
                            .icon(IconName::ZedAgent)
                            .icon_color(Color::Muted)
                            .handler({
                                let this = this.clone();
                                move |window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.set_selected_agent(Agent::NativeAgent, window, cx)
                                    })
                                    .ok();
                                }
                            }),
                    )
                    .separator()
                    .map(|mut menu| {
                        let agent_server_store = agent_server_store.read(cx);
                        let registry_store = project::AgentRegistryStore::try_global(cx);
                        let registry_store_ref = registry_store.as_ref().map(|s| s.read(cx));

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
                            let mut entry = ContextMenuEntry::new(item.display_name.clone());

                            let icon_path = agent_server_store.agent_icon(&item.id).or_else(|| {
                                registry_store_ref
                                    .as_ref()
                                    .and_then(|store| store.agent(item.id.0.as_str()))
                                    .and_then(|a| a.icon_path().cloned())
                            });

                            if let Some(icon_path) = icon_path {
                                entry = entry.custom_icon_svg(icon_path);
                            } else {
                                entry = entry.icon(IconName::ZedAgent);
                            }

                            entry = entry.icon_color(Color::Muted).handler({
                                let this = this.clone();
                                let agent = Agent::Custom {
                                    name: item.id.0.clone(),
                                };
                                move |window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.set_selected_agent(agent.clone(), window, cx)
                                    })
                                    .ok();
                                }
                            });

                            menu = menu.item(entry);
                        }
                        menu
                    })
                }))
            })
            .with_handle(self.selected_agent_menu.clone())
            .anchor(gpui::Corner::TopRight)
            .offset(gpui::Point {
                x: px(1.0),
                y: px(1.0),
            })
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_query = !self.filter_editor.read(cx).text(cx).is_empty();

        h_flex()
            .h(Tab::container_height(cx))
            .px_1()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .gap_1p5()
                    .child(
                        IconButton::new("back", IconName::ArrowLeft)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Back to Sidebar"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_back(window, cx);
                            })),
                    )
                    .child(self.filter_editor.clone())
                    .when(has_query, |this| {
                        this.border_r_1().child(
                            IconButton::new("clear_archive_filter", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Clear Search"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_filter_editor_text(window, cx);
                                    this.update_items(cx);
                                })),
                        )
                    }),
            )
            .child(self.render_agent_picker(cx))
    }
}

impl Focusable for ThreadsArchiveView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ThreadsArchiveView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty = self.items.is_empty();
        let has_query = !self.filter_editor.read(cx).text(cx).is_empty();
        let has_history = self.history.is_some();

        let content = if self.is_loading {
            v_flex()
                .flex_1()
                .justify_center()
                .items_center()
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
                .into_any_element()
        } else if let Some(message) = archive_empty_state_message(has_history, is_empty, has_query)
        {
            v_flex()
                .flex_1()
                .justify_center()
                .items_center()
                .child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .overflow_hidden()
                .child(
                    list(
                        self.list_state.clone(),
                        cx.processor(Self::render_list_entry),
                    )
                    .flex_1()
                    .size_full(),
                )
                .vertical_scrollbar_for(&self.list_state, window, cx)
                .into_any_element()
        };

        v_flex()
            .key_context("ThreadsArchiveView")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::editor_move_down))
            .on_action(cx.listener(Self::editor_move_up))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .size_full()
            .bg(cx.theme().colors().surface_background)
            .child(self.render_header(cx))
            .child(content)
            .when(self.should_offer_thread_import(cx), |this| {
                this.child(self.render_import_footer(cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fuzzy_match_positions_returns_byte_indices() {
        // "🔥abc" — the fire emoji is 4 bytes, so 'a' starts at byte 4, 'b' at 5, 'c' at 6.
        let text = "🔥abc";
        let positions = fuzzy_match_positions("ab", text).expect("should match");
        assert_eq!(positions, vec![4, 5]);

        // Verify positions are valid char boundaries (this is the assertion that
        // panicked before the fix).
        for &pos in &positions {
            assert!(
                text.is_char_boundary(pos),
                "position {pos} is not a valid UTF-8 boundary in {text:?}"
            );
        }
    }

    #[test]
    fn test_fuzzy_match_positions_ascii_still_works() {
        let positions = fuzzy_match_positions("he", "hello").expect("should match");
        assert_eq!(positions, vec![0, 1]);
    }

    #[test]
    fn test_fuzzy_match_positions_case_insensitive() {
        let positions = fuzzy_match_positions("HE", "hello").expect("should match");
        assert_eq!(positions, vec![0, 1]);
    }

    #[test]
    fn test_fuzzy_match_positions_no_match() {
        assert!(fuzzy_match_positions("xyz", "hello").is_none());
    }

    #[test]
    fn test_fuzzy_match_positions_multi_byte_interior() {
        // "café" — 'é' is 2 bytes (0xC3 0xA9), so 'f' starts at byte 4, 'é' at byte 5.
        let text = "café";
        let positions = fuzzy_match_positions("fé", text).expect("should match");
        // 'c'=0, 'a'=1, 'f'=2, 'é'=3..4 — wait, let's verify:
        // Actually: c=1 byte, a=1 byte, f=1 byte, é=2 bytes
        // So byte positions: c=0, a=1, f=2, é=3
        assert_eq!(positions, vec![2, 3]);
        for &pos in &positions {
            assert!(
                text.is_char_boundary(pos),
                "position {pos} is not a valid UTF-8 boundary in {text:?}"
            );
        }
    }
}
