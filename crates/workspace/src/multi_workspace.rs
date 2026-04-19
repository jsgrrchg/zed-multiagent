use anyhow::Result;
use feature_flags::{AgentV2FeatureFlag, FeatureFlagAppExt};
use gpui::{
    AnyElement, AnyView, App, Context, DragMoveEvent, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, ManagedView, MouseButton, PathPromptOptions, Pixels, Render, Subscription, Task,
    Tiling, WeakEntity, Window, WindowId, actions, deferred, px,
};
use project::{DirectoryLister, DisableAiSettings, Project, ProjectGroupKey};
use settings::Settings;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use ui::prelude::*;
use util::ResultExt;
use util::path_list::PathList;

pub const SIDEBAR_RESIZE_HANDLE_SIZE: Pixels = px(6.0);

use crate::{
    CloseIntent, CloseWindow, DockPosition, Event as WorkspaceEvent, Item, ModalView, Panel, Toast,
    Workspace, WorkspaceId, client_side_decorations, notifications::NotificationId,
    persistence::model::MultiWorkspaceId,
};

actions!(
    multi_workspace,
    [
        /// Creates a new workspace within the current window.
        NewWorkspaceInWindow,
        /// Switches to the next workspace within the current window.
        NextWorkspaceInWindow,
        /// Switches to the previous workspace within the current window.
        PreviousWorkspaceInWindow,
        /// Moves the active workspace to a new window.
        MoveWorkspaceToNewWindow,
        /// Moves the active project to a new window.
        MoveProjectToNewWindow,
        /// Toggles the workspace switcher sidebar.
        ToggleWorkspaceSidebar,
        /// Moves focus to or from the workspace sidebar without closing it.
        FocusWorkspaceSidebar,
    ]
);

pub enum MultiWorkspaceEvent {
    ActiveWorkspaceChanged,
    WorkspaceAdded(Entity<Workspace>),
    WorkspaceRemoved(EntityId),
    WorktreePathAdded {
        old_main_paths: PathList,
        added_path: PathBuf,
    },
    WorktreePathRemoved {
        old_main_paths: PathList,
        removed_path: PathBuf,
    },
}

pub trait Sidebar: Focusable + Render + Sized {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>);
    fn has_notifications(&self, cx: &App) -> bool;

    fn is_threads_list_view_active(&self) -> bool {
        true
    }
    /// Makes focus reset back to the search editor upon toggling the sidebar from outside
    fn prepare_for_focus(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
}

pub trait SidebarHandle: 'static + Send + Sync {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&self, width: Option<Pixels>, cx: &mut App);
    fn focus_handle(&self, cx: &App) -> FocusHandle;
    fn focus(&self, window: &mut Window, cx: &mut App);
    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App);
    fn has_notifications(&self, cx: &App) -> bool;
    fn to_any(&self) -> AnyView;
    fn entity_id(&self) -> EntityId;

    fn is_threads_list_view_active(&self, cx: &App) -> bool;
}

#[derive(Clone)]
pub struct DraggedSidebar;

impl Render for DraggedSidebar {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

impl<T: Sidebar> SidebarHandle for Entity<T> {
    fn width(&self, cx: &App) -> Pixels {
        self.read(cx).width(cx)
    }

    fn set_width(&self, width: Option<Pixels>, cx: &mut App) {
        self.update(cx, |this, cx| this.set_width(width, cx))
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        let handle = self.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.prepare_for_focus(window, cx));
    }

    fn has_notifications(&self, cx: &App) -> bool {
        self.read(cx).has_notifications(cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn entity_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.read(cx).is_threads_list_view_active()
    }
}

/// Tracks which workspace the user is currently looking at.
///
/// `Persistent` workspaces live in the `workspaces` vec and are shown in the
/// sidebar. `Transient` workspaces exist outside the vec and are discarded
/// when the user switches away.
enum ActiveWorkspace {
    /// A persistent workspace, identified by index into the `workspaces` vec.
    Persistent(usize),
    /// A workspace not in the `workspaces` vec that will be discarded on
    /// switch or promoted to persistent when the sidebar is opened.
    Transient(Entity<Workspace>),
}

impl ActiveWorkspace {
    fn persistent_index(&self) -> Option<usize> {
        match self {
            Self::Persistent(index) => Some(*index),
            Self::Transient(_) => None,
        }
    }

    fn transient_workspace(&self) -> Option<&Entity<Workspace>> {
        match self {
            Self::Transient(workspace) => Some(workspace),
            Self::Persistent(_) => None,
        }
    }

    /// Sets the active workspace to transient, returning the previous
    /// transient workspace (if any).
    fn set_transient(&mut self, workspace: Entity<Workspace>) -> Option<Entity<Workspace>> {
        match std::mem::replace(self, Self::Transient(workspace)) {
            Self::Transient(old) => Some(old),
            Self::Persistent(_) => None,
        }
    }

