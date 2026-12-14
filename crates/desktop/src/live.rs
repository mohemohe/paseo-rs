//! Rune-facing glue for the desktop daemon bridge.
//!
//! This module contains no network or daemon work. It only installs the bridge during the real
//! app startup path, drains already-produced bridge events in `AppSpec::poll`, and hands bounded
//! quit cleanup to a waiter thread.

use std::time::Duration;

use rune::{QuitCleanup, Tx, Waker};

use crate::bridge::{self, BridgeCommand, BridgeEvent, BridgeOptions};
use crate::state::{ConnectionStatus, State, TimelineKind, VisibleError};
use crate::{composer, editors, sidebar_actions};

const QUIT_WAIT: Duration = Duration::from_secs(3);

/// `AppSpec::setup` hook for the real desktop app. Headless/scene tooling never installs this
/// hook; the `is_headless` guard is retained as a second line of defense.
pub(crate) fn setup(state: &mut State, waker: Waker) {
    if rune::is_headless() || state.live_mode {
        return;
    }
    state.enter_live_mode();
    state.compose.set_waker(waker.clone());
    state.editors = editors::detect_editors();
    state.preferred_editor = state.editors.first().map(|editor| editor.id.clone());
    let options = BridgeOptions::default();
    state.set_layout_store_path(options.home.join("desktop-layout.json"));
    match bridge::spawn(options, waker) {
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
pub(crate) fn poll(state: &mut State, seconds: f64, tx: &mut Tx) -> bool {
    if !state.live_mode {
        return sidebar_actions::poll_history(state, tx);
    }
    let mut changed = composer::drain_picked_files(state);
    changed |= composer::poll_thumbnail_errors(&mut state.compose);
    changed |= crate::sidebar_rows::poll_finder(state, tx);
    changed |= crate::sidebar_actions::poll_editor_launches(state);
    if !state.pending_editors.is_empty() {
        tx.wake_after(Duration::from_millis(50));
    }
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
                const STOPPED: &str = "daemon bridge stopped unexpectedly";
                state.connection = ConnectionStatus::Disconnected {
                    reason: STOPPED.to_owned(),
                };
                state.fail_pending_fork();
                state.fail_tab_archives(STOPPED);
                state.fail_in_flight_sidebar_requests(STOPPED);
                state.permission_responses.clear();
                state.bridge_events = None;
                composer::fail_in_flight(state, STOPPED);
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
            BridgeEvent::ServerIdentity {
                agent_history_search,
                archived_agents_filter,
                server_id,
                endpoint,
            } => {
                state.connect_layout(&server_id, &endpoint);
                state.history_controls.search_supported = agent_history_search;
                state.row_actions.archived_agents_filter = archived_agents_filter;
            }
            BridgeEvent::ConnectionChanged(status) => {
                let connected = matches!(status, ConnectionStatus::Connected { .. });
                let disconnected_reason = match &status {
                    ConnectionStatus::Disconnected { reason } => Some(reason.clone()),
                    _ => None,
                };
                state.permission_responses.clear();
                state.connection = status;
                if connected {
                    composer::retry_message_images(state);
                    state.notify_selected_agent();
                    state.notify_plugin_workspace();
                    composer::ensure_draft_controls(state);
                } else if let Some(reason) = disconnected_reason {
                    state.fail_pending_fork();
                    composer::fail_in_flight(state, &reason);
                    state.fail_in_flight_plugin_requests(&format!(
                        "The daemon connection was lost before a response arrived: {reason}"
                    ));
                    state.plugin_runtime_snapshots.clear();
                    state.fail_tab_archives(&reason);
                    state.fail_in_flight_sidebar_requests(&reason);
                }
            }
            BridgeEvent::AgentArchiveFinished { agent_id, error } => {
                state.finish_tab_archive(&agent_id, error);
            }
            BridgeEvent::WorkspaceAction(event) => crate::sidebar_rows::handle(state, event, tx),
            BridgeEvent::Directory { mut workspaces } => {
                crate::sidebar_archive::filter_directory(state, &mut workspaces);
                if state.replace_live_workspaces(workspaces) {
                    state.notify_selected_agent();
                }
                crate::sidebar_rows::reconcile(state);
                crate::sidebar_archive::reconcile(state);
                sidebar_actions::open_created_workspace_if_listed(state);
                composer::select_pending_agent(state);
                sidebar_actions::reconcile_history_open(state, None);
                composer::ensure_draft_controls(state);
                state.notify_plugin_workspace();
            }
            BridgeEvent::Projects { projects } => {
                state.projects = projects;
            }
            BridgeEvent::WorkspacePinFinished {
                workspace_id,
                error,
            } => {
                sidebar_actions::finish_workspace_pin(state, &workspace_id, error);
            }
            BridgeEvent::WorkspaceCreated { workspace_id } => {
                sidebar_actions::workspace_created(state, &workspace_id);
                state.notify_plugin_workspace();
            }
            BridgeEvent::WorkspaceCreateFailed { message } => {
                sidebar_actions::workspace_create_failed(state, message);
            }
            BridgeEvent::History {
                request_id,
                entries,
                next,
            } => sidebar_actions::finish_history(state, &request_id, entries, next),
            BridgeEvent::HistoryFailed {
                request_id,
                message,
            } => sidebar_actions::history_failed(state, &request_id, message),
            BridgeEvent::HistoryRefreshed { request_id } => {
                sidebar_actions::reconcile_history_open(state, Some(&request_id))
            }
            BridgeEvent::UsageReports { reports } => {
                state.usage_reports = reports;
                state.usage_error = None;
            }
            BridgeEvent::UsageFailed { message } => {
                state.usage_error = Some(message);
            }
            BridgeEvent::GitActionFinished {
                workspace_id,
                action,
                error,
            } => {
                sidebar_actions::finish_git_action(state, &workspace_id, action, error);
            }
            BridgeEvent::AgentTimelineHistory { agent_id, entries } => {
                composer::load_message_thumbnails(state, &entries);
                let prompts = entries.iter().any(|entry| entry.kind == TimelineKind::User);
                if state.merge_live_agent_history(&agent_id, entries) {
                    stick_timeline_to_bottom = true;
                }
                if prompts {
                    composer::forget_recorded_sends(state);
                }
            }
            BridgeEvent::AgentTimelineReset {
                agent_id,
                keep_epoch,
                keep_after,
            } => {
                state.clear_live_agent_timeline(&agent_id, keep_epoch.as_deref(), keep_after);
            }
            BridgeEvent::AgentTimeline { agent_id, entry } => {
                composer::load_message_thumbnails(state, std::slice::from_ref(&entry));
                let prompt = entry.kind == TimelineKind::User;
                if state.append_live_agent_entry(&agent_id, entry) {
                    stick_timeline_to_bottom = true;
                }
                if prompt {
                    composer::forget_recorded_sends(state);
                }
            }
            BridgeEvent::AgentThoughtFinished { agent_id } => {
                state.finish_thought(&agent_id);
            }
            BridgeEvent::AgentTurnMetrics {
                agent_id,
                turn_id,
                metrics,
            } => {
                state.finish_thought(&agent_id);
                state.complete_turn_metrics(agent_id, turn_id, metrics);
            }
            BridgeEvent::ForkContextFinished { request_id, result } => {
                state.finish_fork(&request_id, result);
            }
            BridgeEvent::ForkWorkspaceCreated {
                workspace_id,
                draft_id,
                created_workspace_id,
                agent_id,
            } => {
                composer::fork_workspace_created(
                    state,
                    &workspace_id,
                    &draft_id,
                    &created_workspace_id,
                    &agent_id,
                );
            }
            BridgeEvent::AgentPermissionRequested { agent_id, request } => {
                state.finish_thought(&agent_id);
                state.upsert_live_permission(&agent_id, &request);
            }
            BridgeEvent::PermissionResponseFailed {
                agent_id,
                permission_id,
            } => {
                state.permission_responses.remove(&(agent_id, permission_id));
            }
            BridgeEvent::AgentPermissionResolved {
                agent_id,
                permission_id,
            } => {
                state.finish_thought(&agent_id);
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
            BridgeEvent::ProvidersLoaded { catalog } => {
                composer::catalog_loaded(state, catalog);
            }
            BridgeEvent::ProvidersFailed { message } => {
                eprintln!("paseo-desktop: the provider catalogue could not be read: {message}");
                composer::catalog_failed(state);
            }
            BridgeEvent::DraftControlsFailed {
                workspace_id,
                draft_id,
                model,
            } => {
                composer::draft_controls_failed(state, &workspace_id, &draft_id, model);
            }
            BridgeEvent::MessageSendFinished { send_id, accepted } => {
                composer::message_send_finished(state, send_id, accepted);
            }
            BridgeEvent::DraftControlsLoaded {
                workspace_id,
                draft_id,
                model,
                toggles,
            } => {
                composer::draft_controls_loaded(state, &workspace_id, &draft_id, model, toggles);
            }
            BridgeEvent::AgentConfigFinished {
                agent_id,
                seq,
                error,
                notice,
            } => {
                composer::finish_config_change(state, &agent_id, seq, error, notice);
            }
            BridgeEvent::MessageImageLoaded { path, bytes } => {
                composer::finish_message_image(state, path, Some(bytes));
            }
            BridgeEvent::MessageImageFailed { path } => {
                composer::finish_message_image(state, path, None);
            }
            BridgeEvent::FileUploadFinished {
                attachment_id,
                result,
            } => {
                composer::upload_finished(state, attachment_id, result);
            }
            BridgeEvent::AgentCreated {
                workspace_id,
                draft_id,
                agent_id,
            } => {
                composer::agent_created(state, &workspace_id, &draft_id, &agent_id);
            }
            BridgeEvent::AgentCreateFailed {
                workspace_id,
                draft_id,
                message,
                agent_id_spent,
            } => {
                composer::agent_create_failed(
                    state,
                    &workspace_id,
                    &draft_id,
                    message,
                    agent_id_spent,
                );
            }
        }
    }
    // Apply queued directory updates before expiring pending history opens.
    changed |= sidebar_actions::poll_history(state, tx);
    if stick_timeline_to_bottom {
        tx.scroll_to_bottom("timeline-scroll");
    }
    composer::retry_failed_requests(state, seconds, tx);
    if composer::expire_notice(state, seconds, tx) {
        changed = true;
    }
    if sidebar_actions::expire_git_successes(state, seconds, tx) {
        changed = true;
    }
    if state.turn_overlay.expire(seconds) {
        changed = true;
    }
    if tick_running_elapsed(state, tx) {
        changed = true;
    }
    changed |= crate::sidebar_archive::tick(state, tx);
    state.flush_layout();
    changed
}

/// While the selected agent's turn runs from a prompt whose time is known, redraws the working
/// indicator's elapsed time each second, as upstream's `LiveElapsed` ticks.
fn tick_running_elapsed(state: &mut State, tx: &mut Tx) -> bool {
    let timed = state.selected_agent().is_some_and(|agent| {
        agent.turn_running()
            && agent
                .timeline
                .iter()
                .rev()
                .find(|row| row.kind == crate::state::TimelineKind::User)
                .is_some_and(|row| row.timestamp.is_some())
    });
    if !timed {
        return false;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    let until_next = u64::try_from(1_000 - now_ms.rem_euclid(1_000)).unwrap_or(1_000);
    tx.wake_after(Duration::from_millis(until_next));
    let second = now_ms.div_euclid(1_000);
    if second == state.elapsed_second {
        return false;
    }
    state.elapsed_second = second;
    true
}

/// Bounded application-quit cleanup. The wait itself happens on a short-lived waiter thread, not
/// the Rune UI thread; Rune also enforces the outer cleanup deadline.
pub(crate) fn quit_cleanup(state: &mut State, cleanup: QuitCleanup, _tx: &mut Tx) {
    state.flush_layout();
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
