//! The actions plugins add and the keys that run them (upstream `plugins/shortcuts`).
//!
//! In the user's shortcut overrides an id is `plugin-<plugin>/<id>`, so two plugins never share one.
use std::cell::RefCell;
use std::collections::BTreeMap;

use paseo_plugin_ui::{
    ActionContribution, CommandTarget, KeybindingContribution, NeutralUiTree, SurfaceShortcuts,
};

use crate::State;
use crate::bridge::BridgeCommand;
use crate::explorer::ExplorerTab;
use crate::plugin_panel::{SIDEBAR_POPOVER, SIDEBAR_VIEW};
use crate::shortcuts::Stroke;
use crate::state::{ActiveTab, Page, PluginRuntimeSnapshot, WorkspaceTab, split_host_plugin};

/// What one plugin registered, in registration order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginShortcuts {
    pub actions: Vec<ActionContribution>,
    pub keybindings: Vec<KeybindingContribution>,
}

/// One keybinding with the keys the user has for it.
pub(crate) struct PluginBinding<'a> {
    /// The id the user's overrides name it by.
    pub id: String,
    pub plugin_id: &'a str,
    pub action: &'a ActionContribution,
    pub scope: Option<&'a str>,
    /// `None` when the user cleared them.
    pub strokes: Option<Vec<Stroke>>,
    pub overridden: bool,
}

impl PluginBinding<'_> {
    pub fn labels(&self) -> Option<Vec<String>> {
        Some(self.strokes.as_ref()?.iter().map(Stroke::label).collect())
    }
}

/// One section of Settings → Shortcuts: a row per binding, in the order of the actions.
pub(crate) struct PluginSection<'a> {
    pub plugin_id: &'a str,
    pub title: &'a str,
    pub rows: Vec<PluginBinding<'a>>,
}

fn parse(combo: &str) -> Option<Vec<Stroke>> {
    combo.split(' ').map(Stroke::parse).collect()
}

fn bindings<'a>(
    state: &'a State,
    plugin: &'a PluginRuntimeSnapshot,
) -> impl Iterator<Item = PluginBinding<'a>> {
    let PluginShortcuts {
        actions,
        keybindings,
    } = &plugin.shortcuts;
    keybindings.iter().filter_map(move |binding| {
        let plugin_id = split_host_plugin(&plugin.plugin_id).0;
        let id = format!("plugin-{plugin_id}/{}", binding.id);
        let action = actions.iter().find(|action| action.id == binding.action)?;
        let user = state.prefs.shortcut_overrides();
        let user = user.and_then(|overrides| overrides.get(&id));
        let cleared = user.is_some_and(|value| value.is_null() || value == "");
        let custom = user.and_then(|value| parse(value.as_str()?));
        let overridden = cleared || custom.is_some();
        let strokes = match (cleared, custom) {
            (true, _) => None,
            (false, Some(custom)) => Some(custom),
            (false, None) => Some(parse(&binding.combo)?),
        };
        Some(PluginBinding {
            id,
            plugin_id: &plugin.plugin_id,
            action,
            scope: binding.scope.as_deref(),
            strokes,
            overridden,
        })
    })
}

fn all_bindings(state: &State) -> impl Iterator<Item = PluginBinding<'_>> {
    let plugins = state.window_plugins();
    plugins.flat_map(move |plugin| bindings(state, plugin))
}

/// The bindings of the window's plugins, and those that a plugin has for the components of its
/// sidebar view while the window shows the same plugin of another host.
fn shown_bindings(state: &State) -> impl Iterator<Item = PluginBinding<'_>> {
    let views = state.plugin_surfaces.iter();
    let mut views = views.filter(|panel| panel.location == SIDEBAR_VIEW && panel.tree.is_some());
    let view = views.find(|view| !state.plugin_in_window(&view.plugin_id));
    let mut plugins = state.plugin_runtime_snapshots.iter();
    let other = view.and_then(|view| plugins.find(|plugin| plugin.plugin_id == view.plugin_id));
    let scoped = other
        .into_iter()
        .flat_map(move |plugin| bindings(state, plugin))
        .filter(|binding| binding.scope.is_some());
    all_bindings(state).chain(scoped)
}

pub(crate) fn sections(state: &State) -> Vec<PluginSection<'_>> {
    let sections = state.window_plugins().map(|plugin| {
        let actions = &plugin.shortcuts.actions;
        let mut rows: Vec<_> = bindings(state, plugin).collect();
        rows.sort_by_key(|row| actions.iter().position(|action| *action == *row.action));
        PluginSection {
            plugin_id: &plugin.plugin_id,
            title: crate::command_center::plugin_name(state, &plugin.plugin_id),
            rows,
        }
    });
    sections
        .filter(|section| !section.rows.is_empty())
        .collect()
}

/// The title of another plugin action that shares keys with `strokes`. Bindings of a scope are
/// meant to differ by where the user is.
pub(crate) fn conflict(state: &State, id: &str, strokes: &[Stroke]) -> Option<String> {
    all_bindings(state)
        .filter(|other| other.id != id && other.scope.is_none())
        .find(|other| {
            let keys = other.strokes.iter().flatten();
            other.strokes.is_some() && keys.zip(strokes).all(|(a, b)| a.overlaps(b))
        })
        .map(|other| other.action.title.clone())
}

