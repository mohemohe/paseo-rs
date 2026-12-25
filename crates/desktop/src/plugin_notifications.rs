//! What opening a plugin's notification does: its `onNotificationOpen` handlers run, and when none
//! of them takes care of it, the place the notification names is shown.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use paseo_plugin_ui::PluginNotificationOpened;
use paseo_protocol::{PluginNotificationOpen, PluginNotificationPayload};
use serde_json::Value;

use crate::bridge::BridgeCommand;
use crate::sidebar_actions::open_loaded_workspace;
use crate::state::{PluginScreenRoute, State, close_settings, host_id, select_host};

/// How long the plugin may take to start, as in upstream.
const START_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginNotificationTarget {
    pub server_id: String,
    pub plugin_id: String,
    pub notification_id: String,
    pub open: Option<PluginNotificationOpen>,
    pub data: Option<BTreeMap<String, Value>>,
}

impl PluginNotificationTarget {
    pub(crate) fn new(state: &State, payload: &PluginNotificationPayload) -> Option<Self> {
        let server_id = payload.server_id.as_deref().or(host_id(state))?;
        Some(Self {
            server_id: server_id.to_owned(),
            plugin_id: payload.plugin_id.clone(),
            notification_id: payload.notification_id.clone(),
            open: payload.open.clone(),
            data: payload.data.clone(),
        })
    }
}

/// The notification the user opened last, until something has come of it.
pub(crate) struct OpenedNotification {
    pub(crate) target: PluginNotificationTarget,
    /// When to stop waiting for the plugin. Set once its host is there.
    deadline: Option<Instant>,
    /// The handlers are running.
    running: bool,
}

pub(crate) fn open(state: &mut State, target: PluginNotificationTarget) {
    state.opened_plugin_notification = Some(OpenedNotification {
        target,
        deadline: None,
        running: false,
    });
}

pub(crate) fn poll(state: &mut State, tx: &mut rune::Tx) -> bool {
    let Some(opened) = &state.opened_plugin_notification else {
        return false;
    };
    let host = host_id(state);
    if opened.running || host.is_none() || !state.is_connected() {
        return false;
    }
    let plugin_id = &state.plugin_id_on(&opened.target.server_id, &opened.target.plugin_id);
    let on = if host == Some(opened.target.server_id.as_str()) {
        state.plugins.is_empty() || crate::plugin_themes::is_on(&state.plugins, plugin_id)
    } else {
        state.runs_plugins_of(&opened.target.server_id)
    };
    let can_run = on && state.plugin_allowed(plugin_id);
    if can_run {
        let mut plugins = state.plugin_runtime_snapshots.iter();
        let started = plugins.any(|plugin| plugin.plugin_id == *plugin_id && plugin.started());
        let data = opened.target.data.as_ref();
        let command = started.then(|| BridgeCommand::OpenPluginNotification {
            plugin_id: plugin_id.clone(),
            opened: PluginNotificationOpened {
                notification_id: opened.target.notification_id.clone(),
                data: data.map(|data| Value::Object(data.clone().into_iter().collect())),
            },
        });
        let commands = state.bridge_commands.as_ref();
        let sent = command
            .is_some_and(|command| commands.is_some_and(|commands| commands.send(command).is_ok()));
        let now = Instant::now();
        let Some(opened) = &mut state.opened_plugin_notification else {
            return false;
        };
        opened.running = sent;
        let deadline = *opened.deadline.get_or_insert(now + START_TIMEOUT);
        if sent {
            return false;
        }
        if !started && now < deadline {
            tx.wake_after_key(rune::WakeKey::new(0x706e_6f74), deadline - now);
            return false;
        }
    }
    show_named_place(state);
    true
}

/// The handlers of a notification have run.
pub(crate) fn finished(state: &mut State, plugin_id: &str, notification_id: &str, handled: bool) {
    let opened = state.opened_plugin_notification.as_ref();
    if !opened.is_some_and(|opened| {
        opened.running
            && state.plugin_id_on(&opened.target.server_id, &opened.target.plugin_id) == plugin_id
            && opened.target.notification_id == notification_id
    }) {
        return;
    }
    if handled {
        state.opened_plugin_notification = None;
    } else {
        show_named_place(state);
    }
}

/// Upstream `applyDeclarativeFallback`.
fn show_named_place(state: &mut State) {
    let Some(opened) = state.opened_plugin_notification.take() else {
        return;
    };
    let PluginNotificationTarget {
        server_id,
        plugin_id,
        open,
        ..
    } = opened.target;
    match open {
        Some(PluginNotificationOpen::Agent { agent_id }) => {
            state.pending_agent_link = Some(crate::internal_link::AgentLink {
                server_id,
                agent_id,
            });
        }
        Some(PluginNotificationOpen::Workspace { workspace_id }) => {
            open_loaded_workspace(state, &server_id, &workspace_id, None);
        }
        Some(PluginNotificationOpen::Screen { screen_id, params })
            if host_id(state) == Some(server_id.as_str()) || state.runs_plugins_of(&server_id) =>
        {
            close_settings(state);
            state.open_plugin_screen(PluginScreenRoute {
                plugin_id: state.plugin_id_on(&server_id, &plugin_id),
                screen_id,
                sidebar_item: None,
                params: params.unwrap_or_default(),
            });
        }
        _ => show_host(state, &server_id),
    }
}

pub(crate) fn show_host(state: &mut State, server_id: &str) {
    close_settings(state);
    state.close_remote_agent();
    state.row_menu = None;
    select_host(state, server_id);
}

#[cfg(test)]
#[path = "plugin_notifications_tests.rs"]
mod tests;
