//! Plugin pills above the composer: what the plugin supervisor mounts for the visible agent,
//! and which pill's popover or menu is open.
//!
//! The runtime draws pill items, component icons and popover contents only while they are on
//! screen, so a plugin that observes a timeline from them stops when the agent is switched.
use std::collections::BTreeMap;
use std::sync::Arc;

use paseo_plugin_ui::{
    ComposerPillBehavior, ComposerPillContribution, ComposerPillMenuEntry, ComposerSurface,
    NeutralUiTree, PluginComposerPillItem,
};

use crate::State;
use crate::bridge::BridgeCommand;
use crate::plugin_composers::{self, ComposerStates};
use crate::state::{Page, PluginRuntimeSnapshot, ShellMenu, displayed_host, set_open_menu};

/// The composer plugins draw above: its agent, and the popover open over it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerMount {
    /// The host of an agent that is not on the displayed one.
    pub server_id: Option<String>,
    pub workspace_id: String,
    pub agent_id: Option<String>,
    /// The plugin and its open [`ComposerSurface::ItemPopover`] or `PillPopover`.
    pub popover: Option<(String, ComposerSurface)>,
    /// The plugin and its open menu, as the `PillPopover` at the path of its open submenu.
    pub menu: Option<(String, ComposerSurface)>,
    /// The agents whose chats are on screen, one per pane, for what plugins draw at their ends
    /// and above their composers.
    pub chats: Vec<String>,
    /// The composer whose toolbar shows the plugins' items, by its id.
    pub toolbar: Option<String>,
    /// The New workspace screen that shows the plugins' items, by its target.
    pub new_workspace: Option<String>,
    pub states: Arc<ComposerStates>,
}

/// One plugin's composer surfaces, drawn for the mounted agents.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComposerSnapshot {
    pub items: Vec<PluginComposerPillItem>,
    /// The ids of the items on the composer's toolbar and on the New workspace screen.
    pub toolbar_items: Vec<String>,
    pub new_workspace_items: Vec<String>,
    pub chat_footer_items: Vec<String>,
    pub slash_commands: Vec<paseo_plugin_ui::SlashCommandContribution>,
    /// The plugin reads the composers of all agents.
    pub reads_composers: bool,
    /// `Err` is the message of a surface that failed to draw.
    pub surfaces: BTreeMap<ComposerSurface, Result<Arc<NeutralUiTree>, String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PluginComposerEvent {
    Popover {
        plugin_id: String,
        surface: ComposerSurface,
        workspace_id: String,
        agent_id: String,
        open: bool,
    },
    /// A pill's press threw or rejected.
    Failed(String),
}

/// The pill whose popover or menu is open while `open_menu` is [`ShellMenu::PluginPill`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenPill {
    pub plugin_id: String,
    pub workspace_id: String,
    /// None for a button of the workspace's header.
    pub agent_id: Option<String>,
    /// For a menu, the path of its open submenu.
    pub surface: ComposerSurface,
    /// The pressed pill's key, for an item that draws several.
    pub anchor: Option<String>,
}

/// The `Select` or `Combobox` whose list is open while `open_menu` is
/// [`ShellMenu::PluginControl`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenControl {
    pub plugin_id: String,
    pub surface: ComposerSurface,
    /// Which control of the surface.
    pub index: usize,
}

#[derive(Default)]
pub(crate) struct PluginControls {
    pub open: Option<OpenControl>,
    pub search: rune::TextEdit,
}

/// UI-side state of plugin pills.
#[derive(Default)]
pub(crate) struct PluginPills {
    open: Option<OpenPill>,
    /// The item pill pressed last: a popover its press opens is anchored to it.
    pressed: Option<String>,
    /// The key of the pill whose tooltip shows: the pointer or keyboard focus is on it.
    pub(crate) hinted: Option<String>,
    /// The mount last sent to the supervisor of this connection.
    sent: std::cell::RefCell<ComposerMount>,
    /// The mount of the open agent of another host.
    sent_remote: std::cell::RefCell<ComposerMount>,
}