    /// Sets the active workspace to persistent at the given index,
    /// returning the previous transient workspace (if any).
    fn set_persistent(&mut self, index: usize) -> Option<Entity<Workspace>> {
        match std::mem::replace(self, Self::Persistent(index)) {
            Self::Transient(workspace) => Some(workspace),
            Self::Persistent(_) => None,
        }
    }
}

pub struct MultiWorkspace {
    window_id: WindowId,
    workspaces: Vec<Entity<Workspace>>,
    database_id: Option<MultiWorkspaceId>,
    active_workspace: ActiveWorkspace,
    project_group_keys: Vec<ProjectGroupKey>,
    workspace_group_keys: HashMap<EntityId, ProjectGroupKey>,
    last_active_workspace_by_group: HashMap<ProjectGroupKey, WeakEntity<Workspace>>,
    sidebar: Option<Box<dyn SidebarHandle>>,
    sidebar_open: bool,
    pending_removal_tasks: Vec<Task<()>>,
    _serialize_task: Option<Task<()>>,
    _create_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<MultiWorkspaceEvent> for MultiWorkspace {}

pub fn multi_workspace_enabled(cx: &App) -> bool {
    cx.has_flag::<AgentV2FeatureFlag>() && !DisableAiSettings::get_global(cx).disable_ai
}

impl MultiWorkspace {
    pub fn new(workspace: Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let release_subscription = cx.on_release(|this: &mut MultiWorkspace, _cx| {
            if let Some(task) = this._serialize_task.take() {
                task.detach();
            }
            if let Some(task) = this._create_task.take() {
                task.detach();
            }
            for task in std::mem::take(&mut this.pending_removal_tasks) {
                task.detach();
            }
        });
        let quit_subscription = cx.on_app_quit(Self::app_will_quit);
        let settings_subscription = cx.observe_global_in::<settings::SettingsStore>(window, {
            let mut previous_disable_ai = DisableAiSettings::get_global(cx).disable_ai;
            move |this, window, cx| {
                if DisableAiSettings::get_global(cx).disable_ai != previous_disable_ai {
                    this.collapse_to_single_workspace(window, cx);
                    previous_disable_ai = DisableAiSettings::get_global(cx).disable_ai;
                }
            }
        });
        Self::subscribe_to_workspace(&workspace, window, cx);
        let weak_self = cx.weak_entity();
        workspace.update(cx, |workspace, cx| {
            workspace.set_multi_workspace(weak_self, cx);
        });
        Self {
            window_id: window.window_handle().window_id(),
            workspaces: vec![workspace.clone()],
            database_id: None,
            active_workspace: ActiveWorkspace::Persistent(0),
            project_group_keys: vec![workspace.read(cx).project_group_key(cx)],
            workspace_group_keys: HashMap::from([(
                workspace.entity_id(),
                workspace.read(cx).project_group_key(cx),
            )]),
            last_active_workspace_by_group: HashMap::from([(
                workspace.read(cx).project_group_key(cx),
                workspace.downgrade(),
            )]),
            sidebar: None,
            sidebar_open: false,
            pending_removal_tasks: Vec::new(),
            _serialize_task: None,
            _create_task: None,
            _subscriptions: vec![
                release_subscription,
                quit_subscription,
                settings_subscription,
            ],
        }
    }

    pub fn register_sidebar<T: Sidebar>(&mut self, sidebar: Entity<T>, cx: &mut Context<Self>) {
        self._subscriptions
            .push(cx.observe(&sidebar, |_this, _, cx| {
                cx.notify();
            }));
        self.sidebar = Some(Box::new(sidebar));
        self.sidebar_open =
            crate::workspace_sidebar_state::workspace_sidebar_state(self.window_id, cx).is_open;
        self.sync_all_sidebar_focus_handles(cx);
    }

    pub fn sidebar_open(&self) -> bool {
        self.sidebar_open
    }

    pub fn sidebar_has_notifications(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.has_notifications(cx))
    }

