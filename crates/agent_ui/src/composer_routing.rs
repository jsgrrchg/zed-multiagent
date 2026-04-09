use agent_settings::AgentSettings;
use gpui::{App, Context, Entity, Focusable, Window};
use settings::{FocusComposerFallback, FocusComposerRouting, Settings};
use workspace::Workspace;

use crate::{AgentPanel, NewThread, TextThreadEditor, connection_view::AgentThreadItem};

pub(crate) trait ComposerSurface {
    fn id(&self) -> &'static str;
    fn contains_focus(&self, workspace: &Workspace, window: &Window, cx: &App) -> bool;
    fn focus_composer(
        &self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> bool;
}

#[derive(Clone)]
enum WorkspaceComposerItem {
    AgentThread(Entity<AgentThreadItem>),
    TextThread(Entity<TextThreadEditor>),
}

impl WorkspaceComposerItem {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        match self {
            Self::AgentThread(item) => item.focus_handle(cx),
            Self::TextThread(item) => item.focus_handle(cx),
        }
    }

    fn activate(
        &self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> bool {
        match self {
            Self::AgentThread(item) => workspace.activate_item(item, true, true, window, cx),
            Self::TextThread(item) => workspace.activate_item(item, true, true, window, cx),
        }
    }
}

#[derive(Default)]
struct WorkspaceItemComposerSurface;

impl WorkspaceItemComposerSurface {
    fn active_item(&self, workspace: &Workspace, cx: &App) -> Option<WorkspaceComposerItem> {
        if let Some(item) = workspace.active_item_as::<AgentThreadItem>(cx) {
            return Some(WorkspaceComposerItem::AgentThread(item));
        }

        workspace
            .active_item_as::<TextThreadEditor>(cx)
            .map(WorkspaceComposerItem::TextThread)
    }
}

impl ComposerSurface for WorkspaceItemComposerSurface {
    fn id(&self) -> &'static str {
        "workspace_item"
    }

    fn contains_focus(&self, workspace: &Workspace, window: &Window, cx: &App) -> bool {
        self.active_item(workspace, cx)
            .is_some_and(|item| item.focus_handle(cx).contains_focused(window, cx))
    }

    fn focus_composer(
        &self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> bool {
        self.active_item(workspace, cx)
            .is_some_and(|item| item.activate(workspace, window, cx))
    }
}

#[derive(Clone)]
struct AgentPanelComposerSurface {
    panel: Entity<AgentPanel>,
}

impl ComposerSurface for AgentPanelComposerSurface {
    fn id(&self) -> &'static str {
        "agent_panel"
    }

    fn contains_focus(&self, _workspace: &Workspace, window: &Window, cx: &App) -> bool {
        self.panel.focus_handle(cx).contains_focused(window, cx)
    }

    fn focus_composer(
        &self,
        _workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> bool {
        self.panel
            .update(cx, |panel, cx| panel.focus_composer(window, cx))
    }
}

#[derive(Clone, Copy)]
struct FocusResolution {
    target: &'static str,
    used_fallback: bool,
}

pub(crate) fn focus_composer(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let settings = AgentSettings::get_global(cx);
    let routing = settings.focus_composer_routing;
    let fallback = settings.focus_composer_fallback;
    let panel_surface = workspace
        .panel::<AgentPanel>(cx)
        .map(|panel| AgentPanelComposerSurface { panel });
    let workspace_surface = WorkspaceItemComposerSurface;

    let current_surface = current_surface(
        workspace,
        panel_surface.as_ref(),
        &workspace_surface,
        window,
        cx,
    );
    let mut attempted = Vec::new();

    let resolution = current_surface
        .filter(|surface| {
            attempted.push(surface.id());
            surface.focus_composer(workspace, window, cx)
        })
        .map(|surface| FocusResolution {
            target: surface.id(),
            used_fallback: false,
        })
        .or_else(|| {
            ordered_surfaces(routing, panel_surface.as_ref(), &workspace_surface)
                .into_iter()
                .find_map(|surface| {
                    if attempted.contains(&surface.id()) {
                        return None;
                    }
                    attempted.push(surface.id());
                    surface
                        .focus_composer(workspace, window, cx)
                        .then_some(FocusResolution {
                            target: surface.id(),
                            used_fallback: false,
                        })
                })
        })
        .or_else(|| {
            fallback_resolution(
                fallback,
                routing,
                workspace,
                window,
                cx,
                panel_surface.as_ref(),
            )
        });

    log_resolution(
        resolution,
        current_surface.map(|surface| surface.id()),
        &attempted,
        routing,
        fallback,
    );
}

fn current_surface<'a>(
    workspace: &Workspace,
    panel_surface: Option<&'a AgentPanelComposerSurface>,
    workspace_surface: &'a WorkspaceItemComposerSurface,
    window: &Window,
    cx: &App,
) -> Option<&'a dyn ComposerSurface> {
    let workspace_surface: &'a dyn ComposerSurface = workspace_surface;
    if workspace_surface.contains_focus(workspace, window, cx) {
        return Some(workspace_surface);
    }

    let panel_surface = panel_surface?;
    let panel_surface: &'a dyn ComposerSurface = panel_surface;
    panel_surface
        .contains_focus(workspace, window, cx)
        .then_some(panel_surface)
}

