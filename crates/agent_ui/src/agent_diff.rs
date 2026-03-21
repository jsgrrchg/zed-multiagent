use crate::agent_panel::AgentType;
use crate::{Keep, KeepAll, OpenAgentDiff, Reject, RejectAll};
use acp_thread::{AcpThread, AcpThreadEvent};
use action_log::{ActionLogTelemetry, LastRejectUndo};
use agent_client_protocol as acp;
use agent_settings::AgentSettings;
use anyhow::Result;
use buffer_diff::DiffHunkStatus;
use collections::{HashMap, HashSet};
use editor::{
    Direction, Editor, EditorEvent, EditorSettings, MultiBuffer, MultiBufferSnapshot,
    SelectionEffects, ToPoint,
    actions::{GoToHunk, GoToPreviousHunk},
    multibuffer_context_lines,
    scroll::Autoscroll,
};

use gpui::{
    Action, AnyElement, App, AppContext, Corner, Empty, Entity, EventEmitter, FocusHandle,
    Focusable, Global, SharedString, Subscription, Task, WeakEntity, Window, prelude::*,
};

use language::{Buffer, Capability, OffsetRangeExt, Point};
use multi_buffer::{self, PathKey};
use project::{Project, ProjectItem, ProjectPath};
use settings::{Settings, SettingsStore};
use std::{
    any::{Any, TypeId},
    collections::hash_map::Entry,
    ops::Range,
    sync::Arc,
    time::Instant,
};
use ui::{
    Chip, CommonAnimationExt, ContextMenu, IconButtonShape, KeyBinding, PopoverMenu, TintColor,
    Tooltip, prelude::*, vertical_divider,
};
use util::ResultExt;
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace,
    item::{ItemEvent, SaveOptions, TabContentParams},
    searchable::SearchableItemHandle,
};
use zed_actions::assistant::ToggleFocus;

pub struct AgentDiffPane {
    multibuffer: Entity<MultiBuffer>,
    editor: Entity<Editor>,
    thread: Entity<AcpThread>,
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    title: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl AgentDiffPane {
    pub fn deploy(
        thread: Entity<AcpThread>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        workspace.update(cx, |workspace, cx| {
            Self::deploy_in_workspace(thread, workspace, window, cx)
        })
    }

    pub fn deploy_in_workspace(
        thread: Entity<AcpThread>,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let existing_diff = workspace
            .items_of_type::<AgentDiffPane>(cx)
            .find(|diff| diff.read(cx).thread == thread);

        if let Some(existing_diff) = existing_diff {
            workspace.activate_item(&existing_diff, true, true, window, cx);
            existing_diff
        } else {
            let agent_diff = cx
                .new(|cx| AgentDiffPane::new(thread.clone(), workspace.weak_handle(), window, cx));
            workspace.add_item_to_center(Box::new(agent_diff.clone()), window, cx);
            agent_diff
        }
    }

    pub fn new(
        thread: Entity<AcpThread>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let multibuffer = cx.new(|_| MultiBuffer::new(Capability::ReadWrite));

        let project = thread.read(cx).project().clone();
        let editor = cx.new(|cx| {
            let mut editor =
                Editor::for_multibuffer(multibuffer.clone(), Some(project.clone()), window, cx);
            editor.disable_inline_diagnostics();
            editor.set_expand_all_diff_hunks(cx);
            editor.set_render_diff_hunk_controls(
                pane_diff_hunk_controls(&thread, workspace.clone()),
                cx,
            );
            editor.register_addon(AgentDiffAddon);
            editor
        });

        let action_log = thread.read(cx).action_log().clone();

        let mut this = Self {
            _subscriptions: vec![
                cx.observe_in(&action_log, window, |this, _action_log, window, cx| {
                    this.update_excerpts(window, cx)
                }),
                cx.subscribe(&thread, |this, _thread, event, cx| {
                    this.handle_acp_thread_event(event, cx)
                }),
            ],
            title: SharedString::default(),
            multibuffer,
            editor,
            thread,
            focus_handle,
            workspace,
        };
        this.update_excerpts(window, cx);
        this.update_title(cx);
        this
    }

    fn update_excerpts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed_buffers = self
            .thread
            .read(cx)
            .action_log()
            .read(cx)
            .changed_buffers(cx);

        // Sort edited files alphabetically for consistency with Git diff view
        let mut sorted_buffers: Vec<_> = changed_buffers.iter().collect();
        sorted_buffers.sort_by(|(buffer_a, _), (buffer_b, _)| {
            let path_a = buffer_a.read(cx).file().map(|f| f.path().clone());
            let path_b = buffer_b.read(cx).file().map(|f| f.path().clone());
            path_a.cmp(&path_b)
        });

        let mut paths_to_delete = self
            .multibuffer
            .read(cx)
            .paths()
            .cloned()
            .collect::<HashSet<_>>();

        for (buffer, diff_handle) in sorted_buffers {
            if buffer.read(cx).file().is_none() {
                continue;
            }

            let path_key = PathKey::for_buffer(&buffer, cx);
            paths_to_delete.remove(&path_key);

            let snapshot = buffer.read(cx).snapshot();

            let diff_hunk_ranges = diff_handle
                .read(cx)
                .snapshot(cx)
                .hunks_intersecting_range(
                    language::Anchor::min_max_range_for_buffer(snapshot.remote_id()),
                    &snapshot,
                )
                .map(|diff_hunk| diff_hunk.buffer_range.to_point(&snapshot))
                .collect::<Vec<_>>();

            let (was_empty, is_excerpt_newly_added) =
                self.multibuffer.update(cx, |multibuffer, cx| {
                    let was_empty = multibuffer.is_empty();
                    let (_, is_excerpt_newly_added) = multibuffer.set_excerpts_for_path(
                        path_key.clone(),
                        buffer.clone(),
                        diff_hunk_ranges,
                        multibuffer_context_lines(cx),
                        cx,
                    );
                    multibuffer.add_diff(diff_handle.clone(), cx);
                    (was_empty, is_excerpt_newly_added)
                });

            self.editor.update(cx, |editor, cx| {
                if was_empty {
                    let first_hunk = editor
                        .diff_hunks_in_ranges(
                            &[editor::Anchor::min()..editor::Anchor::max()],
                            &self.multibuffer.read(cx).read(cx),
                        )
                        .next();

                    if let Some(first_hunk) = first_hunk {
                        let first_hunk_start = first_hunk.multi_buffer_range().start;
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_anchor_ranges([first_hunk_start..first_hunk_start]);
                        })
                    }
                }

                if is_excerpt_newly_added
                    && buffer
                        .read(cx)
                        .file()
                        .is_some_and(|file| file.disk_state().is_deleted())
                {
                    editor.fold_buffer(snapshot.text.remote_id(), cx)
                }
            });
        }

        self.multibuffer.update(cx, |multibuffer, cx| {
            for path in paths_to_delete {
                multibuffer.remove_excerpts_for_path(path, cx);
            }
        });

        if self.multibuffer.read(cx).is_empty()
            && self
                .editor
                .read(cx)
                .focus_handle(cx)
                .contains_focused(window, cx)
        {
            self.focus_handle.focus(window, cx);
        } else if self.focus_handle.is_focused(window) && !self.multibuffer.read(cx).is_empty() {
            self.editor.update(cx, |editor, cx| {
                editor.focus_handle(cx).focus(window, cx);
            });
        }
    }

    fn update_title(&mut self, cx: &mut Context<Self>) {
        let new_title = self.thread.read(cx).title();
        if new_title != self.title {
            self.title = new_title;
            cx.emit(EditorEvent::TitleChanged);
        }
    }

    fn handle_acp_thread_event(&mut self, event: &AcpThreadEvent, cx: &mut Context<Self>) {
        if let AcpThreadEvent::TitleUpdated = event {
            self.update_title(cx)
        }
    }

    pub fn move_to_path(&self, path_key: PathKey, window: &mut Window, cx: &mut App) {
        if let Some(position) = self.multibuffer.read(cx).location_for_path(&path_key, cx) {
            self.editor.update(cx, |editor, cx| {
                let first_hunk = editor
                    .diff_hunks_in_ranges(
                        &[position..editor::Anchor::max()],
                        &self.multibuffer.read(cx).read(cx),
                    )
                    .next();

                if let Some(first_hunk) = first_hunk {
                    let first_hunk_start = first_hunk.multi_buffer_range().start;
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_anchor_ranges([first_hunk_start..first_hunk_start]);
                    })
                }
            });
        }
    }

    fn keep(&mut self, _: &Keep, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            keep_edits_in_selection(editor, &snapshot, &self.thread, window, cx);
        });
    }

    fn reject(&mut self, _: &Reject, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            reject_edits_in_selection(
                editor,
                &snapshot,
                &self.thread,
                self.workspace.clone(),
                window,
                cx,
            );
        });
    }

    fn reject_all(&mut self, _: &RejectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.update_excerpts(window, cx);
        if self
            .thread
            .read(cx)
            .action_log()
            .read(cx)
            .changed_buffers(cx)
            .is_empty()
        {
            return;
        }

        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            reject_edits_in_ranges(
                editor,
                &snapshot,
                &self.thread,
                vec![editor::Anchor::min()..editor::Anchor::max()],
                self.workspace.clone(),
                window,
                cx,
            );
        });
    }

    fn keep_all(&mut self, _: &KeepAll, window: &mut Window, cx: &mut Context<Self>) {
        self.update_excerpts(window, cx);
        if self
            .thread
            .read(cx)
            .action_log()
            .read(cx)
            .changed_buffers(cx)
            .is_empty()
        {
            return;
        }

        let telemetry = ActionLogTelemetry::from(self.thread.read(cx));
        let action_log = self.thread.read(cx).action_log().clone();
        action_log.update(cx, |action_log, cx| {
            action_log.keep_all_edits(Some(telemetry), cx)
        });
    }
}

fn keep_edits_in_selection(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let ranges = editor
        .selections
        .disjoint_anchor_ranges()
        .collect::<Vec<_>>();

    keep_edits_in_ranges(editor, buffer_snapshot, thread, ranges, window, cx)
}

fn reject_edits_in_selection(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let ranges = editor
        .selections
        .disjoint_anchor_ranges()
        .collect::<Vec<_>>();
    reject_edits_in_ranges(
        editor,
        buffer_snapshot,
        thread,
        ranges,
        workspace,
        window,
        cx,
    )
}

fn keep_edits_in_ranges(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    ranges: Vec<Range<editor::Anchor>>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let diff_hunks_in_ranges = editor
        .diff_hunks_in_ranges(&ranges, buffer_snapshot)
        .collect::<Vec<_>>();

    update_editor_selection(editor, buffer_snapshot, &diff_hunks_in_ranges, window, cx);

    let multibuffer = editor.buffer().clone();
    for hunk in &diff_hunks_in_ranges {
        let buffer = multibuffer.read(cx).buffer(hunk.buffer_id);
        if let Some(buffer) = buffer {
            let action_log = thread.read(cx).action_log().clone();
            let telemetry = ActionLogTelemetry::from(thread.read(cx));
            action_log.update(cx, |action_log, cx| {
                action_log.keep_edits_in_range(
                    buffer,
                    hunk.buffer_range.clone(),
                    Some(telemetry),
                    cx,
                )
            });
        }
    }
}

fn reject_edits_in_ranges(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    ranges: Vec<Range<editor::Anchor>>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let diff_hunks_in_ranges = editor
        .diff_hunks_in_ranges(&ranges, buffer_snapshot)
        .collect::<Vec<_>>();

    update_editor_selection(editor, buffer_snapshot, &diff_hunks_in_ranges, window, cx);

    let multibuffer = editor.buffer().clone();

    let mut ranges_by_buffer = HashMap::default();
    for hunk in &diff_hunks_in_ranges {
        let buffer = multibuffer.read(cx).buffer(hunk.buffer_id);
        if let Some(buffer) = buffer {
            ranges_by_buffer
                .entry(buffer.clone())
                .or_insert_with(Vec::new)
                .push(hunk.buffer_range.clone());
        }
    }

    let action_log = thread.read(cx).action_log().clone();
    let telemetry = ActionLogTelemetry::from(thread.read(cx));
    let mut undo_buffers = Vec::new();

    for (buffer, ranges) in ranges_by_buffer {
        action_log
            .update(cx, |action_log, cx| {
                let (task, undo_info) =
                    action_log.reject_edits_in_ranges(buffer, ranges, Some(telemetry.clone()), cx);
                undo_buffers.extend(undo_info);
                task
            })
            .detach_and_log_err(cx);
    }
    if !undo_buffers.is_empty() {
        action_log.update(cx, |action_log, _cx| {
            action_log.set_last_reject_undo(LastRejectUndo {
                buffers: undo_buffers,
            });
        });

        if let Some(workspace) = workspace.upgrade() {
            cx.defer(move |cx| {
                workspace.update(cx, |workspace, cx| {
                    crate::ui::show_undo_reject_toast(workspace, action_log, cx);
                });
            });
        }
    }
}

fn update_editor_selection(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    diff_hunks: &[multi_buffer::MultiBufferDiffHunk],
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let newest_cursor = editor
        .selections
        .newest::<Point>(&editor.display_snapshot(cx))
        .head();

    if !diff_hunks.iter().any(|hunk| {
        hunk.row_range
            .contains(&multi_buffer::MultiBufferRow(newest_cursor.row))
    }) {
        return;
    }

    let target_hunk = {
        diff_hunks
            .last()
            .and_then(|last_kept_hunk| {
                let last_kept_hunk_end = last_kept_hunk.multi_buffer_range().end;
                editor
                    .diff_hunks_in_ranges(
                        &[last_kept_hunk_end..editor::Anchor::max()],
                        buffer_snapshot,
                    )
                    .nth(1)
            })
            .or_else(|| {
                let first_kept_hunk = diff_hunks.first()?;
                let first_kept_hunk_start = first_kept_hunk.multi_buffer_range().start;
                editor
                    .diff_hunks_in_ranges(
                        &[editor::Anchor::min()..first_kept_hunk_start],
                        buffer_snapshot,
                    )
                    .next()
            })
    };

    if let Some(target_hunk) = target_hunk {
        editor.change_selections(Default::default(), window, cx, |selections| {
            let next_hunk_start = target_hunk.multi_buffer_range().start;
            selections.select_anchor_ranges([next_hunk_start..next_hunk_start]);
        })
    }
}

impl EventEmitter<EditorEvent> for AgentDiffPane {}

impl Focusable for AgentDiffPane {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.multibuffer.read(cx).is_empty() {
            self.focus_handle.clone()
        } else {
            self.editor.focus_handle(cx)
        }
    }
}

impl Item for AgentDiffPane {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::ZedAssistant).color(Color::Muted))
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some("Agent Diff".into())
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let title = self.thread.read(cx).title();
        Label::new(format!("Review: {}", title))
            .color(if params.selected {
                Color::Default
            } else {
                Color::Muted
            })
            .into_any_element()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Assistant Diff Opened")
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.for_each_project_item(cx, f)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, _| {
            editor.set_nav_history(Some(nav_history));
        });
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<workspace::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        Task::ready(Some(cx.new(|cx| {
            Self::new(self.thread.clone(), self.workspace.clone(), window, cx)
        })))
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.multibuffer.read(cx).is_dirty(cx)
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.multibuffer.read(cx).has_conflict(cx)
    }

    fn can_save(&self, _: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.save(options, project, window, cx)
    }

    fn save_as(
        &mut self,
        _: Entity<Project>,
        _: ProjectPath,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) -> Task<Result<()>> {
        unreachable!()
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.reload(project, window, cx)
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.clone().into())
        } else {
            None
        }
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Agent Diff".into()
    }
}

impl Render for AgentDiffPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty = self.multibuffer.read(cx).is_empty();
        let focus_handle = &self.focus_handle;

        div()
            .track_focus(focus_handle)
            .key_context(if is_empty { "EmptyPane" } else { "AgentDiff" })
            .on_action(cx.listener(Self::keep))
            .on_action(cx.listener(Self::reject))
            .on_action(cx.listener(Self::reject_all))
            .on_action(cx.listener(Self::keep_all))
            .bg(cx.theme().colors().editor_background)
            .flex()
            .items_center()
            .justify_center()
            .size_full()
            .when(is_empty, |el| {
                el.child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .child("No changes to review")
                        .child(
                            Button::new("continue-iterating", "Continue Iterating")
                                .style(ButtonStyle::Filled)
                                .start_icon(
                                    Icon::new(IconName::ForwardArrow)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .full_width()
                                .key_binding(KeyBinding::for_action_in(
                                    &ToggleFocus,
                                    &focus_handle.clone(),
                                    cx,
                                ))
                                .on_click(|_event, window, cx| {
                                    window.dispatch_action(ToggleFocus.boxed_clone(), cx)
                                }),
                        ),
                )
            })
            .when(!is_empty, |el| el.child(self.editor.clone()))
    }
}

