use collections::HashMap;
use gpui::{AnyWeakEntity, App, AppContext, Context, Entity, Global, Window, WindowId};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WorkspaceSidebarState {
    pub is_open: bool,
}

pub struct WorkspaceSidebarStateObserver {
    revision: usize,
}

impl WorkspaceSidebarStateObserver {
    fn new() -> Self {
        Self { revision: 0 }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.revision += 1;
        cx.notify();
    }
}

#[derive(Default)]
struct GlobalWorkspaceSidebarStates(HashMap<WindowId, WorkspaceSidebarState>);

impl Global for GlobalWorkspaceSidebarStates {}

struct GlobalWorkspaceSidebarStateObserver(Entity<WorkspaceSidebarStateObserver>);

impl Global for GlobalWorkspaceSidebarStateObserver {}

#[derive(Default)]
struct GlobalWorkspaceSidebarRegistry(HashMap<WindowId, AnyWeakEntity>);

impl Global for GlobalWorkspaceSidebarRegistry {}

fn ensure_workspace_sidebar_states(cx: &mut App) {
    if !cx.has_global::<GlobalWorkspaceSidebarStates>() {
        cx.set_global(GlobalWorkspaceSidebarStates::default());
    }
}

pub fn workspace_sidebar_state_observer(cx: &mut App) -> Entity<WorkspaceSidebarStateObserver> {
    if let Some(observer) = cx.try_global::<GlobalWorkspaceSidebarStateObserver>() {
        return observer.0.clone();
    }

    let observer = cx.new(|_| WorkspaceSidebarStateObserver::new());
    cx.set_global(GlobalWorkspaceSidebarStateObserver(observer.clone()));
    observer
}

fn ensure_workspace_sidebar_registry(cx: &mut App) {
    if !cx.has_global::<GlobalWorkspaceSidebarRegistry>() {
        cx.set_global(GlobalWorkspaceSidebarRegistry::default());
    }
}

pub fn workspace_sidebar_state(window_id: WindowId, cx: &App) -> WorkspaceSidebarState {
    cx.try_global::<GlobalWorkspaceSidebarStates>()
        .and_then(|states| states.0.get(&window_id).copied())
        .unwrap_or_default()
}

pub fn workspace_sidebar_state_for_window(window: &Window, cx: &App) -> WorkspaceSidebarState {
    workspace_sidebar_state(window.window_handle().window_id(), cx)
}

pub fn workspace_sidebar_is_open(window_id: WindowId, cx: &App) -> bool {
    workspace_sidebar_state(window_id, cx).is_open
}

pub fn workspace_sidebar_is_open_for_window(window: &Window, cx: &App) -> bool {
    workspace_sidebar_state_for_window(window, cx).is_open
}

pub fn set_workspace_sidebar_state(
    window_id: WindowId,
    state: WorkspaceSidebarState,
    cx: &mut App,
) {
    ensure_workspace_sidebar_states(cx);
    let changed = cx
        .global_mut::<GlobalWorkspaceSidebarStates>()
        .0
        .insert(window_id, state)
        != Some(state);
    if changed {
        workspace_sidebar_state_observer(cx).update(cx, |observer, cx| observer.changed(cx));
    }
}

pub fn set_workspace_sidebar_open(window_id: WindowId, is_open: bool, cx: &mut App) {
    set_workspace_sidebar_state(window_id, WorkspaceSidebarState { is_open }, cx);
}

pub fn clear_workspace_sidebar_state(window_id: WindowId, cx: &mut App) {
    if !cx.has_global::<GlobalWorkspaceSidebarStates>() {
        return;
    }

    let changed = cx
        .global_mut::<GlobalWorkspaceSidebarStates>()
        .0
        .remove(&window_id)
        .is_some();
    if changed {
        workspace_sidebar_state_observer(cx).update(cx, |observer, cx| observer.changed(cx));
    }
}

pub fn register_workspace_sidebar<T: 'static>(
    window_id: WindowId,
    sidebar: &Entity<T>,
    cx: &mut App,
) {
    ensure_workspace_sidebar_registry(cx);
    cx.global_mut::<GlobalWorkspaceSidebarRegistry>()
        .0
        .retain(|_, weak| weak.is_upgradable());
    cx.global_mut::<GlobalWorkspaceSidebarRegistry>()
        .0
        .insert(window_id, sidebar.downgrade().into());
}