/// The components of a plugin that can take an action where the user is, outermost first
/// (upstream's action scopes). An open dialog covers all others, also those of other plugins.
fn surfaces<'a>(state: &'a State, plugin_id: &str) -> Vec<&'a NeutralUiTree> {
    let trees = mounted(state, plugin_id);
    let modal = |tree: &&NeutralUiTree| tree.shortcuts.modal;
    if let Some(dialog) = trees.iter().rposition(modal) {
        return vec![trees[dialog]];
    }
    let mut plugins = state.plugin_runtime_snapshots.iter();
    if plugins.any(|other| mounted(state, &other.plugin_id).iter().any(modal)) {
        return Vec::new();
    }
    trees
}

/// The plugin's components on the screen, outermost first: an open popover hides the others.
fn mounted<'a>(state: &'a State, plugin_id: &str) -> Vec<&'a NeutralUiTree> {
    let mut plugins = state.plugin_runtime_snapshots.iter();
    let Some(plugin) = plugins.find(|plugin| plugin.plugin_id == plugin_id) else {
        return Vec::new();
    };
    let panel_tree = |panel: &'a crate::state::PluginWorkspacePanelSnapshot| panel.tree.as_ref();
    let own = |location: &'static str| {
        let panels = state.plugin_surfaces.iter();
        panels
            .filter(move |panel| panel.plugin_id == plugin.plugin_id && panel.location == location)
    };
    if let Some(open) = state.open_plugin_pill() {
        let drawn = plugin.composer.surfaces.get(&open.surface);
        let drawn = drawn.filter(|_| open.plugin_id == plugin_id);
        return drawn
            .and_then(|drawn| drawn.as_deref().ok())
            .into_iter()
            .collect();
    }
    let mut popovers = state.plugin_surfaces.iter();
    if popovers.any(|panel| panel.location == SIDEBAR_POPOVER) {
        return own(SIDEBAR_POPOVER).filter_map(panel_tree).collect();
    }
    if state.open_menu.is_some() {
        return Vec::new();
    }
    let mut trees: Vec<_> = [
        "sidebar",
        "sidebarFooter",
        "sidebarFooterIcon",
        SIDEBAR_VIEW,
    ]
    .into_iter()
    .flat_map(own)
    .filter_map(panel_tree)
    .collect();
    if state.page == Page::Workspace
        && state.explorer_open
        && let ExplorerTab::Plugin {
            plugin_id: shown,
            panel_id,
            agent_id,
        } = state.explorer_tab()
        && shown == plugin_id
    {
        let panel = state.plugin_panel(plugin_id, &panel_id, agent_id.as_deref(), "explorer");
        trees.extend(panel.and_then(panel_tree));
    }
    let focused = match (&state.page, &state.active_tab) {
        (Page::Settings, _) => state
            .shown_settings_screen()
            .filter(|panel| panel.plugin_id == plugin_id)
            .and_then(panel_tree),
        (Page::PluginScreen(route), _) if route.plugin_id == plugin_id => own("screen")
            .find(|panel| panel.panel_id == route.screen_id)
            .and_then(panel_tree),
        (
            Page::Workspace,
            ActiveTab::Other(WorkspaceTab::PluginPanel {
                plugin_id: shown,
                panel_id,
                agent_id,
            }),
        ) if shown == plugin_id => state
            .plugin_panel(plugin_id, panel_id, agent_id.as_deref(), "workspace")
            .and_then(panel_tree),
        (Page::Workspace, ActiveTab::Other(WorkspaceTab::File { path })) => state
            .plugin_file_view(path)
            .filter(|(shown, _)| *shown == plugin_id)
            .and_then(|(_, drawn)| drawn?.as_deref().ok()),
        _ => None,
    };
    trees.extend(focused);
    trees
}

/// Where the user is, for a command's context (upstream `getPluginLocation`).
pub(crate) fn location(state: &State) -> CommandTarget {
    let workspace = state
        .selected_workspace()
        .filter(|_| state.page == Page::Workspace);
    let agent = state
        .selected_agent()
        .filter(|_| state.active_tab == ActiveTab::Agent);
    CommandTarget {
        workspace_id: workspace.map(|workspace| workspace.id.clone()),
        agent_id: workspace.and(agent).map(|agent| agent.id.clone()),
    }
}

pub(crate) fn available(context: &str, location: &CommandTarget) -> bool {
    match context {
        "global" => true,
        "workspace" => location.workspace_id.is_some(),
        _ => location.agent_id.is_some(),
    }
}

/// What a key reaches: the command center and the workspace switcher hide all components.
fn key_surfaces<'a>(state: &'a State, plugin_id: &str) -> Vec<&'a NeutralUiTree> {
    if state.command_center.is_some() || state.switcher.is_some() {
        return Vec::new();
    }
    surfaces(state, plugin_id)
}