fn pane_diff_hunk_controls(
    thread: &Entity<AcpThread>,
    workspace: WeakEntity<Workspace>,
) -> editor::RenderDiffHunkControlsFn {
    let thread = thread.clone();

    Arc::new(
        move |row,
              status,
              hunk_range,
              is_created_file,
              unified_inline,
              line_height,
              editor,
              _,
              cx| {
            render_thread_diff_hunk_controls(
                row,
                status,
                hunk_range,
                is_created_file,
                unified_inline,
                line_height,
                &thread,
                editor,
                workspace.clone(),
                cx,
            )
        },
    )
}

fn inline_diff_hunk_controls(
    reviewing_editor: WeakEntity<Editor>,
    workspace: WeakEntity<Workspace>,
) -> editor::RenderDiffHunkControlsFn {
    Arc::new(
        move |row,
              status,
              hunk_range,
              is_created_file,
              unified_inline,
              line_height,
              editor,
              _,
              cx| {
            let review_state = AgentDiff::global(cx)
                .read(cx)
                .reviewing_editors
                .get(&reviewing_editor)
                .cloned();
            let Some(review_state) = review_state else {
                return Empty.into_any_element();
            };
            let Some(source) = review_state.selected_source().cloned() else {
                return Empty.into_any_element();
            };

            render_diff_hunk_controls(
                row,
                status,
                hunk_range,
                is_created_file,
                unified_inline,
                line_height,
                source,
                editor,
                workspace.clone(),
                cx,
            )
        },
    )
}

fn unified_inline_diff_hunk_controls(
    reviewing_editor: WeakEntity<Editor>,
    workspace: WeakEntity<Workspace>,
) -> editor::RenderDiffHunkControlsFn {
    Arc::new(
        move |row,
              status,
              hunk_range,
              is_created_file,
              unified_inline,
              line_height,
              editor,
              _,
              cx| {
            let review_state = AgentDiff::global(cx)
                .read(cx)
                .reviewing_editors
                .get(&reviewing_editor)
                .cloned();
            let Some(review_state) = review_state else {
                return Empty.into_any_element();
            };

            if !review_state.is_unified() {
                let Some(source) = review_state.selected_source().cloned() else {
                    return Empty.into_any_element();
                };
                return render_diff_hunk_controls(
                    row,
                    status,
                    hunk_range,
                    is_created_file,
                    unified_inline,
                    line_height,
                    source,
                    editor,
                    workspace.clone(),
                    cx,
                );
            }

            let Some(unified_inline) = unified_inline else {
                return Empty.into_any_element();
            };
            let sources_for_chunk =
                unified_control_sources_for_inline(&review_state, &unified_inline);

            if sources_for_chunk.is_empty() {
                return Empty.into_any_element();
            }

            render_unified_review_controls(
                row,
                status,
                is_created_file,
                line_height,
                sources_for_chunk,
                editor,
                workspace.clone(),
                cx,
            )
        },
    )
}

#[derive(Clone)]
struct UnifiedControlSource {
    source: ReviewSource,
    hunk_ranges: Vec<Range<editor::Anchor>>,
    has_conflict: bool,
}

fn unified_control_sources_for_inline(
    review_state: &InlineReviewState,
    unified_inline: &editor::UnifiedInlineMetadata,
) -> Vec<UnifiedControlSource> {
    let visible_sources = review_state.visible_sources();
    unified_inline
        .chunk_sources
        .iter()
        .filter_map(|chunk_source| {
            let source = visible_sources
                .iter()
                .find(|source| source_key_to_review_id(&source.key) == chunk_source.source_id)?;
            Some(UnifiedControlSource {
                source: (*source).clone(),
                hunk_ranges: chunk_source.hunk_ranges.clone(),
                has_conflict: unified_inline.has_conflict,
            })
        })
        .collect()
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)]
fn unified_control_sources_for_chunk(
    review_state: &InlineReviewState,
    snapshot: &MultiBufferSnapshot,
    chunk_id: multi_buffer::UnifiedReviewChunkId,
) -> Vec<UnifiedControlSource> {
    let visible_sources = review_state.visible_sources();
    let Some(chunk) = snapshot.unified_review_chunk_by_id(chunk_id) else {
        return Vec::new();
    };

    let mut sources = chunk
        .hunks
        .iter()
        .filter_map(|hunk| {
            let source = visible_sources
                .iter()
                .find(|source| source_key_to_review_id(&source.key) == hunk.source_id)?;
            Some((source, hunk))
        })
        .fold(
            HashMap::<AgentThreadKey, UnifiedControlSource>::default(),
            |mut sources_by_key, (source, hunk)| {
                let entry = sources_by_key.entry(source.key.clone()).or_insert_with(|| {
                    UnifiedControlSource {
                        source: (*source).clone(),
                        hunk_ranges: Vec::new(),
                        has_conflict: chunk.has_conflict,
                    }
                });
                entry.hunk_ranges.push(hunk.multi_buffer_range());
                entry
                    .hunk_ranges
                    .sort_by_key(|range| range.start.to_point(snapshot));
                sources_by_key
            },
        )
        .into_values()
        .collect::<Vec<_>>();
    sources.sort_by(|left, right| {
        left.hunk_ranges
            .first()
            .map(|range| range.start.to_point(snapshot))
            .cmp(
                &right
                    .hunk_ranges
                    .first()
                    .map(|range| range.start.to_point(snapshot)),
            )
            .then_with(|| {
                left.source
                    .key
                    .session_id
                    .0
                    .cmp(&right.source.key.session_id.0)
            })
    });
    sources
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)]
fn keep_unified_review_hunk(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    source_id: &multi_buffer::ReviewSourceId,
    range: Range<editor::Anchor>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    keep_unified_review_ranges(
        editor,
        buffer_snapshot,
        thread,
        source_id,
        vec![range],
        window,
        cx,
    );
}

