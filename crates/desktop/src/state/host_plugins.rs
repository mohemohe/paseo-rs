//! The client plugins of the hosts other than the manager, which draw rows in the conversations
//! with their agents.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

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
}

#[derive(Clone, Debug, PartialEq)]
pub enum HostPluginUpdate {
    Drawn(Vec<PluginRuntimeSnapshot>),
    /// The names of the installed plugins, by id.
    Installed(BTreeMap<String, String>),
    /// The plugins with client code, which the user is asked about.
    Clients(BTreeSet<String>),
}

#[derive(Default)]
pub(crate) struct HostPlugins {
    drawn: BTreeMap<String, Vec<PluginRuntimeSnapshot>>,
    installed: BTreeMap<String, BTreeMap<String, String>>,
    /// What the bridge was last asked to run.
    wanted: HostPluginsWanted,
}

impl HostPlugins {
    /// The connection they ran over is gone.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

impl State {
    /// The plugins that run for `server_id`.
    pub(crate) fn plugins_on(&self, server_id: &str) -> &[PluginRuntimeSnapshot] {
        if self.runs_own_plugins(server_id) {
            return &self.plugin_runtime_snapshots;
        }
        let drawn = self.host_plugins.drawn.get(server_id);
        drawn.map_or(&[], Vec::as_slice)
    }

    /// The name of an installed plugin of `server_id`.
    pub(crate) fn plugin_name_on(&self, server_id: &str, plugin_id: &str) -> Option<&str> {
        if !self.runs_own_plugins(server_id) {
            let installed = self.host_plugins.installed.get(server_id)?;
            return installed.get(plugin_id).map(String::as_str);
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
        let shown = views.chain(displayed_host(self));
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
        let wanted = HostPluginsWanted {
            approved: approved.collect(),
            bypass: self.prefs.plugin_approval_bypass(),
        };
        if wanted == *running {
            return;
        }
        if let Some(commands) = &self.bridge_commands {
            let _ = commands.send(BridgeCommand::RunHostPlugins(wanted.clone()));
        }
        let drawn = &mut self.host_plugins.drawn;
        drawn.retain(|id, _| wanted.approved.contains_key(id));
        self.host_plugins.wanted = wanted;
    }

    pub(crate) fn update_host_plugins(&mut self, server_id: &str, update: HostPluginUpdate) {
        if !self.host_plugins.wanted.approved.contains_key(server_id) {
            return;
        }
        match update {
            HostPluginUpdate::Drawn(mut plugins) => {
                // Drawn before the user took the approval back.
                plugins.retain(|plugin| {
                    self.plugin_allowed(&host_plugin_id(server_id, &plugin.plugin_id))
                });
                let drawn = &mut self.host_plugins.drawn;
                drawn.insert(server_id.to_owned(), plugins);
            }
            HostPluginUpdate::Installed(plugins) => {
                // One that comes back has to ask again.
                let ids = plugins.keys().cloned().collect();
                self.prefs.prune_plugin_approvals(server_id, &ids);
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
}
