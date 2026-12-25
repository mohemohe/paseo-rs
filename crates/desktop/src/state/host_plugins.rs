//! The client plugins of the hosts other than the manager. They draw rows in the conversations
//! with the agents of their host, and all that plugins add to the window while it is displayed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use paseo_plugin_ui::CommandTarget;

use crate::timeline_transform::Replacements;

use super::{BridgeCommand, PluginRuntimeSnapshot, State, displayed_host, host_id};

/// Between a plugin and its host, in the id its elements and events have in the window.
const HOST: char = '\u{1f}';

/// The id in the window of a plugin that runs for `server_id`, which is not the manager.
pub(crate) fn host_plugin_id(server_id: &str, plugin_id: &str) -> String {
    format!("{plugin_id}{HOST}{server_id}")
}

/// The plugin and the host of a [`host_plugin_id`]; the manager's plugins go by their own id.
pub(crate) fn split_host_plugin(id: &str) -> (&str, Option<&str>) {
    match id.split_once(HOST) {
        Some((plugin, server)) => (plugin, Some(server)),
        None => (id, None),
    }
}

/// The hosts whose plugins run, each with the plugins the user allowed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostPluginsWanted {
    pub approved: BTreeMap<String, BTreeSet<String>>,
    pub bypass: bool,
    /// What these hosts and the manager are called.
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HostPluginUpdate {
    Drawn(Vec<PluginRuntimeSnapshot>),
    /// The ids and names of the installed plugins, in the order they were installed.
    Installed(Vec<(String, String)>),
    /// The plugins with client code, which the user is asked about.
    Clients(BTreeSet<String>),
}

#[derive(Default)]
pub(crate) struct HostPlugins {
    installed: BTreeMap<String, Vec<(String, String)>>,
    /// What the bridge was last asked to run.
    wanted: HostPluginsWanted,
}

impl HostPlugins {
    pub(super) fn hosts(&self) -> impl Iterator<Item = &str> {
        self.wanted.approved.keys().map(String::as_str)
    }

    /// The connection they ran over is gone.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

impl State {
    /// The plugins that run for `server_id`.
    pub(crate) fn plugins_on(
        &self,
        server_id: &str,
    ) -> impl Iterator<Item = &PluginRuntimeSnapshot> + Clone {
        let host = (!self.runs_own_plugins(server_id)).then(|| server_id.to_owned());
        let plugins = self.plugin_runtime_snapshots.iter();
        plugins.filter(move |plugin| split_host_plugin(&plugin.plugin_id).1 == host.as_deref())
    }

    /// The plugins of the displayed host, which add to its workspaces and composers.
    pub(crate) fn workspace_plugins(&self) -> impl Iterator<Item = &PluginRuntimeSnapshot> + Clone {
        self.plugins_on(displayed_host(self).unwrap_or_default())
    }

    /// Whether the plugin runs for the displayed host.
    pub(crate) fn plugin_on_display(&self, id: &str) -> bool {
        let displayed = displayed_host(self).unwrap_or_default();
        match split_host_plugin(id).1 {
            Some(server) => server == displayed,
            None => self.runs_own_plugins(displayed),
        }
    }

    /// Whether the plugin adds to what the window shows of any host. One that the displayed host
    /// and the manager both have runs for the displayed host (upstream
    /// `selectPluginSidebarTarget`).
    pub(crate) fn plugin_in_window(&self, id: &str) -> bool {
        self.plugin_on_display(id)
            || matches!(split_host_plugin(id), (plugin, None) if !self
                .workspace_plugins()
                .any(|other| split_host_plugin(&other.plugin_id).0 == plugin))
    }

    /// The plugins whose global contributions the window shows.
    pub(crate) fn window_plugins(&self) -> impl Iterator<Item = &PluginRuntimeSnapshot> {
        let plugins = self.plugin_runtime_snapshots.iter();
        plugins.filter(|plugin| self.plugin_in_window(&plugin.plugin_id))
    }

    /// Where the user is, as the plugin's host knows it.
    pub(crate) fn plugin_location(&self, id: &str) -> CommandTarget {
        if self.plugin_on_display(id) {
            return crate::plugin_shortcuts::location(self);
        }
        CommandTarget::default()
    }

    /// The place of the plugin that has `id` in the window among those of its host.
    pub(crate) fn plugin_place(&self, id: &str) -> Option<usize> {
        let (plugin, server) = split_host_plugin(id);
        match server {
            Some(server) => {
                let mut installed = self.host_plugins.installed.get(server)?.iter();
                installed.position(|(id, _)| id == plugin)
            }
            None => self.plugins.iter().position(|own| own.id == plugin),
        }
    }

    /// The name of the plugin that has `id` in the window.
    pub(crate) fn plugin_name(&self, id: &str) -> Option<&str> {
        let (plugin, server) = split_host_plugin(id);
        self.plugin_name_on(server.unwrap_or_default(), plugin)
    }