fn keep_unified_review_ranges(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    source_id: &multi_buffer::ReviewSourceId,
    ranges: Vec<Range<editor::Anchor>>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let diff_hunks_in_ranges = editor
        .diff_hunks_in_ranges(&ranges, buffer_snapshot)
        .filter(|hunk| {
            hunk.unified_review
                .as_ref()
                .is_some_and(|review| &review.source_id == source_id)
        })
        .collect::<Vec<_>>();

    if diff_hunks_in_ranges.is_empty() {
        return;
    }

    update_editor_selection(editor, buffer_snapshot, &diff_hunks_in_ranges, window, cx);

    let multibuffer = editor.buffer().clone();
    for hunk in &diff_hunks_in_ranges {
        let buffer = multibuffer.read(cx).buffer(hunk.buffer_id);
        if let Some(buffer) = buffer {
            let action_log = thread.read(cx).action_log().clone();
            let telemetry = ActionLogTelemetry::from(thread.read(cx));
            action_log.update(cx, |action_log, cx| {
                action_log.keep_edits_in_range(
                    buffer,
                    hunk.buffer_range.clone(),
                    Some(telemetry),
                    cx,
                )
            });
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)]
fn reject_unified_review_hunk(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    source_id: &multi_buffer::ReviewSourceId,
    range: Range<editor::Anchor>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    reject_unified_review_ranges(
        editor,
        buffer_snapshot,
        thread,
        source_id,
        vec![range],
        workspace,
        window,
        cx,
    );
}

fn reject_unified_review_ranges(
    editor: &mut Editor,
    buffer_snapshot: &MultiBufferSnapshot,
    thread: &Entity<AcpThread>,
    source_id: &multi_buffer::ReviewSourceId,
    ranges: Vec<Range<editor::Anchor>>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let diff_hunks_in_ranges = editor
        .diff_hunks_in_ranges(&ranges, buffer_snapshot)
        .filter(|hunk| {
            hunk.unified_review
                .as_ref()
                .is_some_and(|review| &review.source_id == source_id)
        })
        .collect::<Vec<_>>();

    if diff_hunks_in_ranges.is_empty() {
        return;
    }

    update_editor_selection(editor, buffer_snapshot, &diff_hunks_in_ranges, window, cx);

    let multibuffer = editor.buffer().clone();
    let mut ranges_by_buffer = HashMap::default();
    for hunk in &diff_hunks_in_ranges {
        let buffer = multibuffer.read(cx).buffer(hunk.buffer_id);
        if let Some(buffer) = buffer {
            ranges_by_buffer
                .entry(buffer.clone())
                .or_insert_with(Vec::new)
                .push(hunk.buffer_range.clone());
        }
    }

    let action_log = thread.read(cx).action_log().clone();
    let telemetry = ActionLogTelemetry::from(thread.read(cx));
    let mut undo_buffers = Vec::new();

    for (buffer, ranges) in ranges_by_buffer {
        action_log
            .update(cx, |action_log, cx| {
                let (task, undo_info) =
                    action_log.reject_edits_in_ranges(buffer, ranges, Some(telemetry.clone()), cx);
                undo_buffers.extend(undo_info);
                task
            })
            .detach_and_log_err(cx);
    }

    if !undo_buffers.is_empty() {
        action_log.update(cx, |action_log, _cx| {
            action_log.set_last_reject_undo(LastRejectUndo {
                buffers: undo_buffers,
            });
        });

        if let Some(workspace) = workspace.upgrade() {
            cx.defer(move |cx| {
                workspace.update(cx, |workspace, cx| {
                    crate::ui::show_undo_reject_toast(workspace, action_log, cx);
                });
            });
        }
    }
}

fn render_unified_review_controls(
    _row: u32,
    _status: &DiffHunkStatus,
    is_created_file: bool,
    line_height: Pixels,
    sources: Vec<UnifiedControlSource>,
    editor: &Entity<Editor>,
    workspace: WeakEntity<Workspace>,
    cx: &mut App,
) -> AnyElement {
    let editor = editor.clone();
    let has_conflict = sources.iter().any(|source| source.has_conflict);
    v_flex()
        .mr_0p5()
        .gap_0p5()
        .px_0p5()
        .pb_1()
        .border_x_1()
        .border_b_1()
        .border_color(cx.theme().colors().border)
        .rounded_b_md()
        .bg(cx.theme().colors().editor_background)
        .block_mouse_except_scroll()
        .shadow_md()
        .when(has_conflict, |this| {
            this.child(
                h_flex().h(line_height * 0.7).child(
                    Label::new("Conflict")
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                ),
            )
        })
        .children(sources.into_iter().enumerate().map(move |(ix, control)| {
            let label = review_source_label(&control.source);
            let short_label = inline_source_display_label(label);
            let color = source_color(&control.source);
            let source_id = source_key_to_review_id(&control.source.key);
            let thread_for_reject = control.source.thread.clone();
            let thread_for_keep = control.source.thread.clone();
            let editor_for_keep = editor.clone();
            let editor_for_reject = editor.clone();
            let hunk_ranges_for_keep = control.hunk_ranges.clone();
            let hunk_ranges_for_reject = control.hunk_ranges.clone();
            let workspace_for_reject = workspace.clone();
            let source_id_for_keep = source_id.clone();
            let source_id_for_reject = source_id.clone();

            h_flex()
                .h(line_height)
                .gap_1()
                .child(div().w(px(3.)).h_full().rounded_sm().bg(color))
                .child(
                    Label::new(short_label)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new(("reject-conflict", ix), "Reject")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Subtle)
                        .disabled(is_created_file)
                        .on_click(move |_event, window, cx| {
                            if let Some(thread) = thread_for_reject.upgrade() {
                                editor_for_reject.update(cx, |editor, cx| {
                                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                                    reject_unified_review_ranges(
                                        editor,
                                        &snapshot,
                                        &thread,
                                        &source_id_for_reject,
                                        hunk_ranges_for_reject.clone(),
                                        workspace_for_reject.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                )
                .child(
                    Button::new(("keep-conflict", ix), "Keep")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .on_click(move |_event, window, cx| {
                            if let Some(thread) = thread_for_keep.upgrade() {
                                editor_for_keep.update(cx, |editor, cx| {
                                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                                    keep_unified_review_ranges(
                                        editor,
                                        &snapshot,
                                        &thread,
                                        &source_id_for_keep,
                                        hunk_ranges_for_keep.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                )
        }))
        .into_any_element()
}

const MAX_INLINE_SOURCE_LABEL_CHARS: usize = 28;
const DEFAULT_THREAD_TITLE: &str = "New Thread";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AgentThreadKey {
    pub(crate) agent_type: AgentType,
    pub(crate) session_id: acp::SessionId,
}

#[derive(Clone)]
struct ReviewSource {
    key: AgentThreadKey,
    thread: WeakEntity<AcpThread>,
    diff: Entity<buffer_diff::BufferDiff>,
    agent_name: SharedString,
    title: SharedString,
    palette_index: usize,
}

/// Mode of inline review for an editor.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InlineReviewMode {
    /// Single-source mode: existing behavior, one source at a time.
    SingleSource,
    /// Unified mode: multiple sources visible simultaneously with conflict detection.
    Unified,
}

#[derive(Clone)]
struct InlineReviewState {
    mode: InlineReviewMode,
    selected_source_ix: usize,
    sources: Vec<ReviewSource>,
    source_visibility: HashMap<AgentThreadKey, bool>,
}

impl InlineReviewState {
    fn selected_source(&self) -> Option<&ReviewSource> {
        self.sources.get(self.selected_source_ix)
    }

    fn selected_source_key(&self) -> Option<&AgentThreadKey> {
        Some(&self.selected_source()?.key)
    }

    fn is_unified(&self) -> bool {
        self.mode == InlineReviewMode::Unified
    }

    fn visible_sources(&self) -> Vec<&ReviewSource> {
        self.sources
            .iter()
            .filter(|source| {
                self.source_visibility
                    .get(&source.key)
                    .copied()
                    .unwrap_or(true)
            })
            .collect()
    }

    fn is_source_visible(&self, key: &AgentThreadKey) -> bool {
        self.source_visibility.get(key).copied().unwrap_or(true)
    }

    #[allow(dead_code)]
    fn source_for_key(&self, key: &AgentThreadKey) -> Option<&ReviewSource> {
        self.sources.iter().find(|s| &s.key == key)
    }

    fn source_for_review_id(
        &self,
        source_id: &multi_buffer::ReviewSourceId,
    ) -> Option<&ReviewSource> {
        self.sources
            .iter()
            .find(|source| &source_key_to_review_id(&source.key) == source_id)
    }
}

/// Stable color palette for distinguishing review sources.
const SOURCE_COLORS: [gpui::Hsla; 6] = [
    gpui::Hsla {
        h: 210.0 / 360.0,
        s: 0.7,
        l: 0.5,
        a: 0.4,
    },
    gpui::Hsla {
        h: 150.0 / 360.0,
        s: 0.7,
        l: 0.45,
        a: 0.4,
    },
    gpui::Hsla {
        h: 30.0 / 360.0,
        s: 0.8,
        l: 0.5,
        a: 0.4,
    },
    gpui::Hsla {
        h: 280.0 / 360.0,
        s: 0.6,
        l: 0.5,
        a: 0.4,
    },
    gpui::Hsla {
        h: 0.0 / 360.0,
        s: 0.7,
        l: 0.5,
        a: 0.4,
    },
    gpui::Hsla {
        h: 60.0 / 360.0,
        s: 0.7,
        l: 0.45,
        a: 0.4,
    },
];

fn source_color_for_index(index: usize) -> gpui::Hsla {
    SOURCE_COLORS[index % SOURCE_COLORS.len()]
}

fn source_color(source: &ReviewSource) -> gpui::Hsla {
    source_color_for_index(source.palette_index)
}

fn source_key_to_review_id(key: &AgentThreadKey) -> multi_buffer::ReviewSourceId {
    multi_buffer::ReviewSourceId::new(format!("{:?}:{}", key.agent_type, key.session_id.0))
}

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

fn has_meaningful_thread_title(title: &SharedString) -> bool {
    !title.is_empty() && title.as_ref() != DEFAULT_THREAD_TITLE
}

fn inline_source_display_label(label: SharedString) -> SharedString {
    let label = label.to_string();
    let char_count = label.chars().count();

    if char_count <= MAX_INLINE_SOURCE_LABEL_CHARS {
        return label.into();
    }

    let truncated = label
        .chars()
        .take(MAX_INLINE_SOURCE_LABEL_CHARS.saturating_sub(3))
        .collect::<String>();
    format!("{truncated}...").into()
}

fn review_source_label(source: &ReviewSource) -> SharedString {
    review_source_label_parts(&source.agent_name, &source.title, &source.key.session_id)
}

fn review_source_label_parts(
    agent_name: &SharedString,
    title: &SharedString,
    session_id: &acp::SessionId,
) -> SharedString {
    if has_meaningful_thread_title(title) {
        format!("{agent_name}: {title}").into()
    } else {
        format!("{agent_name} ({})", session_suffix(session_id)).into()
    }
}

fn render_diff_hunk_controls(
    row: u32,
    _status: &DiffHunkStatus,
    hunk_range: Range<editor::Anchor>,
    is_created_file: bool,
    _unified_inline: Option<editor::UnifiedInlineMetadata>,
    line_height: Pixels,
    source: ReviewSource,
    editor: &Entity<Editor>,
    workspace: WeakEntity<Workspace>,
    cx: &mut App,
) -> AnyElement {
    let editor = editor.clone();
    let Some(thread) = source.thread.upgrade() else {
        return Empty.into_any_element();
    };
    h_flex()
        .h(line_height)
        .mr_0p5()
        .gap_1()
        .px_0p5()
        .pb_1()
        .border_x_1()
        .border_b_1()
        .border_color(cx.theme().colors().border)
        .rounded_b_md()
        .bg(cx.theme().colors().editor_background)
        .gap_1()
        .block_mouse_except_scroll()
        .shadow_md()
        .child(
            Button::new(("reject", row as u64), "Reject")
                .disabled(is_created_file)
                .key_binding(
                    KeyBinding::for_action_in(&Reject, &editor.read(cx).focus_handle(cx), cx)
                        .map(|kb| kb.size(rems_from_px(12.))),
                )
                .on_click({
                    let editor = editor.clone();
                    let thread = thread.clone();
                    move |_event, window, cx| {
                        editor.update(cx, |editor, cx| {
                            let snapshot = editor.buffer().read(cx).snapshot(cx);
                            reject_edits_in_ranges(
                                editor,
                                &snapshot,
                                &thread,
                                vec![hunk_range.start..hunk_range.start],
                                workspace.clone(),
                                window,
                                cx,
                            );
                        })
                    }
                }),
        )
        .child(
            Button::new(("keep", row as u64), "Keep")
                .key_binding(
                    KeyBinding::for_action_in(&Keep, &editor.read(cx).focus_handle(cx), cx)
                        .map(|kb| kb.size(rems_from_px(12.))),
                )
                .on_click({
                    let editor = editor.clone();
                    let thread = thread.clone();
                    move |_event, window, cx| {
                        editor.update(cx, |editor, cx| {
                            let snapshot = editor.buffer().read(cx).snapshot(cx);
                            keep_edits_in_ranges(
                                editor,
                                &snapshot,
                                &thread,
                                vec![hunk_range.start..hunk_range.start],
                                window,
                                cx,
                            );
                        });
                    }
                }),
        )
        .when(
            !editor.read(cx).buffer().read(cx).all_diff_hunks_expanded(),
            |el| {
                el.child(
                    IconButton::new(("next-hunk", row as u64), IconName::ArrowDown)
                        .shape(IconButtonShape::Square)
                        .icon_size(IconSize::Small)
                        // .disabled(!has_multiple_hunks)
                        .tooltip({
                            let focus_handle = editor.focus_handle(cx);
                            move |_window, cx| {
                                Tooltip::for_action_in("Next Hunk", &GoToHunk, &focus_handle, cx)
                            }
                        })
                        .on_click({
                            let editor = editor.clone();
                            move |_event, window, cx| {
                                editor.update(cx, |editor, cx| {
                                    let snapshot = editor.snapshot(window, cx);
                                    let position =
                                        hunk_range.end.to_point(&snapshot.buffer_snapshot());
                                    editor.go_to_hunk_before_or_after_position(
                                        &snapshot,
                                        position,
                                        Direction::Next,
                                        true,
                                        window,
                                        cx,
                                    );
                                    editor.expand_selected_diff_hunks(cx);
                                });
                            }
                        }),
                )
                .child(
                    IconButton::new(("prev-hunk", row as u64), IconName::ArrowUp)
                        .shape(IconButtonShape::Square)
                        .icon_size(IconSize::Small)
                        // .disabled(!has_multiple_hunks)
                        .tooltip({
                            let focus_handle = editor.focus_handle(cx);
                            move |_window, cx| {
                                Tooltip::for_action_in(
                                    "Previous Hunk",
                                    &GoToPreviousHunk,
                                    &focus_handle,
                                    cx,
                                )
                            }
                        })
                        .on_click({
                            let editor = editor.clone();
                            move |_event, window, cx| {
                                editor.update(cx, |editor, cx| {
                                    let snapshot = editor.snapshot(window, cx);
                                    let point =
                                        hunk_range.start.to_point(&snapshot.buffer_snapshot());
                                    editor.go_to_hunk_before_or_after_position(
                                        &snapshot,
                                        point,
                                        Direction::Prev,
                                        true,
                                        window,
                                        cx,
                                    );
                                    editor.expand_selected_diff_hunks(cx);
                                });
                            }
                        }),
                )
            },
        )
        .into_any_element()
}

fn render_thread_diff_hunk_controls(
    row: u32,
    status: &DiffHunkStatus,
    hunk_range: Range<editor::Anchor>,
    is_created_file: bool,
    unified_inline: Option<editor::UnifiedInlineMetadata>,
    line_height: Pixels,
    thread: &Entity<AcpThread>,
    editor: &Entity<Editor>,
    workspace: WeakEntity<Workspace>,
    cx: &mut App,
) -> AnyElement {
    let Some(diff) = thread
        .read(cx)
        .action_log()
        .read(cx)
        .changed_buffers(cx)
        .values()
        .next()
        .cloned()
    else {
        return Empty.into_any_element();
    };

    render_diff_hunk_controls(
        row,
        status,
        hunk_range,
        is_created_file,
        unified_inline,
        line_height,
        ReviewSource {
            key: AgentThreadKey {
                agent_type: AgentType::NativeAgent,
                session_id: thread.read(cx).session_id().clone(),
            },
            thread: thread.downgrade(),
            diff,
            agent_name: thread.read(cx).connection().display_name(),
            title: thread.read(cx).title(),
            palette_index: 0,
        },
        editor,
        workspace,
        cx,
    )
}

fn render_review_source_selector_button(
    button_id: impl Into<ElementId>,
    source_count: usize,
) -> Button {
    Button::new(button_id, format!("{source_count} agents")).end_icon(
        Icon::new(IconName::ChevronDown)
            .size(IconSize::Small)
            .color(Color::Muted),
    )
}

fn render_review_source_controls(editor: WeakEntity<Editor>, cx: &mut App) -> Option<AnyElement> {
    let review_state = AgentDiff::global(cx)
        .read(cx)
        .reviewing_editors
        .get(&editor)
        .cloned()?;

    let source_count = review_state.sources.len();
    let editor_id = editor.upgrade()?.entity_id();

    if review_state.is_unified() && source_count > 1 {
        return Some(
            h_flex()
                .gap_0p5()
                .child(render_unified_source_toggles(&review_state, &editor, cx))
                .child(render_review_source_selector(
                    ("review-source-selector", editor_id),
                    ("review-source-selector-trigger", editor_id),
                    source_count,
                    editor.clone(),
                ))
                .into_any_element(),
        );
    }

    let selected_source = review_state.selected_source()?.clone();
    let label = inline_source_display_label(review_source_label(&selected_source));

    Some(
        h_flex()
            .gap_0p5()
            .child(Chip::new(label).label_color(Color::Muted))
            .when(source_count > 1, |el| {
                el.child(render_review_source_selector(
                    ("review-source-selector", editor_id),
                    ("review-source-selector-trigger", editor_id),
                    source_count,
                    editor.clone(),
                ))
            })
            .into_any_element(),
    )
}

fn render_unified_source_toggles(
    review_state: &InlineReviewState,
    editor: &WeakEntity<Editor>,
    _cx: &mut App,
) -> AnyElement {
    h_flex()
        .gap_1()
        .children(review_state.sources.iter().enumerate().map(|(ix, source)| {
            let label = review_source_label(source);
            let short_label = inline_source_display_label(label);
            let color = source_color(source);
            let visible = review_state.is_source_visible(&source.key);
            let key = source.key.clone();
            let editor = editor.clone();

            h_flex()
                .gap_0p5()
                .child(div().w(px(3.)).h(px(14.)).rounded_sm().bg(color))
                .child(
                    Button::new(("toggle-source", ix), short_label)
                        .label_size(LabelSize::Small)
                        .style(if visible {
                            ButtonStyle::Subtle
                        } else {
                            ButtonStyle::Transparent
                        })
                        .on_click(move |_event, _window, cx| {
                            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                                agent_diff.toggle_review_source_visibility(&editor, &key, cx);
                            });
                        }),
                )
        }))
        .into_any_element()
}

fn render_review_source_selector(
    selector_id: impl Into<ElementId>,
    button_id: impl Into<ElementId>,
    source_count: usize,
    editor: WeakEntity<Editor>,
) -> impl IntoElement {
    PopoverMenu::new(selector_id)
        .anchor(Corner::TopLeft)
        .trigger(render_review_source_selector_button(
            button_id,
            source_count,
        ))
        .menu(move |window, cx| {
            let review_state = AgentDiff::global(cx)
                .read(cx)
                .reviewing_editors
                .get(&editor)
                .cloned()?;
            let editor = editor.clone();

            Some(ContextMenu::build(
                window,
                cx,
                move |mut menu, _window, _cx| {
                    for review_source in &review_state.sources {
                        let editor = editor.clone();
                        let key = review_source.key.clone();
                        let label = review_source_label(review_source);
                        menu = menu.entry(label, None, move |_window, cx| {
                            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                                agent_diff.select_review_source(&editor, &key, cx);
                            });
                        });
                    }
                    if review_state.sources.len() > 1 {
                        let editor = editor.clone();
                        menu =
                            menu.separator()
                                .entry("All (Combined)", None, move |_window, cx| {
                                    AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                                        agent_diff.select_unified_mode(&editor, cx);
                                    });
                                });
                    }
                    menu
                },
            ))
        })
}

struct AgentDiffAddon;

impl editor::Addon for AgentDiffAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn extend_key_context(&self, key_context: &mut gpui::KeyContext, _: &App) {
        key_context.add("agent_diff");
    }
}

pub struct AgentDiffToolbar {
    active_item: Option<AgentDiffToolbarItem>,
    _settings_subscription: Subscription,
}

pub enum AgentDiffToolbarItem {
    Pane(WeakEntity<AgentDiffPane>),
    Editor {
        editor: WeakEntity<Editor>,
        state: EditorState,
        _diff_subscription: Subscription,
    },
}

impl AgentDiffToolbar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            active_item: None,
            _settings_subscription: cx.observe_global::<SettingsStore>(Self::update_location),
        }
    }

    fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_item) = self.active_item.as_ref() else {
            return;
        };

        match active_item {
            AgentDiffToolbarItem::Pane(agent_diff) => {
                if let Some(agent_diff) = agent_diff.upgrade() {
                    agent_diff.focus_handle(cx).focus(window, cx);
                }
            }
            AgentDiffToolbarItem::Editor { editor, .. } => {
                if let Some(editor) = editor.upgrade() {
                    editor.read(cx).focus_handle(cx).focus(window, cx);
                }
            }
        }

        let action = action.boxed_clone();
        cx.defer(move |cx| {
            cx.dispatch_action(action.as_ref());
        })
    }

    fn handle_diff_notify(&mut self, agent_diff: Entity<AgentDiff>, cx: &mut Context<Self>) {
        let Some(AgentDiffToolbarItem::Editor { editor, state, .. }) = self.active_item.as_mut()
        else {
            return;
        };

        *state = agent_diff.read(cx).editor_state(editor);
        self.update_location(cx);
        cx.notify();
    }

    fn update_location(&mut self, cx: &mut Context<Self>) {
        let location = self.location(cx);
        cx.emit(ToolbarItemEvent::ChangeLocation(location));
    }

    fn location(&self, cx: &App) -> ToolbarItemLocation {
        if !EditorSettings::get_global(cx).toolbar.agent_review {
            return ToolbarItemLocation::Hidden;
        }

        match &self.active_item {
            None => ToolbarItemLocation::Hidden,
            Some(AgentDiffToolbarItem::Pane(_)) => ToolbarItemLocation::PrimaryRight,
            Some(AgentDiffToolbarItem::Editor { state, .. }) => match state {
                EditorState::Reviewing => ToolbarItemLocation::PrimaryRight,
                EditorState::Idle => ToolbarItemLocation::Hidden,
            },
        }
    }
}

impl EventEmitter<ToolbarItemEvent> for AgentDiffToolbar {}

impl ToolbarItemView for AgentDiffToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        if let Some(item) = active_pane_item {
            if let Some(pane) = item.act_as::<AgentDiffPane>(cx) {
                self.active_item = Some(AgentDiffToolbarItem::Pane(pane.downgrade()));
                return self.location(cx);
            }

            if let Some(editor) = item.act_as::<Editor>(cx)
                && editor.read(cx).mode().is_full()
            {
                let agent_diff = AgentDiff::global(cx);

                self.active_item = Some(AgentDiffToolbarItem::Editor {
                    editor: editor.downgrade(),
                    state: agent_diff.read(cx).editor_state(&editor.downgrade()),
                    _diff_subscription: cx.observe(&agent_diff, Self::handle_diff_notify),
                });

                return self.location(cx);
            }
        }

        self.active_item = None;
        self.location(cx)
    }

    fn pane_focus_update(
        &mut self,
        _pane_focused: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

impl Render for AgentDiffToolbar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let spinner_icon = div()
            .px_0p5()
            .id("generating")
            .tooltip(Tooltip::text("Generating Changes…"))
            .child(
                Icon::new(IconName::LoadCircle)
                    .size(IconSize::Small)
                    .color(Color::Accent)
                    .with_rotate_animation(3),
            )
            .into_any();

        let Some(active_item) = self.active_item.as_ref() else {
            return Empty.into_any();
        };

        match active_item {
            AgentDiffToolbarItem::Editor { editor, state, .. } => {
                let Some(editor) = editor.upgrade() else {
                    return Empty.into_any();
                };

                let editor_focus_handle = editor.read(cx).focus_handle(cx);
                let is_unified_review = AgentDiff::global(cx)
                    .read(cx)
                    .reviewing_editors
                    .get(&editor.downgrade())
                    .is_some_and(|review_state| review_state.is_unified());

                let content =
                    match state {
                        EditorState::Idle => return Empty.into_any(),
                        EditorState::Reviewing => vec![
                            h_flex()
                                .child(
                                    IconButton::new("hunk-up", IconName::ArrowUp)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::for_action_title_in(
                                            "Previous Hunk",
                                            &GoToPreviousHunk,
                                            &editor_focus_handle,
                                        ))
                                        .on_click({
                                            let editor_focus_handle = editor_focus_handle.clone();
                                            move |_, window, cx| {
                                                editor_focus_handle.dispatch_action(
                                                    &GoToPreviousHunk,
                                                    window,
                                                    cx,
                                                );
                                            }
                                        }),
                                )
                                .child(
                                    IconButton::new("hunk-down", IconName::ArrowDown)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::for_action_title_in(
                                            "Next Hunk",
                                            &GoToHunk,
                                            &editor_focus_handle,
                                        ))
                                        .on_click({
                                            let editor_focus_handle = editor_focus_handle.clone();
                                            move |_, window, cx| {
                                                editor_focus_handle
                                                    .dispatch_action(&GoToHunk, window, cx);
                                            }
                                        }),
                                )
                                .into_any_element(),
                            vertical_divider().into_any_element(),
                            render_review_source_controls(editor.downgrade(), cx)
                                .unwrap_or_else(|| Empty.into_any_element()),
                            (!is_unified_review)
                                .then_some(vertical_divider().into_any_element())
                                .unwrap_or_else(|| Empty.into_any_element()),
                            if is_unified_review {
                                h_flex()
                                .child(
                                    Button::new("bulk-actions-disabled", "Bulk actions unavailable")
                                        .label_size(LabelSize::Small)
                                        .style(ButtonStyle::Transparent)
                                        .disabled(true)
                                        .tooltip(Tooltip::text(
                                            "Bulk actions are unavailable in unified review mode",
                                        )),
                                )
                                .into_any_element()
                            } else {
                                h_flex()
                                    .gap_0p5()
                                    .child(
                                        Button::new("reject-all", "Reject All")
                                            .key_binding({
                                                KeyBinding::for_action_in(
                                                    &RejectAll,
                                                    &editor_focus_handle,
                                                    cx,
                                                )
                                                .map(|kb| kb.size(rems_from_px(12.)))
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.dispatch_action(&RejectAll, window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("keep-all", "Keep All")
                                            .key_binding({
                                                KeyBinding::for_action_in(
                                                    &KeepAll,
                                                    &editor_focus_handle,
                                                    cx,
                                                )
                                                .map(|kb| kb.size(rems_from_px(12.)))
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.dispatch_action(&KeepAll, window, cx)
                                            })),
                                    )
                                    .into_any_element()
                            },
                        ],
                    };

                h_flex()
                    .track_focus(&editor_focus_handle)
                    .size_full()
                    .px_1()
                    .mr_1()
                    .gap_1()
                    .children(content)
                    .child(vertical_divider())
                    .when_some(editor.read(cx).workspace(), |this, _workspace| {
                        this.child(
                            IconButton::new("review", IconName::ListTodo)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::for_action_title_in(
                                    "Review All Files",
                                    &OpenAgentDiff,
                                    &editor_focus_handle,
                                ))
                                .on_click({
                                    cx.listener(move |this, _, window, cx| {
                                        this.dispatch_action(&OpenAgentDiff, window, cx);
                                    })
                                }),
                        )
                    })
                    .child(vertical_divider())
                    .on_action({
                        let editor = editor.clone();
                        move |_action: &OpenAgentDiff, window, cx| {
                            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                                agent_diff.deploy_pane_from_editor(&editor, window, cx);
                            });
                        }
                    })
                    .into_any()
            }
            AgentDiffToolbarItem::Pane(agent_diff) => {
                let Some(agent_diff) = agent_diff.upgrade() else {
                    return Empty.into_any();
                };

                let has_pending_edit_tool_use = agent_diff
                    .read(cx)
                    .thread
                    .read(cx)
                    .has_pending_edit_tool_calls();

                if has_pending_edit_tool_use {
                    return div().px_2().child(spinner_icon).into_any();
                }

                let is_empty = agent_diff.read(cx).multibuffer.read(cx).is_empty();
                if is_empty {
                    return Empty.into_any();
                }

                let focus_handle = agent_diff.focus_handle(cx);

                h_group_xl()
                    .my_neg_1()
                    .py_1()
                    .items_center()
                    .flex_wrap()
                    .child(
                        h_group_sm()
                            .child(
                                Button::new("reject-all", "Reject All")
                                    .key_binding({
                                        KeyBinding::for_action_in(&RejectAll, &focus_handle, cx)
                                            .map(|kb| kb.size(rems_from_px(12.)))
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.dispatch_action(&RejectAll, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("keep-all", "Keep All")
                                    .key_binding({
                                        KeyBinding::for_action_in(&KeepAll, &focus_handle, cx)
                                            .map(|kb| kb.size(rems_from_px(12.)))
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.dispatch_action(&KeepAll, window, cx)
                                    })),
                            ),
                    )
                    .into_any()
            }
        }
    }
}