fn ordered_surfaces<'a>(
    routing: FocusComposerRouting,
    panel_surface: Option<&'a AgentPanelComposerSurface>,
    workspace_surface: &'a WorkspaceItemComposerSurface,
) -> Vec<&'a dyn ComposerSurface> {
    match routing {
        FocusComposerRouting::Auto => {
            let mut surfaces: Vec<&'a dyn ComposerSurface> = vec![workspace_surface];
            if let Some(panel_surface) = panel_surface {
                surfaces.push(panel_surface);
            }
            surfaces
        }
        FocusComposerRouting::CurrentSurface => Vec::new(),
        FocusComposerRouting::AgentPanel => panel_surface
            .map(|panel_surface| vec![panel_surface as &'a dyn ComposerSurface])
            .unwrap_or_default(),
    }
}

#[cfg(test)]
fn ordered_surface_ids(
    routing: FocusComposerRouting,
    has_panel_surface: bool,
) -> Vec<&'static str> {
    match routing {
        FocusComposerRouting::Auto => {
            let mut surfaces = vec!["workspace_item"];
            if has_panel_surface {
                surfaces.push("agent_panel");
            }
            surfaces
        }
        FocusComposerRouting::CurrentSurface => Vec::new(),
        FocusComposerRouting::AgentPanel => has_panel_surface
            .then_some(vec!["agent_panel"])
            .unwrap_or_default(),
    }
}

fn fallback_resolution(
    fallback: FocusComposerFallback,
    routing: FocusComposerRouting,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    panel_surface: Option<&AgentPanelComposerSurface>,
) -> Option<FocusResolution> {
    match fallback {
        FocusComposerFallback::RestoreLastActive => {
            restore_last_active(routing, workspace, window, cx, panel_surface)
        }
        FocusComposerFallback::OpenPanel => open_panel(workspace, window, cx),
        FocusComposerFallback::OpenAgentWorkspace => {
            open_agent_workspace(workspace, window, cx, panel_surface)
        }
        FocusComposerFallback::NewThread => {
            new_thread(routing, workspace, window, cx, panel_surface)
        }
        FocusComposerFallback::Noop => None,
    }
}

fn restore_last_active(
    routing: FocusComposerRouting,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    panel_surface: Option<&AgentPanelComposerSurface>,
) -> Option<FocusResolution> {
    let panel = panel_surface
        .map(|surface| surface.panel.clone())
        .or_else(|| ensure_panel(workspace, window, cx, false))?;

    let restored = match routing {
        FocusComposerRouting::AgentPanel => {
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel.update(cx, |panel, cx| {
                panel.restore_last_active_composer_in_panel(window, cx)
            })
        }
        FocusComposerRouting::Auto | FocusComposerRouting::CurrentSurface => {
            let restored_in_workspace = panel.update(cx, |panel, cx| {
                panel.restore_last_active_composer_in_workspace(window, cx)
            });
            if restored_in_workspace {
                true
            } else {
                workspace.focus_panel::<AgentPanel>(window, cx);
                panel.update(cx, |panel, cx| {
                    panel.restore_last_active_composer_in_panel(window, cx)
                })
            }
        }
    };

    restored.then_some(FocusResolution {
        target: match routing {
            FocusComposerRouting::AgentPanel => "agent_panel",
            FocusComposerRouting::Auto | FocusComposerRouting::CurrentSurface => {
                "restored_last_active"
            }
        },
        used_fallback: true,
    })
}