/// Whose composer pills are above.
#[derive(Clone, Copy)]
pub(crate) struct PillOwner<'a> {
    /// Empty for the manager.
    pub server: &'a str,
    pub workspace: &'a str,
    pub agent: &'a str,
}

impl PluginPills {
    /// A new connection starts a new supervisor with nothing mounted.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The behavior of the menu item at `path`; an empty path is the pill's own.
pub(crate) fn behavior_at<'a>(
    behavior: &'a ComposerPillBehavior,
    path: &[String],
) -> Option<&'a ComposerPillBehavior> {
    let Some((step, rest)) = path.split_first() else {
        return Some(behavior);
    };
    let ComposerPillBehavior::Menu { items } = behavior else {
        return None;
    };
    items.iter().find_map(|entry| match entry {
        ComposerPillMenuEntry::Item {
            id,
            hidden: false,
            disabled: false,
            behavior,
            ..
        } if id == step => behavior_at(behavior, rest),
        _ => None,
    })
}

/// The paths of the items with a component icon that a menu shows while its submenu at `open` is
/// open.
pub(crate) fn menu_icons(behavior: &ComposerPillBehavior, open: &[String]) -> Vec<Vec<String>> {
    let ComposerPillBehavior::Menu { items } = behavior else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in items {
        if let ComposerPillMenuEntry::Item {
            id,
            component_icon,
            hidden: false,
            behavior,
            ..
        } = entry
        {
            paths.extend(component_icon.then(|| vec![id.clone()]));
            if open.first() == Some(id) {
                paths.extend(
                    menu_icons(behavior, &open[1..])
                        .into_iter()
                        .map(|mut path| {
                            path.insert(0, id.clone());
                            path
                        }),
                );
            }
        }
    }
    paths
}

/// Whether a plugin draws something at the chats and composers of agents.
fn adds_to_chats(plugin: &PluginRuntimeSnapshot) -> bool {
    !plugin.composer_pills.is_empty()
        || !plugin.composer.items.is_empty()
        || !plugin.composer.chat_footer_items.is_empty()
}