#[derive(Default)]
pub struct AgentDiff {
    reviewing_editors: HashMap<WeakEntity<Editor>, InlineReviewState>,
    workspace_threads: HashMap<WeakEntity<Workspace>, WorkspaceThreads>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorState {
    Idle,
    Reviewing,
}

struct WorkspaceThreads {
    active_thread: Option<TrackedThreadRef>,
    tracked_threads: Vec<TrackedThread>,
    singleton_editors: HashMap<WeakEntity<Buffer>, HashMap<WeakEntity<Editor>, Subscription>>,
    dirty_buffers: HashSet<WeakEntity<Buffer>>,
    _settings_subscription: Subscription,
    _workspace_subscription: Option<Subscription>,
}

struct TrackedThread {
    key: AgentThreadKey,
    thread: WeakEntity<AcpThread>,
    last_activity: Instant,
    _thread_subscriptions: (Subscription, Subscription),
}

#[derive(Clone)]
struct TrackedThreadRef {
    key: AgentThreadKey,
}

struct AgentDiffGlobal(Entity<AgentDiff>);

impl Global for AgentDiffGlobal {}

impl AgentDiff {
    fn global(cx: &mut App) -> Entity<Self> {
        cx.try_global::<AgentDiffGlobal>()
            .map(|global| global.0.clone())
            .unwrap_or_else(|| {
                let entity = cx.new(|_cx| Self::default());
                let global = AgentDiffGlobal(entity.clone());
                cx.set_global(global);
                entity
            })
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn global_for_test(cx: &mut App) -> Entity<Self> {
        Self::global(cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn set_active_thread(
        workspace: &WeakEntity<Workspace>,
        agent_type: AgentType,
        thread: Entity<AcpThread>,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::sync_workspace_threads(
            workspace,
            vec![(agent_type.clone(), thread.clone())],
            Some((agent_type, thread)),
            window,
            cx,
        );
    }

    pub fn sync_workspace_threads(
        workspace: &WeakEntity<Workspace>,
        threads: Vec<(AgentType, Entity<AcpThread>)>,
        active_thread: Option<(AgentType, Entity<AcpThread>)>,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::global(cx).update(cx, |this, cx| {
            this.sync_workspace_threads_impl(workspace, threads, active_thread, window, cx);
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn active_thread_session_id_for_workspace(
        workspace: &WeakEntity<Workspace>,
        cx: &mut App,
    ) -> Option<agent_client_protocol::SessionId> {
        Self::global(cx)
            .read(cx)
            .workspace_threads
            .get(workspace)
            .and_then(|workspace_thread| {
                workspace_thread
                    .active_thread
                    .as_ref()?
                    .key
                    .session_id
                    .clone()
                    .into()
            })
    }

    fn subscribe_thread(
        workspace: &WeakEntity<Workspace>,
        agent_type: AgentType,
        thread: Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TrackedThread {
        let action_log = thread.read(cx).action_log().clone();
        let key = AgentThreadKey {
            agent_type,
            session_id: thread.read(cx).session_id().clone(),
        };

        let action_log_subscription = cx.observe_in(&action_log, window, {
            let workspace = workspace.clone();
            let key = key.clone();
            move |this, action_log, window, cx| {
                if let Some(workspace_threads) = this.workspace_threads.get_mut(&workspace) {
                    if let Some(tracked) = workspace_threads
                        .tracked_threads
                        .iter_mut()
                        .find(|t| t.key == key)
                    {
                        tracked.last_activity = Instant::now();
                    }
                    for (buffer, _) in action_log.read(cx).changed_buffers(cx) {
                        workspace_threads.dirty_buffers.insert(buffer.downgrade());
                    }
                }
                this.update_reviewing_editors(&workspace, window, cx);
            }
        });

        let thread_subscription = cx.subscribe_in(&thread, window, {
            let workspace = workspace.clone();
            move |this, thread, event, window, cx| {
                this.handle_acp_thread_event(&workspace, thread, event, window, cx)
            }
        });

        TrackedThread {
            key,
            thread: thread.downgrade(),
            last_activity: Instant::now(),
            _thread_subscriptions: (action_log_subscription, thread_subscription),
        }
    }

    fn sync_workspace_threads_impl(
        &mut self,
        workspace: &WeakEntity<Workspace>,
        threads: Vec<(AgentType, Entity<AcpThread>)>,
        active_thread: Option<(AgentType, Entity<AcpThread>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if threads.is_empty() {
            self.clear_reviewing_editors_for_workspace(workspace, cx);
            self.workspace_threads.remove(workspace);
            cx.notify();
            return;
        }

        if !self.workspace_threads.contains_key(workspace) {
            let settings_subscription = cx.observe_global_in::<SettingsStore>(window, {
                let workspace = workspace.clone();
                let mut was_active = AgentSettings::get_global(cx).single_file_review;
                move |this, window, cx| {
                    let is_active = AgentSettings::get_global(cx).single_file_review;
                    if was_active != is_active {
                        was_active = is_active;
                        this.update_reviewing_editors(&workspace, window, cx);
                    }
                }
            });

            let workspace_subscription = workspace
                .upgrade()
                .map(|workspace| cx.subscribe_in(&workspace, window, Self::handle_workspace_event));

            self.workspace_threads.insert(
                workspace.clone(),
                WorkspaceThreads {
                    active_thread: None,
                    tracked_threads: Vec::new(),
                    singleton_editors: HashMap::default(),
                    dirty_buffers: HashSet::default(),
                    _settings_subscription: settings_subscription,
                    _workspace_subscription: workspace_subscription,
                },
            );

            let workspace = workspace.clone();
            cx.defer_in(window, move |this, window, cx| {
                if let Some(workspace) = workspace.upgrade() {
                    this.register_workspace(workspace, window, cx);
                }
            });
        }

        let Some(workspace_threads) = self.workspace_threads.get_mut(workspace) else {
            return;
        };

        let mut existing_threads = std::mem::take(&mut workspace_threads.tracked_threads)
            .into_iter()
            .map(|thread| (thread.key.clone(), thread))
            .collect::<HashMap<_, _>>();

        let mut seen_sessions = HashSet::default();
        let mut tracked_threads = Vec::new();

        for (agent_type, thread) in threads {
            let key = AgentThreadKey {
                agent_type: agent_type.clone(),
                session_id: thread.read(cx).session_id().clone(),
            };
            if !seen_sessions.insert(key.clone()) {
                continue;
            }

            if let Some(existing_thread) = existing_threads.remove(&key) {
                tracked_threads.push(existing_thread);
            } else {
                tracked_threads.push(Self::subscribe_thread(
                    workspace, agent_type, thread, window, cx,
                ));
            }
        }

        workspace_threads.active_thread =
            active_thread.map(|(agent_type, thread)| TrackedThreadRef {
                key: AgentThreadKey {
                    agent_type,
                    session_id: thread.read(cx).session_id().clone(),
                },
            });
        workspace_threads.tracked_threads = tracked_threads;

        self.update_reviewing_editors(workspace, window, cx);
    }

    fn clear_reviewing_editors_for_workspace(
        &mut self,
        workspace: &WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> bool {
        let editors_to_clear = self
            .reviewing_editors
            .keys()
            .filter(|editor| {
                editor
                    .read_with(cx, |editor, _cx| editor.workspace())
                    .ok()
                    .flatten()
                    .is_some_and(|editor_workspace| {
                        editor_workspace.entity_id() == workspace.entity_id()
                    })
            })
            .cloned()
            .collect::<Vec<_>>();

        let cleared_any = !editors_to_clear.is_empty();

        for editor in editors_to_clear {
            self.clear_reviewing_editor(&editor, cx);
        }

        if cleared_any {
            cx.notify();
        }

        cleared_any
    }

    fn register_workspace(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let agent_diff = cx.entity();

        let editors = workspace.update(cx, |workspace, cx| {
            let agent_diff = agent_diff.clone();

            Self::register_review_action::<Keep>(workspace, Self::keep, &agent_diff);
            Self::register_review_action::<Reject>(workspace, Self::reject, &agent_diff);
            Self::register_review_action::<KeepAll>(workspace, Self::keep_all, &agent_diff);
            Self::register_review_action::<RejectAll>(workspace, Self::reject_all, &agent_diff);

            workspace.items_of_type(cx).collect::<Vec<_>>()
        });

        let weak_workspace = workspace.downgrade();

        for editor in editors {
            if let Some(buffer) = Self::full_editor_buffer(editor.read(cx), cx) {
                self.register_editor(weak_workspace.clone(), buffer, editor, window, cx);
            };
        }

        self.update_reviewing_editors(&weak_workspace, window, cx);
    }

    fn register_review_action<T: Action>(
        workspace: &mut Workspace,
        review: impl Fn(
            &Entity<Editor>,
            &Entity<AcpThread>,
            &WeakEntity<Workspace>,
            bool,
            &mut Window,
            &mut App,
        ) -> PostReviewState
        + 'static,
        this: &Entity<AgentDiff>,
    ) {
        let this = this.clone();
        workspace.register_action(move |workspace, _: &T, window, cx| {
            let review = &review;
            let task = this.update(cx, |this, cx| {
                this.review_in_active_editor(workspace, review, window, cx)
            });

            if let Some(task) = task {
                task.detach_and_log_err(cx);
            } else {
                cx.propagate();
            }
        });
    }

    fn touch_tracked_thread(
        &mut self,
        workspace: &WeakEntity<Workspace>,
        thread: &Entity<AcpThread>,
    ) {
        let weak_thread = thread.downgrade();
        if let Some(workspace_threads) = self.workspace_threads.get_mut(workspace) {
            if let Some(tracked) = workspace_threads
                .tracked_threads
                .iter_mut()
                .find(|t| t.thread == weak_thread)
            {
                tracked.last_activity = Instant::now();
            }
        }
    }

    fn handle_acp_thread_event(
        &mut self,
        workspace: &WeakEntity<Workspace>,
        thread: &Entity<AcpThread>,
        event: &AcpThreadEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AcpThreadEvent::NewEntry => {
                if thread
                    .read(cx)
                    .entries()
                    .last()
                    .is_some_and(|entry| entry.diffs().next().is_some())
                {
                    self.touch_tracked_thread(workspace, thread);
                    self.update_reviewing_editors(workspace, window, cx);
                }
            }
            AcpThreadEvent::EntryUpdated(ix) => {
                if thread
                    .read(cx)
                    .entries()
                    .get(*ix)
                    .is_some_and(|entry| entry.diffs().next().is_some())
                {
                    self.touch_tracked_thread(workspace, thread);
                    self.update_reviewing_editors(workspace, window, cx);
                }
            }
            AcpThreadEvent::Stopped(_) => {
                self.update_reviewing_editors(workspace, window, cx);
            }
            AcpThreadEvent::Error | AcpThreadEvent::LoadError(_) | AcpThreadEvent::Refusal => {
                self.update_reviewing_editors(workspace, window, cx);
            }
            AcpThreadEvent::TitleUpdated => {
                self.update_reviewing_editors(workspace, window, cx);
            }
            AcpThreadEvent::TokenUsageUpdated
            | AcpThreadEvent::StatusChanged
            | AcpThreadEvent::SubagentSpawned(_)
            | AcpThreadEvent::EntriesRemoved(_)
            | AcpThreadEvent::ToolAuthorizationRequested(_)
            | AcpThreadEvent::ToolAuthorizationReceived(_)
            | AcpThreadEvent::PromptCapabilitiesUpdated
            | AcpThreadEvent::AvailableCommandsUpdated(_)
            | AcpThreadEvent::Retry(_)
            | AcpThreadEvent::ModeUpdated(_)
            | AcpThreadEvent::ConfigOptionsUpdated(_) => {}
        }
    }

    fn handle_workspace_event(
        &mut self,
        workspace: &Entity<Workspace>,
        event: &workspace::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let workspace::Event::ItemAdded { item } = event
            && let Some(editor) = item.downcast::<Editor>()
            && let Some(buffer) = Self::full_editor_buffer(editor.read(cx), cx)
        {
            self.register_editor(workspace.downgrade(), buffer, editor, window, cx);
        }
    }

    fn full_editor_buffer(editor: &Editor, cx: &App) -> Option<WeakEntity<Buffer>> {
        if editor.mode().is_full() {
            editor
                .buffer()
                .read(cx)
                .as_singleton()
                .map(|buffer| buffer.downgrade())
        } else {
            None
        }
    }

    fn register_editor(
        &mut self,
        workspace: WeakEntity<Workspace>,
        buffer: WeakEntity<Buffer>,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace_thread) = self.workspace_threads.get_mut(&workspace) else {
            return;
        };

        let weak_editor = editor.downgrade();

        workspace_thread
            .singleton_editors
            .entry(buffer.clone())
            .or_default()
            .entry(weak_editor.clone())
            .or_insert_with(|| {
                let workspace = workspace.clone();
                cx.observe_release(&editor, move |this, _, _cx| {
                    let Some(active_thread) = this.workspace_threads.get_mut(&workspace) else {
                        return;
                    };

                    if let Entry::Occupied(mut entry) =
                        active_thread.singleton_editors.entry(buffer)
                    {
                        let set = entry.get_mut();
                        set.remove(&weak_editor);

                        if set.is_empty() {
                            entry.remove();
                        }
                    }
                })
            });

        self.update_reviewing_editors(&workspace, window, cx);
    }

    fn rebuild_workspace_singleton_editors(
        &mut self,
        workspace: &WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace_entity) = workspace.upgrade() else {
            return;
        };
        let Some(workspace_threads) = self.workspace_threads.get_mut(workspace) else {
            return;
        };

        workspace_threads.singleton_editors.clear();

        let editors = workspace_entity.read_with(cx, |workspace, cx| {
            workspace.items_of_type(cx).collect::<Vec<_>>()
        });

        for editor in editors {
            let Some(buffer) = Self::full_editor_buffer(editor.read(cx), cx) else {
                continue;
            };

            let weak_editor = editor.downgrade();
            workspace_threads
                .singleton_editors
                .entry(buffer.clone())
                .or_default()
                .entry(weak_editor.clone())
                .or_insert_with(|| {
                    let workspace = workspace.clone();
                    cx.observe_release(&editor, move |this, _, _cx| {
                        let Some(active_thread) = this.workspace_threads.get_mut(&workspace) else {
                            return;
                        };

                        if let Entry::Occupied(mut entry) =
                            active_thread.singleton_editors.entry(buffer)
                        {
                            let set = entry.get_mut();
                            set.remove(&weak_editor);

                            if set.is_empty() {
                                entry.remove();
                            }
                        }
                    })
                });
        }
    }

    fn update_reviewing_editors(
        &mut self,
        workspace: &WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !AgentSettings::get_global(cx).single_file_review {
            self.clear_reviewing_editors_for_workspace(workspace, cx);
            return;
        }

        self.rebuild_workspace_singleton_editors(workspace, cx);
        if let Some(workspace_threads) = self.workspace_threads.get_mut(workspace) {
            workspace_threads.dirty_buffers.clear();
        }

        let Some(workspace_thread) = self.workspace_threads.get(workspace) else {
            return;
        };

        let active_thread_key = workspace_thread
            .active_thread
            .as_ref()
            .map(|thread| thread.key.clone());

        let mut changed_buffers: HashMap<WeakEntity<Buffer>, Vec<ReviewSource>> =
            HashMap::default();

        // Active thread first, then background threads sorted by most recent activity.
        let mut background: Vec<&TrackedThread> = workspace_thread
            .tracked_threads
            .iter()
            .filter(|t| Some(&t.key) != active_thread_key.as_ref())
            .collect();
        background.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));

        let ordered_threads: Vec<&TrackedThread> = workspace_thread
            .tracked_threads
            .iter()
            .filter(|t| Some(&t.key) == active_thread_key.as_ref())
            .chain(background)
            .collect();

        for tracked_thread in ordered_threads {
            let Some(thread) = tracked_thread.thread.upgrade() else {
                continue;
            };
            let agent_name = thread.read(cx).connection().display_name();
            let title = thread.read(cx).title();

            for (buffer, diff_handle) in thread.read(cx).action_log().read(cx).changed_buffers(cx) {
                if buffer.read(cx).file().is_none() {
                    continue;
                }

                let weak_buffer = buffer.downgrade();
                let review_sources = changed_buffers.entry(weak_buffer).or_default();
                if review_sources
                    .iter()
                    .any(|review_source| review_source.key == tracked_thread.key)
                {
                    continue;
                }

                review_sources.push(ReviewSource {
                    key: tracked_thread.key.clone(),
                    thread: thread.downgrade(),
                    diff: diff_handle,
                    agent_name: agent_name.clone(),
                    title: title.clone(),
                    palette_index: 0,
                });
            }
        }

        let mut unaffected = self.reviewing_editors.clone();

        for (buffer, sources) in changed_buffers {
            let Some(buffer_editors) = workspace_thread.singleton_editors.get(&buffer) else {
                continue;
            };

            for weak_editor in buffer_editors.keys() {
                let Some(editor) = weak_editor.upgrade() else {
                    continue;
                };

                let previous_state = self.reviewing_editors.get(weak_editor).cloned();
                let mut sources = sources.clone();
                let selected_source_ix = previous_state
                    .as_ref()
                    .and_then(|state| state.selected_source_key())
                    .and_then(|selected_key| {
                        sources
                            .iter()
                            .position(|source| &source.key == selected_key)
                    })
                    .unwrap_or(0);

                // Preserve mode from previous state; default to single-source.
                let mode = previous_state
                    .as_ref()
                    .map(|state| state.mode.clone())
                    .unwrap_or(InlineReviewMode::SingleSource);

                // Preserve existing visibility or default all to visible
                let source_visibility = previous_state
                    .as_ref()
                    .map(|state| state.source_visibility.clone())
                    .unwrap_or_default();

                let previous_palette_indices: HashMap<AgentThreadKey, usize> = previous_state
                    .as_ref()
                    .map(|state| {
                        state
                            .sources
                            .iter()
                            .map(|source| (source.key.clone(), source.palette_index))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut next_palette_index = previous_palette_indices
                    .values()
                    .copied()
                    .max()
                    .map(|index| index + 1)
                    .unwrap_or(0);
                for source in &mut sources {
                    source.palette_index = previous_palette_indices
                        .get(&source.key)
                        .copied()
                        .unwrap_or_else(|| {
                            let palette_index = next_palette_index;
                            next_palette_index += 1;
                            palette_index
                        });
                }

                let review_state = InlineReviewState {
                    mode: mode.clone(),
                    selected_source_ix,
                    sources,
                    source_visibility,
                };
                let Some(selected_source) = review_state.selected_source().cloned() else {
                    continue;
                };

                self.reviewing_editors
                    .insert(weak_editor.clone(), review_state.clone());
                unaffected.remove(weak_editor);

                let is_new_editor = previous_state.is_none();
                editor.update(cx, |editor, cx| {
                    if is_new_editor {
                        editor.start_temporary_diff_override();
                        editor.set_expand_all_diff_hunks(cx);
                        editor.register_addon(EditorAgentDiffAddon);
                    }
                });

                if mode == InlineReviewMode::Unified {
                    self.apply_unified_review_sources(
                        &editor,
                        &review_state,
                        workspace.clone(),
                        cx,
                    );
                } else {
                    self.apply_inline_review_source(
                        &editor,
                        &selected_source,
                        workspace.clone(),
                        cx,
                    );
                }

                if is_new_editor {
                    // Jump to first hunk when we enter review mode
                    let multibuffer = editor.read(cx).buffer().clone();
                    editor.update(cx, |editor, cx| {
                        let snapshot = multibuffer.read(cx).snapshot(cx);
                        if let Some(first_hunk) = snapshot.diff_hunks().next() {
                            let first_hunk_start = first_hunk.multi_buffer_range().start;

                            editor.change_selections(
                                SelectionEffects::scroll(Autoscroll::center()),
                                window,
                                cx,
                                |selections| {
                                    selections.select_ranges([first_hunk_start..first_hunk_start])
                                },
                            );
                        }
                    });
                }
            }
        }

        for (editor, _) in unaffected {
            // Note: We could avoid this check by storing `reviewing_editors` by Workspace,
            // but that would add another lookup in `AgentDiff::editor_state`
            // which gets called much more frequently.
            let in_workspace = editor
                .read_with(cx, |editor, _cx| editor.workspace())
                .ok()
                .flatten()
                .is_some_and(|editor_workspace| {
                    editor_workspace.entity_id() == workspace.entity_id()
                });

            if in_workspace {
                self.clear_reviewing_editor(&editor, cx);
            }
        }

        cx.notify();
    }

    fn clear_reviewing_editor(&mut self, editor: &WeakEntity<Editor>, cx: &mut Context<Self>) {
        editor
            .update(cx, |editor, cx| {
                let multibuffer = editor.buffer().clone();
                if let Some(buffer_id) = multibuffer
                    .read(cx)
                    .as_singleton()
                    .map(|buffer| buffer.read(cx).remote_id())
                {
                    multibuffer.update(cx, |multibuffer, cx| {
                        multibuffer.clear_review_sources_for_buffer(buffer_id, cx);
                    });
                }
                editor.end_temporary_diff_override(cx);
                editor.unregister_addon::<EditorAgentDiffAddon>();
            })
            .ok();
        self.reviewing_editors.remove(editor);
    }

    fn apply_inline_review_source(
        &self,
        editor: &Entity<Editor>,
        source: &ReviewSource,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let multibuffer = editor.read(cx).buffer().clone();
        multibuffer.update(cx, |multibuffer, cx| {
            if let Some(buffer_id) = multibuffer
                .as_singleton()
                .map(|buffer| buffer.read(cx).remote_id())
            {
                multibuffer.clear_review_sources_for_buffer(buffer_id, cx);
            }
            multibuffer.add_diff(source.diff.clone(), cx);
        });

        let weak_editor = editor.downgrade();
        editor.update(cx, |editor, cx| {
            editor.start_temporary_diff_override();
            editor.set_render_diff_hunk_controls(
                inline_diff_hunk_controls(weak_editor, workspace.clone()),
                cx,
            );
        });
    }

    fn apply_unified_review_sources(
        &self,
        editor: &Entity<Editor>,
        review_state: &InlineReviewState,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let multibuffer = editor.read(cx).buffer().clone();
        let buffer_id = multibuffer
            .read(cx)
            .as_singleton()
            .map(|b| b.read(cx).remote_id());

        if let Some(buffer_id) = buffer_id {
            let sources: Vec<(
                multi_buffer::ReviewSourceId,
                gpui::Entity<buffer_diff::BufferDiff>,
                bool,
                gpui::Hsla,
            )> = review_state
                .sources
                .iter()
                .map(|source| {
                    let review_id = source_key_to_review_id(&source.key);
                    let visible = review_state.is_source_visible(&source.key);
                    (
                        review_id,
                        source.diff.clone(),
                        visible,
                        source_color(source),
                    )
                })
                .collect();

            multibuffer.update(cx, |multibuffer, cx| {
                // Remove any previous diff from the SingleSource path to avoid
                // conflicting DiffChanged subscriptions during unified review.
                multibuffer.remove_diff(buffer_id);
                multibuffer.set_review_sources_for_buffer(buffer_id, sources, cx);
            });
        }

        let weak_editor = editor.downgrade();
        editor.update(cx, |editor, cx| {
            editor.start_temporary_diff_override();
            editor.set_render_diff_hunk_controls(
                unified_inline_diff_hunk_controls(weak_editor, workspace.clone()),
                cx,
            );
        });
    }

    fn editor_state(&self, editor: &WeakEntity<Editor>) -> EditorState {
        if self.reviewing_editors.contains_key(editor) {
            EditorState::Reviewing
        } else {
            EditorState::Idle
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    fn selected_review_source(&self, editor: &WeakEntity<Editor>) -> Option<ReviewSource> {
        self.reviewing_editors
            .get(editor)?
            .selected_source()
            .cloned()
    }

    fn unified_review_source_at_selection(
        &self,
        editor: &Entity<Editor>,
        cx: &App,
    ) -> Option<ReviewSource> {
        let review_state = self.reviewing_editors.get(&editor.downgrade())?;
        if !review_state.is_unified() {
            return None;
        }

        let selection_ranges = editor
            .read(cx)
            .selections
            .disjoint_anchor_ranges()
            .collect::<Vec<_>>();
        if selection_ranges.is_empty() {
            return None;
        }

        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let mut source_ids = HashSet::default();

        for range in selection_ranges {
            for hunk in snapshot.diff_hunks_in_range(range) {
                let Some(review) = hunk.unified_review.as_ref() else {
                    continue;
                };
                source_ids.insert(review.source_id.clone());
                if source_ids.len() > 1 {
                    return None;
                }
            }
        }

        let source_id = source_ids.into_iter().next()?;
        review_state.source_for_review_id(&source_id).cloned()
    }

    fn routed_review_source(&self, editor: &WeakEntity<Editor>, cx: &App) -> Option<ReviewSource> {
        let review_state = self.reviewing_editors.get(editor)?;
        if !review_state.is_unified() {
            return review_state.selected_source().cloned();
        }

        let editor_entity = editor.upgrade()?;
        if let Some(source) = self.unified_review_source_at_selection(&editor_entity, cx) {
            return Some(source);
        }

        if let Some(workspace) = editor_entity.read(cx).workspace()
            && let Some(active_thread_key) = self
                .workspace_threads
                .get(&workspace.downgrade())
                .and_then(|workspace_threads| workspace_threads.active_thread.as_ref())
                .map(|tracked_thread| tracked_thread.key.clone())
            && review_state.is_source_visible(&active_thread_key)
            && let Some(source) = review_state.source_for_key(&active_thread_key)
        {
            return Some(source.clone());
        }

        review_state.visible_sources().into_iter().next().cloned()
    }

    fn selected_review_thread(
        &self,
        editor: &WeakEntity<Editor>,
        cx: &App,
    ) -> Option<Entity<AcpThread>> {
        self.routed_review_source(editor, cx)?.thread.upgrade()
    }

    fn toggle_review_source_visibility(
        &mut self,
        editor: &WeakEntity<Editor>,
        key: &AgentThreadKey,
        cx: &mut Context<Self>,
    ) {
        let Some(review_state) = self.reviewing_editors.get_mut(editor) else {
            return;
        };

        let current = review_state.is_source_visible(key);
        if current && review_state.visible_sources().len() <= 1 {
            return;
        }
        review_state.source_visibility.insert(key.clone(), !current);

        // Update the multibuffer's review source visibility
        if let Some(editor_entity) = editor.upgrade() {
            let multibuffer = editor_entity.read(cx).buffer().clone();
            if let Some(buffer_id) = multibuffer
                .read(cx)
                .as_singleton()
                .map(|b| b.read(cx).remote_id())
            {
                let review_id = source_key_to_review_id(key);
                multibuffer.update(cx, |multibuffer, cx| {
                    multibuffer.set_review_source_visibility(buffer_id, &review_id, !current, cx);
                });
            }
        }

        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn selected_review_thread_for_editor(
        &self,
        editor: &WeakEntity<Editor>,
        cx: &App,
    ) -> Option<Entity<AcpThread>> {
        self.selected_review_thread(editor, cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn select_review_source_for_editor(
        &mut self,
        editor: &WeakEntity<Editor>,
        key: &AgentThreadKey,
        cx: &mut Context<Self>,
    ) {
        self.select_review_source(editor, key, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn tracked_thread_keys_for_workspace(
        &self,
        workspace: &WeakEntity<Workspace>,
    ) -> Vec<AgentThreadKey> {
        self.workspace_threads
            .get(workspace)
            .map(|workspace_threads| {
                workspace_threads
                    .tracked_threads
                    .iter()
                    .map(|tracked_thread| tracked_thread.key.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn active_thread_key_for_workspace(
        &self,
        workspace: &WeakEntity<Workspace>,
    ) -> Option<AgentThreadKey> {
        self.workspace_threads
            .get(workspace)
            .and_then(|workspace_threads| workspace_threads.active_thread.clone())
            .map(|tracked_thread| tracked_thread.key)
    }

    fn select_review_source(
        &mut self,
        editor: &WeakEntity<Editor>,
        key: &AgentThreadKey,
        cx: &mut Context<Self>,
    ) {
        let selected_source = {
            let Some(review_state) = self.reviewing_editors.get_mut(editor) else {
                return;
            };
            let Some(selected_source_ix) = review_state
                .sources
                .iter()
                .position(|source| &source.key == key)
            else {
                return;
            };

            if selected_source_ix == review_state.selected_source_ix && !review_state.is_unified() {
                return;
            }

            review_state.mode = InlineReviewMode::SingleSource;
            review_state.selected_source_ix = selected_source_ix;
            review_state.selected_source().cloned()
        };

        let Some(selected_source) = selected_source else {
            return;
        };
        let Some(editor_entity) = editor.upgrade() else {
            self.reviewing_editors.remove(editor);
            return;
        };
        let Some(workspace) = editor_entity.read(cx).workspace() else {
            self.reviewing_editors.remove(editor);
            return;
        };

        self.apply_inline_review_source(
            &editor_entity,
            &selected_source,
            workspace.downgrade(),
            cx,
        );
        cx.notify();
    }

    fn select_unified_mode(&mut self, editor: &WeakEntity<Editor>, cx: &mut Context<Self>) {
        let Some(review_state) = self.reviewing_editors.get_mut(editor) else {
            return;
        };
        if review_state.is_unified() {
            return;
        }
        review_state.mode = InlineReviewMode::Unified;

        let review_state = review_state.clone();
        let Some(editor_entity) = editor.upgrade() else {
            self.reviewing_editors.remove(editor);
            return;
        };
        let Some(workspace) = editor_entity.read(cx).workspace() else {
            self.reviewing_editors.remove(editor);
            return;
        };

        self.apply_unified_review_sources(&editor_entity, &review_state, workspace.downgrade(), cx);
        cx.notify();
    }

    fn deploy_pane_from_editor(&self, editor: &Entity<Editor>, window: &mut Window, cx: &mut App) {
        let Some(workspace) = editor.read(cx).workspace() else {
            return;
        };

        let Some(thread) = self.selected_review_thread(&editor.downgrade(), cx) else {
            return;
        };

        AgentDiffPane::deploy(thread, workspace.downgrade(), window, cx).log_err();
    }

    fn keep_all(
        editor: &Entity<Editor>,
        thread: &Entity<AcpThread>,
        _workspace: &WeakEntity<Workspace>,
        is_unified: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> PostReviewState {
        if is_unified {
            return PostReviewState::Pending;
        }
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            keep_edits_in_ranges(
                editor,
                &snapshot,
                thread,
                vec![editor::Anchor::min()..editor::Anchor::max()],
                window,
                cx,
            );
        });
        PostReviewState::AllReviewed
    }

    fn reject_all(
        editor: &Entity<Editor>,
        thread: &Entity<AcpThread>,
        workspace: &WeakEntity<Workspace>,
        is_unified: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> PostReviewState {
        if is_unified {
            return PostReviewState::Pending;
        }
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            reject_edits_in_ranges(
                editor,
                &snapshot,
                thread,
                vec![editor::Anchor::min()..editor::Anchor::max()],
                workspace.clone(),
                window,
                cx,
            );
        });
        PostReviewState::AllReviewed
    }

    fn keep(
        editor: &Entity<Editor>,
        thread: &Entity<AcpThread>,
        _workspace: &WeakEntity<Workspace>,
        _is_unified: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> PostReviewState {
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            keep_edits_in_selection(editor, &snapshot, thread, window, cx);
            Self::post_review_state(&snapshot)
        })
    }

    fn reject(
        editor: &Entity<Editor>,
        thread: &Entity<AcpThread>,
        workspace: &WeakEntity<Workspace>,
        _is_unified: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> PostReviewState {
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            reject_edits_in_selection(editor, &snapshot, thread, workspace.clone(), window, cx);
            Self::post_review_state(&snapshot)
        })
    }

    fn post_review_state(snapshot: &MultiBufferSnapshot) -> PostReviewState {
        for (i, _) in snapshot.diff_hunks().enumerate() {
            if i > 0 {
                return PostReviewState::Pending;
            }
        }
        PostReviewState::AllReviewed
    }

    fn review_in_active_editor(
        &mut self,
        workspace: &mut Workspace,
        review: impl Fn(
            &Entity<Editor>,
            &Entity<AcpThread>,
            &WeakEntity<Workspace>,
            bool,
            &mut Window,
            &mut App,
        ) -> PostReviewState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let active_item = workspace.active_item(cx)?;
        let editor = active_item.act_as::<Editor>(cx)?;

        if !matches!(
            self.editor_state(&editor.downgrade()),
            EditorState::Reviewing
        ) {
            return None;
        }

        let thread = self.selected_review_thread(&editor.downgrade(), cx)?;

        let is_unified = self
            .reviewing_editors
            .get(&editor.downgrade())
            .is_some_and(|review_state| review_state.is_unified());

        let review_result = review(
            &editor,
            &thread,
            &workspace.weak_handle(),
            is_unified,
            window,
            cx,
        );

        if matches!(review_result, PostReviewState::AllReviewed)
            && let Some(curr_buffer) = editor.read(cx).buffer().read(cx).as_singleton()
        {
            let changed_buffers = thread.read(cx).action_log().read(cx).changed_buffers(cx);

            let mut keys = changed_buffers.keys();
            keys.find(|k| *k == &curr_buffer);
            let next_project_path = keys
                .next()
                .filter(|k| *k != &curr_buffer)
                .and_then(|after| after.read(cx).project_path(cx));

            if let Some(path) = next_project_path {
                let task = workspace.open_path(path, None, true, window, cx);
                let task = cx.spawn(async move |_, _cx| task.await.map(|_| ()));
                return Some(task);
            }
        }

        Some(Task::ready(Ok(())))
    }
}

enum PostReviewState {
    AllReviewed,
    Pending,
}

pub struct EditorAgentDiffAddon;

impl editor::Addon for EditorAgentDiffAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn extend_key_context(&self, key_context: &mut gpui::KeyContext, _: &App) {
        key_context.add("agent_diff");
        key_context.add("editor_agent_diff");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Keep;
    use acp_thread::AgentConnection as _;
    use agent_settings::AgentSettings;
    use editor::EditorSettings;
    use gpui::{TestAppContext, UpdateGlobal, VisualTestContext};
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use std::{path::Path, rc::Rc};
    use util::path;
    use workspace::MultiWorkspace;

    trait AppUpdateExt {
        fn update_app<R>(&mut self, update: impl FnOnce(&mut App) -> R) -> R;
    }

    impl AppUpdateExt for TestAppContext {
        fn update_app<R>(&mut self, update: impl FnOnce(&mut App) -> R) -> R {
            self.update(update)
        }
    }

    impl AppUpdateExt for VisualTestContext {
        fn update_app<R>(&mut self, update: impl FnOnce(&mut App) -> R) -> R {
            self.update(|_, cx| update(cx))
        }
    }

    fn first_diff_hunk_start_row(editor: &Entity<Editor>, cx: &App) -> Option<u32> {
        editor
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .diff_hunks()
            .next()
            .map(|hunk| hunk.row_range.start.0)
    }

    fn active_diff_entity_id(
        editor: &Entity<Editor>,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<gpui::EntityId> {
        let buffer_id = buffer.read(cx).remote_id();
        editor
            .read(cx)
            .buffer()
            .read(cx)
            .diff_for(buffer_id)
            .map(|diff| diff.entity_id())
    }

    fn unified_review_hunks(
        editor: &Entity<Editor>,
        cx: &App,
    ) -> Vec<multi_buffer::MultiBufferDiffHunk> {
        editor
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .diff_hunks()
            .filter(|hunk| hunk.unified_review.is_some())
            .collect()
    }

    fn unified_review_chunks(
        editor: &Entity<Editor>,
        cx: &App,
    ) -> Vec<multi_buffer::UnifiedReviewChunk> {
        editor
            .read(cx)
            .buffer()
            .read(cx)
            .snapshot(cx)
            .unified_review_chunks_in_range(editor::Anchor::min()..editor::Anchor::max())
    }

    fn review_state_for_editor(editor: &Entity<Editor>, cx: &App) -> InlineReviewState {
        cx.global::<AgentDiffGlobal>()
            .0
            .read(cx)
            .reviewing_editors
            .get(&editor.downgrade())
            .cloned()
            .expect("editor should be in review state")
    }

    fn review_palette_indices(
        editor: &WeakEntity<Editor>,
        cx: &App,
    ) -> HashMap<AgentThreadKey, usize> {
        cx.try_global::<AgentDiffGlobal>()
            .map(|global| {
                global
                    .0
                    .read(cx)
                    .reviewing_editors
                    .get(editor)
                    .map(|state| {
                        state
                            .sources
                            .iter()
                            .map(|source| (source.key.clone(), source.palette_index))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    fn tracked_thread(thread: &Entity<AcpThread>) -> (AgentType, Entity<AcpThread>) {
        (AgentType::NativeAgent, thread.clone())
    }

    fn active_tracked_thread(thread: &Entity<AcpThread>) -> (AgentType, Entity<AcpThread>) {
        tracked_thread(thread)
    }

    fn review_source_key(session_id: &acp::SessionId) -> AgentThreadKey {
        AgentThreadKey {
            agent_type: AgentType::NativeAgent,
            session_id: session_id.clone(),
        }
    }

    #[test]
    fn test_inline_source_display_label_truncates_long_names() {
        assert_eq!(
            inline_source_display_label("Claude".into()),
            SharedString::from("Claude")
        );
        assert_eq!(
            inline_source_display_label("VeryLongAgentName With Context".into()),
            SharedString::from("VeryLongAgentName With Cont...")
        );
    }

    #[test]
    fn test_review_source_label_uses_title_or_session_suffix() {
        assert_eq!(
            review_source_label_parts(
                &SharedString::from("Codex"),
                &SharedString::from("Fix login"),
                &acp::SessionId::new("abcdef123456".to_string()),
            ),
            SharedString::from("Codex: Fix login")
        );
        assert_eq!(
            review_source_label_parts(
                &SharedString::from("Codex"),
                &SharedString::from(DEFAULT_THREAD_TITLE),
                &acp::SessionId::new("abcdef123456".to_string()),
            ),
            SharedString::from("Codex (123456)")
        );
    }

    #[gpui::test]
    async fn test_single_file_review_distinguishes_same_session_id_across_agents(
        cx: &mut TestAppContext,
    ) {
        use action_log::ActionLog;

        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let shared_session_id = acp::SessionId::new("shared-session".to_string());
        let action_log_a = cx.new(|_| ActionLog::new(project.clone()));
        let action_log_b = cx.new(|_| ActionLog::new(project.clone()));
        let thread_a = cx.new(|cx| {
            AcpThread::new(
                None,
                "Thread A",
                Some(path!("/test").into()),
                Rc::new(acp_thread::StubAgentConnection::new()),
                project.clone(),
                action_log_a.clone(),
                shared_session_id.clone(),
                watch::Receiver::constant(acp::PromptCapabilities::default()),
                cx,
            )
        });
        let thread_b = cx.new(|cx| {
            AcpThread::new(
                None,
                "Thread B",
                Some(path!("/test").into()),
                Rc::new(acp_thread::StubAgentConnection::new()),
                project.clone(),
                action_log_b.clone(),
                shared_session_id.clone(),
                watch::Receiver::constant(acp::PromptCapabilities::default()),
                cx,
            )
        });

        let agent_type_a = AgentType::NativeAgent;
        let agent_type_b = AgentType::Custom {
            name: "codex-acp".into(),
        };

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![
                    (agent_type_a.clone(), thread_a.clone()),
                    (agent_type_b.clone(), thread_b.clone()),
                ],
                Some((agent_type_a.clone(), thread_a.clone())),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let agent_diff = AgentDiff::global(cx);
            assert_eq!(
                agent_diff
                    .read(cx)
                    .reviewing_editors
                    .get(&editor.downgrade())
                    .map(|state| state.sources.len()),
                Some(2),
            );
            let selected_thread = agent_diff
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("the default source should resolve");
            assert_eq!(selected_thread.entity_id(), thread_a.entity_id());
        });

        cx.update_app(|cx| {
            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                agent_diff.select_review_source(
                    &editor.downgrade(),
                    &AgentThreadKey {
                        agent_type: agent_type_b.clone(),
                        session_id: shared_session_id.clone(),
                    },
                    cx,
                );
            });
        });

        cx.update_app(|cx| {
            let selected_thread = AgentDiff::global(cx)
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("switching by composite key should resolve the matching thread");
            assert_eq!(selected_thread.entity_id(), thread_b.entity_id());
        });
    }

    #[gpui::test]
    async fn test_single_file_review_preserves_selected_source_when_priority_changes(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let session_id_b = thread_b.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let agent_diff = AgentDiff::global(cx);
            let reviewing_thread = agent_diff
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("editor should have a selected review thread");
            assert_eq!(reviewing_thread.read(cx).session_id(), &session_id_a);
            assert_eq!(
                agent_diff
                    .read(cx)
                    .reviewing_editors
                    .get(&editor.downgrade())
                    .map(|state| state.sources.len()),
                Some(2),
            );
            let palette_indices = review_palette_indices(&editor.downgrade(), cx);
            assert_eq!(palette_indices.len(), 2);
            assert_ne!(
                palette_indices.get(&review_source_key(&session_id_a)),
                palette_indices.get(&review_source_key(&session_id_b)),
                "each source should keep a distinct stable palette assignment",
            );
        });
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi",
        );

        let initial_palette_indices =
            cx.update_app(|cx| review_palette_indices(&editor.downgrade(), cx));

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_b)),
                window,
                cx,
            )
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let reviewing_thread = AgentDiff::global(cx)
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("editor should preserve its selected source after reprioritization");
            assert_eq!(reviewing_thread.read(cx).session_id(), &session_id_a);
            assert_eq!(
                review_palette_indices(&editor.downgrade(), cx),
                initial_palette_indices,
                "reprioritizing threads should not reshuffle source colors",
            );
        });
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi",
            "changing the active thread should preserve inline diffs on the editor",
        );

        cx.update_app(|cx| {
            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                agent_diff.select_review_source(
                    &editor.downgrade(),
                    &review_source_key(&session_id_b),
                    cx,
                );
            });
        });

        cx.update_app(|cx| {
            let reviewing_thread = AgentDiff::global(cx)
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("editor should switch to the requested source");
            assert_eq!(reviewing_thread.read(cx).session_id(), &session_id_b);
        });
    }

    #[gpui::test]
    async fn test_single_file_review_routes_reject_and_diff_pane_to_owner_thread(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let session_id_b = thread_b.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer1 = project
            .update(cx, |project, cx| project.open_buffer(buffer_path1, cx))
            .await
            .unwrap();
        let buffer2 = project
            .update(cx, |project, cx| project.open_buffer(buffer_path2, cx))
            .await
            .unwrap();
        let editor1 = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer1.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor1.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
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

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_b)),
                window,
                cx,
            )
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let reviewing_thread = AgentDiff::global(cx)
                .read(cx)
                .selected_review_thread(&editor1.downgrade(), cx)
                .expect("editor should still be owned by the thread with the visible diff");
            assert_eq!(reviewing_thread.read(cx).session_id(), &session_id_a);
            assert_eq!(
                AgentDiff::active_thread_session_id_for_workspace(&workspace.downgrade(), cx),
                Some(session_id_b.clone())
            );
        });

