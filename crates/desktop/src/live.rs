//! Rune-facing glue for the desktop daemon bridge.
//!
//! This module contains no network or daemon work. It only installs the bridge during the real
//! app startup path, drains already-produced bridge events in `AppSpec::poll`, and hands bounded
//! quit cleanup to a waiter thread.

use std::time::Duration;

use rune::{QuitCleanup, Tx, Waker};

use crate::bridge::{self, BridgeCommand, BridgeEvent, BridgeOptions};
use crate::state::{ConnectionStatus, State, VisibleError};

const QUIT_WAIT: Duration = Duration::from_secs(3);

/// `AppSpec::setup` hook for the real desktop app. Headless/scene tooling never installs this
/// hook; the `is_headless` guard is retained as a second line of defense.
pub(crate) fn setup(state: &mut State, waker: Waker) {
    if rune::is_headless() || state.live_mode {
        return;
    }
    state.enter_live_mode();
    match bridge::spawn(BridgeOptions::default(), waker) {
        Ok(handle) => {
            state.bridge_commands = Some(handle.commands);
            state.bridge_events = Some(handle.events);
            state.bridge_done = Some(handle.done);
        }
        Err(error) => {
            state.connection = ConnectionStatus::Disconnected {
                reason: format!("daemon startup failed: bridge thread: {error}"),
            };
            state.visible_error = Some(VisibleError {
                title: "Daemon bridge unavailable".to_owned(),
                message: format!("The desktop bridge thread could not start: {error}"),
            });
        }
    }
}

/// `AppSpec::poll` hook. It only drains nonblocking in-memory channels and therefore never
/// blocks rendering on network, agent, daemon, or plugin work.
pub(crate) fn poll(state: &mut State, _seconds: f64, tx: &mut Tx) -> bool {
    if !state.live_mode {
        return false;
    }
    let mut changed = false;
    let mut stick_timeline_to_bottom = false;
    loop {
        let next = state
            .bridge_events
            .as_ref()
            .map(std::sync::mpsc::Receiver::try_recv);
        let event = match next {
            Some(Ok(event)) => event,
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => break,
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                state.connection = ConnectionStatus::Disconnected {
                    reason: "daemon bridge stopped unexpectedly".to_owned(),
                };
                state.fail_in_flight_plugin_requests(
                    "The daemon bridge stopped before a response arrived",
                );
                state.plugin_runtime_snapshots.clear();
                changed = true;
                break;
            }
        };
        changed = true;
        match event {
            BridgeEvent::ConnectionChanged(status) => {
                let connected = matches!(status, ConnectionStatus::Connected { .. });
                let disconnected_reason = match &status {
                    ConnectionStatus::Disconnected { reason } => Some(reason.clone()),
                    _ => None,
                };
                state.connection = status;
                if connected {
                    state.notify_selected_agent();
                    state.notify_plugin_workspace();
                } else if let Some(reason) = disconnected_reason {
                    state.fail_in_flight_plugin_requests(&format!(
                        "The daemon connection was lost before a response arrived: {reason}"
                    ));
                    state.plugin_runtime_snapshots.clear();
                }
            }
            BridgeEvent::Directory { workspaces } => {
                if state.replace_live_workspaces(workspaces) {
                    state.notify_selected_agent();
                }
                state.notify_plugin_workspace();
            }
            BridgeEvent::AgentTimelineHistory { agent_id, entries } => {
                if state.merge_live_agent_history(&agent_id, entries) {
                    stick_timeline_to_bottom = true;
                }
            }
            BridgeEvent::AgentTimeline { agent_id, entry } => {
                if state.append_live_agent_entry(&agent_id, entry) {
                    stick_timeline_to_bottom = true;
                }
            }
            BridgeEvent::AgentPermissionRequested { agent_id, request } => {
                state.upsert_live_permission(&agent_id, &request);
            }
            BridgeEvent::AgentPermissionResolved {
                agent_id,
                permission_id,
            } => {
                state.resolve_live_permission(&agent_id, &permission_id);
            }
            BridgeEvent::PluginList { plugins } => {
                state.replace_live_plugins(plugins);
            }
            BridgeEvent::PluginActionFinished {
                plugin_id,
                action,
                outcome,
            } => {
                state.finish_plugin_action(&plugin_id, action, outcome);
            }
            BridgeEvent::PluginLogsLoaded { plugin_id, entries } => {
                state.replace_plugin_logs(&plugin_id, entries);
            }
            BridgeEvent::PluginLogsFailed {
                plugin_id,
                code,
                message,
            } => {
                state.fail_plugin_logs(&plugin_id, code, message);
            }
            BridgeEvent::PluginPanelsUpdated { plugins } => {
                state.replace_plugin_runtime_snapshots(plugins);
            }
            BridgeEvent::Error { title, message } => {
                state.visible_error = Some(VisibleError { title, message });
            }
        }
    }
    if stick_timeline_to_bottom {
        tx.scroll_to_bottom("timeline-scroll");
    }
    changed
}

/// Bounded application-quit cleanup. The wait itself happens on a short-lived waiter thread, not
/// the Rune UI thread; Rune also enforces the outer cleanup deadline.
pub(crate) fn quit_cleanup(state: &mut State, cleanup: QuitCleanup, _tx: &mut Tx) {
    if let Some(commands) = state.bridge_commands.take() {
        let _ = commands.send(BridgeCommand::Shutdown);
    }
    state.bridge_events.take();
    if let Some(done) = state.bridge_done.take() {
        std::thread::spawn(move || {
            let _ = done.recv_timeout(QUIT_WAIT);
            cleanup.finish();
        });
    } else {
        cleanup.finish();
    }
}
