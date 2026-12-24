//! `client.addSidebarView`: a plugin's view in place of the sidebar's workspace list.

use rune::{El, col, text};

use crate::i18n::tr;
use crate::plugin_panel::SIDEBAR_VIEW;
use crate::state::{
    ActiveTab, ConnectionStatus, Page, PluginInstallation, PluginRuntimeSnapshot, PluginStatus,
    PluginWorkspacePanelSnapshot, State, displayed_host_id, select_host, update_settings,
};
use crate::theme::{Theme, type_scale};

/// What the sidebar shows, and what a view of it is told is on screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SidebarViewMount {
    /// `<plugin>/<view>`; none for the workspace list.
    pub selection: Option<String>,
    /// The host the window shows, whose workspace and agent these are.
    pub server_id: String,
    pub workspace_id: String,
    pub agent_id: Option<String>,
}

/// What `client.sidebarView` and the views ask of the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarViewEvent {
    Selected(Option<String>),
    OpenTerminal {
        server_id: String,
        workspace_id: String,
        terminal_id: String,
    },
    OpenProject {
        server_id: String,
        project_id: String,
    },
    /// The `agent`, `terminal` or `project` to open is gone.
    Unavailable(String),
}

/// The panel id of a view, as the runtime names it.
pub(crate) fn panel_id(view_id: &str) -> String {
    format!("view:{view_id}")
}

/// `<plugin>/<view>` of a view's panel.
pub(crate) fn selection_of(plugin_id: &str, panel_id: &str) -> String {
    let view_id = panel_id.strip_prefix("view:").unwrap_or(panel_id);
    format!("{plugin_id}/{view_id}")
}

pub(crate) fn select(state: &mut State, selection: Option<String>) {
    if state.settings.sidebar_view != selection {
        update_settings(state, |settings| settings.sidebar_view = selection);
    }
}

pub(crate) fn apply(state: &mut State, event: SidebarViewEvent) {
    match event {
        SidebarViewEvent::Selected(selection) => select(state, selection),
        SidebarViewEvent::OpenTerminal {
            server_id,
            workspace_id,
            terminal_id,
        } => crate::sidebar_actions::open_loaded_workspace(
            state,
            &server_id,
            &workspace_id,
            Some(terminal_id),
        ),
        SidebarViewEvent::OpenProject {
            server_id,
            project_id,
        } => {
            select_host(state, &server_id);
            let mut projects = state.projects.iter();
            let project = projects.find(|project| project.id == project_id).cloned();
            match project {
                Some(project) if displayed_host_id(state) == server_id => {
                    crate::state::close_settings(state);
                    crate::sidebar_actions::new_workspace_in(state, project);
                }
                _ => unavailable(state, "project"),
            }
        }
        SidebarViewEvent::Unavailable(kind) => unavailable(state, &kind),
    }
}

fn unavailable(state: &mut State, kind: &str) {
    let message = match kind {
        "agent" => "このエージェントは利用できなくなりました",
        "terminal" => "このターミナルは利用できなくなりました",
        _ => "このプロジェクトは利用できなくなりました",
    };
    let message = tr(state.settings.lang(), message);
    crate::sidebar_archive::toast(state, message);
}

/// The views of the running plugins, as `<plugin>/<view>` and title.
pub(crate) fn options(state: &State) -> impl Iterator<Item = (String, &str)> {
    let views = views(state);
    views.map(|view| {
        let selection = selection_of(&view.plugin_id, &view.panel_id);
        (selection, view.title.as_str())
    })
}

fn views(state: &State) -> impl Iterator<Item = &PluginWorkspacePanelSnapshot> {
    let surfaces = state.plugin_surfaces.iter();
    surfaces.filter(|panel| panel.location == SIDEBAR_VIEW)
}

enum Shown<'a> {
    WorkspaceList,
    /// Its plugin can still come up.
    Loading,
    View(&'a PluginWorkspacePanelSnapshot),
}