pub fn register_workspace_sidebar_for_window<T: 'static>(
    window: &Window,
    sidebar: &Entity<T>,
    cx: &mut App,
) {
    register_workspace_sidebar(window.window_handle().window_id(), sidebar, cx);
}

pub fn workspace_sidebar<T: 'static>(window_id: WindowId, cx: &App) -> Option<Entity<T>> {
    cx.try_global::<GlobalWorkspaceSidebarRegistry>()
        .and_then(|registry| registry.0.get(&window_id)?.upgrade())
        .and_then(|entity| entity.downcast::<T>().ok())
}

pub fn workspace_sidebar_for_window<T: 'static>(window: &Window, cx: &App) -> Option<Entity<T>> {
    workspace_sidebar(window.window_handle().window_id(), cx)
}

pub fn clear_workspace_sidebar(window_id: WindowId, cx: &mut App) {
    if !cx.has_global::<GlobalWorkspaceSidebarRegistry>() {
        return;
    }

    cx.global_mut::<GlobalWorkspaceSidebarRegistry>()
        .0
        .remove(&window_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    struct TestSidebar;

    #[gpui::test]
    async fn stores_and_clears_workspace_sidebar_state(cx: &mut TestAppContext) {
        let window_id = WindowId::from(42_u64);

        cx.update(|cx| {
            assert_eq!(
                workspace_sidebar_state(window_id, cx),
                WorkspaceSidebarState::default()
            );
            assert!(!workspace_sidebar_is_open(window_id, cx));

            set_workspace_sidebar_open(window_id, true, cx);

            assert_eq!(
                workspace_sidebar_state(window_id, cx),
                WorkspaceSidebarState { is_open: true }
            );
            assert!(workspace_sidebar_is_open(window_id, cx));

            clear_workspace_sidebar_state(window_id, cx);

            assert_eq!(
                workspace_sidebar_state(window_id, cx),
                WorkspaceSidebarState::default()
            );
            assert!(!workspace_sidebar_is_open(window_id, cx));
        });
    }

    #[gpui::test]
    async fn stores_and_retrieves_workspace_sidebar_registry_entries(cx: &mut TestAppContext) {
        let window_id = WindowId::from(7_u64);

        cx.update(|cx| {
            let sidebar = cx.new(|_| TestSidebar);

            assert!(workspace_sidebar::<TestSidebar>(window_id, cx).is_none());

            register_workspace_sidebar(window_id, &sidebar, cx);

            let resolved = workspace_sidebar::<TestSidebar>(window_id, cx);
            assert_eq!(resolved, Some(sidebar.clone()));

            clear_workspace_sidebar(window_id, cx);

            assert!(workspace_sidebar::<TestSidebar>(window_id, cx).is_none());
        });
    }

    #[gpui::test]
    async fn sidebar_state_observer_only_notifies_on_real_changes(cx: &mut TestAppContext) {
        let window_id = WindowId::from(9_u64);

        cx.update(|cx| {
            let observer = workspace_sidebar_state_observer(cx);
            assert_eq!(observer.read(cx).revision, 0);

            set_workspace_sidebar_open(window_id, true, cx);
            assert_eq!(observer.read(cx).revision, 1);

            // Idempotent writes should not trigger extra notifications.
            set_workspace_sidebar_open(window_id, true, cx);
            assert_eq!(observer.read(cx).revision, 1);

            set_workspace_sidebar_open(window_id, false, cx);
            assert_eq!(observer.read(cx).revision, 2);

            clear_workspace_sidebar_state(window_id, cx);
            assert_eq!(observer.read(cx).revision, 3);

            // Clearing an already-missing entry should also be a no-op.
            clear_workspace_sidebar_state(window_id, cx);
            assert_eq!(observer.read(cx).revision, 3);
        });
    }

    #[gpui::test]
    async fn sidebar_state_is_isolated_per_window(cx: &mut TestAppContext) {
        let left_window = WindowId::from(11_u64);
        let right_window = WindowId::from(12_u64);

        cx.update(|cx| {
            set_workspace_sidebar_open(left_window, true, cx);
            set_workspace_sidebar_open(right_window, false, cx);

            assert!(workspace_sidebar_is_open(left_window, cx));
            assert!(!workspace_sidebar_is_open(right_window, cx));

            clear_workspace_sidebar_state(left_window, cx);

            assert!(!workspace_sidebar_is_open(left_window, cx));
            assert!(!workspace_sidebar_is_open(right_window, cx));
        });
    }
}