    /// The name of an installed plugin of `server_id`.
    pub(crate) fn plugin_name_on(&self, server_id: &str, plugin_id: &str) -> Option<&str> {
        if !self.runs_own_plugins(server_id) {
            let mut installed = self.host_plugins.installed.get(server_id)?.iter();
            let (_, name) = installed.find(|(id, _)| id == plugin_id)?;
            return Some(name);
        }
        let mut plugins = self.plugins.iter();
        let plugin = plugins.find(|plugin| plugin.id == plugin_id)?;
        Some(&plugin.title)
    }

    /// What plugins draw in place of rows of an agent of the displayed host.
    pub(crate) fn replaced_rows(&self, agent_id: &str) -> Arc<Replacements> {
        let server = displayed_host(self).unwrap_or_default();
        self.timeline_transforms.borrow().shown(server, agent_id)
    }

    /// The id in the window of `plugin_id` on `server_id`.
    pub(crate) fn plugin_id_on(&self, server_id: &str, plugin_id: &str) -> String {
        if self.runs_own_plugins(server_id) {
            return plugin_id.to_owned();
        }
        host_plugin_id(server_id, plugin_id)
    }

    /// Whether the plugins of this host other than the manager were started.
    pub(crate) fn runs_plugins_of(&self, server_id: &str) -> bool {
        self.host_plugins.wanted.approved.contains_key(server_id)
    }

    fn runs_own_plugins(&self, server_id: &str) -> bool {
        server_id.is_empty() || host_id(self) == Some(server_id)
    }

    /// Runs the plugins of the other hosts whose agents are on the screen. They keep running
    /// while the host stays connected.
    pub(crate) fn sync_host_plugins(&mut self) {
        if !self.live_mode || !self.is_connected() {
            return;
        }
        let views = self.remote_views().map(|view| view.server_id.as_str());
        let opened = self.opened_plugin_notification.as_ref();
        let opened = opened.map(|opened| opened.target.server_id.as_str());
        let online = |id: &&str| {
            let mut hosts = self.connected_hosts.iter();
            hosts.any(|host| host.server_id.as_option().is_some_and(|known| known == *id))
        };
        let shown = views
            .chain(displayed_host(self))
            .chain(opened.filter(online));
        let mut hosts: BTreeSet<&str> = shown.filter(|id| !self.runs_own_plugins(id)).collect();
        let running = &self.host_plugins.wanted;
        if hosts.is_empty() && running.approved.is_empty() {
            return;
        }
        let connected = self.connected_hosts.iter();
        let connected = connected.filter_map(|host| Some(host.server_id.as_option()?.as_str()));
        hosts.extend(connected.filter(|id| running.approved.contains_key(*id)));
        let approved = hosts.into_iter().map(|id| {
            let approved = self.prefs.approved_plugin_ids(id);
            (id.to_owned(), approved)
        });
        let approved: BTreeMap<_, _> = approved.collect();
        let labels = approved.keys().map(String::as_str).chain(host_id(self));
        let labels = labels.map(|id| (id.to_owned(), super::host_label_for(self, id)));
        let wanted = HostPluginsWanted {
            labels: labels.collect(),
            bypass: self.prefs.plugin_approval_bypass(),
            approved,
        };
        if wanted == *running {
            return;
        }
        if let Some(commands) = &self.bridge_commands {
            let _ = commands.send(BridgeCommand::RunHostPlugins(wanted.clone()));
        }
        let runs = |id: &str| {
            let server = split_host_plugin(id).1;
            server.is_none_or(|server| wanted.approved.contains_key(server))
        };
        self.plugin_runtime_snapshots
            .retain(|plugin| runs(&plugin.plugin_id));
        self.plugin_surfaces.retain(|panel| runs(&panel.plugin_id));
        self.host_plugins.wanted = wanted;
    }