        cx.update(|window, cx| {
            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                agent_diff.deploy_pane_from_editor(&editor1, window, cx);
            });
        });
        cx.run_until_parked();

        let diff_pane = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<AgentDiffPane>(cx).unwrap()
        });
        assert_eq!(
            diff_pane
                .read_with(cx, |pane, _| pane.thread.clone())
                .entity_id(),
            thread_a.entity_id(),
            "opening the review pane from the editor should use the owner thread",
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&editor1, true, true, window, cx);
        });
        workspace.update(cx, |_, cx| {
            cx.dispatch_action(&crate::Reject);
        });
        cx.run_until_parked();

        assert_eq!(
            editor1.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndef\nghi",
            "rejecting from the editor should apply to the owner thread's diff",
        );
        assert!(
            action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "reject should clear the owner thread's changed buffer",
        );
        assert!(
            !action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "rejecting the background owner diff should not clear the active thread's unrelated changes",
        );
    }

    #[gpui::test]
    async fn test_single_file_review_renders_all_visible_sources_for_same_buffer(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let session_id_b = thread_b.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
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

        cx.update_app(|cx| {
            let buffer_id = buffer.read(cx).remote_id();
            let agent_diff = AgentDiff::global(cx);
            let review_state = agent_diff
                .read(cx)
                .reviewing_editors
                .get(&editor.downgrade())
                .cloned()
                .expect("editor should enter unified inline review");
            assert_eq!(review_state.sources.len(), 2);
            assert!(review_state.is_unified());
            assert_eq!(
                active_diff_entity_id(&editor, &buffer, cx),
                None,
                "unified mode should not rely on a single active diff entity",
            );
            assert_eq!(
                Some(0),
                first_diff_hunk_start_row(&editor, cx),
                "the earliest unified hunk should be discoverable through the normal diff iterator",
            );
            assert!(
                editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .has_review_sources(buffer_id),
                "the multibuffer should keep unified review sources for the singleton buffer",
            );

            let source_ids: HashSet<_> = unified_review_hunks(&editor, cx)
                .into_iter()
                .filter_map(|hunk| hunk.unified_review.map(|review| review.source_id))
                .collect();
            assert_eq!(
                source_ids,
                HashSet::from_iter([
                    source_key_to_review_id(&review_source_key(&session_id_a)),
                    source_key_to_review_id(&review_source_key(&session_id_b)),
                ]),
                "all visible sources should participate in unified inline rendering",
            );
        });

        cx.update_app(|cx| {
            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                agent_diff.toggle_review_source_visibility(
                    &editor.downgrade(),
                    &review_source_key(&session_id_b),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let agent_diff = AgentDiff::global(cx);
            let review_state = agent_diff
                .read(cx)
                .reviewing_editors
                .get(&editor.downgrade())
                .cloned()
                .expect("editor should keep unified review state");
            assert!(!review_state.is_source_visible(&review_source_key(&session_id_b)));
            let source_ids: HashSet<_> = unified_review_hunks(&editor, cx)
                .into_iter()
                .filter_map(|hunk| hunk.unified_review.map(|review| review.source_id))
                .collect();
            assert_eq!(
                source_ids,
                HashSet::from_iter([source_key_to_review_id(&review_source_key(&session_id_a,))]),
                "hiding a source should remove its hunks from the unified render path",
            );
        });

        cx.update_app(|cx| {
            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                agent_diff.toggle_review_source_visibility(
                    &editor.downgrade(),
                    &review_source_key(&session_id_a),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let review_state = AgentDiff::global(cx)
                .read(cx)
                .reviewing_editors
                .get(&editor.downgrade())
                .cloned()
                .expect("editor should still be in unified mode");
            assert!(
                review_state.is_source_visible(&review_source_key(&session_id_a)),
                "the last visible source should stay visible",
            );
            assert_eq!(
                unified_review_hunks(&editor, cx).len(),
                1,
                "preventing the last toggle from hiding should leave one visible source rendered",
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_promotes_later_thread_edits_into_unified_hunks(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let session_id_b = thread_b.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let review_state = AgentDiff::global(cx)
                .read(cx)
                .reviewing_editors
                .get(&editor.downgrade())
                .cloned()
                .expect("the first source should put the editor into inline review");
            assert!(
                !review_state.is_unified(),
                "a single pending thread should still use the single-source path",
            );
        });

        cx.update_app(|cx| {
            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(0, 0), "intro\n")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let review_state = AgentDiff::global(cx)
                .read(cx)
                .reviewing_editors
                .get(&editor.downgrade())
                .cloned()
                .expect("the editor should stay in review after a later thread edits");
            assert!(review_state.is_unified());
            assert_eq!(review_state.sources.len(), 2);

            let source_ids: HashSet<_> = unified_review_hunks(&editor, cx)
                .into_iter()
                .filter_map(|hunk| hunk.unified_review.map(|review| review.source_id))
                .collect();
            assert_eq!(
                source_ids,
                HashSet::from_iter([
                    source_key_to_review_id(&review_source_key(&session_id_a)),
                    source_key_to_review_id(&review_source_key(&session_id_b)),
                ]),
                "later thread edits should be promoted into unified inline hunks instead of plain text",
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_routes_keep_and_reject_for_the_requested_source(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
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

        let thread_b_key =
            review_source_key(&thread_b.read_with(cx, |thread, _| thread.session_id().clone()));
        let thread_b_source_id = source_key_to_review_id(&thread_b_key);

        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let target_hunk = snapshot
                .diff_hunks()
                .find(|hunk| {
                    hunk.unified_review
                        .as_ref()
                        .is_some_and(|review| review.source_id == thread_b_source_id)
                })
                .expect("thread B should have a rendered unified hunk");
            keep_unified_review_hunk(
                editor,
                &snapshot,
                &thread_b,
                &thread_b_source_id,
                target_hunk.multi_buffer_range(),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.as_rope().to_string()),
            "Abc\ndef\ndEf\nghi",
            "keeping thread B should preserve both sources' edits in the working buffer",
        );
        assert!(
            !action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "keeping thread B should leave thread A reviewable",
        );
        assert!(
            action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "keeping thread B should clear only thread B's review state",
        );

        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b_key =
            review_source_key(&thread_b.read_with(cx, |thread, _| thread.session_id().clone()));
        let thread_b_source_id = source_key_to_review_id(&thread_b_key);
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        cx.update_app(|cx| {
            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(0, 1), "A")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let target_hunk = snapshot
                .diff_hunks()
                .find(|hunk| {
                    hunk.unified_review
                        .as_ref()
                        .is_some_and(|review| review.source_id == thread_b_source_id)
                })
                .expect("thread B should be reattached with a unified hunk");
            reject_unified_review_hunk(
                editor,
                &snapshot,
                &thread_b,
                &thread_b_source_id,
                target_hunk.multi_buffer_range(),
                workspace.downgrade(),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.as_rope().to_string()),
            "abc\ndef\ndEf\nghi",
            "rejecting thread B should revert only thread B's edit",
        );
        assert!(
            !action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "rejecting thread B should leave thread A reviewable",
        );
        assert!(
            action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "rejecting thread B should clear only thread B's review state",
        );
    }

    #[gpui::test]
    async fn test_single_file_review_projects_later_deleted_source_inline(cx: &mut TestAppContext) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let session_id_b = thread_b.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(1, 0), "")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            let review_state = review_state_for_editor(&editor, cx);
            assert_eq!(
                snapshot.text(),
                "abc\ndEf\nghi",
                "a later deleted source should keep its removed text inline in unified review",
            );

            let chunks = unified_review_chunks(&editor, cx);
            assert_eq!(chunks.len(), 2);

            let source_sets = chunks
                .iter()
                .map(|chunk| {
                    chunk
                        .hunks
                        .iter()
                        .map(|hunk| hunk.source_id.clone())
                        .collect::<HashSet<_>>()
                })
                .collect::<Vec<_>>();

            assert!(
                source_sets.contains(&HashSet::from_iter([source_key_to_review_id(
                    &review_source_key(&session_id_a),
                )])),
                "thread A should keep its own unified chunk after thread B joins",
            );
            assert!(
                source_sets.contains(&HashSet::from_iter([source_key_to_review_id(
                    &review_source_key(&session_id_b),
                )])),
                "thread B should contribute its own unified chunk instead of degrading to row-only metadata",
            );
            assert!(
                chunks.iter().any(|chunk| {
                    chunk.hunks.iter().any(|hunk| {
                        hunk.source_id == source_key_to_review_id(&review_source_key(&session_id_b))
                            && hunk.status.kind == buffer_diff::DiffHunkStatusKind::Deleted
                    })
                }),
                "the later source should be modeled as a real deleted chunk",
            );

            let controls_per_hunk = unified_review_hunks(&editor, cx)
                .into_iter()
                .map(|hunk| {
                    let review = hunk
                        .unified_review
                        .as_ref()
                        .expect("unified hunk metadata should exist");
                    (
                        review.source_id.clone(),
                        unified_control_sources_for_chunk(&review_state, &snapshot, review.chunk_id),
                    )
                })
                .collect::<Vec<_>>();

            assert!(
                controls_per_hunk.iter().any(|(source_id, controls)| {
                    *source_id == source_key_to_review_id(&review_source_key(&session_id_a))
                        && controls.len() == 1
                        && controls[0].source.key == review_source_key(&session_id_a)
                }),
                "thread A should still have chunk controls after thread B joins later",
            );
            assert!(
                controls_per_hunk.iter().any(|(source_id, controls)| {
                    *source_id == source_key_to_review_id(&review_source_key(&session_id_b))
                        && controls.len() == 1
                        && controls[0].source.key == review_source_key(&session_id_b)
                }),
                "thread B should also resolve chunk controls from the unified projection",
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_keep_from_chunk_projection_preserves_other_source(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let session_id_b = thread_b.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(1, 0), "")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        let thread_a_source_id = source_key_to_review_id(&review_source_key(&session_id_a));
        let thread_b_source_id = source_key_to_review_id(&review_source_key(&session_id_b));

        let thread_a_ranges = cx.update_app(|cx| {
            let chunk = unified_review_chunks(&editor, cx)
                .into_iter()
                .find(|chunk| {
                    chunk
                        .hunks
                        .iter()
                        .any(|hunk| hunk.source_id == thread_a_source_id)
                })
                .expect("thread A should keep a projected unified chunk");

            chunk
                .hunks
                .into_iter()
                .filter(|hunk| hunk.source_id == thread_a_source_id)
                .map(|hunk| hunk.multi_buffer_range())
                .collect::<Vec<_>>()
        });

        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            keep_unified_review_ranges(
                editor,
                &snapshot,
                &thread_a,
                &thread_a_source_id,
                thread_a_ranges,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        assert!(
            action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "keeping thread A through chunk projection should clear only thread A",
        );
        assert!(
            !action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "keeping thread A should leave thread B reviewable",
        );

        cx.update_app(|cx| {
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            let review_state = review_state_for_editor(&editor, cx);
            assert_eq!(
                snapshot.text(),
                "abc\ndEf\nghi",
                "keeping thread A should not remove thread B's deleted text inline",
            );
            assert_eq!(
                first_diff_hunk_start_row(&editor, cx),
                Some(0),
                "thread B should still have an actionable diff hunk after thread A is kept",
            );
            let source_ids: HashSet<_> = unified_review_hunks(&editor, cx)
                .into_iter()
                .filter_map(|hunk| hunk.unified_review.map(|review| review.source_id))
                .collect();
            assert!(
                source_ids.is_empty()
                    || source_ids == HashSet::from_iter([thread_b_source_id.clone()]),
                "after keeping thread A, only thread B may remain in unified metadata",
            );
            let remaining_hunk = unified_review_hunks(&editor, cx)
                .into_iter()
                .find(|hunk| {
                    hunk.unified_review
                        .as_ref()
                        .is_some_and(|review| review.source_id == thread_b_source_id)
                })
                .expect("thread B should keep its projected hunk after thread A is accepted");
            let control_sources = unified_control_sources_for_chunk(
                &review_state,
                &snapshot,
                remaining_hunk
                    .unified_review
                    .as_ref()
                    .expect("remaining unified hunk should expose chunk metadata")
                    .chunk_id,
            );
            assert_eq!(control_sources.len(), 1);
            assert_eq!(
                control_sources[0].source.key,
                review_source_key(&session_id_b)
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_conflicting_sources_share_chunk_controls(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
                agent_settings.single_file_review = true;
                store.override_global(agent_settings);
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"file1": "abcd"}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let buffer_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("test/file1", cx)
            })
            .unwrap();

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let session_id_b = thread_b.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(0, 1), "A")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));

            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(0, 1), "Z")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            let review_state = review_state_for_editor(&editor, cx);
            let chunks = unified_review_chunks(&editor, cx);
            assert_eq!(
                chunks.len(),
                1,
                "overlapping edits should merge into one unified chunk"
            );
            assert!(chunks[0].has_conflict);
            assert_eq!(chunks[0].hunks.len(), 2);

            let control_sources =
                unified_control_sources_for_chunk(&review_state, &snapshot, chunks[0].chunk_id);
            let control_keys = control_sources
                .iter()
                .map(|source| source.source.key.clone())
                .collect::<HashSet<_>>();

            assert_eq!(control_sources.len(), 2);
            assert!(control_sources.iter().all(|source| source.has_conflict));
            assert_eq!(
                control_keys,
                HashSet::from_iter([
                    review_source_key(&session_id_a),
                    review_source_key(&session_id_b),
                ]),
                "conflict controls should expose actions for both sources in the shared chunk",
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_routes_editor_actions_and_diff_pane_from_selection(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());
        let thread_b_source_id = source_key_to_review_id(&review_source_key(
            &thread_b.read_with(cx, |thread, _| thread.session_id().clone()),
        ));

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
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

        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let target_hunk = snapshot
                .diff_hunks()
                .find(|hunk| {
                    hunk.unified_review
                        .as_ref()
                        .is_some_and(|review| review.source_id == thread_b_source_id)
                })
                .expect("thread B should have a unified hunk");
            let cursor = target_hunk.multi_buffer_range().start;
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_anchor_ranges([cursor..cursor]);
            });
        });

        cx.update(|window, cx| {
            AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                agent_diff.deploy_pane_from_editor(&editor, window, cx);
            });
        });
        cx.run_until_parked();

        let diff_pane = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<AgentDiffPane>(cx).unwrap()
        });
        assert_eq!(
            diff_pane
                .read_with(cx, |pane, _| pane.thread.clone())
                .entity_id(),
            thread_b.entity_id(),
            "opening the review pane should follow the source under the current selection",
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&editor, true, true, window, cx);
        });
        workspace.update(cx, |_, cx| {
            cx.dispatch_action(&crate::Reject);
        });
        cx.run_until_parked();

        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.as_rope().to_string()),
            "abc\ndef\ndEf\nghi",
            "rejecting from unified mode should target the source under selection",
        );
        assert!(
            !action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "rejecting thread B should leave thread A reviewable",
        );
        assert!(
            action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "rejecting thread B should clear only thread B",
        );
    }

    #[gpui::test]
    async fn test_single_file_review_disables_bulk_actions_in_unified_mode(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer(buffer_path.clone(), cx)
            })
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        let apply_edits = |buffer: &Entity<Buffer>,
                           action_log_a: &Entity<action_log::ActionLog>,
                           action_log_b: &Entity<action_log::ActionLog>,
                           cx: &mut App| {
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
        };

        cx.update_app(|cx| {
            apply_edits(&buffer, &action_log_a, &action_log_b, cx);
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            assert!(
                AgentDiff::global(cx)
                    .read(cx)
                    .reviewing_editors
                    .get(&editor.downgrade())
                    .is_some_and(|state| state.is_unified()),
                "two sources on the same file should enter unified inline review",
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&editor, true, true, window, cx);
        });
        workspace.update(cx, |_, cx| {
            cx.dispatch_action(&crate::KeepAll);
        });
        cx.run_until_parked();

        assert!(
            !action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "Keep All should stay disabled in unified mode",
        );
        assert!(
            !action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "Keep All should not clear any source in unified mode",
        );

        workspace.update(cx, |_, cx| {
            cx.dispatch_action(&crate::RejectAll);
        });
        cx.run_until_parked();

        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.as_rope().to_string()),
            "Abc\ndef\ndEf\nghi",
            "Reject All should leave the working buffer untouched in unified mode",
        );
        assert!(
            !action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "Reject All should remain disabled for thread A in unified mode",
        );
        assert!(
            !action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "Reject All should remain disabled for thread B in unified mode",
        );
    }

    #[gpui::test]
    async fn test_single_file_review_same_line_non_overlapping_changes_do_not_conflict(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
                agent_settings.single_file_review = true;
                store.override_global(agent_settings);
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({"file1": "abcd"}))
            .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let buffer_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("test/file1", cx)
            })
            .unwrap();

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 0)..Point::new(0, 1), "A")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));

            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(0, 2)..Point::new(0, 3), "C")], None, cx)
                    .unwrap();
            });
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let unified_hunks = unified_review_hunks(&editor, cx);
            let unified_chunks = unified_review_chunks(&editor, cx);
            assert_eq!(unified_hunks.len(), 2);
            assert_eq!(
                unified_chunks.len(),
                2,
                "non-overlapping edits on the same line should stay as separate unified chunks",
            );
            assert!(
                unified_hunks.iter().all(|hunk| {
                    hunk.unified_review
                        .as_ref()
                        .is_some_and(|review| !review.has_conflict)
                }),
                "changes on the same line with non-overlapping buffer ranges should not conflict",
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_falls_back_to_single_source_when_a_source_disappears(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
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

        cx.update_app(|cx| {
            let selected_thread = AgentDiff::global(cx)
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("the default source should remain available before cleanup");
            assert_eq!(selected_thread.read(cx).session_id(), &session_id_a);
        });

        cx.update_app(|cx| {
            action_log_b.update(cx, |log, cx| log.keep_all_edits(None, cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let agent_diff = AgentDiff::global(cx);
            let selected_thread = agent_diff
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("the editor should fall back to the remaining source");
            assert_eq!(selected_thread.read(cx).session_id(), &session_id_a);
            assert_eq!(
                agent_diff
                    .read(cx)
                    .reviewing_editors
                    .get(&editor.downgrade())
                    .map(|state| state.sources.len()),
                Some(1),
            );
            assert!(
                !editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .has_review_sources(buffer.read(cx).remote_id()),
                "falling back to single-source mode should clear unified review storage",
            );
            assert!(
                active_diff_entity_id(&editor, &buffer, cx).is_some(),
                "single-source fallback should restore a normal diff projection",
            );
        });
    }

    #[gpui::test]
    async fn test_agent_diff_pane_keep_all_survives_when_other_threads_still_have_changes(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            json!({
                "file1": "abc\ndef\nghi",
                "file2": "jkl\nmno\npqr",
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

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let buffer1 = project
            .update(cx, |project, cx| project.open_buffer(buffer_path1, cx))
            .await
            .unwrap();
        let buffer2 = project
            .update(cx, |project, cx| project.open_buffer(buffer_path2, cx))
            .await
            .unwrap();

        cx.update_app(|cx| {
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

        cx.update(|window, cx| {
            AgentDiffPane::deploy(thread_a.clone(), workspace.downgrade(), window, cx).unwrap();
        });
        cx.run_until_parked();

        let diff_pane = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<AgentDiffPane>(cx).unwrap()
        });
        assert!(
            !diff_pane.read_with(cx, |pane, cx| pane.multibuffer.read(cx).is_empty()),
            "thread A should initially have reviewable changes in the pane",
        );

        diff_pane.update_in(cx, |pane, window, cx| {
            pane.keep_all(&KeepAll, window, cx);
        });
        cx.run_until_parked();

        assert!(
            diff_pane.read_with(cx, |pane, cx| pane.multibuffer.read(cx).is_empty()),
            "keeping all changes should leave the pane empty instead of crashing",
        );
        assert!(
            action_log_a
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "thread A should be cleared after Keep All",
        );
        assert!(
            !action_log_b
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "thread B should keep its pending changes",
        );
    }

    #[gpui::test]
    async fn test_agent_diff_pane_bulk_actions_are_safe_after_inline_review_clears_thread(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread)],
                Some(active_tracked_thread(&thread)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            AgentDiffPane::deploy(thread.clone(), workspace.downgrade(), window, cx).unwrap();
        });
        cx.run_until_parked();

        let diff_pane = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<AgentDiffPane>(cx).unwrap()
        });
        assert!(
            !diff_pane.read_with(cx, |pane, cx| pane.multibuffer.read(cx).is_empty()),
            "the diff pane should start with reviewable content",
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&editor, true, true, window, cx);
        });
        workspace.update(cx, |_, cx| {
            cx.dispatch_action(&crate::Keep);
        });
        cx.run_until_parked();

        assert!(
            action_log
                .read_with(cx, |log, cx| log.changed_buffers(cx))
                .is_empty(),
            "inline keep should clear the thread before exercising pane bulk actions",
        );

        diff_pane.update_in(cx, |pane, window, cx| {
            pane.keep_all(&KeepAll, window, cx);
            pane.reject_all(&RejectAll, window, cx);
        });
        cx.run_until_parked();

        assert!(
            diff_pane.read_with(cx, |pane, cx| pane.multibuffer.read(cx).is_empty()),
            "bulk actions should be a no-op and leave the pane empty once the thread was cleared inline",
        );
    }

    #[gpui::test]
    async fn test_single_file_review_clears_editor_when_no_sources_remain(cx: &mut TestAppContext) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::set_active_thread(
                &workspace.downgrade(),
                AgentType::NativeAgent,
                thread,
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            assert!(matches!(
                AgentDiff::global(cx)
                    .read(cx)
                    .editor_state(&editor.downgrade()),
                EditorState::Reviewing
            ));
        });

        cx.update_app(|cx| {
            action_log.update(cx, |log, cx| log.keep_all_edits(None, cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let agent_diff = AgentDiff::global(cx);
            assert!(matches!(
                agent_diff.read(cx).editor_state(&editor.downgrade()),
                EditorState::Idle
            ));
            assert!(
                agent_diff
                    .read(cx)
                    .selected_review_source(&editor.downgrade())
                    .is_none(),
                "editor state should be cleared once there are no valid sources",
            );
            assert!(
                !agent_diff
                    .read(cx)
                    .reviewing_editors
                    .contains_key(&editor.downgrade()),
                "reviewing editor bookkeeping should be removed when no sources remain",
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_disabling_setting_clears_inline_review(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::set_active_thread(
                &workspace.downgrade(),
                AgentType::NativeAgent,
                thread,
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            assert!(matches!(
                AgentDiff::global(cx)
                    .read(cx)
                    .editor_state(&editor.downgrade()),
                EditorState::Reviewing
            ));
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
                agent_settings.single_file_review = false;
                store.override_global(agent_settings);
            });
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let agent_diff = AgentDiff::global(cx);
            assert!(matches!(
                agent_diff.read(cx).editor_state(&editor.downgrade()),
                EditorState::Idle
            ));
            assert!(
                agent_diff
                    .read(cx)
                    .selected_review_source(&editor.downgrade())
                    .is_none(),
                "disabling single file review should clear all inline review state",
            );
        });
    }

    #[gpui::test]
    async fn test_single_file_review_refreshes_source_title_after_rename(cx: &mut TestAppContext) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::set_active_thread(
                &workspace.downgrade(),
                AgentType::NativeAgent,
                thread.clone(),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let source = AgentDiff::global(cx)
                .read(cx)
                .selected_review_source(&editor.downgrade())
                .expect("editor should have a selected review source");
            assert_eq!(source.title, SharedString::from(DEFAULT_THREAD_TITLE));
        });

        cx.update_app(|cx| {
            thread
                .update(cx, |thread, cx| {
                    thread.set_title("Renamed Thread".into(), cx)
                })
                .detach_and_log_err(cx);
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let source = AgentDiff::global(cx)
                .read(cx)
                .selected_review_source(&editor.downgrade())
                .expect("editor should keep a selected review source after rename");
            assert_eq!(source.title, SharedString::from("Renamed Thread"));
        });
    }

    #[gpui::test]
    async fn test_single_file_review_removes_detached_threads_from_unified_review(
        cx: &mut TestAppContext,
    ) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread_a = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let thread_b = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let session_id_a = thread_a.read_with(cx, |thread, _| thread.session_id().clone());
        let action_log_a = thread_a.read_with(cx, |thread, _| thread.action_log().clone());
        let action_log_b = thread_b.read_with(cx, |thread, _| thread.action_log().clone());

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a), tracked_thread(&thread_b)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        let editor = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });

        cx.update_app(|cx| {
            action_log_a.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            action_log_b.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit([(Point::new(1, 1)..Point::new(1, 2), "E")], None, cx)
                    .unwrap();
            });
            action_log_a.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
            action_log_b.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            AgentDiff::sync_workspace_threads(
                &workspace.downgrade(),
                vec![tracked_thread(&thread_a)],
                Some(active_tracked_thread(&thread_a)),
                window,
                cx,
            )
        });
        cx.run_until_parked();

        cx.update_app(|cx| {
            let agent_diff = AgentDiff::global(cx);
            let selected_thread = agent_diff
                .read(cx)
                .selected_review_thread(&editor.downgrade(), cx)
                .expect("editor should resolve to the remaining thread after pruning");
            assert_eq!(selected_thread.read(cx).session_id(), &session_id_a);
            assert_eq!(
                agent_diff
                    .read(cx)
                    .reviewing_editors
                    .get(&editor.downgrade())
                    .map(|state| state.sources.len()),
                Some(1),
                "only the remaining source should stay attached to the editor",
            );
        });
    }

    #[gpui::test]
    async fn test_multibuffer_agent_diff(cx: &mut TestAppContext) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            json!({"file1": "abc\ndef\nghi\njkl\nmno\npqr\nstu\nvwx\nyz"}),
        )
        .await;
        let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
        let buffer_path = project
            .read_with(cx, |project, cx| {
                project.find_project_path("test/file1", cx)
            })
            .unwrap();

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();

        let action_log = cx.read(|cx| thread.read(cx).action_log().clone());

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let agent_diff = cx.new_window_entity(|window, cx| {
            AgentDiffPane::new(thread.clone(), workspace.downgrade(), window, cx)
        });
        let editor = agent_diff.read_with(cx, |diff, _cx| diff.editor.clone());

        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        cx.update_app(|cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer
                    .edit(
                        [
                            (Point::new(1, 1)..Point::new(1, 2), "E"),
                            (Point::new(3, 2)..Point::new(3, 3), "L"),
                            (Point::new(5, 0)..Point::new(5, 1), "P"),
                            (Point::new(7, 1)..Point::new(7, 2), "W"),
                        ],
                        None,
                        cx,
                    )
                    .unwrap()
            });
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        // When opening the assistant diff, the cursor is positioned on the first hunk.
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi\njkl\njkL\nmno\npqr\nPqr\nstu\nvwx\nvWx\nyz"
        );
        assert_eq!(
            editor
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(1, 0)..Point::new(1, 0)
        );

        // After keeping a hunk, the cursor should be positioned on the second hunk.
        agent_diff.update_in(cx, |diff, window, cx| diff.keep(&Keep, window, cx));
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndEf\nghi\njkl\njkL\nmno\npqr\nPqr\nstu\nvwx\nvWx\nyz"
        );
        assert_eq!(
            editor
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(3, 0)..Point::new(3, 0)
        );

        // Rejecting a hunk also moves the cursor to the next hunk, possibly cycling if it's at the end.
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([Point::new(10, 0)..Point::new(10, 0)])
            });
        });
        agent_diff.update_in(cx, |diff, window, cx| {
            diff.reject(&crate::Reject, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndEf\nghi\njkl\njkL\nmno\npqr\nPqr\nstu\nvwx\nyz"
        );
        assert_eq!(
            editor
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(3, 0)..Point::new(3, 0)
        );

        // Keeping a range that doesn't intersect the current selection doesn't move it.
        agent_diff.update_in(cx, |_diff, window, cx| {
            let position = editor
                .read(cx)
                .buffer()
                .read(cx)
                .read(cx)
                .anchor_before(Point::new(7, 0));
            editor.update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                keep_edits_in_ranges(
                    editor,
                    &snapshot,
                    &thread,
                    vec![position..position],
                    window,
                    cx,
                )
            });
        });
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndEf\nghi\njkl\njkL\nmno\nPqr\nstu\nvwx\nyz"
        );
        assert_eq!(
            editor
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(3, 0)..Point::new(3, 0)
        );
    }

    #[gpui::test]
    async fn test_single_file_review_diff(cx: &mut TestAppContext) {
        cx.update_app(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            prompt_store::init(cx);
            theme::init(theme::LoadThemes::JustBase, cx);
            language_model::init_settings(cx);
            workspace::register_project_item::<Editor>(cx);
        });

        cx.update_app(|cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut agent_settings = store.get::<AgentSettings>(None).clone();
                agent_settings.single_file_review = true;
                store.override_global(agent_settings);
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            json!({"file1": "abc\ndef\nghi\njkl\nmno\npqr\nstu\nvwx\nyz"}),
        )
        .await;
        fs.insert_tree(path!("/test"), json!({"file2": "abc\ndef\nghi"}))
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

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        // Add the diff toolbar to the active pane
        let diff_toolbar = cx.new_window_entity(|_, cx| AgentDiffToolbar::new(cx));

        workspace.update_in(cx, {
            let diff_toolbar = diff_toolbar.clone();

            move |workspace, window, cx| {
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.toolbar().update(cx, |toolbar, cx| {
                        toolbar.add_item(diff_toolbar, window, cx);
                    });
                })
            }
        });

        let connection = Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update_app(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), Path::new(path!("/test")), cx)
            })
            .await
            .unwrap();
        let action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());

        // Set the active thread
        cx.update(|window, cx| {
            AgentDiff::set_active_thread(
                &workspace.downgrade(),
                AgentType::NativeAgent,
                thread.clone(),
                window,
                cx,
            )
        });

        let buffer1 = project
            .update(cx, |project, cx| {
                project.open_buffer(buffer_path1.clone(), cx)
            })
            .await
            .unwrap();
        let buffer2 = project
            .update(cx, |project, cx| {
                project.open_buffer(buffer_path2.clone(), cx)
            })
            .await
            .unwrap();

        // Open an editor for buffer1
        let editor1 = cx.new_window_entity(|window, cx| {
            Editor::for_buffer(buffer1.clone(), Some(project.clone()), window, cx)
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor1.clone()), None, true, window, cx);
        });
        cx.run_until_parked();

        // Toolbar knows about the current editor, but it's hidden since there are no changes yet
        assert!(diff_toolbar.read_with(cx, |toolbar, _cx| matches!(
            toolbar.active_item,
            Some(AgentDiffToolbarItem::Editor {
                state: EditorState::Idle,
                ..
            })
        )));
        assert_eq!(
            diff_toolbar.read_with(cx, |toolbar, cx| toolbar.location(cx)),
            ToolbarItemLocation::Hidden
        );

        // Make changes
        cx.update_app(|cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer1.clone(), cx));
            buffer1.update(cx, |buffer, cx| {
                buffer
                    .edit(
                        [
                            (Point::new(1, 1)..Point::new(1, 2), "E"),
                            (Point::new(3, 2)..Point::new(3, 3), "L"),
                            (Point::new(5, 0)..Point::new(5, 1), "P"),
                            (Point::new(7, 1)..Point::new(7, 2), "W"),
                        ],
                        None,
                        cx,
                    )
                    .unwrap()
            });
            action_log.update(cx, |log, cx| log.buffer_edited(buffer1.clone(), cx));

            action_log.update(cx, |log, cx| log.buffer_read(buffer2.clone(), cx));
            buffer2.update(cx, |buffer, cx| {
                buffer
                    .edit(
                        [
                            (Point::new(0, 0)..Point::new(0, 1), "A"),
                            (Point::new(2, 1)..Point::new(2, 2), "H"),
                        ],
                        None,
                        cx,
                    )
                    .unwrap();
            });
            action_log.update(cx, |log, cx| log.buffer_edited(buffer2.clone(), cx));
        });
        cx.run_until_parked();

        // The already opened editor displays the diff and the cursor is at the first hunk
        assert_eq!(
            editor1.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndef\ndEf\nghi\njkl\njkL\nmno\npqr\nPqr\nstu\nvwx\nvWx\nyz"
        );
        assert_eq!(
            editor1
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(1, 0)..Point::new(1, 0)
        );

        // The toolbar is displayed in the right state
        assert_eq!(
            diff_toolbar.read_with(cx, |toolbar, cx| toolbar.location(cx)),
            ToolbarItemLocation::PrimaryRight
        );
        assert!(diff_toolbar.read_with(cx, |toolbar, _cx| matches!(
            toolbar.active_item,
            Some(AgentDiffToolbarItem::Editor {
                state: EditorState::Reviewing,
                ..
            })
        )));

        // The toolbar respects its setting
        override_toolbar_agent_review_setting(false, cx);
        assert_eq!(
            diff_toolbar.read_with(cx, |toolbar, cx| toolbar.location(cx)),
            ToolbarItemLocation::Hidden
        );
        override_toolbar_agent_review_setting(true, cx);
        assert_eq!(
            diff_toolbar.read_with(cx, |toolbar, cx| toolbar.location(cx)),
            ToolbarItemLocation::PrimaryRight
        );

        // After keeping a hunk, the cursor should be positioned on the second hunk.
        workspace.update(cx, |_, cx| {
            cx.dispatch_action(&Keep);
        });
        cx.run_until_parked();
        assert_eq!(
            editor1.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndEf\nghi\njkl\njkL\nmno\npqr\nPqr\nstu\nvwx\nvWx\nyz"
        );
        assert_eq!(
            editor1
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(3, 0)..Point::new(3, 0)
        );

        // Rejecting a hunk also moves the cursor to the next hunk, possibly cycling if it's at the end.
        editor1.update_in(cx, |editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([Point::new(10, 0)..Point::new(10, 0)])
            });
        });
        workspace.update(cx, |_, cx| {
            cx.dispatch_action(&Reject);
        });
        cx.run_until_parked();
        assert_eq!(
            editor1.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndEf\nghi\njkl\njkL\nmno\npqr\nPqr\nstu\nvwx\nyz"
        );
        assert_eq!(
            editor1
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(3, 0)..Point::new(3, 0)
        );

        // Keeping a range that doesn't intersect the current selection doesn't move it.
        editor1.update_in(cx, |editor, window, cx| {
            let buffer = editor.buffer().read(cx);
            let position = buffer.read(cx).anchor_before(Point::new(7, 0));
            let snapshot = buffer.snapshot(cx);
            keep_edits_in_ranges(
                editor,
                &snapshot,
                &thread,
                vec![position..position],
                window,
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(
            editor1.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\ndEf\nghi\njkl\njkL\nmno\nPqr\nstu\nvwx\nyz"
        );
        assert_eq!(
            editor1
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(3, 0)..Point::new(3, 0)
        );

        // Reviewing the last change opens the next changed buffer
        workspace
            .update_in(cx, |workspace, window, cx| {
                AgentDiff::global(cx).update(cx, |agent_diff, cx| {
                    agent_diff.review_in_active_editor(workspace, AgentDiff::keep, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap();

        cx.run_until_parked();

        let editor2 = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<Editor>(cx).unwrap()
        });

        let editor2_path = editor2
            .read_with(cx, |editor, cx| editor.project_path(cx))
            .unwrap();
        assert_eq!(editor2_path, buffer_path2);

        assert_eq!(
            editor2.read_with(cx, |editor, cx| editor.text(cx)),
            "abc\nAbc\ndef\nghi\ngHi"
        );
        assert_eq!(
            editor2
                .update(cx, |editor, cx| editor
                    .selections
                    .newest::<Point>(&editor.display_snapshot(cx)))
                .range(),
            Point::new(0, 0)..Point::new(0, 0)
        );

        // Editor 1 toolbar is hidden since all changes have been reviewed
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&editor1, true, true, window, cx)
        });

        assert!(diff_toolbar.read_with(cx, |toolbar, _cx| matches!(
            toolbar.active_item,
            Some(AgentDiffToolbarItem::Editor {
                state: EditorState::Idle,
                ..
            })
        )));
        assert_eq!(
            diff_toolbar.read_with(cx, |toolbar, cx| toolbar.location(cx)),
            ToolbarItemLocation::Hidden
        );
    }

    fn override_toolbar_agent_review_setting(active: bool, cx: &mut VisualTestContext) {
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, _cx| {
                let mut editor_settings = store.get::<EditorSettings>(None).clone();
                editor_settings.toolbar.agent_review = active;
                store.override_global(editor_settings);
            })
        });
        cx.run_until_parked();
    }
}