fn open_panel(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<FocusResolution> {
    let panel = ensure_panel(workspace, window, cx, true)?;
    workspace.focus_panel::<AgentPanel>(window, cx);
    panel
        .update(cx, |panel, cx| panel.focus_composer(window, cx))
        .then_some(FocusResolution {
            target: "agent_panel",
            used_fallback: true,
        })
}

fn open_agent_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    panel_surface: Option<&AgentPanelComposerSurface>,
) -> Option<FocusResolution> {
    let panel = panel_surface
        .map(|surface| surface.panel.clone())
        .or_else(|| ensure_panel(workspace, window, cx, false))?;

    panel
        .update(cx, |panel, cx| {
            panel.restore_last_active_composer_in_workspace(window, cx)
        })
        .then_some(FocusResolution {
            target: "workspace_item",
            used_fallback: true,
        })
}

fn new_thread(
    routing: FocusComposerRouting,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    panel_surface: Option<&AgentPanelComposerSurface>,
) -> Option<FocusResolution> {
    let panel = panel_surface
        .map(|surface| surface.panel.clone())
        .or_else(|| ensure_panel(workspace, window, cx, true))?;

    let opened = panel.update(cx, |panel, cx| {
        if !matches!(routing, FocusComposerRouting::AgentPanel) {
            panel.request_workspace_open_for_next_agent_thread();
        }
        panel.new_thread(&NewThread, window, cx);
        if matches!(routing, FocusComposerRouting::AgentPanel) {
            panel.focus_composer(window, cx)
        } else {
            panel.restore_last_active_composer_in_workspace(window, cx)
                || panel.focus_composer(window, cx)
        }
    });

    opened.then_some(FocusResolution {
        target: if matches!(routing, FocusComposerRouting::AgentPanel) {
            "new_thread_panel"
        } else {
            "new_thread_workspace"
        },
        used_fallback: true,
    })
}

fn ensure_panel(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    open_panel: bool,
) -> Option<Entity<AgentPanel>> {
    if open_panel {
        workspace.open_panel::<AgentPanel>(window, cx);
    }
    workspace.panel::<AgentPanel>(cx)
}

fn log_resolution(
    resolution: Option<FocusResolution>,
    current_surface: Option<&'static str>,
    attempted: &[&'static str],
    routing: FocusComposerRouting,
    fallback: FocusComposerFallback,
) {
    let result = resolution
        .map(|resolution| resolution.target)
        .unwrap_or("none");
    let used_fallback = resolution.is_some_and(|resolution| resolution.used_fallback);

    log::debug!(
        "focus composer routed: current_surface={}, attempted={:?}, routing={}, fallback={}, target={}, used_fallback={}",
        current_surface.unwrap_or("none"),
        attempted,
        routing.as_ref(),
        fallback.as_ref(),
        result,
        used_fallback,
    );

    match resolution {
        Some(resolution) if resolution.used_fallback => telemetry::event!(
            "Focus Composer Fallback Used",
            routing = routing.as_ref(),
            fallback = fallback.as_ref(),
            current_surface = current_surface.unwrap_or("none"),
            target = resolution.target,
        ),
        None => telemetry::event!(
            "Focus Composer Failed",
            routing = routing.as_ref(),
            fallback = fallback.as_ref(),
            current_surface = current_surface.unwrap_or("none"),
        ),
        _ => {}
    }
}

trait EnumLabel {
    fn as_ref(&self) -> &'static str;
}

impl EnumLabel for FocusComposerRouting {
    fn as_ref(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::CurrentSurface => "current_surface",
            Self::AgentPanel => "agent_panel",
        }
    }
}

impl EnumLabel for FocusComposerFallback {
    fn as_ref(&self) -> &'static str {
        match self {
            Self::RestoreLastActive => "restore_last_active",
            Self::OpenPanel => "open_panel",
            Self::OpenAgentWorkspace => "open_agent_workspace",
            Self::NewThread => "new_thread",
            Self::Noop => "noop",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_surface_ids_follow_the_routing_setting() {
        assert_eq!(
            ordered_surface_ids(FocusComposerRouting::Auto, true),
            vec!["workspace_item", "agent_panel"]
        );
        assert_eq!(
            ordered_surface_ids(FocusComposerRouting::CurrentSurface, true),
            Vec::<&'static str>::new()
        );
        assert_eq!(
            ordered_surface_ids(FocusComposerRouting::AgentPanel, true),
            vec!["agent_panel"]
        );
    }

    #[test]
    fn ordered_surface_ids_skip_missing_panel_targets() {
        assert_eq!(
            ordered_surface_ids(FocusComposerRouting::Auto, false),
            vec!["workspace_item"]
        );
        assert_eq!(
            ordered_surface_ids(FocusComposerRouting::AgentPanel, false),
            Vec::<&'static str>::new()
        );
    }
}