    pub fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.is_threads_list_view_active(cx))
    }

    pub fn multi_workspace_enabled(&self, cx: &App) -> bool {
        cx.has_flag::<AgentV2FeatureFlag>() && !DisableAiSettings::get_global(cx).disable_ai
    }

    pub fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) {
            return;
        }

        if self.sidebar_open() {
            self.close_sidebar(window, cx);
        } else {
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn set_sidebar_open_state(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sidebar_open == open {
            return;
        }

        self.sidebar_open = open;
        crate::workspace_sidebar_state::set_workspace_sidebar_open(self.window_id, open, cx);
        self.sync_all_sidebar_focus_handles(cx);

        if !open {
            self.collapse_to_active_workspace(cx);
        }

        self.serialize(cx);
        cx.notify();
    }

    pub fn focus_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) {
            return;
        }

        if self.sidebar_open() {
            let sidebar_is_focused = self
                .sidebar
                .as_ref()
                .is_some_and(|s| s.focus_handle(cx).contains_focused(window, cx));

            if sidebar_is_focused {
                let pane = self.workspace().read(cx).active_pane().clone();
                let pane_focus = pane.read(cx).focus_handle(cx);
                window.focus(&pane_focus, cx);
            } else if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        } else {
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn open_sidebar(&mut self, cx: &mut Context<Self>) {
        self.set_sidebar_open_state(true, cx);
    }

    pub fn close_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_sidebar_open_state(false, cx);
        let pane = self.workspace().read(cx).active_pane().clone();
        let pane_focus = pane.read(cx).focus_handle(cx);
        window.focus(&pane_focus, cx);
    }

    pub fn close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let workspaces = this.update(cx, |multi_workspace, _cx| {
                multi_workspace.workspaces().to_vec()
            })?;

            for workspace in workspaces {
                let should_continue = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_close(CloseIntent::CloseWindow, window, cx)
                    })?
                    .await?;
                if !should_continue {
                    return anyhow::Ok(());
                }
            }

            cx.update(|window, _cx| {
                window.remove_window();
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn subscribe_to_workspace(
        workspace: &Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        cx.subscribe_in(&project, window, {
            let workspace = workspace.downgrade();
            move |this, _project, event, _window, cx| match event {
                project::Event::WorktreeAdded(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreeUpdatedRootRepoCommonDir(_) => {
                    if let Some(workspace) = workspace.upgrade() {
                        this.handle_workspace_key_change(&workspace, cx);
                    }
                }
                _ => {}
            }
        })
        .detach();

        cx.subscribe_in(workspace, window, |this, workspace, event, window, cx| {
            if let WorkspaceEvent::Activate = event {
                this.activate(workspace.clone(), window, cx);
            }
        })
        .detach();
    }

    pub fn add_project_group_key(&mut self, project_group_key: ProjectGroupKey) {
        if project_group_key.path_list().paths().is_empty() {
            return;
        }
        if self.project_group_keys.contains(&project_group_key) {
            return;
        }
        self.project_group_keys.push(project_group_key);
    }

    pub(crate) fn set_workspace_group_key(
        &mut self,
        workspace: &Entity<Workspace>,
        project_group_key: ProjectGroupKey,
    ) {
        self.workspace_group_keys
            .insert(workspace.entity_id(), project_group_key.clone());
        self.add_project_group_key(project_group_key);
    }

    pub fn project_group_key_for_workspace(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> ProjectGroupKey {
        self.workspace_group_keys
            .get(&workspace.entity_id())
            .cloned()
            .unwrap_or_else(|| workspace.read(cx).project_group_key(cx))
    }

    fn remove_stale_project_group_keys(&mut self, cx: &App) {
        let workspace_keys: HashSet<ProjectGroupKey> =
            self.workspace_group_keys.values().cloned().collect();
        self.project_group_keys
            .retain(|key| workspace_keys.contains(key));
        self.last_active_workspace_by_group
            .retain(|key, workspace| {
                workspace_keys.contains(key)
                    && workspace.upgrade().is_some_and(|workspace| {
                        self.project_group_key_for_workspace(&workspace, cx) == *key
                    })
            });
    }

    fn record_last_active_workspace_for_group(&mut self, workspace: &Entity<Workspace>, cx: &App) {
        let key = self.project_group_key_for_workspace(workspace, cx);
        self.last_active_workspace_by_group
            .insert(key, workspace.downgrade());
    }

    fn handle_workspace_key_change(
        &mut self,
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let workspace_id = workspace.entity_id();
        let old_key = self.project_group_key_for_workspace(workspace, cx);
        let new_key = workspace.read(cx).project_group_key(cx);

        if new_key.path_list().paths().is_empty() || old_key == new_key {
            return;
        }

        self.set_workspace_group_key(workspace, new_key.clone());

        let active_workspace = self.workspace().clone();
        let changed_root_paths = workspace.read(cx).root_paths(cx);
        let old_paths = old_key.path_list().paths();
        let new_paths = new_key.path_list().paths();

        let duplicate_workspaces: Vec<Entity<Workspace>> = self
            .workspaces
            .iter()
            .filter(|ws| {
                ws.entity_id() != workspace_id
                    && self.project_group_key_for_workspace(ws, cx) == new_key
                    && ws.read(cx).root_paths(cx) == changed_root_paths
            })
            .cloned()
            .collect();

        if duplicate_workspaces.contains(&active_workspace) {
            self.detach_workspace(workspace, cx);
            self.workspaces.retain(|w| w != workspace);
        } else {
            for duplicate in &duplicate_workspaces {
                self.detach_workspace(duplicate, cx);
                self.workspaces.retain(|w| w != duplicate);
            }
        }

        let group_workspaces: Vec<Entity<Workspace>> = self
            .workspaces
            .iter()
            .filter(|ws| {
                ws.entity_id() != workspace_id
                    && self.project_group_key_for_workspace(ws, cx) == old_key
            })
            .cloned()
            .collect();

        for group_workspace in &group_workspaces {
            self.set_workspace_group_key(group_workspace, new_key.clone());

            let project = group_workspace.read(cx).project().clone();

            for added_path in new_paths.iter().filter(|p| !old_paths.contains(p)) {
                project
                    .update(cx, |project, cx| {
                        project.find_or_create_worktree(added_path, true, cx)
                    })
                    .detach_and_log_err(cx);
            }

            for removed_path in old_paths.iter().filter(|p| !new_paths.contains(p)) {
                project.update(cx, |project, cx| {
                    project.remove_worktree_for_main_worktree_path(removed_path, cx);
                });
            }
        }

        let target = if self.workspaces.contains(&active_workspace) {
            &active_workspace
        } else {
            workspace
        };
        if let Some(new_index) = self.workspaces.iter().position(|ws| ws == target) {
            self.active_workspace = ActiveWorkspace::Persistent(new_index);
        }

        self.remove_stale_project_group_keys(cx);

        let old_main_paths = old_key.path_list().clone();
        for added_path in new_paths.iter().filter(|p| !old_paths.contains(p)) {
            cx.emit(MultiWorkspaceEvent::WorktreePathAdded {
                old_main_paths: old_main_paths.clone(),
                added_path: added_path.clone(),
            });
        }
        for removed_path in old_paths.iter().filter(|p| !new_paths.contains(p)) {
            cx.emit(MultiWorkspaceEvent::WorktreePathRemoved {
                old_main_paths: old_main_paths.clone(),
                removed_path: removed_path.clone(),
            });
        }

        self.serialize(cx);
        cx.notify();
    }

    pub fn restore_project_group_keys(&mut self, keys: Vec<ProjectGroupKey>) {
        let mut restored = keys;
        for existing_key in &self.project_group_keys {
            if !restored.contains(existing_key) {
                restored.push(existing_key.clone());
            }
        }
        self.project_group_keys = restored;
    }

    pub fn project_group_keys(&self) -> impl Iterator<Item = &ProjectGroupKey> {
        self.project_group_keys.iter()
    }

    /// Returns the project groups, ordered by most recently added.
    pub fn project_groups(
        &self,
        cx: &App,
    ) -> impl Iterator<Item = (ProjectGroupKey, Vec<Entity<Workspace>>)> {
        let mut groups = self
            .project_group_keys
            .iter()
            .rev()
            .map(|key| (key.clone(), Vec::new()))
            .collect::<Vec<_>>();
        for workspace in &self.workspaces {
            let key = self.project_group_key_for_workspace(workspace, cx);
            if let Some((_, workspaces)) = groups.iter_mut().find(|(k, _)| k == &key) {
                workspaces.push(workspace.clone());
            }
        }
        groups.into_iter()
    }

    pub fn last_active_workspace_for_group(
        &self,
        key: &ProjectGroupKey,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        let workspace = self.last_active_workspace_by_group.get(key)?.upgrade()?;
        (self.project_group_key_for_workspace(&workspace, cx) == *key).then_some(workspace)
    }

    pub fn workspaces_for_project_group(
        &self,
        project_group_key: &ProjectGroupKey,
        cx: &App,
    ) -> impl Iterator<Item = &Entity<Workspace>> {
        self.workspaces
            .iter()
            .filter(move |ws| self.project_group_key_for_workspace(ws, cx) == *project_group_key)
    }

    pub fn remove_folder_from_project_group(
        &mut self,
        project_group_key: &ProjectGroupKey,
        path: &Path,
        cx: &mut Context<Self>,
    ) {
        let new_path_list = project_group_key.path_list().without_path(path);
        if new_path_list.is_empty() {
            return;
        }

        let new_key = ProjectGroupKey::new(project_group_key.host(), new_path_list);

        let workspaces: Vec<_> = self
            .workspaces_for_project_group(project_group_key, cx)
            .cloned()
            .collect();

        self.add_project_group_key(new_key);

        for workspace in workspaces {
            let project = workspace.read(cx).project().clone();
            project.update(cx, |project, cx| {
                project.remove_worktree_for_main_worktree_path(path, cx);
            });
        }

        self.serialize(cx);
        cx.notify();
    }

    pub fn prompt_to_add_folders_to_project_group(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.workspace().update(cx, |workspace, cx| {
            workspace.prompt_for_open_path(
                PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: true,
                    prompt: None,
                },
                DirectoryLister::Project(workspace.project().clone()),
                window,
                cx,
            )
        });

        let key = key.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Some(new_paths) = paths.await.ok().flatten() {
                if !new_paths.is_empty() {
                    this.update(cx, |multi_workspace, cx| {
                        multi_workspace.add_folders_to_project_group(&key, new_paths, cx);
                    })?;
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn add_folders_to_project_group(
        &mut self,
        project_group_key: &ProjectGroupKey,
        new_paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let mut all_paths: Vec<PathBuf> = project_group_key.path_list().paths().to_vec();
        all_paths.extend(new_paths.iter().cloned());
        let new_path_list = PathList::new(&all_paths);
        let new_key = ProjectGroupKey::new(project_group_key.host(), new_path_list);

        let workspaces: Vec<_> = self
            .workspaces_for_project_group(project_group_key, cx)
            .cloned()
            .collect();

        self.add_project_group_key(new_key);

        for workspace in workspaces {
            let project = workspace.read(cx).project().clone();
            for path in &new_paths {
                project
                    .update(cx, |project, cx| {
                        project.find_or_create_worktree(path, true, cx)
                    })
                    .detach_and_log_err(cx);
            }
        }

        self.serialize(cx);
        cx.notify();
    }

    pub fn remove_project_group(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.project_group_keys.retain(|k| k != key);
        self.last_active_workspace_by_group.remove(key);

        let workspaces: Vec<_> = self
            .workspaces_for_project_group(key, cx)
            .cloned()
            .collect();
        for workspace in workspaces {
            self.remove(&workspace, window, cx);
        }

        self.serialize(cx);
        cx.notify();
    }

    /// Finds an existing workspace in this multi-workspace whose paths match,
    /// or creates a new one (deserializing its saved state from the database).
    /// Never searches other windows or matches workspaces with a superset of
    /// the requested paths.
    pub fn find_or_create_local_workspace(
        &mut self,
        path_list: PathList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        if let Some(workspace) = self
            .workspaces
            .iter()
            .find(|ws| PathList::new(&ws.read(cx).root_paths(cx)) == path_list)
            .cloned()
        {
            self.activate(workspace.clone(), window, cx);
            return Task::ready(Ok(workspace));
        }

        if let Some(transient) = self.active_workspace.transient_workspace() {
            if transient.read(cx).project_group_key(cx).path_list() == &path_list {
                return Task::ready(Ok(transient.clone()));
            }
        }

        let paths = path_list.paths().to_vec();
        let app_state = self.workspace().read(cx).app_state().clone();
        let requesting_window = window.window_handle().downcast::<MultiWorkspace>();

        cx.spawn(async move |_this, cx| {
            let result = cx
                .update(|cx| {
                    Workspace::new_local(paths, app_state, requesting_window, None, None, true, cx)
                })
                .await?;
            Ok(result.workspace)
        })
    }

    pub fn workspace(&self) -> &Entity<Workspace> {
        match &self.active_workspace {
            ActiveWorkspace::Persistent(index) => &self.workspaces[*index],
            ActiveWorkspace::Transient(workspace) => workspace,
        }
    }

    pub fn workspaces(&self) -> &[Entity<Workspace>] {
        &self.workspaces
    }

    pub fn active_workspace_index(&self) -> usize {
        self.active_workspace.persistent_index().unwrap_or(0)
    }

    fn set_single_workspace(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = workspace.read(cx).project_group_key(cx);
        let already_present = self
            .workspaces
            .iter()
            .any(|existing| *existing == workspace);
        let previous = std::mem::replace(&mut self.workspaces, vec![workspace.clone()]);

        if !already_present {
            Self::subscribe_to_workspace(&workspace, window, cx);
            let weak_self = cx.weak_entity();
            workspace.update(cx, |workspace, cx| {
                workspace.set_multi_workspace(weak_self, cx);
            });
            cx.emit(MultiWorkspaceEvent::WorkspaceAdded(workspace.clone()));
        }

        self.set_workspace_group_key(&workspace, key);
        self.active_workspace = ActiveWorkspace::Persistent(0);
        self.sync_all_sidebar_focus_handles(cx);

        for previous_workspace in previous {
            if previous_workspace != workspace {
                self.detach_workspace(&previous_workspace, cx);
            }
        }

        self.remove_stale_project_group_keys(cx);

        cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged);
        cx.notify();
    }

    /// Ensures the workspace is in the multiworkspace and makes it the active one.
    pub fn activate(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Re-activating the current workspace is a no-op.
        if self.workspace() == &workspace {
            self.focus_active_workspace(window, cx);
            return;
        }

        if !self.multi_workspace_enabled(cx) || !self.sidebar_open {
            self.set_single_workspace(workspace, window, cx);
            self.record_last_active_workspace_for_group(self.workspace(), cx);
            self.serialize(cx);
            self.focus_active_workspace(window, cx);
            return;
        }

        let index = self.insert_workspace(workspace, window, cx);
        let changed = self.active_workspace.persistent_index() != Some(index);
        self.active_workspace = ActiveWorkspace::Persistent(index);
        self.record_last_active_workspace_for_group(self.workspace(), cx);
        if changed {
            cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged);
            self.serialize(cx);
        }
        self.focus_active_workspace(window, cx);
        cx.notify();
    }

    /// Collapses to a single transient workspace, discarding all persistent
    /// workspaces. Used when multi-workspace is disabled (e.g. disable_ai).
    fn collapse_to_single_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_open {
            self.close_sidebar(window, cx);
        }
    }

    fn collapse_to_active_workspace(&mut self, cx: &mut Context<Self>) {
        if self.workspaces.len() <= 1 {
            self.active_workspace = ActiveWorkspace::Persistent(0);
            return;
        }

        let active = self.workspace().clone();
        let previous = std::mem::replace(&mut self.workspaces, vec![active.clone()]);
        self.active_workspace = ActiveWorkspace::Persistent(0);
        self.sync_all_sidebar_focus_handles(cx);

        for workspace in previous {
            if workspace != active {
                self.detach_workspace(&workspace, cx);
            }
        }

        self.remove_stale_project_group_keys(cx);

        cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged);
        cx.notify();
    }

    /// Inserts a workspace into the list if not already present. Returns the
    /// index of the workspace (existing or newly inserted). Does not change
    /// the active workspace index.
    fn insert_workspace(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(index) = self.workspaces.iter().position(|w| *w == workspace) {
            index
        } else {
            let project_group_key = workspace.read(cx).project_group_key(cx);

            Self::subscribe_to_workspace(&workspace, window, cx);
            self.sync_sidebar_to_workspace(&workspace, cx);
            let weak_self = cx.weak_entity();
            workspace.update(cx, |workspace, cx| {
                workspace.set_multi_workspace(weak_self, cx);
            });

            self.set_workspace_group_key(&workspace, project_group_key);
            self.workspaces.push(workspace.clone());
            cx.emit(MultiWorkspaceEvent::WorkspaceAdded(workspace));
            cx.notify();
            self.workspaces.len() - 1
        }
    }

    /// Clears session state and DB binding for a workspace that is being
    /// removed or replaced. The DB row is preserved so the workspace still
    /// appears in the recent-projects list.
    fn detach_workspace(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        self.workspace_group_keys.remove(&workspace.entity_id());
        cx.emit(MultiWorkspaceEvent::WorkspaceRemoved(workspace.entity_id()));

        workspace.update(cx, |workspace, _cx| {
            workspace.session_id.take();
            workspace._schedule_serialize_workspace.take();
            workspace._serialize_workspace_task.take();
        });

        if let Some(workspace_id) = workspace.read(cx).database_id() {
            let db = crate::persistence::WorkspaceDb::global(cx);
            self.pending_removal_tasks.retain(|task| !task.is_ready());
            self.pending_removal_tasks
                .push(cx.background_spawn(async move {
                    db.set_session_binding(workspace_id, None, None)
                        .await
                        .log_err();
                }));
        }
    }

    fn sync_sidebar_to_workspace(&self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        let sidebar_focus_handle = if self.sidebar_open() {
            self.sidebar.as_ref().map(|s| s.focus_handle(cx))
        } else {
            None
        };
        workspace.update(cx, |workspace, _| {
            workspace.set_sidebar_focus_handle(sidebar_focus_handle.clone());
        });
    }

    fn sync_all_sidebar_focus_handles(&self, cx: &mut Context<Self>) {
        for workspace in &self.workspaces {
            self.sync_sidebar_to_workspace(workspace, cx);
        }
    }

    pub(crate) fn serialize(&mut self, cx: &mut App) {
        let window_id = self.window_id;
        let state = MultiWorkspaceState {
            active_workspace_id: self.workspace().read(cx).database_id(),
            sidebar_open: self.sidebar_open,
            project_group_keys: self
                .project_group_keys
                .iter()
                .cloned()
                .map(Into::into)
                .collect(),
        };
        self._serialize_task = Some(cx.background_spawn(async move {
            crate::persistence::write_multi_workspace_state(window_id, state).await;
        }));
    }

    /// Returns the in-flight serialization task (if any) so the caller can
    /// await it. Used by the quit handler to ensure pending DB writes
    /// complete before the process exits.
    pub fn flush_serialization(&mut self) -> Task<()> {
        self._serialize_task.take().unwrap_or(Task::ready(()))
    }

    fn app_will_quit(&mut self, _cx: &mut Context<Self>) -> impl Future<Output = ()> + use<> {
        let mut tasks: Vec<Task<()>> = Vec::new();
        if let Some(task) = self._serialize_task.take() {
            tasks.push(task);
        }
        tasks.extend(std::mem::take(&mut self.pending_removal_tasks));

        async move {
            futures::future::join_all(tasks).await;
        }
    }

    pub fn focus_active_workspace(&self, window: &mut Window, cx: &mut App) {
        // If a dock panel is zoomed, focus it instead of the center pane.
        // Otherwise, focusing the center pane triggers dismiss_zoomed_items_to_reveal
        // which closes the zoomed dock.
        let focus_handle = {
            let workspace = self.workspace().read(cx);
            let mut target = None;
            for dock in workspace.all_docks() {
                let dock = dock.read(cx);
                if dock.is_open() {
                    if let Some(panel) = dock.active_panel() {
                        if panel.is_zoomed(window, cx) {
                            target = Some(panel.panel_focus_handle(cx));
                            break;
                        }
                    }
                }
            }
            target.unwrap_or_else(|| {
                let pane = workspace.active_pane().clone();
                pane.read(cx).focus_handle(cx)
            })
        };
        window.focus(&focus_handle, cx);
    }

    pub fn panel<T: Panel>(&self, cx: &App) -> Option<Entity<T>> {
        self.workspace().read(cx).panel::<T>(cx)
    }

    pub fn active_modal<V: ManagedView + 'static>(&self, cx: &App) -> Option<Entity<V>> {
        self.workspace().read(cx).active_modal::<V>(cx)
    }

    pub fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.add_panel(panel, window, cx);
        });
    }

    pub fn focus_panel<T: Panel>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<T>> {
        self.workspace()
            .update(cx, |workspace, cx| workspace.focus_panel::<T>(window, cx))
    }

    // used in a test
    pub fn toggle_modal<V: ModalView, B>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: B,
    ) where
        B: FnOnce(&mut Window, &mut gpui::Context<V>) -> V,
    {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, build);
        });
    }

    pub fn toggle_dock(
        &mut self,
        dock_side: DockPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_dock(dock_side, window, cx);
        });
    }

    pub fn active_item_as<I: 'static>(&self, cx: &App) -> Option<Entity<I>> {
        self.workspace().read(cx).active_item_as::<I>(cx)
    }

    pub fn items_of_type<'a, T: Item>(
        &'a self,
        cx: &'a App,
    ) -> impl 'a + Iterator<Item = Entity<T>> {
        self.workspace().read(cx).items_of_type::<T>(cx)
    }

    pub fn database_id(&self) -> Option<MultiWorkspaceId> {
        self.database_id
    }

    pub fn set_database_id(&mut self, id: Option<MultiWorkspaceId>) {
        self.database_id = id;
    }

    pub fn activate_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        debug_assert!(
            index < self.workspaces.len(),
            "workspace index out of bounds"
        );
        let workspace = self.workspaces[index].clone();
        self.activate(workspace, window, cx);
    }

    pub fn activate_next_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspaces.len() > 1 {
            let next_index = (self.active_workspace_index() + 1) % self.workspaces.len();
            self.activate_index(next_index, window, cx);
        }
    }

    pub fn activate_previous_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspaces.len() > 1 {
            let prev_index = if self.active_workspace_index() == 0 {
                self.workspaces.len() - 1
            } else {
                self.active_workspace_index() - 1
            };
            self.activate_index(prev_index, window, cx);
        }
    }

    pub fn take_pending_removal_tasks(&mut self) -> Vec<Task<()>> {
        let mut tasks: Vec<Task<()>> = std::mem::take(&mut self.pending_removal_tasks)
            .into_iter()
            .filter(|task| !task.is_ready())
            .collect();
        if let Some(task) = self._create_task.take() {
            if !task.is_ready() {
                tasks.push(task);
            }
        }
        tasks
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_random_database_id(&mut self, cx: &mut Context<Self>) {
        self.workspace().update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
        Self::new(workspace, window, cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_add_workspace(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Workspace> {
        let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
        self.activate(workspace.clone(), window, cx);
        workspace
    }

    pub fn create_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !multi_workspace_enabled(cx) {
            return;
        }
        let app_state = self.workspace().read(cx).app_state().clone();
        let project = Project::local(
            app_state.client.clone(),
            app_state.node_runtime.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags::default(),
            cx,
        );
        let new_workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
        self.activate(new_workspace.clone(), window, cx);

        let weak_workspace = new_workspace.downgrade();
        self._create_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = crate::persistence::DB.next_id().await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(workspace_id) => {
                    if let Some(workspace) = weak_workspace.upgrade() {
                        let session_id = workspace.read(cx).session_id();
                        let window_id = window.window_handle().window_id().as_u64();
                        workspace.update(cx, |workspace, _cx| {
                            workspace.set_database_id(workspace_id);
                        });
                        cx.background_spawn(async move {
                            crate::persistence::DB
                                .set_session_binding(workspace_id, session_id, Some(window_id))
                                .await
                                .log_err();
                        })
                        .detach();
                    } else {
                        cx.background_spawn(async move {
                            crate::persistence::DB
                                .delete_workspace_by_id(workspace_id)
                                .await
                                .log_err();
                        })
                        .detach();
                    }
                    this.serialize(cx);
                }
                Err(error) => {
                    log::error!("Failed to create workspace: {error:#}");
                    if let Some(index) = weak_workspace.upgrade().and_then(|workspace| {
                        this.workspaces.iter().position(|ws| *ws == workspace)
                    }) {
                        this.remove_workspace(index, window, cx);
                    }
                    this.workspace().update(cx, |workspace, cx| {
                        let id = NotificationId::unique::<MultiWorkspace>();
                        workspace.show_toast(
                            Toast::new(id, format!("Failed to create workspace: {error}")),
                            cx,
                        );
                    });
                }
            })
            .log_err();
        }));
    }

    fn take_workspace(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        delete_from_persistence: bool,
    ) -> Option<Entity<Workspace>> {
        let workspace = self.workspaces.get(index)?.clone();
        let old_key = self.project_group_key_for_workspace(&workspace, cx);

        let removed_workspace = if self.workspaces.len() <= 1 {
            let has_worktrees = workspace.read(cx).visible_worktrees(cx).next().is_some();
            if !has_worktrees {
                return None;
            }

            let old_workspace = workspace.clone();
            let app_state = old_workspace.read(cx).app_state().clone();

            let project = Project::local(
                app_state.client.clone(),
                app_state.node_runtime.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            );

            let new_workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));

            self.workspaces[0] = new_workspace.clone();
            self.active_workspace = ActiveWorkspace::Persistent(0);

            Self::subscribe_to_workspace(&new_workspace, window, cx);
            self.sync_sidebar_to_workspace(&new_workspace, cx);

            let weak_self = cx.weak_entity();
            new_workspace.update(cx, |workspace, cx| {
                workspace.set_multi_workspace(weak_self, cx);
            });
            self.set_workspace_group_key(
                &new_workspace,
                new_workspace.read(cx).project_group_key(cx),
            );

            self.detach_workspace(&old_workspace, cx);
            cx.emit(MultiWorkspaceEvent::WorkspaceAdded(new_workspace));
            cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged);

            old_workspace
        } else {
            let removed_workspace = self.workspaces.remove(index);

            if let Some(active_index) = self.active_workspace.persistent_index() {
                if active_index >= self.workspaces.len() {
                    self.active_workspace = ActiveWorkspace::Persistent(self.workspaces.len() - 1);
                } else if active_index > index {
                    self.active_workspace = ActiveWorkspace::Persistent(active_index - 1);
                }
            }

            self.detach_workspace(&removed_workspace, cx);
            cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged);

            removed_workspace
        };

        if delete_from_persistence
            && let Some(workspace_id) = removed_workspace.read(cx).database_id()
        {
            self.pending_removal_tasks.retain(|task| !task.is_ready());
            self.pending_removal_tasks
                .push(cx.background_spawn(async move {
                    crate::persistence::DB
                        .delete_workspace_by_id(workspace_id)
                        .await
                        .log_err();
                }));
        }

        if !self
            .workspace_group_keys
            .values()
            .any(|key| *key == old_key)
        {
            self.project_group_keys.retain(|k| k != &old_key);
        }

        self.serialize(cx);
        self.focus_active_workspace(window, cx);
        cx.notify();

        Some(removed_workspace)
    }

    pub fn remove(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.workspaces.iter().position(|w| w == workspace) else {
            return false;
        };
        self.remove_workspace(index, window, cx);
        true
    }

    pub fn remove_workspace(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.take_workspace(index, window, cx, true);
    }

    pub fn move_workspace_to_new_window(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.take_workspace(index, window, cx, false) else {
            return;
        };

        let app_state = workspace.read(cx).app_state().clone();

        cx.defer(move |cx| {
            let options = (app_state.build_window_options)(None, cx);
            let Ok(window_handle) = cx.open_window(options, |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.finish_window_transfer(window, cx);
                });
                cx.new(|cx| MultiWorkspace::new(workspace.clone(), window, cx))
            }) else {
                return;
            };

            let _ = window_handle.update(cx, |_, window, _| {
                window.activate_window();
            });
        });
    }

    pub fn move_project_group_to_new_window(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspaces: Vec<_> = self
            .workspaces_for_project_group(key, cx)
            .cloned()
            .collect();
        if workspaces.is_empty() {
            return;
        }

        self.project_group_keys.retain(|k| k != key);
        self.last_active_workspace_by_group.remove(key);

        let mut removed = Vec::new();
        for workspace in &workspaces {
            if let Some(index) = self.workspaces.iter().position(|w| w == workspace)
                && let Some(removed_workspace) = self.take_workspace(index, window, cx, false)
            {
                removed.push(removed_workspace);
            }
        }

        if removed.is_empty() {
            return;
        }

        let app_state = removed[0].read(cx).app_state().clone();

        cx.defer(move |cx| {
            let options = (app_state.build_window_options)(None, cx);
            let first = removed[0].clone();
            let rest = removed[1..].to_vec();

            let Ok(new_window) = cx.open_window(options, |window, cx| {
                first.update(cx, |workspace, cx| {
                    workspace.finish_window_transfer(window, cx);
                });
                cx.new(|cx| MultiWorkspace::new(first.clone(), window, cx))
            }) else {
                return;
            };

            new_window
                .update(cx, |mw, window, cx| {
                    for workspace in rest {
                        workspace.update(cx, |workspace, cx| {
                            workspace.finish_window_transfer(window, cx);
                        });
                        let index = mw.insert_workspace(workspace.clone(), window, cx);
                        mw.active_workspace = ActiveWorkspace::Persistent(index);
                    }
                    window.activate_window();
                })
                .log_err();
        });
    }

    /// Serialize, close, then reopen the project in a new window.
    /// This avoids leaving pending tasks attached to the old window.
    pub fn open_project_group_in_new_window(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let paths: Vec<PathBuf> = key.path_list().ordered_paths().cloned().collect();
        if paths.is_empty() {
            return Task::ready(Ok(()));
        }

        let app_state = self.workspace().read(cx).app_state().clone();

        let workspaces: Vec<_> = self
            .workspaces_for_project_group(key, cx)
            .cloned()
            .collect();
        let mut serialization_tasks = Vec::new();
        for workspace in &workspaces {
            serialization_tasks.push(workspace.update(cx, |workspace, inner_cx| {
                workspace.flush_serialization(window, inner_cx)
            }));
        }

        self.remove_project_group(key, window, cx);
        let multi_workspace_serialization = self.flush_serialization();

        cx.spawn(async move |_this, cx| {
            futures::future::join_all(serialization_tasks).await;
            multi_workspace_serialization.await;

            cx.update(|cx| Workspace::new_local(paths, app_state, None, None, None, true, cx))
                .await?;

            Ok(())
        })
    }

    fn move_active_workspace_to_new_window(
        &mut self,
        _: &MoveWorkspaceToNewWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_workspace_to_new_window(self.active_workspace_index(), window, cx);
    }

    fn open_active_project_in_new_window(
        &mut self,
        _: &MoveProjectToNewWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.workspace().read(cx).project_group_key(cx);
        self.open_project_group_in_new_window(&key, window, cx)
            .detach_and_log_err(cx);
    }

    pub fn open_project(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        let workspace = self.workspace().clone();

        if multi_workspace_enabled(cx) {
            workspace.update(cx, |workspace, cx| {
                workspace.open_workspace_for_paths(true, paths, window, cx)
            })
        } else {
            cx.spawn_in(window, async move |_this, cx| {
                let should_continue = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_close(crate::CloseIntent::ReplaceWindow, window, cx)
                    })?
                    .await?;
                if should_continue {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.open_workspace_for_paths(true, paths, window, cx)
                        })?
                        .await
                } else {
                    Ok(workspace)
                }
            })
        }
    }
}