fn shown(state: &State) -> Shown<'_> {
    let Some(selection) = &state.settings.sidebar_view else {
        return Shown::WorkspaceList;
    };
    let mut own = views(state);
    if let Some(view) = own.find(|view| selection_of(&view.plugin_id, &view.panel_id) == *selection)
    {
        return Shown::View(view);
    }
    let plugin_id = selection.split('/').next().unwrap_or_default();
    let waiting = match state.connection {
        _ if !state.live_mode => false,
        ConnectionStatus::Disconnected { .. } => false,
        ConnectionStatus::Connecting { .. } => true,
        ConnectionStatus::Connected { .. } => {
            let settled = |plugin: &PluginRuntimeSnapshot| {
                plugin.plugin_id == plugin_id && (plugin.started() || plugin.error.is_some())
            };
            // The list comes once the plugins are up; one that is not then will not start.
            let mut plugins = state.plugins.iter();
            let runs = |plugin: &PluginInstallation| {
                plugin.id == plugin_id && plugin.enabled && plugin.status == PluginStatus::Running
            };
            !state.plugins_listed
                || (plugins.any(runs)
                    && state.plugin_allowed(plugin_id)
                    && !state.plugin_runtime_snapshots.iter().any(settled))
        }
    };
    if waiting {
        Shown::Loading
    } else {
        Shown::WorkspaceList
    }
}

/// What stands in the sidebar for the workspace list, if anything (upstream `SidebarViewSlot`).
pub(crate) fn replacement(state: &State, t: &Theme) -> Option<El> {
    let lang = state.settings.lang();
    let slot = col()
        .key("plugin-sidebar-view")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0);
    let message = |message: &'static str| {
        text(tr(lang, message))
            .font(type_scale::base())
            .color(t.foreground)
            .w_full()
            .wrap()
    };
    let view = match shown(state) {
        Shown::WorkspaceList => return None,
        Shown::Loading => None,
        Shown::View(view) => Some(view),
    };
    Some(match view.map(|view| (view, &view.error, &view.tree)) {
        Some((_, Some(_), _)) => slot.child(
            col()
                .w_full()
                .padding(16.0)
                .gap(12.0)
                .items_start()
                .child(message("サイドバーのビューを読み込めませんでした。").role("alert"))
                .child(crate::view::action_button(
                    "plugin-sidebar-view-default",
                    tr(lang, "デフォルトのビューを使用"),
                    tr(lang, "デフォルトのビューを使用"),
                    true,
                    t.surface2,
                    t.foreground,
                    |state, _| select(state, None),
                )),
        ),
        Some((view, None, Some(tree))) => slot.role("region").label(view.title.clone()).child(
            crate::plugin_view::render_panel_tree(
                state,
                tree,
                &view.plugin_id,
                &crate::plugin_view::PluginPalette::new(t),
                &format!("sidebar-view-{}", view.plugin_id),
            ),
        ),
        _ => slot.child(
            message("読み込み中...")
                .role("status")
                .color(t.foreground_muted)
                .padding(16.0),
        ),
    })
}

impl State {
    pub(crate) fn sidebar_view_mount(&self) -> SidebarViewMount {
        let mut mount = SidebarViewMount {
            selection: self.settings.sidebar_view.clone(),
            ..Default::default()
        };
        if mount.selection.is_some()
            && self.page == Page::Workspace
            && self.remote_agent.is_none()
            && let Some(workspace) = self.selected_workspace()
        {
            mount.server_id = displayed_host_id(self);
            mount.workspace_id.clone_from(&workspace.id);
            let agent = self.selected_agent();
            let agent = agent.filter(|_| self.active_tab == ActiveTab::Agent);
            mount.agent_id = agent.map(|agent| agent.id.clone());
        }
        mount
    }
}

#[cfg(test)]
#[path = "plugin_sidebar_view_tests.rs"]
mod tests;