    pub(crate) fn update_host_plugins(&mut self, server_id: &str, update: HostPluginUpdate) {
        if !self.host_plugins.wanted.approved.contains_key(server_id) {
            return;
        }
        match update {
            HostPluginUpdate::Drawn(mut plugins) => {
                for plugin in &mut plugins {
                    plugin.plugin_id = host_plugin_id(server_id, &plugin.plugin_id);
                    // Only the manager's plugins stand in for the workspace list.
                    let view = crate::plugin_panel::SIDEBAR_VIEW;
                    plugin.panels.retain(|panel| panel.location != view);
                    for panel in &mut plugin.panels {
                        panel.plugin_id.clone_from(&plugin.plugin_id);
                    }
                }
                self.replace_plugins_of(Some(server_id), plugins);
            }
            HostPluginUpdate::Installed(plugins) => {
                // One that comes back has to ask again.
                let ids = plugins.iter().map(|(id, _)| id.clone()).collect();
                if self.prefs.prune_plugin_approvals(server_id, &ids) {
                    self.sync_plugin_approvals();
                }
                let installed = &mut self.host_plugins.installed;
                installed.insert(server_id.to_owned(), plugins);
            }
            HostPluginUpdate::Clients(clients) => {
                self.ask_plugin_approvals(server_id, clients.into_iter().collect());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ConnectionStatus;

    #[test]
    fn another_hosts_plugins_ask_under_their_own_name_and_again_once_reinstalled() {
        let mut state = State::default();
        let (commands, sent) = std::sync::mpsc::channel();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.connection = ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        let view = state.new_remote_view("far", "agent");
        state.remote_agent = Some(view);
        let approved = |state: &mut State| {
            state.sync_host_plugins();
            sent.try_iter().find_map(|command| match command {
                BridgeCommand::RunHostPlugins(wanted) => wanted.approved.get("far").cloned(),
                _ => None,
            })
        };
        assert_eq!(approved(&mut state), Some(BTreeSet::new()));
        assert_eq!(approved(&mut state), None, "nothing changed");

        // The manager has another plugin of that id.
        state.plugins[0].id = "cards".into();
        let own = state.plugins[0].title.clone();
        let install = |state: &mut State, names: &[(&str, &str)]| {
            let names = names
                .iter()
                .map(|(id, name)| ((*id).into(), (*name).into()));
            state.update_host_plugins("far", HostPluginUpdate::Installed(names.collect()));
        };
        install(&mut state, &[("cards", "Far cards")]);
        assert_eq!(state.plugin_name_on("far", "cards"), Some("Far cards"));
        assert_eq!(state.plugin_name_on("", "cards"), Some(&*own));
        let far = host_plugin_id("far", "cards");
        assert_eq!(state.plugin_name(&far), Some("Far cards"));
        assert_eq!(state.plugin_place(&far), Some(0));
        let clients = || HostPluginUpdate::Clients(BTreeSet::from(["cards".to_owned()]));
        state.update_host_plugins("far", clients());
        let request = state.plugin_approval_queue[0].clone();
        assert_eq!((&*request.server_id, &*request.plugin_id), ("far", "cards"));
        state.answer_plugin_approval(request.id, true);
        let cards = BTreeSet::from(["cards".to_owned()]);
        assert_eq!(approved(&mut state), Some(cards));

        install(&mut state, &[]);
        assert_eq!(approved(&mut state), Some(BTreeSet::new()));
        install(&mut state, &[("cards", "Far cards")]);
        state.update_host_plugins("far", clients());
        assert_eq!(state.plugin_approval_queue.len(), 1);
    }

    #[test]
    fn the_displayed_hosts_plugin_stands_for_the_managers_of_the_same_id() {
        let mut state = State {
            live_mode: true,
            ..Default::default()
        };
        state.prefs.set_plugin_approval_bypass(true);
        state.manager_server_info = Some(crate::state::ServerInfoView {
            server_id: "manager".into(),
            ..Default::default()
        });
        let plugin = |id: &str| PluginRuntimeSnapshot {
            plugin_id: id.into(),
            ..Default::default()
        };
        state.replace_plugin_runtime_snapshots(vec![plugin("cards"), plugin("own")]);
        for host in ["far", "seen"] {
            let wanted = &mut state.host_plugins.wanted;
            wanted.approved.insert(host.into(), BTreeSet::new());
            let drawn = HostPluginUpdate::Drawn(vec![plugin("cards")]);
            state.update_host_plugins(host, drawn);
        }
        fn ids<'a>(plugins: impl Iterator<Item = &'a PluginRuntimeSnapshot>) -> Vec<String> {
            plugins.map(|plugin| plugin.plugin_id.clone()).collect()
        }
        assert_eq!(ids(state.window_plugins()), ["cards", "own"]);
        assert_eq!(ids(state.workspace_plugins()), ["cards", "own"]);

        state.active_host = Some("far".into());
        let far = host_plugin_id("far", "cards");
        assert_eq!(ids(state.window_plugins()), ["own", &far]);
        assert_eq!(ids(state.workspace_plugins()), [far.as_str()]);
        assert_eq!(
            ids(state.plugins_on("seen")),
            [host_plugin_id("seen", "cards")]
        );
        // Associations of files name the plugin of whichever host.
        let panel = paseo_plugin_ui::PluginFilePanel {
            id: "md".into(),
            title: "Markdown".into(),
            icon: None,
            extensions: Vec::new(),
            filenames: Vec::new(),
        };
        let panel = crate::file_panels::FilePanel::Plugin(&far, &panel);
        assert_eq!(panel.id(), "plugin:cards/md");
        // The manager's plugins know nothing of the displayed host's workspaces.
        assert_eq!(state.plugin_location("own"), CommandTarget::default());
        // What the manager's plugins draw anew leaves the others be.
        state.replace_plugin_runtime_snapshots(vec![plugin("own")]);
        assert_eq!(state.plugin_runtime_snapshots.len(), 3);
    }
}