impl Render for MultiWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let multi_workspace_enabled = self.multi_workspace_enabled(cx);

        let sidebar: Option<AnyElement> = if multi_workspace_enabled && self.sidebar_open() {
            self.sidebar.as_ref().map(|sidebar_handle| {
                let weak = cx.weak_entity();

                let sidebar_width = sidebar_handle.width(cx);
                let resize_handle = deferred(
                    div()
                        .id("sidebar-resize-handle")
                        .absolute()
                        .right(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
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
                                weak.update(cx, |this, cx| {
                                    if let Some(sidebar) = this.sidebar.as_mut() {
                                        sidebar.set_width(None, cx);
                                    }
                                    this.serialize(cx);
                                })
                                .ok();
                                cx.stop_propagation();
                            } else {
                                weak.update(cx, |this, cx| {
                                    this.serialize(cx);
                                })
                                .ok();
                            }
                        })
                        .occlude(),
                );

                div()
                    .id("sidebar-container")
                    .relative()
                    .h_full()
                    .w(sidebar_width)
                    .flex_shrink_0()
                    .child(sidebar_handle.to_any())
                    .child(resize_handle)
                    .into_any_element()
            })
        } else {
            None
        };

        let ui_font = theme::setup_ui_font(window, cx);
        let text_color = cx.theme().colors().text;

        let workspace = self.workspace().clone();
        let workspace_key_context = workspace.update(cx, |workspace, cx| workspace.key_context(cx));
        let root = workspace.update(cx, |workspace, cx| workspace.actions(h_flex(), window, cx));

        client_side_decorations(
            root.key_context(workspace_key_context)
                .relative()
                .size_full()
                .font(ui_font)
                .text_color(text_color)
                .on_action(cx.listener(Self::close_window))
                .on_action(
                    cx.listener(|this: &mut Self, _: &NewWorkspaceInWindow, window, cx| {
                        this.create_workspace(window, cx);
                    }),
                )
                .when(self.multi_workspace_enabled(cx), |this| {
                    this.on_action(cx.listener(
                        |this: &mut Self, _: &ToggleWorkspaceSidebar, window, cx| {
                            this.toggle_sidebar(window, cx);
                        },
                    ))
                    .on_action(cx.listener(
                        |this: &mut Self, _: &FocusWorkspaceSidebar, window, cx| {
                            this.focus_sidebar(window, cx);
                        },
                    ))
                    .on_action(cx.listener(Self::move_active_workspace_to_new_window))
                    .when(self.project_group_keys().count() >= 2, |this| {
                        this.on_action(cx.listener(Self::open_active_project_in_new_window))
                    })
                })
                .when(
                    self.sidebar_open() && self.multi_workspace_enabled(cx),
                    |this| {
                        this.on_drag_move(cx.listener(
                            move |this: &mut Self,
                                  e: &DragMoveEvent<DraggedSidebar>,
                                  window,
                                  cx| {
                                if let Some(sidebar) = &this.sidebar {
                                    let new_width = e.event.position.x;
                                    sidebar.set_width(Some(new_width), cx);
                                }
                            },
                        ))
                    },
                )
                .on_action(
                    cx.listener(|this: &mut Self, _: &NextWorkspaceInWindow, window, cx| {
                        this.activate_next_workspace(window, cx);
                    }),
                )
                .on_action(cx.listener(
                    |this: &mut Self, _: &PreviousWorkspaceInWindow, window, cx| {
                        this.activate_previous_workspace(window, cx);
                    },
                ))
                .children(sidebar)
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .size_full()
                        .overflow_hidden()
                        .child(self.workspace().clone()),
                )
                .child(self.workspace().read(cx).modal_layer.clone()),
            window,
            cx,
            Tiling {
                left: multi_workspace_enabled && self.sidebar_open(),
                ..Tiling::default()
            },
        )
    }
}