/// Whether the command center can run the action for the screen beneath it.
pub(crate) fn can_run(state: &State, plugin_id: &str, action: &str) -> bool {
    takes(state, plugin_id, action, &surfaces(state, plugin_id))
}

/// Whether a key can run the action.
pub(crate) fn key_can_run(state: &State, plugin_id: &str, action: &str) -> bool {
    takes(state, plugin_id, action, &key_surfaces(state, plugin_id))
}

/// Whether one of the components or the action's own `run` takes the action now.
fn takes(state: &State, plugin_id: &str, action: &str, surfaces: &[&NeutralUiTree]) -> bool {
    let mut plugins = state.plugin_runtime_snapshots.iter();
    let plugin = plugins.find(|plugin| plugin.plugin_id == plugin_id);
    let mut actions = plugin
        .into_iter()
        .flat_map(|plugin| &plugin.shortcuts.actions);
    let Some(action) = actions.find(|known| known.id == action) else {
        return false;
    };
    let handles = |tree: &&NeutralUiTree| tree.shortcuts.handlers.contains(&action.id);
    state.is_connected()
        && (surfaces.iter().any(handles)
            || (action.runs && available(&action.context, &state.plugin_location(plugin_id))))
}

/// Runs the action for the screen beneath the command center.
pub(crate) fn run(state: &mut State, plugin_id: &str, action: &str) -> bool {
    let surfaces = instances(&surfaces(state, plugin_id));
    ask(state, plugin_id, action, surfaces)
}

pub(crate) fn run_key(state: &mut State, plugin_id: &str, action: &str) -> bool {
    let surfaces = instances(&key_surfaces(state, plugin_id));
    ask(state, plugin_id, action, surfaces)
}

/// Innermost first.
fn instances(surfaces: &[&NeutralUiTree]) -> Vec<u64> {
    surfaces.iter().rev().map(|tree| tree.instance_id).collect()
}

/// Asks the plugin's runtime to run the action: by the components, then by its own `run`.
fn ask(state: &mut State, plugin_id: &str, action: &str, surfaces: Vec<u64>) -> bool {
    state.plugin_runs += 1;
    let command = BridgeCommand::RunPluginAction {
        run_id: state.plugin_runs,
        plugin_id: plugin_id.to_owned(),
        action: action.to_owned(),
        surfaces,
        target: state.plugin_location(plugin_id),
    };
    let sent = state.bridge_commands.as_ref();
    state.is_connected() && sent.is_some_and(|commands| commands.send(command).is_ok())
}

/// The bindings that apply now, with how deep their scope sits: 0 for none.
pub(crate) fn active(state: &State) -> Vec<(usize, PluginBinding<'_>)> {
    let mut bindings: Vec<_> = shown_bindings(state)
        .filter(|binding| binding.strokes.is_some())
        .collect();
    let mut scopes: BTreeMap<&str, Vec<&SurfaceShortcuts>> = BTreeMap::new();
    for binding in &bindings {
        if binding.scope.is_some() && !scopes.contains_key(binding.plugin_id) {
            let trees = key_surfaces(state, binding.plugin_id);
            let shortcuts = trees.into_iter().map(|tree| &tree.shortcuts).collect();
            scopes.insert(binding.plugin_id, shortcuts);
        }
    }
    let ranked = bindings.drain(..).filter_map(|binding| {
        let Some(scope) = binding.scope else {
            return Some((0, binding));
        };
        let active = scopes[binding.plugin_id].iter();
        let active: Vec<_> = active.flat_map(|surface| &surface.scopes).collect();
        let depth = active.iter().rposition(|name| *name == scope)?;
        Some((depth + 1, binding))
    });
    ranked.collect()
}

/// The keys shown for an action: those of its first binding.
pub(crate) fn action_labels(state: &State, plugin_id: &str, action: &str) -> Option<Vec<String>> {
    let mut bindings = shown_bindings(state);
    bindings
        .find(|binding| {
            binding.plugin_id == plugin_id
                && binding.action.id == action
                && binding.strokes.is_some()
        })?
        .labels()
}

thread_local! {
    /// What `Shortcut` elements draw in this frame, by plugin and action.
    static LABELS: RefCell<BTreeMap<(String, String), Vec<String>>> = const { RefCell::new(BTreeMap::new()) };
}

pub(crate) fn begin_frame(state: &State) {
    let mut labels = BTreeMap::new();
    for binding in shown_bindings(state) {
        if let Some(keys) = binding.labels() {
            let key = (binding.plugin_id.to_owned(), binding.action.id.clone());
            labels.entry(key).or_insert(keys);
        }
    }
    LABELS.set(labels);
}

/// The keys of the action in the frame being drawn.
pub(crate) fn frame_labels(plugin_id: &str, action: &str) -> Option<Vec<String>> {
    let key = (plugin_id.to_owned(), action.to_owned());
    LABELS.with_borrow(|labels| labels.get(&key).cloned())
}

#[cfg(test)]
#[path = "plugin_shortcuts_tests.rs"]
mod tests;