impl State {
    /// The agent whose composer the main pane shows. That of another host has a workspace once
    /// it is read.
    pub(crate) fn pill_owner(&self) -> Option<PillOwner<'_>> {
        let Some(view) = &self.remote_agent else {
            return Some(PillOwner {
                server: displayed_host(self).unwrap_or_default(),
                workspace: &self.selected_workspace,
                agent: &self.selected_agent,
            });
        };
        Some(PillOwner {
            server: &view.server_id,
            workspace: view.workspace_id.as_deref()?,
            agent: &view.agent_id,
        })
    }

    /// The open plugin pill, while its workspace and agent are still the visible ones.
    pub(crate) fn open_plugin_pill(&self) -> Option<&OpenPill> {
        self.plugin_pills.open.as_ref().filter(|open| {
            let shown = match &open.agent_id {
                None => open.workspace_id == self.selected_workspace,
                Some(agent) => self
                    .pill_owner()
                    .is_some_and(|own| own.workspace == open.workspace_id && own.agent == agent),
            };
            shown && self.open_menu == Some(ShellMenu::PluginPill)
        })
    }

    fn composer_pill(&self, plugin_id: &str, key: &str) -> Option<&ComposerPillContribution> {
        self.plugin_runtime_snapshots
            .iter()
            .find(|plugin| plugin.plugin_id == plugin_id)?
            .composer_pills
            .iter()
            .find(|pill| pill.key == key && !pill.hidden)
    }

    /// Whether the open pill shows a popover (rather than a menu), and is still registered.
    fn open_pill_popover(&self, open: &OpenPill) -> Option<bool> {
        match &open.surface {
            ComposerSurface::PillPopover { key, path } => {
                let pill = self
                    .composer_pill(&open.plugin_id, key)
                    .filter(|pill| !pill.disabled)?;
                match behavior_at(&pill.behavior, path)? {
                    ComposerPillBehavior::Popover => Some(true),
                    ComposerPillBehavior::Menu { .. } => Some(false),
                    ComposerPillBehavior::Action => None,
                }
            }
            ComposerSurface::ItemPopover { id } => self
                .plugin_runtime_snapshots
                .iter()
                .any(|plugin| {
                    plugin.plugin_id == open.plugin_id
                        && plugin.composer.items.iter().any(|item| item.id == *id)
                })
                .then_some(true),
            _ => None,
        }
    }

    /// Tells the supervisor which agent's composer is visible. Called on every view build; only
    /// a change is sent, and nothing at all while no plugin draws something there.
    pub(crate) fn sync_plugin_composer(&self) {
        if !self.live_mode || !self.is_connected() {
            return;
        }
        let used = self.workspace_plugins().any(adds_to_chats);
        let any = |test: fn(&ComposerSnapshot) -> bool| {
            let mut plugins = self.workspace_plugins();
            plugins.any(|plugin| test(&plugin.composer))
        };
        let toolbar = any(|composer| !composer.toolbar_items.is_empty());
        let screen = any(|composer| !composer.new_workspace_items.is_empty());
        let all = any(|composer| composer.reads_composers);
        let mut mount = ComposerMount::default();
        if toolbar && let Some(key) = plugin_composers::shown(self) {
            mount.toolbar = Some(plugin_composers::composer_id(&key));
        }
        if screen && let Some((_, target)) = plugin_composers::new_workspace(self) {
            mount.new_workspace = Some(target);
        }
        if toolbar || screen || all {
            mount.states = Arc::new(plugin_composers::states(self, all));
        }
        if used
            && self.page == Page::Workspace
            && let Some(workspace) = self.selected_workspace()
        {
            mount.workspace_id.clone_from(&workspace.id);
            mount.agent_id = self.selected_agent().map(|agent| agent.id.clone());
            let mut chats: Vec<_> = self.visible_agent_ids().map(str::to_owned).collect();
            chats.extend(mount.agent_id.clone());
            chats.sort_unstable();
            chats.dedup();
            mount.chats = chats;
            if self.remote_agent.is_none() {
                self.mount_open_pill(&mut mount);
            }
        }
        self.send_mount(&self.plugin_pills.sent, mount);
        self.sync_remote_composer();
    }

    /// The same for the open agent of another host, whose own plugins draw there.
    fn sync_remote_composer(&self) {
        let sent = &self.plugin_pills.sent_remote;
        let view = self.remote_agent.as_ref();
        let view = view.filter(|view| {
            self.page == Page::Workspace
                && displayed_host(self) != Some(&view.server_id)
                && self.plugins_on(&view.server_id).any(adds_to_chats)
        });
        let mut mount = ComposerMount::default();
        if let Some(view) = view
            && let Some(workspace) = &view.workspace_id
        {
            mount.server_id = Some(view.server_id.clone());
            mount.workspace_id.clone_from(workspace);
            mount.agent_id = Some(view.agent_id.clone());
            mount.chats = vec![view.agent_id.clone()];
            self.mount_open_pill(&mut mount);
        }
        let left = sent.borrow().server_id.clone();
        if left.is_some() && left != mount.server_id {
            let nothing = ComposerMount {
                server_id: left,
                ..ComposerMount::default()
            };
            self.send_mount(sent, nothing);
        }
        if mount.server_id.is_some() {
            self.send_mount(sent, mount);
        } else {
            *sent.borrow_mut() = mount;
        }
    }

    fn mount_open_pill(&self, mount: &mut ComposerMount) {
        let Some(open) = self.open_plugin_pill() else {
            return;
        };
        let surface = Some((open.plugin_id.clone(), open.surface.clone()));
        match self.open_pill_popover(open) {
            Some(true) => mount.popover = surface,
            Some(false) => mount.menu = surface,
            None => {}
        }
    }

    fn send_mount(&self, sent: &std::cell::RefCell<ComposerMount>, mount: ComposerMount) {
        let mut sent = sent.borrow_mut();
        if *sent != mount
            && self.bridge_commands.as_ref().is_some_and(|commands| {
                commands
                    .send(BridgeCommand::PluginComposer(mount.clone()))
                    .is_ok()
            })
        {
            *sent = mount;
        }
    }

    /// Closes the open pill when its registration, or its agent, is gone, and the open list of a
    /// control that is.
    pub(crate) fn reconcile_plugin_pill(&mut self) {
        if self.open_menu == Some(ShellMenu::PluginControl)
            && !self.plugin_controls.open.as_ref().is_some_and(|open| {
                let mut plugins = self.plugin_runtime_snapshots.iter();
                let plugin = plugins.find(|plugin| plugin.plugin_id == open.plugin_id);
                plugin.is_some_and(|plugin| plugin.composer.surfaces.contains_key(&open.surface))
            })
        {
            set_open_menu(self, None);
        }
        if self.open_menu == Some(ShellMenu::PluginPill)
            && self
                .open_plugin_pill()
                .and_then(|open| self.open_pill_popover(open))
                .is_none()
        {
            self.close_plugin_pill();
        }
    }

    pub(crate) fn close_plugin_pill(&mut self) {
        self.plugin_pills.open = None;
        if self.open_menu == Some(ShellMenu::PluginPill) {
            set_open_menu(self, None);
        }
    }

    pub(crate) fn show_plugin_pill(
        &mut self,
        plugin_id: &str,
        surface: ComposerSurface,
        anchor: Option<String>,
    ) {
        let header = match &surface {
            ComposerSurface::PillPopover { key, .. } => self
                .composer_pill(plugin_id, key)
                .is_some_and(|pill| pill.agent().is_none()),
            _ => false,
        };
        let (workspace_id, agent_id) = match self.pill_owner().filter(|_| !header) {
            Some(own) => (own.workspace.to_owned(), Some(own.agent.to_owned())),
            None if header => (self.selected_workspace.clone(), None),
            None => return,
        };
        set_open_menu(self, Some(ShellMenu::PluginPill));
        self.plugin_pills.hinted = None;
        self.plugin_pills.open = Some(OpenPill {
            plugin_id: plugin_id.to_owned(),
            workspace_id,
            agent_id,
            surface,
            anchor,
        });
    }

    /// The pointer or keyboard focus came to a pill or left it. Like upstream's, a pill's tooltip
    /// stays away while a panel is open.
    pub(crate) fn hint_plugin_pill(&mut self, key: &str, on: bool) {
        if !on {
            self.plugin_pills.hinted.take_if(|hinted| hinted == key);
        } else if self.open_plugin_pill().is_none() {
            self.plugin_pills.hinted = Some(key.to_owned());
        }
    }

    pub(crate) fn plugin_pill_pressed(&mut self, key: String) {
        self.plugin_pills.hinted = None;
        self.plugin_pills.pressed = Some(key);
    }

    pub(crate) fn apply_plugin_composer(&mut self, event: PluginComposerEvent) {
        match event {
            PluginComposerEvent::Failed(message) => crate::sidebar_archive::toast(self, message),
            PluginComposerEvent::Popover {
                plugin_id,
                surface,
                workspace_id,
                agent_id,
                open: true,
            } => {
                let own = self.pill_owner();
                if own.is_some_and(|own| own.agent == agent_id && own.workspace == workspace_id) {
                    let anchor = self.plugin_pills.pressed.clone();
                    self.show_plugin_pill(&plugin_id, surface, anchor);
                }
            }
            PluginComposerEvent::Popover {
                plugin_id,
                surface,
                agent_id,
                ..
            } => {
                let closes = self.plugin_pills.open.as_ref().is_some_and(|open| {
                    open.plugin_id == plugin_id
                        && open.agent_id.as_deref().unwrap_or_default() == agent_id
                        && match (&open.surface, &surface) {
                            // A replaced pill closes whatever its menu had opened.
                            (
                                ComposerSurface::PillPopover { key, path },
                                ComposerSurface::PillPopover {
                                    key: closed,
                                    path: from,
                                },
                            ) => key == closed && (from.is_empty() || path == from),
                            (open, closed) => open == closed,
                        }
                });
                if closes {
                    self.close_plugin_pill();
                }
            }
        }
    }
}
