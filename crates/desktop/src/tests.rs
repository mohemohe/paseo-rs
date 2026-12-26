//! Headless Runtime tests for the deterministic desktop MVP.

use rune::accesskit::Toggled;
use rune::{Env, Key, KeyEvent, Mods, Runtime, TextEdit};

use crate::bridge::{BridgeCommand, BridgeEvent};
use crate::scenes;
use crate::state::{
    ActiveTab, AgentStatus, MockOutgoingAction, Page, PluginActionKind, PluginActionOutcome,
    PluginActionStatus, PluginEvent, PluginLogEntry, PluginLogStream, SettingsSection, ShellMenu,
    State, ThemePreference, TimelineEntry, TimelineKind, TimelinePosition, Workspace,
    interrupt_selected_agent, reload_plugin, sample_permission, select_agent, select_plugin,
    toggle_plugin,
};
use crate::{spec, view};

#[path = "../tests/support/rune_gpu.rs"]
mod rune_gpu;

pub(crate) fn runtime(state: State) -> Runtime<State> {
    Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0))
}

/// Opens `agent_id` as a user does: its workspace's sidebar row, then its tab.
fn open_agent(rt: &mut Runtime<State>, agent_id: &str) {
    let workspace_id = rt
        .state
        .workspaces
        .iter()
        .find(|workspace| workspace.agents.iter().any(|agent| agent.id == agent_id))
        .map(|workspace| workspace.id.clone())
        .unwrap_or_else(|| panic!("no workspace holds {agent_id}"));
    if rt.state.selected_workspace != workspace_id {
        rt.click(&format!("workspace-{workspace_id}"));
    }
    rt.click(&format!("tab-{agent_id}"));
}

/// Opens the mock counter plugin panel from the tab rail's "+" menu.
fn open_counter_tab(rt: &mut Runtime<State>) {
    rt.click("new-tab-button");
    rt.click("new-tab-plugin-local-example-counter");
    assert!(rt.find("plugin-counter-panel").is_some());
}

fn type_text(rt: &mut Runtime<State>, value: &str) {
    for ch in value.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(1.0 / 60.0);
    }
}

fn prompt_submissions(state: &State) -> Vec<(&str, &str, &str)> {
    state
        .outgoing_actions
        .iter()
        .filter_map(|action| match action {
            MockOutgoingAction::PromptSubmitted {
                workspace_id,
                agent_id,
                prompt,
            } => Some((workspace_id.as_str(), agent_id.as_str(), prompt.as_str())),
            _ => None,
        })
        .collect()
}

fn respond_to_permission(state: &mut State, approved: bool) {
    use paseo_protocol::AgentPermissionResponse::*;
    let response = if approved {
        Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        }
    } else {
        Deny {
            selected_action_id: None,
            message: Some("Denied by user".into()),
            interrupt: None,
        }
    };
    crate::state::respond_to_permission(
        state,
        &("agent-claude".into(), "perm-001".into()),
        "test",
        response,
    );
}

fn pending_permission_state() -> State {
    let mut state = State::default();
    scenes::pending_permission_scene(&mut state);
    state
}

fn pending_permission_state_with_empty_workspace() -> State {
    let mut state = pending_permission_state();
    state.workspaces.push(Workspace {
        id: "ws-empty".to_owned(),
        name: "empty workspace".to_owned(),
        project_name: "empty".to_owned(),
        path: "/workspaces/empty".to_owned(),
        agents: Vec::new(),
        // Pinned, so the 固定済み section keeps it in view above the project groups.
        pinned_at: Some("2026-12-12T00:00:00Z".to_owned()),
        ..Workspace::default()
    });
    state
}

#[test]
fn default_headless_state_keeps_mock_data_and_has_no_bridge_channels() {
    let state = State::default();
    assert!(!state.live_mode);
    assert!(state.bridge_commands.is_none());
    assert!(state.bridge_events.is_none());
    assert!(state.bridge_done.is_none());
    assert!(
        state
            .workspaces
            .iter()
            .any(|workspace| workspace.id == "ws-paseo")
    );
    assert!(
        state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .any(|agent| agent.id == "agent-claude")
    );
    assert!(!state.workspaces.is_empty());
}

#[test]
fn live_prompt_submission_uses_bridge_without_mock_echo() {
    let mut rt = runtime(State::default());
    let (commands, received) = std::sync::mpsc::channel();
    rt.update(move |state, _| {
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state
            .selected_composer_mut()
            .replace_text("hello live".to_owned());
    });

    rt.update(crate::composer::submit);

    match received.try_recv() {
        Ok(BridgeCommand::SendMessage(message)) => {
            assert_eq!(message.agent_id, "agent-claude");
            assert_eq!(message.text, "hello live");
            assert_eq!(message.behavior, crate::composer::SendBehavior::Steer);
            assert!(message.images.is_empty() && message.attachments.is_empty());
        }
        other => panic!("expected a live prompt bridge command, got {other:?}"),
    }
    assert!(rt.state.outgoing_actions.is_empty());
    assert!(
        !rt.state
            .selected_agent()
            .expect("selected agent")
            .timeline
            .iter()
            .any(|entry| entry.body == "hello live")
    );
}

#[test]
fn live_permission_response_blocks_duplicates_until_failure_resolution_or_disconnect() {
    let mut state = State::default();
    let permission = sample_permission(&state);
    state.workspaces[0].agents[0]
        .pending_permissions
        .push(permission.clone());
    let (commands, received) = std::sync::mpsc::channel();
    let (events, incoming) = std::sync::mpsc::channel();
    state.live_mode = true;
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(incoming);
    let mut rt = runtime(state);
    let check_buttons = |rt: &mut Runtime<State>, enabled| {
        rt.frame(0.0);
        for key in [
            "permission-approve-12:agent-claude-perm-001",
            "permission-deny-12:agent-claude-perm-001",
        ] {
            let button = rt
                .elements()
                .into_iter()
                .find(|el| el.key.as_deref() == Some(key))
                .unwrap();
            assert_eq!(button.focusable, enabled);
        }
    };
    let deliver = |rt: &mut Runtime<State>, event| {
        events.send(event).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.0);
    };
    check_buttons(&mut rt, true);
    rt.click("permission-approve-12:agent-claude-perm-001");
    check_buttons(&mut rt, false);
    rt.update(|state, _| {
        respond_to_permission(state, true);
        respond_to_permission(state, false);
    });
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::RespondPermission {
            response: paseo_protocol::AgentPermissionResponse::Allow { .. },
            ..
        })
    ));
    assert!(received.try_recv().is_err());

    deliver(
        &mut rt,
        BridgeEvent::PermissionResponseFailed {
            agent_id: permission.agent_id.clone(),
            permission_id: permission.id.clone(),
        },
    );
    check_buttons(&mut rt, true);
    let next_non_terminal = || {
        received
            .try_iter()
            .find(|cmd| !matches!(cmd, BridgeCommand::Terminal(_)))
    };
    assert!(matches!(
        next_non_terminal(),
        Some(BridgeCommand::Heartbeat(_))
    ));
    rt.click("permission-deny-12:agent-claude-perm-001");
    assert!(matches!(
        next_non_terminal(),
        Some(BridgeCommand::RespondPermission {
            response: paseo_protocol::AgentPermissionResponse::Deny { .. },
            ..
        })
    ));
    check_buttons(&mut rt, false);
    deliver(
        &mut rt,
        BridgeEvent::AgentPermissionResolved {
            agent_id: permission.agent_id.clone(),
            permission_id: permission.id.clone(),
        },
    );
    assert!(rt.state.permission_responses.is_empty());
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_none()
    );

    deliver(
        &mut rt,
        BridgeEvent::AgentPermissionRequested {
            agent_id: permission.agent_id.clone(),
            request: permission,
        },
    );
    rt.click("permission-approve-12:agent-claude-perm-001");
    check_buttons(&mut rt, false);
    deliver(
        &mut rt,
        BridgeEvent::ConnectionChanged(crate::state::ConnectionStatus::Disconnected {
            reason: "offline".into(),
        }),
    );
    assert!(rt.state.permission_responses.is_empty());
}

#[test]
fn live_permission_response_uses_bridge_without_mock_action_log() {
    let mut rt = runtime(State::default());
    let permission = sample_permission(&rt.state);
    let (commands, received) = std::sync::mpsc::channel();
    rt.update(move |state, _| {
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.workspaces[0].agents[0]
            .pending_permissions
            .push(permission);
    });

    rt.update(|state, _| respond_to_permission(state, true));

    match received.try_recv() {
        Ok(BridgeCommand::RespondPermission {
            agent_id,
            permission_id,
            response,
        }) => {
            assert_eq!(agent_id, "agent-claude");
            assert_eq!(permission_id, "perm-001");
            assert!(matches!(
                response,
                paseo_protocol::AgentPermissionResponse::Allow { .. }
            ));
        }
        other => panic!("expected a live permission bridge command, got {other:?}"),
    }
    assert!(
        !rt.state
            .outgoing_actions
            .iter()
            .any(|action| matches!(action, MockOutgoingAction::PermissionResponded { .. }))
    );
}

#[test]
fn live_interrupt_uses_bridge_without_mock_action_log() {
    let mut rt = runtime(State::default());
    let (commands, received) = std::sync::mpsc::channel();
    rt.update(move |state, _| {
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.workspaces[0].agents[0].status = AgentStatus::Streaming;
    });

    rt.update(|state, _| interrupt_selected_agent(state));

    match received.try_recv() {
        Ok(BridgeCommand::InterruptAgent { agent_id }) => {
            assert_eq!(agent_id, "agent-claude");
        }
        other => panic!("expected a live interrupt bridge command, got {other:?}"),
    }
    assert!(
        !rt.state
            .outgoing_actions
            .iter()
            .any(|action| matches!(action, MockOutgoingAction::InterruptRequested { .. }))
    );
    assert_eq!(
        rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::Streaming),
        "live interrupt delivery is confirmed by daemon stream events, not optimistic mock state"
    );
}

#[test]
fn live_plugin_actions_use_bridge_commands_and_mock_mode_is_unchanged() {
    let mut rt = runtime(State::default());
    let (commands, received) = std::sync::mpsc::channel();
    rt.update(move |state, _| {
        state.live_mode = true;
        state.bridge_commands = Some(commands);
    });

    rt.update(|state, _| toggle_plugin(state, "local-example"));
    match received.try_recv() {
        Ok(BridgeCommand::DisablePlugin { plugin_id }) => {
            assert_eq!(plugin_id, "local-example");
        }
        other => panic!("expected a live disable bridge command, got {other:?}"),
    }
    assert!(
        rt.state
            .plugins
            .iter()
            .find(|plugin| plugin.id.as_str() == "local-example")
            .expect("plugin")
            .enabled,
        "live disable must wait for the daemon-refreshed list"
    );
    assert!(
        rt.state
            .plugin_actions
            .get("local-example")
            .map(|action| &action.status)
            == Some(&PluginActionStatus::InFlight)
    );

    rt.update(|state, _| {
        state.finish_plugin_action(
            "local-example",
            PluginActionKind::Disable,
            PluginActionOutcome::Succeeded,
        );
        state.plugins[0].enabled = false;
        toggle_plugin(state, "local-example");
    });
    match received.try_recv() {
        Ok(BridgeCommand::EnablePlugin { plugin_id }) => {
            assert_eq!(plugin_id, "local-example");
        }
        other => panic!("expected a live enable bridge command, got {other:?}"),
    }

    rt.update(|state, _| {
        state.finish_plugin_action(
            "local-example",
            PluginActionKind::Enable,
            PluginActionOutcome::Succeeded,
        );
        reload_plugin(state, "local-example");
    });
    match received.try_recv() {
        Ok(BridgeCommand::ReloadPlugin { plugin_id }) => {
            assert_eq!(plugin_id, "local-example");
        }
        other => panic!("expected a live reload bridge command, got {other:?}"),
    }

    rt.update(|state, _| {
        state.finish_plugin_action(
            "local-example",
            PluginActionKind::Reload,
            PluginActionOutcome::Succeeded,
        );
        select_plugin(state, "local-example");
    });
    match received.try_recv() {
        Ok(BridgeCommand::FetchPluginLogs { plugin_id }) => {
            assert_eq!(plugin_id, "local-example");
        }
        other => panic!("expected a live plugin-logs bridge command, got {other:?}"),
    }
    assert!(rt.state.outgoing_actions.is_empty());

    let mut mock = State::default();
    toggle_plugin(&mut mock, "local-example");
    reload_plugin(&mut mock, "local-example");
    assert!(
        !mock
            .plugins
            .iter()
            .find(|plugin| plugin.id.as_str() == "local-example")
            .expect("plugin")
            .enabled
    );
    assert!(mock.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PluginEnabledSet { plugin_id, enabled: false }
            if plugin_id.as_str() == "local-example"
    )));
    assert!(mock.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PluginReloadRequested { plugin_id } if plugin_id.as_str() == "local-example"
    )));
}

#[test]
fn plugin_log_tail_is_bounded_to_the_newest_100_entries() {
    let mut state = State::default();
    let entries: Vec<PluginLogEntry> = (0..105)
        .map(|sequence| PluginLogEntry {
            sequence,
            timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
            stream: PluginLogStream::Stdout,
            message: format!("log {sequence}"),
        })
        .collect();

    state.replace_plugin_logs("local-example", entries);

    let entries = state
        .plugin_logs
        .get("local-example")
        .expect("bounded plugin logs");
    assert_eq!(entries.len(), 100);
    assert_eq!(entries.first().map(|entry| entry.sequence), Some(5));
    assert_eq!(entries.last().map(|entry| entry.sequence), Some(104));
}

/// A daemon row of the default state's `agent-claude` timeline at `epoch`/`seq`: an assistant
/// message of its own (`m{seq}`), so consecutive rows never fold into one.
fn daemon_row(epoch: &str, seq: u64) -> TimelineEntry {
    TimelineEntry {
        id: format!("agent-claude-{epoch}-{seq}"),
        kind: TimelineKind::Assistant,
        title: "Claude".to_owned(),
        body: format!("row {seq}"),
        time: "00:00:00".to_owned(),
        position: Some(Box::new(TimelinePosition {
            epoch: epoch.to_owned(),
            seq,
            seq_end: seq,
            covers: Vec::new(),
        })),
        message_id: Some(format!("m{seq}")),
        ..TimelineEntry::default()
    }
}

/// A chunk of the assistant message `message` at `epoch`/`seq`.
fn daemon_chunk(epoch: &str, seq: u64, message: &str, text: &str) -> TimelineEntry {
    TimelineEntry {
        body: text.to_owned(),
        message_id: Some(message.to_owned()),
        ..daemon_row(epoch, seq)
    }
}

fn daemon_rows(epoch: &str, seqs: std::ops::RangeInclusive<u64>) -> Vec<TimelineEntry> {
    seqs.map(|seq| daemon_row(epoch, seq)).collect()
}

fn agent_timeline_ids(state: &State) -> Vec<String> {
    state
        .selected_agent()
        .expect("selected agent")
        .timeline
        .iter()
        .map(|entry| entry.id.clone())
        .collect()
}

fn agent_timeline_seqs(state: &State) -> Vec<u64> {
    state
        .selected_agent()
        .expect("selected agent")
        .timeline
        .iter()
        .map(|entry| entry.position.as_ref().expect("daemon row").seq)
        .collect()
}

fn live_agent_state() -> State {
    let mut state = State::default();
    assert_eq!(state.selected_agent, "agent-claude");
    assert!(state.clear_live_agent_timeline("agent-claude", None, None));
    state
}

/// Reselecting an agent reads history that holds rows produced while it was unselected after the
/// rows already cached; they are merged in sequence order, not in front of the cached rows.
#[test]
fn catch_up_history_merges_newer_rows_after_cached_rows_in_sequence_order() {
    let mut state = live_agent_state();
    state.merge_live_agent_history("agent-claude", daemon_rows("epoch-a", 1..=3), false);
    // A live row that arrived before the history read was applied.
    state.append_live_agent_entry("agent-claude", daemon_row("epoch-a", 6));

    state.merge_live_agent_history("agent-claude", daemon_rows("epoch-a", 1..=5), false);

    assert_eq!(agent_timeline_seqs(&state), (1..=6).collect::<Vec<_>>());
}

/// A projected history row can stand for several live rows (upstream's stream coalescing folds
/// a reply's chunks into one row). When the first chunk is already shown, the full row replaces
/// it instead of being ignored as a duplicate, and live rows outside its coverage stay after it.
#[test]
fn projected_history_row_replaces_the_live_rows_it_covers() {
    let mut state = live_agent_state();
    state.append_live_agent_entry("agent-claude", daemon_chunk("epoch-a", 5, "m1", "Hel"));
    state.append_live_agent_entry("agent-claude", daemon_chunk("epoch-a", 6, "m1", "lo world"));
    // The live chunks of one message are shown as one row.
    assert_eq!(agent_timeline_seqs(&state), vec![5]);
    state.append_live_agent_entry(
        "agent-claude",
        daemon_chunk("epoch-a", 7, "m2", "next reply"),
    );

    let mut projected = daemon_chunk("epoch-a", 5, "m1", "Hello world");
    if let Some(position) = projected.position.as_mut() {
        position.covers = vec![(5, 6)];
    }
    state.merge_live_agent_history("agent-claude", vec![projected], false);

    let bodies: Vec<&str> = state
        .selected_agent()
        .expect("selected agent")
        .timeline
        .iter()
        .map(|entry| entry.body.as_str())
        .collect();
    assert_eq!(bodies, vec!["Hello world", "next reply"]);
    assert_eq!(agent_timeline_seqs(&state), vec![5, 7]);
}

/// Upstream answers a projected row on every catch-up page one of its source seqs falls in, at its
/// original anchor: a tool call started on one page and completed on the next is read twice. It
/// is shown once, at its anchor, with the later (completed) projection.
#[test]
fn history_row_read_on_two_pages_is_merged_once_at_its_anchor() {
    let mut state = live_agent_state();
    state.merge_live_agent_history("agent-claude", daemon_rows("epoch-a", 1..=2), false);

    let mut running = daemon_row("epoch-a", 3);
    running.body = "Tool call running".to_owned();
    let mut completed = daemon_row("epoch-a", 3);
    completed.body = "Tool call completed".to_owned();
    if let Some(position) = completed.position.as_mut() {
        position.covers = vec![(3, 3), (6, 6)];
    }
    let mut history = vec![running];
    history.extend(daemon_rows("epoch-a", 4..=5));
    history.push(completed);
    history.push(daemon_row("epoch-a", 7));
    state.merge_live_agent_history("agent-claude", history, false);

    assert_eq!(agent_timeline_seqs(&state), vec![1, 2, 3, 4, 5, 7]);
    let tool = &state.selected_agent().expect("selected agent").timeline[2];
    assert_eq!(tool.body, "Tool call completed");
}

/// A reset that keeps an epoch only above a seq drops the cached rows of that epoch at or below
/// it (a catch-up could not resume from them) and keeps the newer live rows.
#[test]
fn reset_keeping_rows_after_a_seq_drops_the_cached_rows_up_to_it() {
    let mut state = live_agent_state();
    state.merge_live_agent_history("agent-claude", daemon_rows("epoch-a", 1..=3), false);
    state.append_live_agent_entry("agent-claude", daemon_row("epoch-a", 9));

    state.clear_live_agent_timeline("agent-claude", Some("epoch-a"), Some(3));

    assert_eq!(agent_timeline_seqs(&state), vec![9]);
}

/// When the merged timeline exceeds its cap, the oldest rows are dropped and the newly read rows
/// are kept.
#[test]
fn catch_up_history_over_the_cap_keeps_the_newest_rows() {
    let mut state = live_agent_state();
    state.merge_live_agent_history("agent-claude", daemon_rows("epoch-a", 1..=1_000), false);

    state.merge_live_agent_history("agent-claude", daemon_rows("epoch-a", 996..=1_005), false);

    assert_eq!(agent_timeline_seqs(&state), (6..=1_005).collect::<Vec<_>>());
    let page = &state.timeline_pages["agent-claude"];
    assert_eq!(page.start_cursor.as_ref().unwrap().seq, 6);
    assert!(page.has_older);
}

#[test]
fn timeline_paging_uses_the_oldest_cursor_and_rejects_obsolete_replies() {
    let mut state = live_agent_state();
    let (commands, sent) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let id = "agent-claude";
    let cursor = |seq| paseo_protocol::AgentTimelineCursor {
        epoch: "epoch-a".into(),
        seq,
    };
    let page = state.timeline_pages.entry(id.into()).or_default();
    assert!(page.finish(None, Some(cursor(81)), true));
    assert!(page.finish(None, Some(cursor(201)), false));
    assert!(state.load_older_timeline());
    assert!(!state.load_older_timeline());
    let BridgeCommand::FetchOlderTimeline {
        agent_id,
        cursor: before,
        request_id,
    } = sent.try_recv().unwrap()
    else {
        panic!("expected older page")
    };
    assert_eq!(agent_id, id);
    assert_eq!(before, cursor(81));
    assert!(sent.try_recv().is_err());
    let page = state.timeline_pages.get_mut(id).unwrap();
    assert!(!page.finish(Some(request_id + 1), Some(cursor(1)), false));
    assert_eq!(page.older_request, Some(request_id));
    assert!(page.finish(Some(request_id), Some(cursor(41)), true));
    assert_eq!(page.start_cursor, Some(cursor(41)));
    assert!(state.load_older_timeline());
    let request = state.timeline_pages[id].older_request.unwrap();
    state.clear_live_agent_timeline(id, None, None);
    let page = state.timeline_pages.get_mut(id).unwrap();
    assert!(!page.finish(Some(request), Some(cursor(1)), false));
    assert!(page.start_cursor.is_none());
    assert!(!page.has_older);
}

#[test]
fn timeline_passive_pane_pages_its_own_history() {
    use crate::state::PaneDirection::{Left, Right};
    use crate::state::TimelineViewport;
    let mut state = live_agent_state();
    assert!(state.split_pane(Right));
    assert!(state.focus_adjacent_pane(Left));
    assert!(state.move_active_tab_to_adjacent_pane(Right));
    state.live_mode = true;
    let focused = "agent-claude";
    let passive = "agent-review";
    assert_eq!(state.selected_agent, focused);
    assert!(!state.clear_live_agent_timeline(passive, None, None));
    let cursor = |seq| paseo_protocol::AgentTimelineCursor {
        epoch: "b".into(),
        seq,
    };
    for (id, seq) in [(focused, 81), (passive, 3)] {
        state
            .timeline_pages
            .get_mut(id)
            .unwrap()
            .finish(None, Some(cursor(seq)), true);
    }
    state.merge_live_agent_history(passive, daemon_rows("b", 3..=4), false);
    let (commands, sent) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut pos = rune::ScrollPos::default();
    pos.viewport[1] = 500.0;
    state.timeline_pages[passive]
        .viewport
        .set(TimelineViewport::measured(pos));
    assert!(state.poll_timeline_viewport());
    assert!(!state.load_older_timeline_for(passive));
    let BridgeCommand::FetchOlderTimeline {
        agent_id,
        cursor: before,
        request_id,
    } = sent.try_recv().unwrap()
    else {
        panic!("expected passive history request");
    };
    assert_eq!(agent_id, passive);
    assert_eq!(before, cursor(3));
    assert!(sent.try_recv().is_err());
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_events = Some(received);
    events
        .send(BridgeEvent::AgentTimelineHistory {
            agent_id,
            epoch: Some("b".into()),
            retirements: vec![],
            active_segment_start_seq: None,
            start_cursor: Some(cursor(1)),
            has_older: false,
            older_request: Some(request_id),
            entries: daemon_rows("b", 1..=2),
        })
        .unwrap();
    let mut rt = runtime(state);
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
        assert_eq!(state.selected_agent, focused);
        assert_eq!(state.timeline_pages[focused].start_cursor, Some(cursor(81)));
        assert!(state.timeline_pages[focused].older_request.is_none());
        assert!(agent_timeline_seqs(state).is_empty());
        assert_eq!(state.timeline_pages[passive].start_cursor, Some(cursor(1)));
        assert!(!state.load_older_timeline_for(passive));
        let rows = &state.agent_by_id_mut(passive).unwrap().timeline;
        let seqs: Vec<_> = rows
            .iter()
            .map(|r| r.position.as_ref().unwrap().seq)
            .collect();
        assert_eq!(seqs, [1, 2, 3, 4]);
    });
}

#[test]
fn timeline_underfill_waits_for_layout_and_failed_older_page_retries_the_same_cursor() {
    use crate::state::{TimelineLoad, TimelineViewport};
    let mut state = live_agent_state();
    let id = "agent-claude";
    let (commands, sent) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let cursor = paseo_protocol::AgentTimelineCursor {
        epoch: "a".into(),
        seq: 12,
    };
    state
        .timeline_pages
        .get_mut(id)
        .unwrap()
        .finish(None, Some(cursor.clone()), true);
    assert!(!state.poll_timeline_viewport());
    let mut pos = rune::ScrollPos::default();
    pos.viewport[1] = 500.0;
    let viewport = state.timeline_pages[id].viewport.clone();
    viewport.set(TimelineViewport::measured(pos));
    assert!(state.poll_timeline_viewport());
    assert!(!state.poll_timeline_viewport());
    let request = state.timeline_pages[id].older_request;
    state.timeline_pages.get_mut(id).unwrap().failed(request);
    assert!(!state.poll_timeline_viewport());
    state.retry_timeline();
    assert_eq!(state.timeline_pages[id].status(), TimelineLoad::Retrying);
    let retry = state.timeline_pages[id].older_request;
    assert_ne!(retry, request);
    for request_id in [request.unwrap(), retry.unwrap()] {
        assert_eq!(
            sent.try_recv().unwrap(),
            BridgeCommand::FetchOlderTimeline {
                agent_id: id.into(),
                cursor: cursor.clone(),
                request_id,
            }
        );
    }
    assert!(
        state
            .timeline_pages
            .get_mut(id)
            .unwrap()
            .finish(retry, None, false)
    );
    assert!(!state.timeline_pages[id].has_older);
    assert_eq!(state.timeline_pages[id].status(), TimelineLoad::Idle);
    pos.max[1] = 600.0;
    assert!(TimelineViewport::measured(pos).unwrap().near_top);
    pos.offset[1] = 500.0;
    assert!(TimelineViewport::measured(pos).unwrap().near_top);
    pos.offset[1] = 501.0;
    assert!(!TimelineViewport::measured(pos).unwrap().near_top);
}

#[test]
fn a_turn_shown_from_its_middle_is_read_back_to_its_prompt_without_scrolling() {
    use crate::state::TimelineViewport;
    let mut state = live_agent_state();
    let id = "agent-claude";
    let (commands, sent) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let turn = |seqs: std::ops::RangeInclusive<u64>| {
        let mut rows = daemon_rows("a", seqs);
        for row in &mut rows {
            row.turn_id = Some("t1".into());
        }
        rows
    };
    let cursor = |seq| {
        Some(paseo_protocol::AgentTimelineCursor {
            epoch: "a".into(),
            seq,
        })
    };
    // At the bottom of a long page: nothing asks for older rows but the turn.
    let mut bottom = rune::ScrollPos::default();
    bottom.viewport[1] = 500.0;
    bottom.max[1] = 5_000.0;
    bottom.offset[1] = 5_000.0;
    let viewport = state.timeline_pages[id].viewport.clone();
    let page = state.timeline_pages.get_mut(id).unwrap();
    page.finish(None, cursor(41), true);
    state.merge_live_agent_history(id, turn(41..=80), false);
    viewport.set(TimelineViewport::measured(bottom));
    assert!(state.poll_timeline_viewport());
    let request = state.timeline_pages[id].older_request;
    assert!(matches!(
        sent.try_recv(),
        Ok(BridgeCommand::FetchOlderTimeline { cursor, .. }) if cursor.seq == 41
    ));
    let page = state.timeline_pages.get_mut(id).unwrap();
    // The prompt is loaded now. The page also holds the end of the turn before it, which waits
    // for the reader.
    assert!(page.finish(request, cursor(2), true));
    let mut older = turn(11..=40);
    older[0].kind = TimelineKind::User;
    let mut before = turn(2..=10);
    for row in &mut before {
        row.turn_id = Some("t0".into());
    }
    before.append(&mut older);
    state.merge_live_agent_history(id, before, true);
    viewport.set(TimelineViewport::measured(bottom));
    assert!(!state.poll_timeline_viewport());
    assert!(sent.try_recv().is_err());
}

#[test]
fn an_open_work_group_stays_open_when_an_older_page_adds_calls_to_it() {
    let mut state = live_agent_state();
    state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseTurns;
    let id = "agent-claude";
    let calls = |seqs: std::ops::RangeInclusive<u64>| {
        let mut rows = daemon_rows("a", seqs);
        for row in &mut rows {
            row.kind = TimelineKind::Tool;
            row.turn_id = Some("t1".into());
        }
        rows
    };
    state.merge_live_agent_history(id, calls(11..=20), false);
    let group = |seq| format!("work-agent-claude-a-{seq}");
    state.timeline_expanded.insert(group(11));
    state.merge_live_agent_history(id, calls(1..=10), true);
    assert!(state.timeline_expanded.contains(&group(1)));
}

#[test]
fn timeline_prepend_at_exact_top_preserves_the_message_and_live_rows_do_not_pull_it_away() {
    check_timeline_prepend(41);
}

#[test]
fn timeline_prepend_holds_partially_visible_message_at_nonzero_offset() {
    check_timeline_prepend(42);
}

fn check_timeline_prepend(visible: u64) {
    let mut state = live_agent_state();
    let id = "agent-claude";
    state.live_mode = true;
    let (commands, sent) = std::sync::mpsc::channel();
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(received);
    let send_page = |first, last, request| {
        events
            .send(BridgeEvent::AgentTimelineHistory {
                epoch: None,
                retirements: vec![],
                active_segment_start_seq: None,
                agent_id: id.into(),
                entries: daemon_rows("a", first..=last),
                start_cursor: Some(paseo_protocol::AgentTimelineCursor {
                    epoch: "a".into(),
                    seq: first,
                }),
                has_older: first > 1,
                older_request: request,
            })
            .unwrap();
    };
    let poll = |rt: &mut Runtime<State>| {
        rt.update(|s, tx| {
            crate::live::poll(s, 0.0, tx);
        });
        // settle_all explicitly pins every chat viewport. Step normal frames instead.
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
    };
    let mut rt = runtime(state);
    send_page(41, 70, None);
    poll(&mut rt);
    poll(&mut rt);
    assert!(rt.find("scroll-to-bottom-button").is_none());
    rt.update(|_, tx| tx.scroll_to_instant("timeline-scroll", 0.0, 0.0));
    rt.frame(0.0);
    let key = format!("timeline-entry-agent-claude-a-{visible}");
    let first_y = |rt: &Runtime<State>| rt.presented(&key).unwrap().0[1];
    if visible != 41 {
        let offset = first_y(&rt) - rt.presented("timeline-scroll").unwrap().0[1] + 2.0;
        assert!(offset > 0.0 && offset <= 96.0, "{offset}");
        rt.update(|_, tx| tx.scroll_to_instant("timeline-scroll", 0.0, offset));
        rt.frame(0.0);
    }
    let y = first_y(&rt);
    poll(&mut rt);
    assert!(
        (first_y(&rt) - y).abs() < 1.0,
        "spinner moved the first message"
    );
    assert!(rt.find("timeline-loading-older").is_some());
    assert!(rt.find("scroll-to-bottom-button").is_some());
    let request = sent
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::FetchOlderTimeline { request_id, .. } => Some(request_id),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        rt.state.timeline_pages[id].first_row.clone(),
        Some(format!("stream-agent-claude-a-{visible}"))
    );
    send_page(1, 40, Some(request));
    poll(&mut rt);
    assert!(
        (first_y(&rt) - y).abs() < 1.0,
        "prepend: {} vs {y}",
        first_y(&rt)
    );
    assert!(rt.find("timeline-loading-older").is_none());
    events
        .send(BridgeEvent::AgentTimeline {
            agent_id: id.into(),
            entry: daemon_row("a", 71),
        })
        .unwrap();
    poll(&mut rt);
    assert!((first_y(&rt) - y).abs() < 1.0);
    rt.click("scroll-to-bottom-button");
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    poll(&mut rt);
    assert!(rt.find("scroll-to-bottom-button").is_none());
    assert!(!rt.state.timeline_pages[id].viewport.get().unwrap().away);
    events
        .send(BridgeEvent::AgentTimeline {
            agent_id: id.into(),
            entry: daemon_row("a", 72),
        })
        .unwrap();
    poll(&mut rt);
    assert!(!rt.state.timeline_pages[id].viewport.get().unwrap().away);
}

#[test]
fn timeline_retry_is_scoped_disabled_and_finishes_on_empty_history() {
    let mut state = live_agent_state();
    state.live_mode = true;
    let (commands, sent) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_events = Some(received);
    let mut rt = runtime(state);
    let id = "agent-claude".to_owned();
    let mut send = |event| {
        events.send(event).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.0);
    };
    send(BridgeEvent::AgentTimelineLoading {
        agent_id: id.clone(),
    });
    send(BridgeEvent::AgentTimelineFailed {
        agent_id: id.clone(),
        older_request: None,
    });
    assert!(rt.find("agent-initial-fill").is_none());
    let next_non_terminal = || {
        sent.try_iter()
            .find(|cmd| !matches!(cmd, BridgeCommand::Terminal(_)))
    };
    assert!(matches!(
        next_non_terminal(),
        Some(BridgeCommand::Heartbeat(_))
    ));
    rt.click("agent-timeline-sync-retry");
    assert_eq!(
        next_non_terminal().unwrap(),
        BridgeCommand::RetryTimeline {
            agent_id: id.clone()
        }
    );
    assert_eq!(
        rt.state.timeline_pages[&id].status(),
        crate::state::TimelineLoad::Retrying
    );
    rt.state.retry_timeline();
    assert!(sent.try_recv().is_err());
    events
        .send(BridgeEvent::AgentTimelineHistory {
            epoch: None,
            retirements: vec![],
            active_segment_start_seq: None,
            agent_id: id,
            entries: vec![],
            start_cursor: None,
            has_older: false,
            older_request: None,
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.0);
    assert!(rt.find("agent-initial-fill").is_none());
    assert!(rt.find("agent-timeline-sync-retry").is_none());
}

#[test]
fn saved_rows_are_drawn_until_the_host_is_read_and_changes_are_saved_again() {
    let mut state = live_agent_state();
    state.live_mode = true;
    let id = "agent-claude";
    state.active_host = Some("srv".into());
    state.agent_by_id_mut(id).unwrap().timeline.clear();
    let (commands, sent) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_events = Some(received);
    let mut rt = runtime(state);
    let mut rows = daemon_rows("a", 3..=5);
    rows[2].streaming = true;
    let start = paseo_protocol::AgentTimelineCursor {
        epoch: "a".into(),
        seq: 3,
    };
    let saved = crate::timeline_cache::SavedTimeline {
        active_segment_start_seq: Some(4),
        ..crate::timeline_cache::SavedTimeline::new(id, &rows, &start, true)
    };
    let send = |rt: &mut Runtime<State>, event| {
        events.send(event).unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.0);
    };
    let saves = || {
        sent.try_iter()
            .filter_map(|command| match command {
                BridgeCommand::SaveTimeline {
                    server_id,
                    timeline,
                } => Some((server_id, timeline.end, timeline.active_segment_start_seq)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    send(&mut rt, BridgeEvent::AgentTimelineSaved(Box::new(saved)));
    send(
        &mut rt,
        BridgeEvent::AgentTimelineLoading {
            agent_id: id.into(),
        },
    );
    assert_eq!(agent_timeline_seqs(&rt.state), [3, 4, 5]);
    assert!(!rt.state.selected_agent().unwrap().timeline[2].streaming);
    assert!(rt.find("timeline-sync-status").is_some());
    assert!(rt.find("agent-initial-fill").is_none());
    send(
        &mut rt,
        BridgeEvent::AgentTimelineHistory {
            epoch: Some("a".into()),
            retirements: vec![],
            active_segment_start_seq: None,
            agent_id: id.into(),
            entries: daemon_rows("a", 6..=7),
            start_cursor: Some(paseo_protocol::AgentTimelineCursor {
                epoch: "a".into(),
                seq: 6,
            }),
            has_older: true,
            older_request: None,
        },
    );
    assert!(rt.find("timeline-sync-status").is_none());
    assert_eq!(agent_timeline_seqs(&rt.state), [3, 4, 5, 6, 7]);
    let page = &rt.state.timeline_pages[id];
    assert_eq!(
        (page.start_cursor.clone(), page.has_older),
        (Some(start), true)
    );
    assert!(saves().is_empty(), "a change is saved a moment later");
    std::thread::sleep(std::time::Duration::from_millis(1_050));
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    assert_eq!(saves(), [("srv".to_owned(), 7, Some(4))]);
}

#[test]
fn rewind_filters_late_history_and_live_rows_without_losing_local_or_updated_rows() {
    let mut state = live_agent_state();
    let agent = "agent-claude";
    let mut rows = daemon_rows("a", 1..=3);
    rows[0].position.as_mut().unwrap().seq_end = 4;
    rows.push(TimelineEntry {
        id: "local".into(),
        kind: TimelineKind::User,
        ..Default::default()
    });
    state.merge_live_agent_history(agent, rows, false);
    let cut = paseo_protocol::AgentTimelineRetirement {
        seq: 5,
        retire_from_seq: 2,
    };
    state.apply_timeline_retirements(agent, "a", &[cut]);
    state.merge_live_agent_history(agent, daemon_rows("a", 2..=3), true);
    state.append_live_agent_entry(agent, daemon_row("a", 4));
    assert_eq!(agent_timeline_ids(&state), ["agent-claude-a-1", "local"]);
    state.clear_live_agent_timeline(agent, Some("b"), None);
    state.append_live_agent_entry(agent, daemon_row("b", 2));
    assert_eq!(agent_timeline_seqs(&state), [2]);
}

#[test]
fn rewind_history_event_applies_retirements_and_segment_boundary() {
    let mut state = live_agent_state();
    state.live_mode = true;
    let agent = "agent-claude";
    state.merge_live_agent_history(agent, daemon_rows("a", 1..=3), false);
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_events = Some(received);
    events
        .send(BridgeEvent::AgentTimelineHistory {
            agent_id: agent.into(),
            epoch: Some("a".into()),
            retirements: vec![paseo_protocol::AgentTimelineRetirement {
                seq: 4,
                retire_from_seq: 2,
            }],
            active_segment_start_seq: Some(1),
            start_cursor: None,
            has_older: false,
            older_request: None,
            entries: daemon_rows("a", 5..=6),
        })
        .unwrap();
    let mut rt = runtime(state);
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    assert_eq!(agent_timeline_seqs(&rt.state), [1, 5, 6]);
    assert_eq!(
        rt.state.timeline_pages[agent].active_segment_start_seq,
        Some(1)
    );
}

/// A reset that retires an old epoch keeps the live rows of the new epoch, which the history read
/// of that epoch does not contain; the history then merges before them.
#[test]
fn epoch_reset_keeps_new_epoch_live_rows_and_merges_history_before_them() {
    let mut state = live_agent_state();
    state.live_mode = true;
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_events = Some(received);
    for event in [
        BridgeEvent::AgentTimelineHistory {
            epoch: None,
            retirements: vec![],
            active_segment_start_seq: None,
            agent_id: "agent-claude".to_owned(),
            start_cursor: None,
            has_older: false,
            older_request: None,
            entries: daemon_rows("epoch-a", 1..=2),
        },
        BridgeEvent::AgentTimeline {
            agent_id: "agent-claude".to_owned(),
            entry: daemon_row("epoch-b", 2),
        },
        BridgeEvent::AgentTimelineReset {
            agent_id: "agent-claude".to_owned(),
            keep_epoch: Some("epoch-b".to_owned()),
            keep_after: None,
        },
        BridgeEvent::AgentTimelineHistory {
            epoch: None,
            retirements: vec![],
            active_segment_start_seq: None,
            agent_id: "agent-claude".to_owned(),
            start_cursor: None,
            has_older: false,
            older_request: None,
            entries: daemon_rows("epoch-b", 1..=1),
        },
    ] {
        events.send(event).expect("queue bridge event");
    }

    let mut rt = runtime(state);
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });

    assert_eq!(
        agent_timeline_ids(&rt.state),
        vec!["agent-claude-epoch-b-1", "agent-claude-epoch-b-2"]
    );
}

fn service_url_dialog() -> Runtime<State> {
    let app = spec();
    let mut state = State::default();
    let (_, apply) = app
        .scenes
        .iter()
        .find(|s| s.0 == "workspace-scripts")
        .unwrap();
    apply(&mut state);
    state.settings.service_url_behavior = crate::preferences::ServiceUrlBehavior::Ask;
    let mut rt = runtime(state);
    rt.on_key = app.on_key;
    rt.frame(0.);
    rt.click("workspace-service-open-api");
    rt.frame(0.);
    assert!(rt.state.service_url_prompt.is_some());
    rt
}

#[test]
fn workspace_scripts_service_url_blocks_shortcuts_and_returns_to_origin() {
    let mut rt = service_url_dialog();
    let origin = rt.state.selected_workspace.clone();
    rt.key(KeyEvent {
        key: Key::Command(']'),
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.);
    assert_eq!(rt.state.selected_workspace, origin);

    let other = rt
        .state
        .workspaces
        .iter()
        .find(|ws| ws.id != origin)
        .unwrap()
        .id
        .clone();
    crate::state::select_workspace(&mut rt.state, &other);
    rt.frame(0.);
    assert_eq!(rt.state.selected_workspace, other);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.);
    assert!(rt.state.service_url_prompt.is_none());
    assert_eq!(rt.state.selected_workspace, origin);
    assert_eq!(rt.state.browsers.len(), 1);
}

#[test]
fn workspace_scripts_service_url_tab_reaches_both_choices() {
    let mut rt = service_url_dialog();
    let mut external = false;
    let mut internal = false;
    for _ in 0..4 {
        rt.key(KeyEvent::from(Key::Tab));
        rt.frame(0.);
        rt.update(|_, tx| {
            external |= tx.focus_within("service-url-external");
            internal |= tx.focus_within("service-url-in-app");
        });
    }
    assert!(external && internal);
}

#[test]
fn workspace_scripts_service_url_escape_remembers_external() {
    use crate::preferences::ServiceUrlBehavior;
    let mut rt = service_url_dialog();
    let url = rt.state.service_url_prompt.as_ref().unwrap().url.clone();
    rt.click("service-url-remember");
    rt.frame(0.);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(0.);
    assert!(rt.state.service_url_prompt.is_none());
    assert_eq!(
        rt.state.outgoing_actions,
        vec![MockOutgoingAction::ExternalUrlRequested { url }]
    );
    assert_eq!(
        rt.state.prefs.app_settings().service_url_behavior,
        ServiceUrlBehavior::External
    );
}

#[test]
fn workspace_scripts_service_url_choices() {
    use crate::preferences::ServiceUrlBehavior::*;
    let app = spec();
    let (_, apply) = app
        .scenes
        .iter()
        .find(|s| s.0 == "workspace-scripts")
        .unwrap();
    for (initial, choice, remember) in [
        (External, External, false),
        (InApp, InApp, false),
        (Ask, InApp, false),
        (Ask, External, false),
        (Ask, InApp, true),
        (Ask, External, true),
    ] {
        let mut state = State::default();
        apply(&mut state);
        state.settings.service_url_behavior = initial;
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "192.168.1.5:6767".into(),
        };
        let mut rt = runtime(state);
        rt.frame(0.);
        rt.click("workspace-service-open-api");
        rt.frame(0.);
        assert_eq!(rt.find("service-url-in-app").is_some(), initial == Ask);
        if initial == Ask {
            assert!(rt.state.browsers.is_empty());
            assert!(rt.state.outgoing_actions.is_empty());
            if remember {
                rt.click("service-url-remember");
            }
            rt.click(if choice == InApp {
                "service-url-in-app"
            } else {
                "service-url-external"
            });
            assert_eq!(
                rt.state.prefs.app_settings().service_url_behavior,
                if remember { choice } else { Ask }
            );
        }
        assert!(rt.state.service_url_prompt.is_none());
        let url = "http://192.168.1.5:8080";
        if choice == InApp {
            assert_eq!(rt.state.browsers.values().next().unwrap().url, url);
            assert!(rt.state.outgoing_actions.is_empty());
        } else {
            assert!(rt.state.browsers.is_empty());
            assert_eq!(
                rt.state.outgoing_actions,
                vec![MockOutgoingAction::ExternalUrlRequested { url: url.into() }]
            );
        }
    }
}

#[test]
fn workspace_scripts_open_remote_service_in_system_browser() {
    let mut state = State::default();
    let app = spec();
    let (_, apply) = app
        .scenes
        .iter()
        .find(|s| s.0 == "workspace-scripts")
        .unwrap();
    apply(&mut state);
    state.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "192.168.1.5:6767".into(),
    };
    state.live_mode = true;
    state.settings.service_url_behavior = crate::preferences::ServiceUrlBehavior::External;
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("workspace-service-open-api");
    rt.frame(0.0);
    assert_eq!(rt.take_url_requests(), ["http://192.168.1.5:8080"]);
    assert!(rt.state.open_menu.is_none());
}

#[test]
fn all_named_scenes_are_registered_and_render_deterministically() {
    let app = spec();
    let names: Vec<&str> = app.scenes.iter().map(|scene| scene.0).collect();
    assert_eq!(
        names,
        [
            "default",
            "external-link-prompt",
            "split-panes",
            "explorer-files",
            "explorer-pull-request",
            "explorer-changes",
            "working-diff",
            "explorer-search",
            "file-tab",
            "file-markdown",
            "explorer-rename",
            "session-streaming",
            "timeline-lightbox",
            "timeline-image",
            "timeline-history-error",
            "timeline-initial-loading",
            "timeline-scroll-to-bottom",
            "timeline-find",
            "timeline-outline",
            "timeline-tools",
            "timeline-cards",
            "timeline-thinking",
            "timeline-collapsed-turn",
            "timeline-long-prompt",
            "timeline-peer-message",
            "turn-stats",
            "context-details",
            "pending-permission",
            "plugin-counter",
            "live-plugin-panel",
            "plugin-provider-icons",
            "plugin-greeting-screen",
            "plugin-footer",
            "plugin-sidebar-popover",
            "plugin-sidebar-view",
            "browser",
            "disconnected",
            "visible-error",
            "onboarding",
            "settings",
            "settings-plugin-theme",
            "settings-host-picker",
            "settings-connected-hosts",
            "settings-add-host",
            "settings-add-host-direct",
            "settings-add-host-link",
            "settings-devices",
            "settings-devices-access",
            "settings-devices-invite",
            "settings-devices-invite-link",
            "settings-mcp-server",
            "settings-mcp-server-connect",
            "mcp-server-approval",
            "host-refusal",
            "settings-agent-profiles",
            "settings-remote-daemon",
            "settings-remote-projects",
            "settings-remote-plugins",
            "provider-detail",
            "provider-account",
            "settings-plugins",
            "history",
            "schedules-empty",
            "schedules-list",
            "schedules-mixed",
            "schedules-form",
            "schedules-ended",
            "schedules-details",
            "schedules-logs",
            "command-center",
            "command-center-plugins",
            "command-center-archived",
            "import-session",
            "composer-attachments",
            "composer-workspace-file",
            "quit-unsaved",
            "update-ready",
            "composer-forge-picker",
            "composer-autocomplete",
            "composer-tracks",
            "composer-plugin-popover",
            "header-plugin-buttons",
            "composer-plugin-tooltip",
            "file-panel-picker",
            "composer-subagents",
            "composer-queue",
            "composer-provider-switch",
            "composer-cancelling",
            "provider-toast",
            "model-menu",
            "mode-menu",
            "git-menu",
            "sidebar-row-menu",
            "sidebar-display-menu",
            "sidebar-badges",
            "sidebar-label-create",
            "sidebar-selection",
            "sidebar-archived",
            "archive-confirm",
            "add-project",
            "new-workspace-form",
            "new-workspace-form-plugin-items",
            "new-workspace-form-ref-picker",
            "setup-completed",
            "setup-failed",
            "workspace-scripts",
        ]
    );

    for (name, apply) in app.scenes.iter().copied() {
        let mut state = State::default();
        apply(&mut state);
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert!(rt.find("paseo-root").is_some(), "{name} renders the root");
        if name.starts_with("settings") || matches!(name, "provider-detail" | "provider-account") {
            assert!(rt.find("settings-back").is_some(), "{name} can go back");
            assert!(rt.find("settings-sidebar").is_some());
            assert!(rt.find("navigation-pane").is_none());
            assert!(rt.find("workspace-header").is_none());
            assert!(rt.find("workspace-tabs").is_none());
            if name == "settings" {
                assert!(rt.find("settings-general").is_some(), "{name} opens 一般");
                assert!(rt.find("settings-app-version").is_none());
                assert!(rt.find("plugin-panel").is_none());
            } else if name == "settings-plugins" {
                assert!(
                    rt.find("plugin-panel").is_some(),
                    "{name} renders plugin settings"
                );
                assert!(rt.find("plugin-card-local-example").is_some());
                assert!(rt.find("plugin-failed-scratch-notes").is_some());
                assert!(rt.find("plugin-error-scratch-notes").is_some());
                assert!(rt.find("plugin-detail-local-example").is_none());
                assert!(rt.find("plugin-chevron-local-example").is_some());
            } else {
                let expected = match name {
                    "settings-plugin-theme" => "settings-theme-catppuccin/theme/latte",
                    "settings-host-picker" => "settings-host-option-self",
                    "provider-detail" => "provider-detail",
                    "provider-account" => "provider-sign-in-answer",
                    "settings-connected-hosts" => "connected-host-add",
                    "settings-add-host" => "add-host-method-pair-link",
                    "settings-add-host-direct" => "connected-host-connection",
                    "settings-add-host-link" => "connected-host-link",
                    "settings-devices" => "settings-devices",
                    "settings-devices-access" => "settings-devices",
                    "settings-devices-invite" | "settings-devices-invite-link" => {
                        "settings-devices"
                    }
                    "settings-mcp-server" | "settings-mcp-server-connect" => "settings-mcp-server",
                    "settings-agent-profiles" => "settings-agent-profiles",
                    "settings-remote-daemon" => "settings-daemon",
                    "settings-remote-projects" => "settings-projects",
                    "settings-remote-plugins" => "plugin-remote-list",
                    _ => panic!("unhandled settings scene {name}"),
                };
                assert!(rt.find(expected).is_some(), "{name} renders {expected}");
            }
            continue;
        }
        assert!(
            rt.find("navigation-pane").is_some(),
            "{name} renders navigation"
        );
        if name == "mcp-server-approval" {
            assert!(rt.find("mcp-approval-approve").is_some());
            continue;
        }
        if name == "plugin-greeting-screen" {
            assert!(rt.find("plugin-screen").is_some());
            assert!(rt.find("workspace-tabs").is_none());
            continue;
        }
        if name == "split-panes" {
            assert!(rt.find("pane-0-workspace-tabs").is_some());
            assert!(rt.find("pane-1-workspace-tabs").is_some());
            assert!(rt.find("pane-0-timeline-scroll").is_some());
            assert!(rt.find("plugin-counter-panel").is_some());
            assert!(rt.find("pane-0-composer-box").is_some());
            continue;
        }
        if name.starts_with("schedules-") {
            assert!(rt.find("schedules-pane").is_some());
            continue;
        }
        if name == "history" {
            assert!(rt.find("history-pane").is_some(), "{name} renders 履歴");
            assert!(rt.find("history-list").is_some());
            assert!(rt.find("workspace-header").is_none());
            continue;
        }
        if name.starts_with("new-workspace-form") {
            assert!(rt.find("new-workspace-form").is_some());
            assert!(rt.find("workspace-tabs").is_none());
            assert!(rt.find("timeline-scroll").is_none());
            continue;
        }
        if name == "command-center" {
            assert!(rt.find("command-center").is_some(), "{name} renders 検索");
            assert!(rt.find("command-center-workspace-ws-paseo").is_none());
            let recent = rt
                .elements()
                .iter()
                .filter(|element| {
                    element
                        .key
                        .as_deref()
                        .is_some_and(|key| key.starts_with("command-center-workspace-"))
                })
                .count();
            assert_eq!(recent, 3);
        }
        assert!(
            rt.find("workspace-header").is_some(),
            "{name} renders the header"
        );
        assert!(
            rt.find("workspace-tabs").is_some(),
            "{name} renders the tab rail"
        );
        assert!(
            rt.find("plugin-panel").is_none(),
            "{name} has no permanent plugin pane"
        );
        let plugin_tab = matches!(
            name,
            "plugin-counter" | "live-plugin-panel" | "plugin-provider-icons"
        );
        let setup_tab = matches!(name, "setup-completed" | "setup-failed");
        assert_eq!(rt.find("workspace-setup-panel").is_some(), setup_tab);
        let file_tab = matches!(
            name,
            "file-tab" | "file-markdown" | "quit-unsaved" | "file-panel-picker"
        );
        assert_eq!(
            rt.find("timeline-scroll").is_some(),
            !plugin_tab && !setup_tab && !file_tab && !matches!(name, "working-diff" | "browser"),
            "{name} renders the timeline only on agent tabs"
        );
        assert_eq!(rt.find("file-panel").is_some(), file_tab);
        assert_eq!(
            rt.find("working-diff-header-src/lib.rs").is_some(),
            name == "working-diff"
        );
        assert_eq!(
            rt.find("explorer").is_some(),
            name.starts_with("explorer-")
                || matches!(name, "file-tab" | "file-markdown" | "working-diff")
        );
        assert_eq!(
            rt.find("explorer-draft").is_some(),
            name == "explorer-rename"
        );
        match name {
            "composer-queue" => {
                assert!(rt.find("composer-queue").is_some());
                assert!(rt.find("queue-edit-queued-2").is_some());
                assert!(rt.find("queue-edit-queued-3").is_none());
                assert!(rt.find("queue-send-queued-3").is_some());
                assert!(rt.find("queue-cancel-queued-3").is_some());
                assert!(rt.find("queue-row-queued-1").is_some());
                rt.update(|state, _| {
                    let owner = state.selected_agent.clone();
                    let agent = state.agent_by_id_mut(&owner).unwrap();
                    agent.timeline.push(TimelineEntry {
                        id: "delivered".into(),
                        kind: TimelineKind::User,
                        turn_id: Some("accepted".into()),
                        client_message_id: Some("queued-1".into()),
                        ..TimelineEntry::default()
                    });
                });
                rt.frame(1.0 / 60.0);
                assert!(rt.find("queue-row-queued-1").is_none());
                rt.click("queue-edit-queued-2");
                assert!(rt.find("queue-row-queued-2").is_none());
                assert!(rt.state.composer.text.starts_with("添付のサンプル"));
            }
            "composer-tracks" => {
                assert!(rt.find("composer-track-scroll").is_some());
                assert!(rt.find("composer-subagents-pill").is_some());
                assert!(rt.find("composer-background-pill").is_some());
            }
            "composer-plugin-popover" => {
                assert!(rt.find("composer-tasks-pill").is_some());
                assert!(
                    rt.find("composer-plugin-pill-checks-countdown-body")
                        .is_some()
                );
            }
            "composer-plugin-tooltip" => {
                assert!(rt.find("composer-plugin-pill-checks-tps-tooltip").is_some());
            }
            "file-markdown" => assert!(rt.find("markdown-front-matter").is_some()),
            "file-panel-picker" => assert!(rt.find("file-panel-use").is_some()),
            "composer-subagents" => {
                assert!(rt.find("provider-row-research").is_some());
                assert!(rt.find("subagents-archive-finished").is_some());
            }
            "composer-cancelling" => assert!(rt.find("interrupt-spinner").is_some()),
            "timeline-find" => {
                assert!(rt.find("timeline-find-input").is_some());
                assert!(rt.find("timeline-find-active").is_some());
            }
            "timeline-outline" => assert!(rt.find("chat-outline-preview").is_some()),
            "timeline-history-error" => assert!(rt.find("agent-timeline-sync-retry").is_some()),
            "timeline-initial-loading" => assert!(rt.find("agent-initial-fill").is_some()),
            "timeline-scroll-to-bottom" => assert!(rt.find("scroll-to-bottom-button").is_some()),
            "session-streaming" => assert!(rt.elements().iter().any(|element| {
                element
                    .key
                    .as_deref()
                    .is_some_and(|key| key.starts_with("stream-indicator-"))
            })),
            "pending-permission" => assert!(
                rt.find("permission-approve-12:agent-claude-perm-001")
                    .is_some()
            ),
            "plugin-counter" => {
                assert_eq!(rt.state.counter.value, 7);
                assert!(rt.find("plugin-counter-panel").is_some());
                assert!(rt.find("tab-plugin-local-example-counter").is_some());
            }
            "browser" => {
                assert!(rt.find("browser-tab").is_some());
                assert!(rt.find("browser-open").is_some());
            }
            "live-plugin-panel" => {
                assert!(rt.find("live-plugin-panels").is_some());
                assert!(rt.find("live-plugin-panel-local-example-counter").is_some());
                assert!(rt.find("root-panel-0-heading").is_some());
                assert!(rt.find("root-panel-1-status").is_some());
                assert!(rt.find("root-panel-2-increment").is_some());
                let elements = rt.elements();
                let text_at = |key: &str| {
                    elements
                        .iter()
                        .find(|element| element.key.as_deref() == Some(key))
                        .and_then(|element| element.text.as_deref())
                };
                assert_eq!(
                    text_at("root-panel-0-heading"),
                    Some("Workspace plugin panel")
                );
                assert_eq!(
                    text_at("root-panel-1-status"),
                    Some("RPC counter: 0\nThe RPC has not run yet.")
                );
                assert!(rt.state.bridge_commands.is_none());
            }
            "disconnected" | "visible-error" => assert!(rt.find("visible-error").is_some()),
            _ => {}
        }
    }
}

#[test]
fn navigation_composer_submission_and_interrupt_use_mock_state() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);

    assert_eq!(rt.state.selected_workspace, "ws-paseo");
    assert_eq!(rt.state.selected_agent, "agent-claude");

    assert!(rt.find("workspace-ws-plugins").is_some());
    open_agent(&mut rt, "agent-counter");
    assert_eq!(rt.state.selected_workspace, "ws-plugins");
    assert_eq!(rt.state.selected_agent, "agent-counter");

    assert!(rt.find("workspace-ws-paseo").is_some());
    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
    assert_eq!(rt.state.selected_agent, "agent-claude");

    rt.click("composer");
    type_text(&mut rt, "hello");
    assert_eq!(rt.state.composer.text, "hello");

    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);

    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PromptSubmitted { workspace_id, agent_id, prompt }
            if workspace_id.as_str() == "ws-paseo" && agent_id.as_str() == "agent-claude" && prompt.as_str() == "hello"
    )));
    assert_eq!(rt.state.composer.text, "");
    let agent = rt.state.selected_agent().expect("selected agent");
    assert_eq!(agent.status, AgentStatus::Streaming);
    assert!(agent.timeline.iter().any(|entry| entry.body == "hello"));
    assert!(
        agent
            .timeline
            .iter()
            .any(|entry| entry.body.contains("not sent to a daemon"))
    );

    rt.click("interrupt");
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::InterruptRequested { workspace_id, agent_id }
            if workspace_id.as_str() == "ws-paseo" && agent_id.as_str() == "agent-claude"
    )));
    assert_eq!(
        rt.state.selected_agent().expect("selected agent").status,
        AgentStatus::Idle
    );
    assert!(
        rt.state
            .selected_agent()
            .expect("selected agent")
            .timeline
            .iter()
            .all(|entry| !entry.streaming)
    );

    rt.click("composer");
    type_text(&mut rt, "again");
    rt.click("send");
    let prompt_actions = rt
        .state
        .outgoing_actions
        .iter()
        .filter(|action| matches!(action, MockOutgoingAction::PromptSubmitted { .. }))
        .count();
    assert_eq!(prompt_actions, 2);
}

#[test]
fn shell_sidebar_tabs_and_settings_navigation_stay_in_ui_state() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);

    // The titlebar toggle hides the sidebar; the header then carries the toggle.
    rt.click("sidebar-toggle");
    assert!(!rt.state.sidebar_open);
    assert!(rt.find("navigation-pane").is_none());
    rt.click("sidebar-toggle");
    assert!(rt.state.sidebar_open);
    assert!(rt.find("navigation-pane").is_some());

    // ⌘B flips the sidebar when no control claims it.
    let command_b = KeyEvent {
        key: Key::Command('b'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    };
    rt.update(|state, tx| assert!(crate::on_key(state, &command_b, tx)));
    assert!(!rt.state.sidebar_open);
    rt.update(|state, tx| assert!(crate::on_key(state, &command_b, tx)));
    assert!(rt.state.sidebar_open);

    // A draft agent tab shows the new-agent state; closing it returns to the agent.
    rt.click("new-tab-button");
    assert_eq!(rt.state.open_menu, Some(ShellMenu::NewTab));
    rt.click("new-tab-agent");
    assert_eq!(rt.state.open_menu, None);
    assert!(rt.find("new-agent-title").is_some());
    assert!(rt.find("timeline-scroll").is_none());
    rt.click("tab-new-agent-1-close");
    assert_eq!(rt.state.active_tab, ActiveTab::Agent);
    assert!(rt.find("timeline-scroll").is_some());

    // Plugin panel tabs belong to the workspace they were opened in.
    open_counter_tab(&mut rt);
    rt.click("workspace-ws-plugins");
    assert!(rt.find("tab-plugin-local-example-counter").is_none());
    rt.click("workspace-ws-paseo");
    assert!(rt.find("tab-plugin-local-example-counter").is_some());
    assert!(matches!(rt.state.active_tab, ActiveTab::Other(_)));
    assert!(rt.find("plugin-counter-panel").is_some());

    // Settings replaces the shell on its 一般 section; plugins live under ホスト → プラグイン, and
    // "戻る" restores the shell as it was.
    rt.click("sidebar-settings");
    assert_eq!(rt.state.page, Page::Settings);
    assert_eq!(rt.state.settings_section, SettingsSection::General);
    assert!(rt.find("navigation-pane").is_none());
    assert!(rt.find("workspace-tabs").is_none());
    assert!(rt.find("settings-general").is_some());
    assert!(rt.find("plugin-card-local-example").is_none());
    rt.click("settings-nav-plugins");
    assert_eq!(rt.state.settings_section, SettingsSection::Plugins);
    assert!(rt.find("plugin-card-local-example").is_some());
    rt.click("settings-back");
    assert_eq!(rt.state.page, Page::Workspace);
    assert!(rt.find("plugin-counter-panel").is_some());
    assert!(rt.state.outgoing_actions.is_empty());
}

#[test]
fn workspace_menu_toggles_and_copies_the_workspace_path() {
    let clipboard = rune::clipboard::memory();
    let mut rt = runtime(State::default());
    rt.use_clipboard(&clipboard);
    rt.frame(0.0);
    let info = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key) && !element.exiting)
    };

    assert!(info(&rt, "workspace-menu-copy-path").is_none());
    let trigger = info(&rt, "workspace-menu-button").expect("workspace menu trigger");
    assert_eq!(trigger.role, "button");
    assert_eq!(trigger.label.as_deref(), Some("ワークスペースアクション"));

    // The trigger toggles the menu.
    rt.click("workspace-menu-button");
    assert_eq!(rt.state.open_menu, Some(ShellMenu::Workspace));
    let item = info(&rt, "workspace-menu-copy-path").expect("copy path item");
    assert_eq!(item.role, "menuitem");
    assert_eq!(item.label.as_deref(), Some("ワークスペースパスをコピー"));
    rt.click("workspace-menu-button");
    assert_eq!(rt.state.open_menu, None);
    assert!(info(&rt, "workspace-menu-copy-path").is_none());

    // Its item copies the selected workspace's path and closes the menu.
    rt.click("workspace-menu-button");
    rt.click("workspace-menu-copy-path");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.open_menu, None);
    assert!(info(&rt, "workspace-menu-copy-path").is_none());
    assert_eq!(
        clipboard.text().as_deref().map(String::as_str),
        Some("/workspaces/awayuki-desktop")
    );
    assert!(rt.state.outgoing_actions.is_empty());
}

#[test]
fn split_panes_focus_before_click_and_keep_menus_local() {
    let mut s = State::default();
    scenes::split_panes_scene(&mut s);
    let mut rt = runtime(s);
    rt.frame(0.);
    let ([left, top, width, height], _) = rt.presented("pane-1").unwrap();
    let (x, y) = (left + width / 2., top + height * 0.8);
    rt.pointer_down(x, y);
    rt.frame(0.016);
    assert_eq!(
        rt.state
            .selected_workspace_layout()
            .unwrap()
            .focused_pane_id,
        1
    );
    assert!(rt.find("composer-box").is_none());
    assert!(rt.find("pane-0-timeline-scroll").is_some());
    rt.pointer_up(x, y);
    rt.click("pane-0-new-tab-button");
    assert!(rt.find("pane-1-new-tab-browser").is_none());
    rt.click("pane-0-new-tab-browser");
    assert!(rt.find("pane-0-browser-tab").is_some());
    assert!(rt.find("plugin-counter-panel").is_some());
    rt.click("pane-0-tab-agent-claude");
    assert!(rt.find("pane-0-composer-box").is_some());
}

#[test]
fn split_panes_drag_targets_only_the_pressed_rail() {
    let mut state = State::default();
    scenes::split_panes_scene(&mut state);
    let before = state.selected_workspace_tabs().to_vec();
    assert!(state.focus_pane(1));
    let other = state.selected_workspace_tabs().to_vec();
    let mut rt = runtime(state);
    rt.frame(0.);
    let ([x, y, w, h], _) = rt.presented("pane-0-tab-agent-review").unwrap();
    let ([left, _, width, _], _) = rt.presented("pane-0-tab-agent-claude").unwrap();
    let end = left + width / 2.;
    let y = y + h / 2.;
    rt.pointer_down(x + w / 2., y);
    rt.frame(0.016);
    rt.pointer_move(end, y);
    rt.frame(0.016);
    assert!(rt.find("pane-0-tab-drop-indicator").is_some());
    assert!(rt.find("pane-1-tab-drop-indicator").is_none());
    rt.pointer_up(end, y);
    rt.frame(0.016);
    let layout = rt.state.selected_workspace_layout().unwrap();
    assert_eq!(
        layout.focused().slots,
        [before[1].clone(), before[0].clone()]
    );
    assert_eq!(layout.panes().nth(1).unwrap().0.slots, other);
}

#[test]
fn split_panes_maximize_and_restore_preserve_geometry() {
    use crate::state::{PaneDirection, SplitNode};
    let mut s = State::default();
    assert!(s.split_pane(PaneDirection::Right));
    let SplitNode::Group { id, .. } = s.selected_workspace_layout().unwrap().root else {
        panic!()
    };
    assert!(s.resize_split(id, &[0.65, 0.35]));
    let root = s.selected_workspace_layout().unwrap().root.clone();
    let mut rt = tab_menu_runtime(s, "pane-0-tab-agent-review");
    let bounds = rt.presented(&format!("split-group-{id}")).unwrap().0;
    rt.click("pane-0-tab-menu-maximize-pane");
    rt.frame(0.4);
    assert_eq!(rt.presented("pane-0").unwrap().0, bounds);
    let timeline = rt.presented("pane-0-timeline-scroll").unwrap().0;
    assert!(timeline[2] > 0. && timeline[3] > bounds[3] / 2.);
    assert!(rt.find("pane-1").is_none());
    let mut rt = tab_menu_runtime(rt.state, "pane-0-tab-agent-review");
    rt.click("pane-0-tab-menu-maximize-pane");
    rt.frame(0.4);
    assert!(rt.find("pane-1").is_some());
    assert_eq!(rt.state.selected_workspace_layout().unwrap().root, root);
}

#[test]
fn split_panes_context_confirms_before_archiving_agents() {
    let mut rt = tab_menu_runtime(State::default(), "tab-agent-review");
    assert!(rt.find("tab-menu-close-pane").is_none());
    rt.click("tab-menu-split-pane-right");
    let layout = rt.state.selected_workspace_layout().unwrap();
    assert_eq!(layout.focused().slots.len(), 1);
    assert!(matches!(
        rt.state.active_tab,
        ActiveTab::Other(crate::state::WorkspaceTab::NewAgent { .. })
    ));
    let mut rt = tab_menu_runtime(rt.state, "pane-0-tab-agent-review");
    assert_eq!(
        rt.state
            .selected_workspace_layout()
            .unwrap()
            .focused_pane_id,
        0
    );
    rt.click("pane-0-tab-menu-close-pane");
    assert_eq!(
        rt.state
            .selected_workspace_layout()
            .unwrap()
            .panes()
            .count(),
        2
    );
    rt.click("tab-archive");
    assert_eq!(
        rt.state
            .selected_workspace_layout()
            .unwrap()
            .panes()
            .count(),
        1
    );
    assert!(rt.find("tab-agent-claude").is_none());
    assert!(rt.find("tab-agent-review").is_none());
}

#[test]
fn split_panes_nested_dividers_resize_only_their_neighbours() {
    use crate::state::PaneDirection::{Down, Right};
    let mut state = State::default();
    assert!(state.split_pane(Right));
    assert!(state.split_pane(Right));
    assert!(state.split_pane(Down));
    let mut rt = runtime(state);
    rt.frame(0.);
    let rect = |rt: &Runtime<State>, key: &str| rt.presented(key).unwrap().0;
    let first = rect(&rt, "pane-0");
    let second = rect(&rt, "pane-1");
    let third = rect(&rt, "pane-3");
    let fourth = rect(&rt, "pane-4");
    assert!((first[2] - 2. * second[2]).abs() <= 2.);
    assert!((third[3] - fourth[3]).abs() <= 1.);
    for (key, dx, dy) in [
        ("split-divider-2-0", -60., 0.),
        ("split-divider-5-0", 0., 50.),
    ] {
        let [left, top, w, h] = rect(&rt, key);
        let (x, y) = (left + w / 2., top + h / 2.);
        rt.pointer_down(x, y);
        rt.pointer_move(x + dx, y + dy);
        rt.frame(0.016);
        rt.pointer_up(x + dx, y + dy);
        rt.frame(0.016);
    }
    assert!((rect(&rt, "pane-0")[2] - first[2] + 60.).abs() <= 1.);
    assert!((rect(&rt, "pane-1")[2] - second[2] - 60.).abs() <= 1.);
    assert!((rect(&rt, "pane-3")[2] - third[2]).abs() <= 1.);
    assert!((rect(&rt, "pane-3")[3] - third[3] - 50.).abs() <= 1.);
    assert!((rect(&rt, "pane-4")[3] - fourth[3] + 50.).abs() <= 1.);
}

#[test]
fn tab_drag_previews_then_moves_on_release_and_click_selects() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    let before = rt.state.selected_workspace_tabs().to_vec();
    let ([x, y, w, h], _) = rt.presented("tab-agent-review").unwrap();
    let ([left, _, width, _], _) = rt.presented("tab-agent-claude").unwrap();
    let y = y + h / 2.0;
    let end = left + width / 2.0;
    rt.pointer_down(x + w / 2.0, y);
    rt.pointer_move(end, y);
    rt.frame(0.016);
    assert!(rt.find("tab-drop-indicator").is_some());
    assert_eq!(rt.state.selected_workspace_tabs(), before);
    rt.pointer_up(end, y);
    rt.frame(0.016);
    assert!(rt.find("tab-drop-indicator").is_none());
    assert_eq!(
        rt.state.selected_workspace_tabs(),
        [before[1].clone(), before[0].clone()]
    );
    assert_eq!(rt.state.selected_agent, "agent-claude");
    rt.click("tab-agent-review");
    assert_eq!(rt.state.selected_agent, "agent-review");
}

#[test]
fn dragging_across_draft_and_plugin_tabs_can_be_cancelled() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    rt.click("new-tab-button");
    rt.click("new-tab-agent");
    open_counter_tab(&mut rt);
    let mut expected = rt.state.selected_workspace_tabs().to_vec();
    let ([x, y, w, h], _) = rt.presented("tab-agent-claude").unwrap();
    let ([left, _, width, _], _) = rt.presented("tab-plugin-local-example-counter").unwrap();
    let y = y + h / 2.0;
    let end = left + width / 2.0;
    for cancel in [true, false] {
        rt.pointer_down(x + w / 2.0, y);
        rt.pointer_move(end, y);
        rt.frame(0.016);
        assert!(rt.find("tab-drop-indicator").is_some());
        if cancel {
            rt.cancel_pointer();
        } else {
            rt.pointer_up(end, y);
            expected.rotate_left(1);
        }
        rt.frame(0.016);
        assert!(rt.find("tab-drop-indicator").is_none());
        assert_eq!(rt.state.selected_workspace_tabs(), expected);
    }
}

#[test]
fn running_ring_holds_27_angles_per_turn() {
    let turn = crate::view::RING_TURN[1];
    assert_eq!(turn.at, 0.9);
    for step in 0..27 {
        for offset in [0.1, 0.9] {
            let angle = turn.rotate * turn.easing.eval((step as f32 + offset) / 27.0);
            assert!((angle.to_degrees() - step as f32 * 360.0 / 27.0).abs() < 0.0001);
        }
    }
}

#[test]
fn closing_middle_draft_or_panel_selects_right_then_left_at_end() {
    let mut s = State::default();
    crate::state::open_new_agent_tab(&mut s);
    crate::state::open_plugin_panel_tab(&mut s, "plugin", "panel");
    let panel = s.active_tab.clone();
    assert!(s.select_workspace_tab_at(2));
    assert!(s.close_active_tab());
    assert_eq!(s.active_tab, panel);
    crate::state::open_new_agent_tab(&mut s);
    let draft = s.active_tab.clone();
    assert!(s.select_workspace_tab_at(2));
    assert!(s.close_active_tab());
    assert_eq!(s.active_tab, draft);
    assert!(s.close_active_tab());
    assert_eq!(s.selected_agent, "agent-review");
}

#[test]
fn focus_menu_hides_header_and_exit_restores_it() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    rt.click("workspace-menu-button");
    rt.click("workspace-menu-focus");
    assert!(rt.state.focus_mode());
    assert!(rt.find("navigation-pane").is_none());
    assert!(rt.state.sidebar_open);
    assert!(rt.find("workspace-header").is_none());
    assert!(rt.find("workspace-tabs").is_some());
    rt.click("focus-mode-exit");
    assert!(!rt.state.focus_mode());
    assert!(rt.find("workspace-header").is_some());
    assert!(rt.find("focus-mode-exit").is_none());
    assert!(rt.find("navigation-pane").is_some());

    rt.click("sidebar-toggle");
    rt.click("workspace-menu-button");
    rt.click("workspace-menu-focus");
    assert!(rt.find("navigation-pane").is_none());
    rt.click("focus-mode-exit");
    assert!(rt.find("navigation-pane").is_none());
    assert!(!rt.state.sidebar_open);
}

#[test]
fn claude_logo_in_tab_and_model_selector() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    assert!(rt.find("tab-agent-claude-claude").is_some());
    assert!(rt.find("composer-model-claude").is_some());
}

#[test]
fn agent_tabs_show_and_announce_the_agent_status() {
    let tab_label = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .and_then(|element| element.label)
    };

    let mut rt = runtime(State::default());
    rt.frame(0.0);
    assert_eq!(
        tab_label(&rt, "tab-agent-claude").as_deref(),
        Some("Bookmarks author.acct filter")
    );
    assert!(rt.find("tab-agent-claude-status").is_none());

    for (scene, status) in [
        (scenes::session_streaming_scene as fn(&mut State), "実行中"),
        (scenes::pending_permission_scene, "入力待ち"),
    ] {
        let mut state = State::default();
        scene(&mut state);
        let mut rt = runtime(state);
        rt.frame(0.0);
        assert_eq!(
            tab_label(&rt, "tab-agent-claude"),
            Some(format!("Bookmarks author.acct filter, {status}"))
        );
        assert!(rt.find("tab-agent-claude-status").is_some(), "{status}");
        assert!(rt.find("tab-agent-review-status").is_none(), "{status}");

        assert_eq!(
            rt.find("tab-agent-claude-running-arc").is_some(),
            status == "実行中"
        );

        // A background agent's state stays visible from another tab.
        rt.click("new-tab-button");
        rt.click("new-tab-agent");
        assert!(rt.find("new-agent-title").is_some());
        assert!(rt.find("tab-agent-claude-status").is_some(), "{status}");
    }

    let mut state = State::default();
    state.set_agent_status("ws-paseo", "agent-review", AgentStatus::Error);
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert_eq!(
        tab_label(&rt, "tab-agent-review").as_deref(),
        Some("Bookmarks filter review, 失敗")
    );
    assert!(rt.find("tab-agent-review-status").is_some());
}

#[test]
fn closable_tabs_reveal_their_close_control_without_taking_title_width() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    rt.click("new-tab-button");
    rt.click("new-tab-agent");
    rt.frame(1.0 / 60.0);

    // At rest (pointer elsewhere) the close overlay is transparent, and the title is not cut.
    rt.pointer_move(1200.0, 700.0);
    rt.frame(1.0);
    let overlay = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some("tab-new-agent-1-close-overlay"))
        .expect("close overlay");
    assert_eq!(overlay.opacity, 0.0);
    let title = rt
        .elements()
        .into_iter()
        .find(|element| element.text.as_deref() == Some("新しいエージェント"))
        .expect("draft tab title");
    assert!(!title.text_cut, "the draft tab's title fits its chip");

    assert!(rt.find("tab-agent-claude-close").is_some());

    rt.click("tab-new-agent-1-close");
    assert_eq!(rt.state.active_tab, ActiveTab::Agent);
    assert!(rt.find("tab-new-agent-1").is_none());
}

#[test]
fn tab_rail_scrolls_its_tabs_and_keeps_the_new_tab_button_reachable() {
    let mut state = State::default();
    let template = state.workspaces[0].agents[0].clone();
    for index in 0..20 {
        let mut agent = template.clone();
        agent.id = format!("agent-extra-{index}");
        agent.title = format!("Extra agent number {index}");
        state.workspaces[0].agents.push(agent);
    }
    let mut rt = runtime(state);
    rt.frame(0.0);

    assert_eq!(rt.try_click("new-tab-button"), Ok(()));
    assert_eq!(rt.state.open_menu, Some(ShellMenu::NewTab));
    let (button, _) = rt.presented("new-tab-button").expect("new tab button");
    assert!(button[0] + button[2] <= 1280.0, "{button:?}");
    rt.click("new-tab-plugin-local-example-counter");
    assert!(rt.find("plugin-counter-panel").is_some());
    assert!(rt.find("tab-plugin-local-example-counter").is_some());
}

#[test]
fn resolve_tab_wheel_scroll_handles_direction_clamping_and_passthrough() {
    use crate::view::resolve_tab_wheel_scroll;
    use rune::WheelEvent;

    assert_eq!(
        resolve_tab_wheel_scroll(0.0, 0.0, 400.0, WheelEvent::new(0.0, -40.0)),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(0.0, f32::NAN, 400.0, WheelEvent::new(0.0, -40.0)),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(0.0, 200.0, 400.0, WheelEvent::new(0.0, -40.0)),
        Some(40.0)
    );
    assert_eq!(
        resolve_tab_wheel_scroll(80.0, 200.0, 400.0, WheelEvent::new(0.0, 40.0)),
        Some(40.0)
    );
    assert_eq!(
        resolve_tab_wheel_scroll(180.0, 200.0, 400.0, WheelEvent::new(0.0, -40.0)),
        Some(200.0)
    );
    assert_eq!(
        resolve_tab_wheel_scroll(20.0, 200.0, 400.0, WheelEvent::new(0.0, 40.0)),
        Some(0.0)
    );
    assert_eq!(
        resolve_tab_wheel_scroll(0.0, 200.0, 400.0, WheelEvent::new(0.0, 40.0)),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(200.0, 200.0, 400.0, WheelEvent::new(0.0, -40.0)),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(40.0, 200.0, 400.0, WheelEvent::new(-40.0, -40.0)),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(
            40.0,
            200.0,
            400.0,
            WheelEvent::new(0.0, -40.0).mods(Mods {
                shift: true,
                ..Default::default()
            })
        ),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(
            40.0,
            200.0,
            400.0,
            WheelEvent::new(0.0, -40.0).mods(Mods {
                ctrl: true,
                ..Default::default()
            })
        ),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(40.0, 200.0, 400.0, WheelEvent::new(0.0, -40.0).touch(true)),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(40.0, 200.0, 400.0, WheelEvent::new(0.0, 0.0)),
        None
    );
    assert_eq!(
        resolve_tab_wheel_scroll(
            0.0,
            800.0,
            300.0,
            WheelEvent::new(0.0, -250.0).page(true).ticks(Some(-1.0))
        ),
        Some(300.0)
    );
}

#[test]
fn tab_rail_scrolls_horizontally_on_vertical_wheel() {
    use rune::WheelEvent;

    let mut state = State::default();
    let template = state.workspaces[0].agents[0].clone();
    for index in 0..20 {
        let mut agent = template.clone();
        agent.id = format!("agent-extra-{index}");
        agent.title = format!("Extra agent number {index}");
        state.workspaces[0].agents.push(agent);
    }
    state.reconcile_workspace_tabs();
    let mut rt = runtime(state);
    rt.set_system_scroll_bars(rune::ScrollBars::Always);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);

    let (viewport, _) = rt
        .presented("workspace-tab-scroll")
        .expect("tab scroll viewport");
    let (last, _) = rt.presented("tab-agent-extra-19").expect("last tab");
    assert!(
        last[0] + last[2] > viewport[0] + viewport[2],
        "expected tabs to overflow viewport: last={last:?} viewport={viewport:?}"
    );
    let initial_x = rt.presented("tab-agent-claude").expect("first tab").0[0];
    let x = viewport[0] + viewport[2] * 0.5;
    let y = viewport[1] + viewport[3] * 0.5;

    // Two rapid notched vertical wheel-down events stack cleanly.
    rt.wheel_event(WheelEvent::new(0.0, -40.0).at(x, y).notch(true));
    rt.wheel_event(WheelEvent::new(0.0, -40.0).at(x, y).notch(true));
    for _ in 0..120 {
        rt.frame(1.0 / 60.0);
    }
    let after_down = rt.presented("tab-agent-claude").expect("first tab").0[0];
    assert!(
        (initial_x - after_down - 80.0).abs() < 1.0,
        "expected ~80 pt left shift after two notches: initial={initial_x} after={after_down}"
    );

    // Notched vertical wheel-up scrolls back toward the start.
    rt.wheel_event(WheelEvent::new(0.0, 40.0).at(x, y).notch(true));
    for _ in 0..120 {
        rt.frame(1.0 / 60.0);
    }
    let after_up = rt.presented("tab-agent-claude").expect("first tab").0[0];
    assert!(
        (initial_x - after_up - 40.0).abs() < 1.0,
        "expected ~40 pt left shift after notch up: initial={initial_x} after={after_up}"
    );

    // Non-notched vertical wheel jumps immediately on the next frame.
    rt.wheel_event(WheelEvent::new(0.0, -120.0).at(x, y));
    rt.frame(1.0 / 60.0);
    let after_instant = rt.presented("tab-agent-claude").expect("first tab").0[0];
    assert!(
        (initial_x - after_instant - 160.0).abs() < 1.0,
        "expected ~160 pt left shift after -120 instant wheel: initial={initial_x} after={after_instant}"
    );

    // Vertical wheel over the horizontal scroll bar track also scrolls horizontally.
    let (bar, _) = rt
        .presented("workspace-tab-scroll-scroll-area/scroll-bar")
        .expect("tab horizontal scroll bar");
    rt.wheel_event(WheelEvent::new(0.0, -40.0).at(bar[0] + bar[2] * 0.5, bar[1] + bar[3] * 0.5));
    rt.frame(1.0 / 60.0);
    let after_bar = rt.presented("tab-agent-claude").expect("first tab").0[0];
    assert!(
        (initial_x - after_bar - 200.0).abs() < 1.0,
        "expected ~200 pt left shift after wheel over scroll bar: initial={initial_x} after={after_bar}"
    );

    // Horizontal wheel passes through to Rune without double-scrolling.
    rt.frame(0.2);
    rt.wheel_event(WheelEvent::new(-60.0, 0.0).at(x, y));
    rt.frame(1.0 / 60.0);
    let after_dx = rt.presented("tab-agent-claude").expect("first tab").0[0];
    assert!(
        (initial_x - after_dx - 260.0).abs() < 1.0,
        "expected ~260 pt left shift after -60 horizontal wheel: initial={initial_x} after={after_dx}"
    );

    // Shift+wheel passes through to Rune without double-scrolling.
    rt.frame(0.2);
    rt.wheel_event(WheelEvent::new(0.0, -60.0).at(x, y).mods(Mods {
        shift: true,
        ..Default::default()
    }));
    rt.frame(1.0 / 60.0);
    let after_shift = rt.presented("tab-agent-claude").expect("first tab").0[0];
    assert!(
        (initial_x - after_shift - 320.0).abs() < 1.0,
        "expected ~320 pt left shift after Shift+wheel: initial={initial_x} after={after_shift}"
    );

    // Ctrl+wheel leaves horizontal offset unchanged.
    rt.frame(0.2);
    rt.wheel_event(WheelEvent::new(0.0, -60.0).at(x, y).mods(Mods {
        ctrl: true,
        ..Default::default()
    }));
    rt.frame(1.0 / 60.0);
    let after_ctrl = rt.presented("tab-agent-claude").expect("first tab").0[0];
    assert!(
        (after_ctrl - after_shift).abs() < 0.5,
        "expected Ctrl+wheel to leave offset unchanged: before={after_shift} after={after_ctrl}"
    );

    assert!(
        rt.live_only_warnings().is_empty(),
        "{:#?}",
        rt.live_only_warnings()
    );
}

#[test]
fn split_pane_tab_rail_scrolls_only_target_pane_on_vertical_wheel() {
    use crate::state::{PaneDirection, WorkspaceTab, WorkspaceTabSlot};
    use rune::WheelEvent;

    let mut state = State::default();
    let template = state.workspaces[0].agents[0].clone();
    for index in 0..20 {
        let mut agent = template.clone();
        agent.id = format!("agent-extra-{index}");
        agent.title = format!("Extra agent number {index}");
        state.workspaces[0].agents.push(agent);
    }
    state.reconcile_workspace_tabs();
    assert!(state.split_pane(PaneDirection::Right));
    {
        let layout = state
            .workspace_tabs
            .get_mut("ws-paseo")
            .expect("workspace layout");
        let pane1 = layout.focused_mut();
        for id in 100..120 {
            pane1
                .slots
                .push(WorkspaceTabSlot::Other(WorkspaceTab::NewAgent { id }));
        }
    }
    assert!(state.focus_pane(0));

    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);

    let (pane1_vp, _) = rt
        .presented("pane-1-workspace-tab-scroll")
        .expect("pane-1 tab scroll viewport");
    let pane0_before = rt
        .presented("pane-0-tab-agent-claude")
        .expect("pane-0 tab")
        .0[0];
    let pane1_first_key = rt
        .state
        .workspace_tabs
        .get("ws-paseo")
        .and_then(|l| l.panes().find(|(p, _)| p.id == 1))
        .and_then(|(p, _)| p.slots.first())
        .map(|slot| match slot {
            WorkspaceTabSlot::Agent(id) | WorkspaceTabSlot::PendingAgent(id) => {
                format!("pane-1-tab-{id}")
            }
            WorkspaceTabSlot::Other(tab) => format!("pane-1-{}", tab.key()),
        })
        .expect("pane-1 first tab key");
    let pane1_before = rt.presented(&pane1_first_key).expect("pane-1 first tab").0[0];

    rt.wheel_event(WheelEvent::new(0.0, -80.0).at(
        pane1_vp[0] + pane1_vp[2] * 0.5,
        pane1_vp[1] + pane1_vp[3] * 0.5,
    ));
    rt.frame(1.0 / 60.0);

    let pane0_after = rt
        .presented("pane-0-tab-agent-claude")
        .expect("pane-0 tab")
        .0[0];
    let pane1_after = rt.presented(&pane1_first_key).expect("pane-1 first tab").0[0];
    assert!(
        (pane1_before - pane1_after - 80.0).abs() < 1.0,
        "expected pane-1 tabs to scroll left by ~80 pt: before={pane1_before} after={pane1_after}"
    );
    assert!(
        (pane0_after - pane0_before).abs() < 0.5,
        "expected pane-0 tabs to remain stationary: before={pane0_before} after={pane0_after}"
    );
    assert!(
        rt.live_only_warnings().is_empty(),
        "{:#?}",
        rt.live_only_warnings()
    );
}

#[test]
fn explorer_tab_strip_scrolls_horizontally_on_vertical_wheel() {
    use rune::WheelEvent;

    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    state.explorer_open = true;
    let template = state.plugin_runtime_snapshots[0].panels[0].clone();
    for i in 0..6 {
        let mut panel = template.clone();
        panel.panel_id = format!("extra-{i}");
        panel.title = format!("Explorer Panel {i}");
        panel.location = "explorer".into();
        panel.locations = vec!["explorer".into()];
        panel.agent_id = None;
        state.plugin_runtime_snapshots[0].panels.push(panel);
    }
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);

    let (viewport, _) = rt
        .presented("explorer-tab-scroll")
        .expect("explorer tab scroll viewport");
    let (last, _) = rt
        .presented("explorer-tab-local-example-extra-5")
        .expect("last explorer tab");
    assert!(
        last[0] + last[2] > viewport[0] + viewport[2],
        "expected explorer tabs to overflow: last={last:?} viewport={viewport:?}"
    );
    let initial_x = rt
        .presented("explorer-tab-files")
        .expect("files explorer tab")
        .0[0];
    let x = viewport[0] + viewport[2] * 0.5;
    let y = viewport[1] + viewport[3] * 0.5;

    rt.wheel_event(WheelEvent::new(0.0, -80.0).at(x, y));
    rt.frame(1.0 / 60.0);
    let after_down = rt
        .presented("explorer-tab-files")
        .expect("files explorer tab")
        .0[0];
    assert!(
        (initial_x - after_down - 80.0).abs() < 1.0,
        "expected explorer tabs to scroll left by ~80 pt: initial={initial_x} after={after_down}"
    );

    rt.wheel_event(WheelEvent::new(0.0, 40.0).at(x, y));
    rt.frame(1.0 / 60.0);
    let after_up = rt
        .presented("explorer-tab-files")
        .expect("files explorer tab")
        .0[0];
    assert!(
        (initial_x - after_up - 40.0).abs() < 1.0,
        "expected explorer tabs to scroll back to ~40 pt: initial={initial_x} after={after_up}"
    );
    assert!(
        rt.live_only_warnings().is_empty(),
        "{:#?}",
        rt.live_only_warnings()
    );
}

#[test]
fn mock_counter_tab_acts_for_its_own_plugin_whatever_settings_selected() {
    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);

    // Select the other (enabled) plugin in Settings, then use the counter tab.
    rt.click("plugin-select-scratch-notes");
    assert_eq!(rt.state.selected_plugin, "scratch-notes");
    rt.click("settings-back");
    open_counter_tab(&mut rt);
    rt.click("plugin-counter-increment");
    assert_eq!(rt.state.counter.value, 1);
    assert_eq!(
        rt.state.outgoing_actions,
        [MockOutgoingAction::PluginCounterIncrementRequested {
            plugin_id: "local-example".to_owned(),
            input_value: 0,
        }]
    );

    // A disabled counter plugin disables its tab's button and leaves the "+" menu.
    rt.update(|state, _| {
        state
            .plugins
            .iter_mut()
            .find(|plugin| plugin.id == "local-example")
            .expect("counter plugin")
            .enabled = false;
    });
    rt.frame(1.0 / 60.0);
    let increment = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some("plugin-counter-increment"))
        .expect("increment button");
    assert!(!increment.focusable);
    rt.click("plugin-counter-increment");
    assert_eq!(rt.state.counter.value, 1);
    assert!(rt.state.available_plugin_panels().is_empty());
    rt.click("new-tab-button");
    assert!(rt.find("new-tab-agent").is_some());
    assert!(rt.find("new-tab-plugin-local-example-counter").is_none());
}

#[test]
fn browser_viewport_tracks_selected_tab() {
    let mut state = State::default();
    state.open_browser_tab(Some("https://example.org/".into()));
    state.browser_webview_available = true;
    let id = state.browsers.keys().next().unwrap().clone();
    let mut rt = runtime(state);
    rt.frame(0.);
    assert!(rt.find(&format!("browser-viewport-{id}")).is_some());
    let tabs = crate::browser_tabs::tab_views(&rt);
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].browser_id, id);
    assert_eq!(tabs[0].url.as_deref(), Some("https://example.org/"));
    let [_, _, w, h] = tabs[0].rect.expect("visible browser");
    assert!(w > 0. && h > 0.);

    rt.click("tab-agent-review");
    let tabs = crate::browser_tabs::tab_views(&rt);
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].rect, None);
}

#[test]
fn browser_viewports_in_split_panes_hide_while_menu_is_open() {
    let mut state = State::default();
    state.open_browser_tab(None);
    state.browser_webview_available = true;
    assert!(state.split_pane(crate::state::PaneDirection::Right));
    state.open_browser_tab(None);
    let mut rt = runtime(state);
    rt.frame(0.);
    let tabs = crate::browser_tabs::tab_views(&rt);
    assert_eq!(tabs.len(), 2);
    let mut rects = [tabs[0].rect.unwrap(), tabs[1].rect.unwrap()];
    assert!(rects.iter().all(|r| r[2] > 0. && r[3] > 0.));
    rects.sort_by(|a, b| a[0].total_cmp(&b[0]));
    assert!(rects[0][0] + rects[0][2] <= rects[1][0]);

    rt.click("pane-1-new-tab-button");
    assert_eq!(rt.state.open_menu, Some(ShellMenu::NewTab));
    assert!(
        crate::browser_tabs::tab_views(&rt)
            .iter()
            .all(|tab| tab.rect.is_none())
    );
}

#[test]
fn browser_launcher_enter_and_close_use_the_same_tab() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    rt.click("new-tab-button");
    rt.click("new-tab-browser");
    let ActiveTab::Other(crate::state::WorkspaceTab::Browser { browser_id }) =
        rt.state.active_tab.clone()
    else {
        panic!("expected a browser tab");
    };
    rt.click(&format!("browser-address-{browser_id}"));
    type_text(&mut rt, "example.org/docs");
    assert!(rt.state.browsers[&browser_id].url.is_empty());
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.browsers[&browser_id].url,
        "https://example.org/docs"
    );
    rt.click(&format!("tab-browser-{browser_id}-close"));
    assert!(rt.find("browser-tab").is_none());
    assert!(rt.state.browsers.is_empty());
}

#[test]
fn reselecting_the_selected_workspace_keeps_its_active_tab() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    rt.click("tab-agent-review");
    rt.click("workspace-ws-paseo");
    assert_eq!(rt.state.selected_agent, "agent-review");
    assert_eq!(rt.state.active_tab, ActiveTab::Agent);

    open_counter_tab(&mut rt);
    rt.click("workspace-ws-paseo");
    assert!(matches!(rt.state.active_tab, ActiveTab::Other(_)));
    assert!(rt.find("plugin-counter-panel").is_some());
}

#[test]
fn directory_replacement_restores_the_destination_tab_and_closes_the_menu() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    let mut workspaces = state.workspaces.clone();
    // Both workspaces have the same panel open, but ws-plugins last focused a draft.
    crate::state::select_workspace(&mut state, "ws-plugins");
    crate::state::open_plugin_panel_tab(&mut state, "local-example", "counter");
    crate::state::open_new_agent_tab(&mut state);
    let draft = state.active_tab.clone();
    crate::state::select_workspace(&mut state, "ws-paseo");
    crate::state::open_plugin_panel_tab(&mut state, "local-example", "counter");
    crate::state::set_open_menu(&mut state, Some(ShellMenu::NewTab));
    assert!(matches!(state.active_tab, ActiveTab::Other(_)));

    // The daemon's directory drops ws-paseo: ws-plugins is selected on its draft, and the
    // menu of the workspace that went away does not reopen there.
    workspaces.retain(|workspace| workspace.id != "ws-paseo");
    state.replace_live_workspaces(workspaces);
    assert_eq!(state.selected_workspace, "ws-plugins");
    assert_eq!(state.active_tab, draft);
    assert_eq!(state.open_menu, None);

    // And no workspace at all closes the menu too.
    crate::state::set_open_menu(&mut state, Some(ShellMenu::Workspace));
    state.replace_live_workspaces(Vec::new());
    assert_eq!(state.open_menu, None);
}

#[test]
fn settings_plugins_shows_the_whole_installation_error_in_the_details() {
    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    // The gallery row keeps its two-line summary.
    assert!(rt.find("plugin-error-scratch-notes").is_some());
    rt.click("plugin-select-scratch-notes");
    let elements = rt.elements();
    let error = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("plugin-detail-error-scratch-notes"))
        .expect("full error row");
    assert_eq!(error.role, "alert");
    assert_eq!(
        error.text.as_deref(),
        Some("server entry failed to load: SyntaxError: Unexpected token (3:14)")
    );
    assert!(!error.text_cut);
}

#[test]
fn plugin_client_console_bounds_entries_and_utf8_bytes() {
    use paseo_plugin_ui::ConsoleStream::Stdout;
    let mut details = crate::state::PluginRuntimeDetails::default();
    for n in 0..201 {
        details.append_console(Stdout, n.to_string());
    }
    assert_eq!(details.console.len(), 200);
    assert_eq!(details.console.front().unwrap().message, "1");
    details.append_console(Stdout, "x".repeat(16384));
    assert_eq!(details.console.len(), 1);
    details.append_console(Stdout, "あ".repeat(6000));
    assert_eq!(details.console.len(), 1);
    assert_eq!(details.console[0].message, "あ".repeat(16384 / 3));
}

#[test]
fn plugin_client_console_and_cleanup_error_are_scoped_to_selection() {
    use paseo_plugin_ui::ConsoleStream::{Stderr, Stdout};
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    state.plugin_runtime_snapshots[0].last_shutdown_cleanup_invoked = true;
    let details = state
        .plugin_runtime_details
        .entry("local-example".into())
        .or_default();
    details.cleanup_error = Some("callback threw".into());
    details.append_console(Stdout, "first".into());
    details.append_console(Stderr, "second".into());
    state
        .plugin_runtime_details
        .entry("scratch-notes".into())
        .or_default()
        .append_console(Stdout, "other".into());
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("sidebar-settings");
    rt.click("settings-nav-plugins");
    rt.click("plugin-select-local-example");
    assert!(rt.find("plugin-client-console-local-example").is_some());
    assert!(rt.find("plugin-client-console-scratch-notes").is_none());
    let lines = rt
        .elements()
        .into_iter()
        .filter_map(|e| e.text)
        .collect::<Vec<_>>();
    assert!(
        lines
            .iter()
            .any(|s| s == "前回のランタイムのクリーンアップに失敗しました: callback threw")
    );
    assert!(
        lines
            .windows(2)
            .any(|pair| pair == ["stdout first", "stderr second"])
    );
    assert!(!lines.iter().any(|s| s == "stdout other"));
}

#[test]
fn live_settings_plugins_show_runtime_errors_diagnostics_contributions_and_offline_host() {
    use paseo_plugin_ui::{
        CommandCenterItemContribution, ComposerPillContribution, PluginUiDiagnostic,
        PluginUiDiagnosticKind,
    };

    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    state.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "test endpoint".to_owned(),
    };
    let mut snapshots = state.plugin_runtime_snapshots.clone();
    for location in ["explorer", "screen", "sidebar", "settings", "unknown"] {
        let mut panel = snapshots[0].panels[0].clone();
        panel.location = location.into();
        panel.title = location.into();
        snapshots[0].panels.push(panel);
    }
    state.replace_plugin_runtime_snapshots(snapshots);
    assert_eq!(state.plugin_surfaces.len(), 2);
    let runtime_state = &mut state.plugin_runtime_snapshots[0];
    runtime_state.error = Some("client entry threw".to_owned());
    runtime_state.diagnostics = vec![PluginUiDiagnostic {
        kind: PluginUiDiagnosticKind::Module,
        phase: "render".to_owned(),
        message: "unknown host component".to_owned(),
        module: None,
        api: None,
    }];
    runtime_state.command_center_items = vec![CommandCenterItemContribution {
        id: "open-counter".to_owned(),
        title: "Open counter".to_owned(),
        icon: None,
        context: "workspace".to_owned(),
        action: None,
        keywords: Vec::new(),
    }];
    runtime_state.composer_pills = vec![ComposerPillContribution {
        key: "pill-1".to_owned(),
        id: "counter-pill".to_owned(),
        workspace_id: "ws-paseo".to_owned(),
        agent_id: "agent-claude".to_owned(),
        title: "Counter pill".to_owned(),
        icon: None,
        label: None,
        ..Default::default()
    }];
    let mut rt = runtime(state);
    rt.frame(0.0);
    let info = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing element {key}"))
    };

    // The tab shows the client error and diagnostic inline, above the panel.
    assert_eq!(info(&rt, "live-plugin-error-local-example").role, "alert");
    assert!(rt.find("live-plugin-panel-local-example-counter").is_some());

    rt.click("sidebar-settings");
    rt.click("settings-nav-plugins");
    rt.click("plugin-select-local-example");
    assert!(rt.find("plugin-host-offline").is_none());
    let error = info(&rt, "plugin-runtime-error-local-example");
    assert_eq!(error.role, "alert");
    assert_eq!(
        error.text.as_deref(),
        Some("プラグインクライアントのエラー: client entry threw")
    );
    let diagnostic = info(&rt, "plugin-runtime-diagnostic-local-example-0");
    assert_eq!(diagnostic.role, "alert");
    assert_eq!(
        diagnostic.text.as_deref(),
        Some("プラグインの診断（render）: unknown host component")
    );
    assert_eq!(
        info(&rt, "plugin-runtime-contribution-local-example-0")
            .text
            .as_deref(),
        Some("コマンドセンターの項目: Open counter")
    );
    assert_eq!(
        info(&rt, "plugin-runtime-contribution-local-example-1")
            .text
            .as_deref(),
        Some("入力欄のピル: Counter pill")
    );
    assert_eq!(
        info(&rt, "plugin-runtime-panels-local-example")
            .text
            .as_deref(),
        Some("Plugin counter、explorer")
    );
    assert!(rt.find("plugin-logs-error-local-example").is_some());

    // A dropped connection takes the plugin host offline.
    rt.update(|state, _| {
        state.connection = crate::state::ConnectionStatus::Disconnected {
            reason: "test".to_owned(),
        };
    });
    rt.frame(1.0 / 60.0);
    let offline = info(&rt, "plugin-host-offline");
    assert_eq!(offline.role, "alert");
    assert_eq!(
        offline.label.as_deref(),
        Some("プラグインホストはオフラインです")
    );
}

#[test]
fn hosts_button_manage_opens_settings_on_the_daemon_section() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    rt.click("sidebar-hosts");
    rt.click("sidebar-host-manage");
    assert_eq!(rt.state.page, Page::Settings);
    assert_eq!(rt.state.settings_section, SettingsSection::Daemon);
    assert!(rt.find("settings-daemon").is_some());
}

#[test]
fn settings_sections_show_device_and_host_pages_and_the_theme_choice_applies() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    let text_of = |rt: &Runtime<State>, key: &str| {
        rt.elements()
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .and_then(|element| element.text.clone())
    };

    rt.click("sidebar-settings");
    assert_eq!(text_of(&rt, "settings-language").as_deref(), Some("日本語"));
    rt.click("settings-nav-about");
    assert_eq!(
        text_of(&rt, "settings-app-version").as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );

    // 外観: the theme picker follows the system until a palette is pinned.
    rt.click("settings-nav-appearance");
    assert!(rt.find("settings-appearance").is_some());
    let checked = |rt: &Runtime<State>, key: &str| {
        let tree = rt.accessibility_tree();
        tree.nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some(key))
            .and_then(|(_, node)| node.toggled())
    };
    assert_eq!(checked(&rt, "settings-theme-system"), Some(Toggled::True));
    assert_eq!(checked(&rt, "settings-theme-light"), Some(Toggled::False));
    rt.click("settings-theme-light");
    assert_eq!(rt.state.theme_preference, ThemePreference::Light);
    assert_eq!(checked(&rt, "settings-theme-light"), Some(Toggled::True));
    assert!(!ThemePreference::Light.is_dark(true));
    assert!(ThemePreference::Dark.is_dark(false));
    assert!(ThemePreference::System.is_dark(true));

    // ホスト → デーモン: the connection the shell is using.
    rt.click("settings-nav-daemon");
    let elements = rt.elements();
    let status = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("settings-connection-status"))
        .expect("connection status row");
    assert_eq!(status.role, "status");
    assert_eq!(
        status.label.as_deref(),
        Some("接続済み · local mock endpoint")
    );
    assert_eq!(
        text_of(&rt, "settings-connection-endpoint").as_deref(),
        Some("local mock endpoint")
    );
    assert_eq!(
        text_of(&rt, "settings-workspace-count").as_deref(),
        Some("10")
    );

    // ⌘B belongs to the workspace shell; 戻る keeps the pinned theme, and reopening Settings
    // starts on 一般 again.
    let command_b = KeyEvent {
        key: Key::Command('b'),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    };
    rt.update(|state, tx| assert!(!crate::on_key(state, &command_b, tx)));
    rt.click("settings-back");
    assert_eq!(rt.state.page, Page::Workspace);
    assert_eq!(rt.state.theme_preference, ThemePreference::Light);
    rt.click("sidebar-settings");
    assert_eq!(rt.state.settings_section, SettingsSection::General);
    assert!(rt.state.outgoing_actions.is_empty());
}

#[test]
fn composer_draft_does_not_follow_navigation_into_another_session() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);

    rt.click("composer");
    type_text(&mut rt, "claude draft");
    assert_eq!(rt.state.composer.text, "claude draft");

    open_agent(&mut rt, "agent-counter");
    assert_eq!(rt.state.selected_workspace, "ws-plugins");
    assert_eq!(rt.state.selected_agent, "agent-counter");
    assert_eq!(rt.state.composer.text, "");

    rt.click("send");
    assert!(prompt_submissions(&rt.state).is_empty());
}

#[test]
fn composer_drafts_restore_independently_and_submit_only_their_owning_session() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);

    rt.click("composer");
    type_text(&mut rt, "claude draft");
    open_agent(&mut rt, "agent-review");
    assert_eq!(rt.state.composer.text, "");
    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.composer.text, "claude draft");
    open_agent(&mut rt, "agent-counter");
    assert_eq!(rt.state.composer.text, "");

    rt.click("composer");
    type_text(&mut rt, "counter draft");
    assert_eq!(rt.state.composer.text, "counter draft");

    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.composer.text, "claude draft");
    open_agent(&mut rt, "agent-counter");
    assert_eq!(rt.state.composer.text, "counter draft");
    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.composer.text, "claude draft");

    rt.click("send");
    assert_eq!(
        prompt_submissions(&rt.state),
        vec![("ws-paseo", "agent-claude", "claude draft")]
    );
    assert_eq!(rt.state.composer.text, "");

    open_agent(&mut rt, "agent-counter");
    assert_eq!(rt.state.composer.text, "counter draft");

    rt.click("send");
    assert_eq!(
        prompt_submissions(&rt.state),
        vec![
            ("ws-paseo", "agent-claude", "claude draft"),
            ("ws-plugins", "agent-counter", "counter draft"),
        ]
    );
    assert_eq!(rt.state.composer.text, "");

    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.composer.text, "");
    open_agent(&mut rt, "agent-counter");
    assert_eq!(rt.state.composer.text, "");
}

#[test]
fn composer_draft_scope_includes_both_workspace_and_agent() {
    let mut state = State::default();
    state.workspaces[1].agents[0].id = "agent-claude".to_owned();

    state.composer.replace_text("first workspace draft");
    select_agent(&mut state, "ws-plugins", "agent-claude");
    assert_eq!(state.composer.text, "");

    state.composer.replace_text("second workspace draft");
    select_agent(&mut state, "ws-paseo", "agent-claude");
    assert_eq!(state.composer.text, "first workspace draft");

    select_agent(&mut state, "ws-plugins", "agent-claude");
    assert_eq!(state.composer.text, "second workspace draft");
}

#[test]
fn empty_workspace_selection_shows_empty_session_without_leaking_draft_or_permission() {
    let mut rt = runtime(pending_permission_state_with_empty_workspace());
    rt.frame(0.0);

    assert!(rt.find("workspace-ws-empty").is_some());
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_some()
    );
    rt.click("composer");
    type_text(&mut rt, "claude draft");
    assert_eq!(rt.state.composer.text, "claude draft");

    rt.click("workspace-ws-empty");
    assert_eq!(rt.state.selected_workspace, "ws-empty");
    assert_eq!(rt.state.selected_agent, "");
    assert!(rt.state.selected_agent().is_none());
    assert_eq!(rt.state.composer.text, "");
    assert!(rt.find("empty-session").is_some());
    assert!(rt.find("timeline-scroll").is_none());
    assert!(rt.find("timeline-entry-entry-2").is_none());
    // A workspace without agents shows a draft composer of its own, empty.
    assert!(rt.find("composer").is_some());
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_none()
    );
    assert!(rt.state.pending_permission.is_some());

    let action_count = rt.state.outgoing_actions.len();
    rt.update(|state, _| respond_to_permission(state, true));
    assert_eq!(rt.state.outgoing_actions.len(), action_count);
    assert!(rt.state.pending_permission.is_some());

    rt.click("workspace-ws-paseo");
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
    assert_eq!(rt.state.selected_agent, "agent-claude");
    assert!(rt.find("empty-session").is_none());
    assert!(rt.find("timeline-scroll").is_some());
    assert!(rt.find("timeline-entry-entry-2").is_some());
    assert_eq!(rt.state.composer.text, "claude draft");
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_some()
    );

    open_agent(&mut rt, "agent-review");
    assert_eq!(rt.state.composer.text, "");
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_none()
    );
    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.composer.text, "claude draft");
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_some()
    );
}

#[test]
fn permission_approve_and_deny_are_separate_mock_transitions() {
    let mut approve_rt = runtime(pending_permission_state());
    approve_rt.frame(0.0);
    assert!(
        approve_rt
            .find("permission-card-12:agent-claude-perm-001")
            .is_some()
    );
    approve_rt.click("permission-approve-12:agent-claude-perm-001");
    assert!(approve_rt.state.pending_permission.is_none());
    assert!(
        approve_rt
            .state
            .outgoing_actions
            .iter()
            .any(|action| matches!(
                action,
                MockOutgoingAction::PermissionResponded { permission_id, approved: true }
                    if permission_id.as_str() == "perm-001"
            ))
    );
    assert_eq!(
        approve_rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::Idle)
    );

    let mut deny_rt = runtime(pending_permission_state());
    deny_rt.frame(0.0);
    deny_rt.click("permission-deny-12:agent-claude-perm-001");
    assert!(deny_rt.state.pending_permission.is_none());
    assert!(deny_rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PermissionResponded { permission_id, approved: false }
            if permission_id.as_str() == "perm-001"
    )));
}

#[test]
fn approving_waiting_permission_returns_session_to_idle() {
    let mut rt = runtime(pending_permission_state());
    rt.frame(0.0);
    assert_eq!(
        rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::WaitingForPermission)
    );

    rt.click("permission-approve-12:agent-claude-perm-001");

    assert!(rt.state.pending_permission.is_none());
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PermissionResponded { permission_id, approved: true }
            if permission_id.as_str() == "perm-001"
    )));
    assert_eq!(
        rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::Idle)
    );
}

#[test]
fn approving_old_permission_after_new_prompt_keeps_streaming_interruptible() {
    let mut rt = runtime(pending_permission_state());
    rt.frame(0.0);

    rt.click("composer");
    type_text(&mut rt, "continue while approval is pending");
    rt.click("send");
    assert_eq!(
        rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::Streaming)
    );
    assert!(
        rt.state
            .selected_agent()
            .expect("selected agent")
            .timeline
            .iter()
            .any(|entry| entry.streaming)
    );

    rt.click("permission-approve-12:agent-claude-perm-001");

    assert!(rt.state.pending_permission.is_none());
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PermissionResponded { permission_id, approved: true }
            if permission_id.as_str() == "perm-001"
    )));
    assert_eq!(
        rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::Streaming)
    );
    assert!(
        rt.state
            .selected_agent()
            .expect("selected agent")
            .timeline
            .iter()
            .any(|entry| entry.streaming)
    );

    rt.click("interrupt");
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::InterruptRequested { workspace_id, agent_id }
            if workspace_id.as_str() == "ws-paseo" && agent_id.as_str() == "agent-claude"
    )));
    assert_eq!(
        rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::Idle)
    );
}

#[test]
fn pending_permission_controls_follow_the_owning_session_selection() {
    let mut rt = runtime(pending_permission_state());
    rt.frame(0.0);

    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_some()
    );
    open_agent(&mut rt, "agent-review");
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
    assert_eq!(rt.state.selected_agent, "agent-review");
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_none()
    );

    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.selected_agent, "agent-claude");
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_some()
    );

    open_agent(&mut rt, "agent-counter");
    assert_eq!(rt.state.selected_workspace, "ws-plugins");
    assert_eq!(rt.state.selected_agent, "agent-counter");
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_none()
    );
    assert!(
        rt.find("permission-approve-12:agent-claude-perm-001")
            .is_none()
    );
    assert!(
        rt.try_click("permission-approve-12:agent-claude-perm-001")
            .is_err()
    );
    rt.update(|state, _| respond_to_permission(state, true));
    assert!(rt.state.pending_permission.is_some());
    assert!(
        !rt.state
            .outgoing_actions
            .iter()
            .any(|action| matches!(action, MockOutgoingAction::PermissionResponded { .. }))
    );

    open_agent(&mut rt, "agent-claude");
    assert_eq!(rt.state.selected_workspace, "ws-paseo");
    assert_eq!(rt.state.selected_agent, "agent-claude");
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_some()
    );

    rt.click("permission-approve-12:agent-claude-perm-001");
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PermissionResponded { permission_id, approved: true }
            if permission_id.as_str() == "perm-001"
    )));
}

#[test]
fn interrupting_waiting_permission_clears_stale_actionable_request() {
    let mut rt = runtime(pending_permission_state());
    rt.frame(0.0);

    assert!(
        rt.find("permission-approve-12:agent-claude-perm-001")
            .is_some()
    );
    rt.click("interrupt");
    assert_eq!(
        rt.state.agent_status("ws-paseo", "agent-claude"),
        Some(AgentStatus::Idle)
    );
    assert!(rt.state.pending_permission.is_none());
    assert!(
        rt.find("permission-card-12:agent-claude-perm-001")
            .is_none()
    );
    assert!(
        rt.find("permission-approve-12:agent-claude-perm-001")
            .is_none()
    );

    rt.update(|state, _| respond_to_permission(state, true));
    assert!(
        !rt.state
            .outgoing_actions
            .iter()
            .any(|action| matches!(action, MockOutgoingAction::PermissionResponded { .. }))
    );
}

#[test]
fn plugin_counter_settings_and_reload_events_stay_inside_mock_state() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);

    open_counter_tab(&mut rt);
    rt.click("plugin-counter-increment");
    assert_eq!(rt.state.counter.value, 1);
    assert_eq!(
        rt.state.counter.handled_by.as_deref(),
        Some("mock UI state (no daemon RPC)")
    );
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PluginCounterIncrementRequested { plugin_id, input_value: 0 }
            if plugin_id.as_str() == "local-example"
    )));
    assert!(rt.state.plugin_events.iter().any(|event| matches!(
        event,
        PluginEvent::CounterIncremented { value: 1, handled_by }
            if handled_by.as_str() == "mock UI state (no daemon RPC)"
    )));

    rt.click("sidebar-settings");
    rt.click("settings-nav-plugins");
    rt.click("plugin-select-local-example");
    assert_eq!(rt.state.selected_plugin, "local-example");

    rt.click("plugin-toggle-local-example");
    assert!(
        !rt.state
            .plugins
            .iter()
            .find(|plugin| plugin.id.as_str() == "local-example")
            .expect("plugin")
            .enabled
    );
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PluginEnabledSet { plugin_id, enabled: false }
            if plugin_id.as_str() == "local-example"
    )));

    rt.click("plugin-reload-local-example");
    assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
        action,
        MockOutgoingAction::PluginReloadRequested { plugin_id } if plugin_id.as_str() == "local-example"
    )));
    assert_eq!(rt.state.plugin_events.len(), 1);
}

#[test]
fn interactive_controls_expose_stable_elements_roles_labels_and_accessibility_state() {
    let mut rt = runtime(State::default());
    rt.frame(0.0);
    let elements = rt.elements();
    let info = |key: &str| {
        elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing element {key}"))
    };

    assert_eq!(info("navigation-pane").role, "navigation");
    assert_eq!(info("workspace-agent-list").role, "listbox");
    assert_eq!(info("workspace-ws-paseo").role, "option");
    assert_eq!(info("workspace-tabs").role, "tablist");
    assert_eq!(info("tab-agent-claude").role, "tab");
    assert_eq!(info("tab-agent-review").role, "tab");
    assert_eq!(info("new-tab-button").role, "button");
    assert_eq!(info("sidebar-toggle").role, "button");
    assert_eq!(info("sidebar-settings").role, "button");
    assert_eq!(info("connection-status").role, "status");
    assert_eq!(info("timeline-scroll").role, "log");
    // The composer is a rune-kit TextArea: its inner editor carries upstream's name.
    assert_eq!(info("composer").role, "textbox");
    assert_eq!(info("input").role, "textbox");
    assert_eq!(
        info("input").label.as_deref(),
        Some("エージェントにメッセージ...")
    );
    assert_eq!(info("send").role, "button");
    assert_eq!(info("send").label.as_deref(), Some("メッセージを送信"));
    assert!(
        !info("send").focusable,
        "empty composer keeps Send disabled"
    );

    let tree = rt.accessibility_tree();
    let selected = |key: &str| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some(key))
            .and_then(|(_, node)| node.is_selected())
    };
    assert_eq!(selected("workspace-ws-paseo"), Some(true));
    assert_eq!(selected("tab-agent-claude"), Some(true));
    assert_eq!(selected("tab-agent-review"), Some(false));
    let label = |key: &str| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some(key))
            .and_then(|(_, node)| node.label().map(str::to_owned))
    };
    assert_eq!(
        label("input").as_deref(),
        Some("エージェントにメッセージ...")
    );
    assert_eq!(label("send").as_deref(), Some("メッセージを送信"));

    open_counter_tab(&mut rt);
    let elements = rt.elements();
    let info = |key: &str| {
        elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing element {key}"))
    };
    assert_eq!(info("tab-plugin-local-example-counter").role, "tab");
    assert_eq!(info("plugin-counter-increment").role, "button");
    assert_eq!(
        info("plugin-counter-increment").label.as_deref(),
        Some("Increment plugin counter, currently 0")
    );
    assert!(info("plugin-counter-increment").focusable);

    let tree = rt.accessibility_tree();
    let node_label = |key: &str| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some(key))
            .and_then(|(_, node)| node.label().map(str::to_owned))
    };
    assert_eq!(
        node_label("plugin-counter-increment").as_deref(),
        Some("Increment plugin counter, currently 0")
    );

    rt.click("sidebar-settings");
    rt.click("settings-nav-plugins");
    let elements = rt.elements();
    let info = |key: &str| {
        elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing settings element {key}"))
    };
    assert_eq!(info("settings-back").role, "button");
    assert_eq!(info("settings-back").label.as_deref(), Some("戻る"));
    assert_eq!(info("settings-sections").role, "listbox");
    assert_eq!(info("settings-nav-plugins").role, "option");
    assert_eq!(info("plugin-select-local-example").role, "option");
    let tree = rt.accessibility_tree();
    let selected = |key: &str| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some(key))
            .and_then(|(_, node)| node.is_selected())
    };
    assert_eq!(selected("settings-nav-plugins"), Some(true));
    assert_eq!(selected("settings-nav-general"), Some(false));
    rt.click("plugin-select-local-example");
    let elements = rt.elements();
    let info = |key: &str| {
        elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing settings element {key}"))
    };
    assert_eq!(info("plugin-reload-local-example").role, "button");
    assert_eq!(
        info("plugin-reload-local-example").label.as_deref(),
        Some("Reload Local example (mock)")
    );
    let toggle = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("plugin-toggle-local-example"))
        .expect("plugin toggle");
    assert_eq!(toggle.role, "switch");
    let tree = rt.accessibility_tree();
    let toggle_state = tree
        .nodes
        .iter()
        .find(|(_, node)| node.author_id() == Some("plugin-toggle-local-example"))
        .and_then(|(_, node)| node.toggled());
    assert_eq!(toggle_state, Some(Toggled::True));

    let mut live_state = State::default();
    scenes::live_plugin_panel_scene(&mut live_state);
    let mut live_rt = runtime(live_state);
    live_rt.frame(0.0);
    let live_elements = live_rt.elements();
    let live_info = |key: &str| {
        live_elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing live plugin element {key}"))
    };
    assert_eq!(live_info("root-panel-2-increment").role, "button");
    assert_eq!(
        live_info("root-panel-2-increment").label.as_deref(),
        Some("Increment plugin counter, currently 0")
    );
    assert!(live_info("root-panel-2-increment").focusable);

    let live_tree = live_rt.accessibility_tree();
    let live_label = live_tree
        .nodes
        .iter()
        .find(|(_, node)| node.author_id() == Some("root-panel-2-increment"))
        .and_then(|(_, node)| node.label().map(str::to_owned));
    assert_eq!(
        live_label.as_deref(),
        Some("Increment plugin counter, currently 0")
    );
    assert!(live_rt.state.bridge_commands.is_none());
}

#[test]
fn disconnected_and_error_scene_shows_banner_and_blocks_submission_without_daemon_claim() {
    let mut state = State::default();
    scenes::disconnected_scene(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);

    let elements = rt.elements();
    let connection = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("connection-status"))
        .expect("connection status");
    assert_eq!(connection.role, "status");
    assert!(
        connection
            .label
            .as_deref()
            .is_some_and(|label| label.starts_with("切断 ·"))
    );
    assert!(rt.find("visible-error").is_some());

    rt.update(|state, tx| {
        state.composer = TextEdit::new("hello");
        crate::composer::submit(state, tx);
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.outgoing_actions.is_empty());

    rt.click("dismiss-error");
    assert!(rt.state.visible_error.is_none());
}

#[test]
fn pending_permission_scene_constructor_is_deterministic() {
    let state = State::default();
    let request = sample_permission(&state);
    assert_eq!(request.id, "perm-001");
    assert_eq!(request.workspace_id, "ws-paseo");
    assert_eq!(request.agent_id, "agent-claude");
    assert_eq!(request.tool_name, "Bash");
}

#[test]
fn plugin_sidebar_navigation_only_sends_relevant_changes() {
    let mut state = State::default();
    let (commands, inputs) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let sync = |state: &State| {
        let visible = state.sidebar_visible_at(1280.0);
        state.sync_plugin_navigation(visible);
        state.sync_plugin_navigation(visible);
    };
    for open in [false, true] {
        state.sidebar_open = open;
        sync(&state);
    }
    state.page = Page::Settings;
    sync(&state);
    assert!(inputs.try_recv().is_err());

    let mut greeting = State::default();
    scenes::plugin_greeting_screen_scene(&mut greeting);
    state.plugin_surfaces = greeting.plugin_surfaces;
    for (page, expected) in [(Page::Settings, false), (Page::Workspace, true)] {
        state.page = page;
        sync(&state);
        assert!(matches!(
            inputs.try_recv(),
            Ok(BridgeCommand::PluginNavigation {
                sidebar_visible,
                current_screen: None,
                ..
            }) if sidebar_visible == expected
        ));
        assert!(inputs.try_recv().is_err());
    }
}

#[test]
fn plugin_screen_close_restores_nested_routes_without_sidebar() {
    let mut state = State::default();
    scenes::plugin_greeting_screen_scene(&mut state);
    let Page::PluginScreen(route) = state.page.clone() else {
        unreachable!()
    };
    state.close_plugin_screen();
    assert_eq!(state.page, Page::Workspace);
    state.sidebar_open = false;
    state.page = Page::History;
    state.open_plugin_screen(route.clone());
    let mut detail = route.clone();
    detail.params.insert("name".into(), "Details".into());
    state.open_plugin_screen(detail);
    let mut rt = runtime(state);
    rt.frame(0.016);
    assert!(rt.find("sidebar-archive").is_none());
    for expected in [Page::PluginScreen(route), Page::History] {
        rt.click("plugin-surface-close");
        rt.frame(0.016);
        assert_eq!(rt.state.page, expected);
    }
}

#[test]
fn plugin_sidebar_navigation_tracks_page_and_handles_removal() {
    let mut state = State::default();
    scenes::plugin_greeting_screen_scene(&mut state);
    let Page::PluginScreen(mut route) = state.page else {
        unreachable!()
    };
    route.params.insert("name".into(), "Paseo".into());
    state.page = Page::Workspace;
    let panels = &mut state.plugin_surfaces;
    let mut second = panels[0].clone();
    second.panel_id = "another".into();
    panels.push(second);
    let (commands, inputs) = std::sync::mpsc::channel();
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(received);
    let mut rt = runtime(state);
    rt.frame(0.016);
    let keys = rt
        .elements()
        .into_iter()
        .filter_map(|e| e.key)
        .filter(|k| k == "sidebar-schedules" || k.starts_with("sidebar-plugin-"))
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        [
            "sidebar-plugin-greeting-example-greeting",
            "sidebar-plugin-greeting-example-another",
            "sidebar-schedules"
        ]
    );
    let poll = |rt: &mut Runtime<State>| {
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.016);
    };
    events
        .send(BridgeEvent::OpenPluginScreen(route.clone()))
        .unwrap();
    poll(&mut rt);
    assert_eq!(rt.state.page, Page::PluginScreen(route.clone()));
    assert!(inputs.try_iter().any(|c| matches!(c, BridgeCommand::PluginNavigation { current_screen: Some(r), sidebar_visible: true, .. } if r == route)));
    assert!(rt.find("plugin-screen-title").is_some());
    events
        .send(BridgeEvent::PluginPanelsUpdated { plugins: vec![] })
        .unwrap();
    poll(&mut rt);
    assert!(rt.find("plugin-screen-unavailable").is_some());
    assert!(rt.find(&keys[0]).is_none());
    assert!(rt.find("sidebar-nav").is_none());
    rt.update(|state, _| crate::sidebar_actions::open_history(state));
    rt.frame(0.016);
    assert_eq!(rt.state.page, Page::History);
    assert!(inputs.try_iter().any(|c| matches!(
        c,
        BridgeCommand::PluginNavigation {
            current_screen: None,
            sidebar_visible: true,
            ..
        }
    )));
}

#[test]
fn legacy_plugin_sidebar_items_open_their_surface() {
    let mut state = State::default();
    scenes::plugin_greeting_screen_scene(&mut state);
    state.page = Page::History;
    let item = |id: &str, title: &str| paseo_plugin_ui::PluginLegacySidebarItem {
        id: id.into(),
        title: title.into(),
        icon: Some(paseo_plugin_ui::PluginIcon::Named("Gauge".into())),
        surface: "greeting".into(),
    };
    state.plugin_runtime_snapshots[0].sidebar_items = vec![
        item("limits", "Usage Monitor"),
        item("history", "Usage history"),
    ];
    let mut rt = runtime(state);
    rt.frame(0.016);
    let rows: Vec<_> = rt
        .elements()
        .into_iter()
        .filter_map(|e| e.key)
        .filter(|key| key.starts_with("sidebar-plugin-greeting-example-"))
        .collect();
    let row = |id: &str| format!("sidebar-plugin-greeting-example-{id}");
    assert_eq!(rows, [row("limits"), row("history"), row("greeting")]);

    // Settings orders and hides the rows; a stopped plugin's entry keeps its place.
    let stored = |key: &str, visible| crate::preferences::SidebarFooterItem {
        key: key.into(),
        visible,
    };
    let mut state = std::mem::take(&mut rt.state);
    state.settings.sidebar_nav_items = vec![stored("plugin:gone:x", false)];
    crate::state::open_settings(&mut state);
    crate::state::select_settings_section(&mut state, crate::state::SettingsSection::Sidebar);
    rt = Runtime::new(
        state,
        crate::view,
        (1280.0, 2400.0),
        rune::Env::new(true, 1.0),
    );
    rt.frame(0.016);
    rt.click("sidebar-nav-move-up-plugin:greeting-example:history");
    rt.click("sidebar-nav-toggle-plugin:greeting-example:limits");
    assert_eq!(
        rt.state.settings.sidebar_nav_items,
        [
            stored("plugin:gone:x", false),
            stored("plugin:greeting-example:history", true),
            stored("plugin:greeting-example:limits", false),
            stored("plugin:greeting-example:greeting", true),
        ]
    );
    rt.update(|state, _| state.page = Page::History);
    rt.frame(0.016);
    assert!(rt.find(&row("limits")).is_none());
    let place = |rt: &Runtime<State>, id: &str| rt.find(&row(id)).unwrap().1;
    assert!(place(&rt, "history") < place(&rt, "greeting"));
    rt.update(|state, _| state.settings.sidebar_nav_items.clear());
    rt.frame(0.016);

    let title = |rt: &mut Runtime<State>| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("plugin-screen-title"))
            .and_then(|e| e.text)
    };
    // Pressing the open row again must not add a page to go back through.
    for _ in 0..2 {
        rt.click(&row("history"));
        rt.frame(0.016);
        assert_eq!(title(&mut rt).as_deref(), Some("Usage history"));
        assert!(rt.find("plugin-screen-icon").is_some());
    }
    assert!(matches!(&rt.state.page, Page::PluginScreen(route)
        if route.screen_id == "greeting" && route.sidebar_item.as_deref() == Some("history")));
    let expanded = |rt: &mut Runtime<State>, id: &str| {
        let key = row(id);
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_ref() == Some(&key))
            .unwrap()
            .expanded
    };
    assert_eq!(expanded(&mut rt, "history"), Some(true));
    assert_eq!(expanded(&mut rt, "limits"), Some(false));

    rt.click("plugin-surface-close");
    rt.frame(0.016);
    assert_eq!(rt.state.page, Page::History);
}

#[test]
fn plugin_panel_location_prefers_supported_request_then_workspace_then_first() {
    use crate::plugin_panel::resolve_panel_location;
    let both = ["explorer".to_owned(), "workspace".to_owned()];
    assert_eq!(
        resolve_panel_location(&both, Some("explorer")),
        Some("explorer")
    );
    assert_eq!(resolve_panel_location(&both, None), Some("workspace"));
    assert_eq!(resolve_panel_location(&both, Some("unknown")), None);
    assert_eq!(resolve_panel_location(&both[..1], Some("workspace")), None);
    assert_eq!(resolve_panel_location(&both[..1], None), Some("explorer"));
    assert_eq!(resolve_panel_location(&[], None), Some("workspace"));
}

#[test]
fn plugin_agent_tabs_validate_membership_focus_and_render_only_the_selected_target() {
    use crate::state::{WorkspaceTab, open_requested_panel};

    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    state.workspaces[0].background = true;
    let panels = &mut state.plugin_runtime_snapshots[0].panels;
    for agent in ["agent-claude", "agent-review"] {
        let mut details = panels[0].clone();
        details.panel_id = "details".into();
        details.title = "Details".into();
        details.agent_id = Some(agent.into());
        panels.push(details);
    }
    let (commands, inputs) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let open = |s: &mut State, ws, agent| {
        open_requested_panel(
            s,
            "local-example",
            "details",
            Some(ws),
            agent,
            true,
            "workspace",
        );
    };
    let original = state.active_tab.clone();
    let count = state.selected_workspace_tabs().len();
    open(&mut state, "missing", Some("agent-review"));
    open(&mut state, "ws-plugins", Some("agent-review"));
    open(&mut state, "ws-paseo", Some("missing"));
    open(&mut state, "ws-paseo", None);
    assert_eq!(state.selected_workspace, "ws-paseo");
    assert_eq!(state.active_tab, original);
    assert_eq!(state.selected_workspace_tabs().len(), count);
    assert!(inputs.try_recv().is_err());

    let tab = |agent: &str| WorkspaceTab::PluginPanel {
        plugin_id: "local-example".into(),
        panel_id: "details".into(),
        agent_id: Some(agent.into()),
    };
    let a = tab("agent-claude");
    let b = tab("agent-review");
    open(&mut state, "ws-paseo", Some("agent-claude"));
    open(&mut state, "ws-paseo", Some("agent-review"));
    assert_ne!(a.key(), b.key());
    assert_eq!(state.active_tab, ActiveTab::Other(b.clone()));
    open(&mut state, "ws-paseo", Some("agent-claude"));
    assert_eq!(state.active_tab, ActiveTab::Other(a.clone()));
    assert_eq!(state.selected_workspace_tabs().len(), count + 2);
    let mounted = inputs
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::PluginWorkspaceInput { open_panels, .. } => Some(open_panels),
            _ => None,
        })
        .last()
        .unwrap();
    assert_eq!(
        mounted
            .into_iter()
            .filter_map(|(_, target, _)| target.agent_id)
            .collect::<Vec<_>>(),
        ["agent-claude", "agent-review"]
    );
    assert_eq!(state.available_plugin_panels().len(), 1);
    let mut rt = runtime(state);
    rt.frame(0.016);
    for key in [a.key(), b.key()] {
        let chip = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_ref() == Some(&key))
            .unwrap();
        assert_eq!(chip.label.as_deref(), Some("Details"));
    }
    assert!(rt.find("tab-plugin-local-example-counter").is_some());
    assert!(
        rt.find("root-agent-agent-claude-panel-2-increment")
            .is_some()
    );
    rt.click(&b.key());
    rt.frame(0.016);
    assert!(
        rt.find("root-agent-agent-review-panel-2-increment")
            .is_some()
    );
    rt.click("new-tab-button");
    assert!(rt.find("new-tab-plugin-local-example-counter").is_some());
    assert!(rt.find("new-tab-plugin-local-example-details").is_none());
    rt.click("new-tab-button");
    rt.update(|s, _| {
        s.workspaces[0]
            .agents
            .retain(|agent| agent.id != "agent-review");
    });
    rt.frame(0.016);
    assert!(rt.find("live-plugin-panels-empty").is_some());
    assert!(
        rt.find("root-agent-agent-review-panel-2-increment")
            .is_none()
    );
}

#[test]
fn explorer_plugin_agent_chips_select_and_close_independently() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    for id in ["agent-claude", "agent-review", "agent-claude"] {
        crate::state::open_requested_panel(
            &mut state,
            "local-example",
            "details",
            Some("ws-paseo"),
            Some(id),
            true,
            "explorer",
        );
    }
    let mut rt = runtime(state);
    rt.frame(0.016);
    let first = "explorer-tab-local-example:details:agent:agent-claude";
    let second = "explorer-tab-local-example:details:agent:agent-review";
    assert!(rt.find(first).is_some());
    assert!(rt.find(second).is_some());
    rt.click(second);
    rt.frame(0.016);
    assert!(matches!(rt.state.explorer_tab(),
        crate::explorer::ExplorerTab::Plugin { agent_id: Some(id), .. } if id == "agent-review"
    ));
    rt.click("explorer-close-local-example:details:agent:agent-claude");
    rt.frame(0.016);
    assert!(rt.find(first).is_none());
    assert!(rt.find(second).is_some());
}

#[test]
fn plugin_open_panel_selects_explorer_and_refocuses_workspace_tab() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    let panels = &mut state.plugin_runtime_snapshots[0].panels;
    panels[0].locations.push("explorer".into());
    let mut explorer = panels[0].clone();
    explorer.location = "explorer".into();
    panels.push(explorer);
    assert_eq!(state.available_plugin_panels().len(), 1);
    assert_eq!(state.explorer_plugin_panels().count(), 1);
    let (commands, inputs) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mounted = || {
        inputs
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::PluginWorkspaceInput { open_panels, .. } => Some(open_panels),
                _ => None,
            })
            .last()
            .expect("panel layout sent")
    };
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_events = Some(received);
    let mut rt = runtime(state);
    let open = |rt: &mut Runtime<State>, location: &str, agent_id: Option<&str>| {
        events
            .send(BridgeEvent::OpenPluginPanel {
                plugin_id: "local-example".into(),
                panel_id: "counter".into(),
                workspace_id: agent_id.map(|_| "ws-plugins".to_owned()),
                agent_id: agent_id.map(str::to_owned),
                agent_panel: false,
                location: location.into(),
            })
            .unwrap();
        rt.update(|state, tx| {
            crate::live::poll(state, 0.0, tx);
        });
        rt.frame(0.016);
    };
    open(&mut rt, "explorer", None);
    assert_eq!(mounted().len(), 2);
    assert!(rt.find("explorer-tab-local-example-counter").is_some());
    assert!(rt.find("explorer-root-panel-2-increment").is_some());
    assert!(rt.find("root-panel-2-increment").is_some());
    assert!(rt.find("explorer-tab-files").is_some());
    rt.click("explorer-tab-files");
    rt.frame(0.016);
    assert!(rt.find("explorer-root-panel-2-increment").is_none());
    assert_eq!(
        mounted(),
        [("local-example".into(), "counter".into(), "workspace".into())].into()
    );
    open(&mut rt, "workspace", Some("agent-counter"));
    assert_eq!(rt.state.selected_workspace, "ws-plugins");
    let tab = rt.state.active_tab.clone();
    assert!(matches!(
        tab,
        ActiveTab::Other(crate::state::WorkspaceTab::PluginPanel { agent_id: None, .. })
    ));
    let count = rt.state.selected_workspace_tabs().len();
    rt.update(|state, _| select_agent(state, "ws-plugins", "agent-counter"));
    open(&mut rt, "workspace", None);
    assert_eq!(rt.state.active_tab, tab);
    assert_eq!(rt.state.selected_workspace_tabs().len(), count);
    let ActiveTab::Other(panel) = tab else {
        unreachable!()
    };
    rt.update(|state, _| crate::state::close_workspace_tab(state, &panel));
    assert!(mounted().is_empty());
}

#[test]
fn timeline_plugin_rows_request_only_visible_items_and_mount_the_cached_tree() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    state.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    let agent = state.agent_by_id_mut("agent-claude").unwrap();
    agent.timeline = (1..=100)
        .map(|seq| {
            daemon_row("plugin", seq).with_plugin(crate::timeline::PluginItem {
                id: seq.to_string(),
                plugin_id: "local-example".into(),
                kind: "build".into(),
                version: 1.into(),
                data: seq.into(),
            })
        })
        .collect();
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut rt = runtime(state);
    rt.frame(0.0);
    open_agent(&mut rt, "agent-claude");
    rt.frame(0.1);
    crate::view::session::sync_plugin_rows(&mut rt.state);
    let rows = received
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::PluginTimelineRows(rows) => Some(rows),
            _ => None,
        })
        .expect("visible rows");
    let [_, top, _, height] = rt.presented("timeline-scroll").unwrap().0;
    let visible = (1..=100)
        .filter(|id| {
            rt.presented(&format!("timeline-entry-agent-claude-plugin-{id}"))
                .is_some_and(|(rect, _)| rect[1] < top + height && rect[1] + rect[3] > top)
        })
        .map(|id| id.to_string())
        .collect::<std::collections::BTreeSet<_>>();
    assert!(!visible.is_empty() && visible.len() < 100);
    assert_eq!(
        rows.keys()
            .map(|key| key.item.clone())
            .collect::<std::collections::BTreeSet<_>>(),
        visible
    );
    let middle = rows.len() / 2;
    let (key, input) = rows.into_iter().nth(middle).unwrap();
    let path = format!(
        "timeline-entry-agent-claude-plugin-{}-plugin-increment",
        key.item
    );
    let mut tree = scenes::live_counter_tree(7, 0, 42);
    tree.panel_id = format!("timeline:build/1:{}", key.item);
    let expected = tree.panel_id.clone();
    let changed = key.item.clone();
    let paseo_plugin_ui::NeutralNode::Element { mut children, .. } = tree.root else {
        panic!("expected panel children");
    };
    tree.root = children.pop().unwrap();
    rt.state.plugin_runtime_snapshots[0].timeline.insert(
        key,
        crate::state::PluginRowSnapshot {
            input,
            tree: Some(tree.into()),
        },
    );
    rt.invalidate();
    rt.frame(0.2);
    assert!(rt.find(&path).is_some());
    // The tree stays while the plugin draws the changed data.
    let entries = &mut rt.state.agent_by_id_mut("agent-claude").unwrap().timeline;
    let entry = entries.iter_mut().find(|entry| {
        let item = entry.plugin.as_ref().unwrap();
        item.id == changed
    });
    let item = entry.unwrap().plugin.as_mut().unwrap();
    std::sync::Arc::make_mut(item).data = "changed".into();
    rt.invalidate();
    rt.frame(0.25);
    assert!(rt.find(&path).is_some());
    rt.click(&path);
    assert!(received.try_iter().any(|command| matches!(command,
        BridgeCommand::DispatchPluginUiEvent { panel_id, revision: 7, handler_id: 42, .. } if panel_id == expected)));
    rt.state
        .agent_by_id_mut("agent-claude")
        .unwrap()
        .timeline
        .clear();
    rt.invalidate();
    rt.frame(0.3);
    crate::view::session::sync_plugin_rows(&mut rt.state);
    assert!(
        matches!(received.try_iter().last(), Some(BridgeCommand::PluginTimelineRows(rows)) if rows.is_empty())
    );
}

#[test]
fn live_plugin_panels_from_another_workspace_are_cleared_and_ignored() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    let glyph = crate::plugin_icons::counter_icon();
    state.plugin_runtime_snapshots[0].panels[0].icon = Some(glyph.clone());
    assert_eq!(state.available_plugin_panels()[0].icon, Some(glyph));
    let (events, received) = std::sync::mpsc::channel();
    state.bridge_events = Some(received);
    let paseo_snapshot = state.plugin_runtime_snapshots.clone();
    assert_eq!(state.selected_workspace, "ws-paseo");
    assert_eq!(paseo_snapshot[0].panels[0].workspace_id, "ws-paseo");

    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(
        rt.find("tab-plugin-local-example-counter-plugin-icon")
            .is_some()
    );
    assert!(rt.find("live-plugin-panel-local-example-counter").is_some());
    assert!(rt.find("root-panel-2-increment").is_some());

    // Switching A -> B must not leave A's panel tree (and its press targets) under B.
    open_agent(&mut rt, "agent-counter");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.selected_workspace, "ws-plugins");
    assert!(rt.find("live-plugin-panel-local-example-counter").is_none());
    assert!(rt.find("root-panel-2-increment").is_none());
    assert!(
        rt.state
            .plugin_runtime_snapshots
            .iter()
            .all(|plugin| plugin.panels.is_empty())
    );

    // A snapshot rendered for A that was queued before the worker saw B is ignored.
    events
        .send(BridgeEvent::PluginPanelsUpdated {
            plugins: paseo_snapshot.clone(),
        })
        .expect("queue stale snapshot");
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plugin_runtime_snapshots.len(), 1);
    assert!(rt.state.plugin_runtime_snapshots[0].panels.is_empty());
    assert!(rt.find("live-plugin-panel-local-example-counter").is_none());
    assert!(rt.find("root-panel-2-increment").is_none());

    // The snapshot rendered for B is shown.
    let mut plugins_snapshot = paseo_snapshot;
    plugins_snapshot[0].panels[0].workspace_id = "ws-plugins".to_owned();
    events
        .send(BridgeEvent::PluginPanelsUpdated {
            plugins: plugins_snapshot,
        })
        .expect("queue current snapshot");
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(1.0 / 60.0);
    rt.click("new-tab-button");
    rt.click("new-tab-plugin-local-example-counter");
    assert!(rt.find("live-plugin-panel-local-example-counter").is_some());
    assert!(rt.find("root-panel-2-increment").is_some());
}

/// Scripted-input tests that replay JSON fixtures through Rune's own headless `--script` runner
/// (`App::args(..).try_run()`), so taps, typing and keys go through Rune's hit testing, focus and
/// key routing rather than through our handlers. Assertions read Rune's `--tree`/`--tree-at`
/// element dumps plus a copy of the final state taken by an observing `poll` hook.
mod script_replay {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Receiver, Sender, channel};

    use rune::{App, AppSpec, Tx, Waker};
    use serde_json::Value;

    use crate::bridge::{BridgeCommand, BridgeEvent};
    use crate::scenes;
    use crate::state::{
        AgentStatus, ConnectionStatus, MockOutgoingAction, PluginActionKind, PluginActionOutcome,
        PluginActionState, PluginActionStatus, PluginInstallation, PluginStatus, State,
    };

    use super::rune_gpu;

    /// The parts of [`State`] the tests assert, copied after every poll of the scripted run.
    #[derive(Clone, Debug, Default)]
    struct Observed {
        outgoing_actions: Vec<MockOutgoingAction>,
        composer_text: String,
        pending_permission: Option<String>,
        visible_error: Option<String>,
        counter_value: u32,
        selected_workspace: String,
        selected_agent: String,
        selected_agent_status: Option<AgentStatus>,
        selected_plugin: String,
        plugin_actions: BTreeMap<String, PluginActionState>,
    }

    impl Observed {
        fn of(state: &State) -> Self {
            Self {
                outgoing_actions: state.outgoing_actions.clone(),
                composer_text: state.composer.text.clone(),
                pending_permission: state
                    .pending_permission
                    .as_ref()
                    .map(|request| request.id.clone()),
                visible_error: state
                    .visible_error
                    .as_ref()
                    .map(|error| error.title.clone()),
                counter_value: state.counter.value,
                selected_workspace: state.selected_workspace.clone(),
                selected_agent: state.selected_agent.clone(),
                selected_agent_status: state.selected_agent().map(|agent| agent.status),
                selected_plugin: state.selected_plugin.clone(),
                plugin_actions: state.plugin_actions.clone(),
            }
        }
    }

    /// Per-test-thread wiring between the test body and the hooks Rune calls during the run.
    /// Rune renders a headless `try_run` on the calling thread, which `setup_ran` verifies.
    #[derive(Default)]
    struct Harness {
        bridge: Option<(Sender<BridgeCommand>, Receiver<BridgeEvent>)>,
        feed: Option<Sender<BridgeEvent>>,
        timed_events: Vec<(f64, BridgeEvent)>,
        /// Test-specific state adjustment applied by `setup`, after Rune applied the scene and
        /// before the first poll drains the initial bridge events.
        prepare: Option<fn(&mut State)>,
        setup_ran: bool,
        observed: Option<Observed>,
    }

    thread_local! {
        static HARNESS: RefCell<Harness> = RefCell::new(Harness::default());
    }

    /// `AppSpec::setup` for scripted runs: installs in-memory bridge channels exactly where
    /// `live::setup` installs the real bridge's, without spawning a bridge thread or daemon.
    fn install_scripted_bridge(state: &mut State, _waker: Waker) {
        HARNESS.with(|harness| {
            let mut harness = harness.borrow_mut();
            harness.setup_ran = true;
            if let Some(prepare) = harness.prepare.take() {
                prepare(state);
            }
            if let Some((commands, events)) = harness.bridge.take() {
                state.bridge_commands = Some(commands);
                state.bridge_events = Some(events);
            }
        });
    }

    /// `AppSpec::poll` for scripted runs: releases bridge events whose virtual time has come,
    /// runs the real `live::poll`, and copies the resulting state out for the assertions.
    fn observe_poll(state: &mut State, seconds: f64, tx: &mut Tx) -> bool {
        HARNESS.with(|harness| {
            let mut harness = harness.borrow_mut();
            let mut due = Vec::new();
            let mut index = 0;
            while index < harness.timed_events.len() {
                if harness.timed_events[index].0 <= seconds {
                    due.push(harness.timed_events.remove(index).1);
                } else {
                    index += 1;
                }
            }
            if let Some(feed) = &harness.feed {
                for event in due {
                    feed.send(event)
                        .expect("scripted bridge event receiver is alive");
                }
            }
        });
        let changed = crate::live::poll(state, seconds, tx);
        HARNESS.with(|harness| harness.borrow_mut().observed = Some(Observed::of(state)));
        changed
    }

    /// Arms a scripted bridge: `initial` events are queued before the first frame and `timed`
    /// ones are delivered at their virtual time. Returns the UI → bridge command receiver.
    fn arm_bridge(
        initial: Vec<BridgeEvent>,
        timed: Vec<(f64, BridgeEvent)>,
    ) -> Receiver<BridgeCommand> {
        let (commands, received) = channel();
        let (feed, events) = channel();
        for event in initial {
            feed.send(event).expect("queue initial bridge event");
        }
        HARNESS.with(|harness| {
            let mut harness = harness.borrow_mut();
            harness.bridge = Some((commands, events));
            harness.feed = Some(feed);
            harness.timed_events = timed;
        });
        received
    }

    /// Registers a state adjustment that the scripted `setup` applies on top of the scene.
    fn prepare_state(prepare: fn(&mut State)) {
        HARNESS.with(|harness| harness.borrow_mut().prepare = Some(prepare));
    }

    struct Replay {
        /// Rune's `--tree` dump, taken one second after the script's last event.
        tree: Value,
        /// Rune's `--tree-at` dumps, one per requested mark, in order.
        trees_at: Vec<Value>,
        observed: Observed,
    }

    fn fixture(name: &str) -> PathBuf {
        crate::test_paths::manifest_dir()
            .join("tests/fixtures/scripts")
            .join(name)
    }

    fn read_json(path: &Path) -> Value {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    /// Runs `scene` headlessly while Rune replays `script`, through the app's own view, scenes
    /// and `live::poll`. `None` (after one skip line) when the host has no GPU adapter.
    fn replay(scene: &str, script: &Path, tree_at_marks: &[&str]) -> Option<Replay> {
        let dir = tempfile::tempdir().expect("temporary output directory");
        let tree_path = dir.path().join("tree.json");
        let mut args = vec![
            "--scene".to_owned(),
            scene.to_owned(),
            "--script".to_owned(),
            script.display().to_string(),
            "--tree".to_owned(),
            tree_path.display().to_string(),
            "--scale".to_owned(),
            "1".to_owned(),
        ];
        if !tree_at_marks.is_empty() {
            args.push("--tree-at".to_owned());
            args.push(
                tree_at_marks
                    .iter()
                    .map(|mark| format!("mark:{mark}"))
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        let spec = AppSpec::<State> {
            setup: Some(install_scripted_bridge),
            poll: Some(observe_poll),
            ..crate::spec()
        };
        let run = App::new(spec).args(args).try_run();

        let harness = HARNESS.with(|harness| std::mem::take(&mut *harness.borrow_mut()));
        if let Err(error) = run {
            rune_gpu::skip_without_gpu_adapter(&format!("headless replay of {scene}"), &error);
            return None;
        }
        assert!(
            harness.setup_ran,
            "Rune must run the headless app on the test thread"
        );
        let observed = harness.observed.expect("poll observed the scripted run");
        let trees_at = (0..tree_at_marks.len())
            .map(|index| read_json(&dir.path().join(format!("tree.{index}.json"))))
            .collect();
        Some(Replay {
            tree: read_json(&tree_path),
            trees_at,
            observed,
        })
    }

    fn element<'a>(tree: &'a Value, key: &str) -> Option<&'a Value> {
        tree["elements"]
            .as_array()
            .expect("tree has an elements array")
            .iter()
            .find(|element| element["key"] == key)
    }

    fn has_element(tree: &Value, key: &str) -> bool {
        element(tree, key).is_some()
    }

    fn focusable(tree: &Value, key: &str) -> bool {
        element(tree, key).unwrap_or_else(|| panic!("missing element {key}"))["focusable"]
            .as_bool()
            .expect("focusable flag")
    }

    fn label<'a>(tree: &'a Value, key: &str) -> Option<&'a str> {
        element(tree, key).and_then(|element| element["label"].as_str())
    }

    fn text<'a>(tree: &'a Value, key: &str) -> Option<&'a str> {
        element(tree, key).and_then(|element| element["text"].as_str())
    }

    /// Elements other than `excluded_key` whose text is exactly `wanted`.
    fn texts_equal_outside(tree: &Value, excluded_key: &str, wanted: &str) -> usize {
        tree["elements"]
            .as_array()
            .expect("tree has an elements array")
            .iter()
            .filter(|element| element["key"] != excluded_key && element["text"] == wanted)
            .count()
    }

    fn any_text(tree: &Value, predicate: impl Fn(&str) -> bool) -> bool {
        tree["elements"]
            .as_array()
            .expect("tree has an elements array")
            .iter()
            .filter_map(|element| element["text"].as_str())
            .any(predicate)
    }

    /// The GPU skip must match only Rune's missing-adapter error, and never when
    /// `PASEO_REQUIRE_GPU_TESTS=1` asks for the GPU tests to be mandatory.
    #[test]
    fn gpu_tests_skip_only_when_rune_reports_no_adapter() {
        let missing = "no GPU adapter: No suitable graphics adapter found";
        assert!(rune_gpu::should_skip(missing, false));
        assert!(!rune_gpu::should_skip(missing, true));
        for other in [
            r#"no GPU adapter matches WGPU_ADAPTER_NAME="Missing""#,
            "no GPU device: Metal device does not support MTLSharedEvent",
            "no software GPU adapter: No suitable graphics adapter found",
            "the provided GPU device was lost before headless rendering started",
            "unknown scene: nope",
        ] {
            assert!(!rune_gpu::should_skip(other, false), "{other}");
            assert!(!rune_gpu::should_skip(other, true), "{other}");
        }
    }

    #[test]
    fn scripted_typing_and_enter_submit_the_composer_prompt() {
        let Some(replay) = replay(
            "default",
            &fixture("composer_submit.json"),
            &["typed", "submitted"],
        ) else {
            return;
        };
        const PROMPT: &str = "hello from the script";

        let typed = &replay.trees_at[0];
        assert!(
            focusable(typed, "send"),
            "typed text enables the Send button before Enter"
        );
        assert_eq!(text(typed, "input"), Some(PROMPT));
        assert_eq!(
            texts_equal_outside(typed, "input", PROMPT),
            0,
            "nothing is submitted before Enter"
        );

        let submitted = &replay.trees_at[1];
        assert_ne!(text(submitted, "input"), Some(PROMPT));
        assert_eq!(
            texts_equal_outside(submitted, "input", PROMPT),
            1,
            "the submitted prompt is rendered once in the timeline"
        );
        assert!(
            !focusable(submitted, "send"),
            "the cleared composer disables Send again"
        );
        assert!(replay.tree["elements"].as_array().is_some_and(|elements| {
            elements.iter().any(|element| {
                element["key"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("stream-indicator-"))
            })
        }));

        let observed = &replay.observed;
        assert_eq!(
            observed.outgoing_actions,
            [MockOutgoingAction::PromptSubmitted {
                workspace_id: "ws-paseo".to_owned(),
                agent_id: "agent-claude".to_owned(),
                prompt: PROMPT.to_owned(),
            }]
        );
        assert!(observed.composer_text.is_empty());
        assert_eq!(observed.selected_agent_status, Some(AgentStatus::Streaming));
    }

    #[test]
    fn scripted_tap_approves_the_pending_permission_card() {
        let Some(replay) = replay(
            "pending-permission",
            &fixture("permission_approve.json"),
            &["card-shown"],
        ) else {
            return;
        };

        let shown = &replay.trees_at[0];
        assert!(has_element(
            shown,
            "permission-approve-12:agent-claude-perm-001"
        ));
        assert!(has_element(
            shown,
            "permission-deny-12:agent-claude-perm-001"
        ));

        assert!(!has_element(
            &replay.tree,
            "permission-approve-12:agent-claude-perm-001"
        ));
        assert!(!has_element(
            &replay.tree,
            "permission-deny-12:agent-claude-perm-001"
        ));
        assert!(any_text(&replay.tree, |text| text
            .starts_with("Permission approved for Bash")));

        let observed = &replay.observed;
        assert_eq!(
            observed.outgoing_actions,
            [MockOutgoingAction::PermissionResponded {
                permission_id: "perm-001".to_owned(),
                approved: true,
            }]
        );
        assert_eq!(observed.pending_permission, None);
        assert_eq!(observed.selected_agent_status, Some(AgentStatus::Idle));
    }

    #[test]
    fn scripted_tap_denies_the_pending_permission_card() {
        let Some(replay) = replay("pending-permission", &fixture("permission_deny.json"), &[])
        else {
            return;
        };

        assert!(!has_element(
            &replay.tree,
            "permission-approve-12:agent-claude-perm-001"
        ));
        assert!(any_text(&replay.tree, |text| text
            .starts_with("Permission denied for Bash")));
        assert_eq!(
            replay.observed.outgoing_actions,
            [MockOutgoingAction::PermissionResponded {
                permission_id: "perm-001".to_owned(),
                approved: false,
            }]
        );
        assert_eq!(replay.observed.pending_permission, None);
    }

    #[test]
    fn scripted_press_on_live_plugin_counter_dispatches_the_latest_revision_and_handler() {
        let mut scene_state = State::default();
        scenes::live_plugin_panel_scene(&mut scene_state);
        let mut rerendered = scene_state.plugin_runtime_snapshots.clone();
        rerendered[0].panels[0].tree = Some(scenes::live_counter_tree(2, 1, 2));
        let commands = arm_bridge(
            vec![BridgeEvent::ConnectionChanged(
                ConnectionStatus::Connected {
                    endpoint: "scripted test bridge".to_owned(),
                },
            )],
            vec![(
                0.5,
                BridgeEvent::PluginPanelsUpdated {
                    plugins: rerendered,
                },
            )],
        );

        let Some(replay) = replay(
            "live-plugin-panel",
            &fixture("live_plugin_counter_press.json"),
            &["first-press", "rerendered"],
        ) else {
            return;
        };

        let dispatched: Vec<(String, String, u64, u64)> = commands
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::DispatchPluginUiEvent {
                    plugin_id,
                    panel_id,
                    revision,
                    handler_id,
                    ..
                } => Some((plugin_id, panel_id, revision, handler_id)),
                _ => None,
            })
            .collect();
        assert_eq!(
            dispatched,
            [
                ("local-example".to_owned(), "counter".to_owned(), 1, 1),
                ("local-example".to_owned(), "counter".to_owned(), 2, 2),
            ],
            "each press carries the revision and handler id of the tree it was rendered from"
        );

        let first = &replay.trees_at[0];
        assert_eq!(
            label(first, "root-panel-2-increment"),
            Some("Increment plugin counter, currently 0")
        );
        let rerendered = &replay.trees_at[1];
        assert_eq!(
            label(rerendered, "root-panel-2-increment"),
            Some("Increment plugin counter, currently 1")
        );
        assert_eq!(
            text(rerendered, "root-panel-1-status"),
            Some("RPC counter: 1\nplugin subprocess")
        );
        assert_eq!(replay.observed.visible_error, None);
    }

    fn local_example_installation(version: &str) -> PluginInstallation {
        PluginInstallation {
            id: "local-example".to_owned(),
            registry_id: None,
            title: "Local example".to_owned(),
            version: version.to_owned(),
            source: "plugin-examples/local-plugin".to_owned(),
            enabled: true,
            required: false,
            status: PluginStatus::Running,
            directory: "plugin-examples/local-plugin".to_owned(),
            error: None,
            description: None,
            icon: None,
            media: Vec::new(),
        }
    }

    fn scratch_notes_installation() -> PluginInstallation {
        PluginInstallation {
            id: "scratch-notes".to_owned(),
            registry_id: None,
            title: "Scratch notes".to_owned(),
            version: "1.0.0".to_owned(),
            source: "plugins/scratch-notes".to_owned(),
            enabled: true,
            required: false,
            status: PluginStatus::Running,
            directory: "plugins/scratch-notes".to_owned(),
            error: None,
            description: Some("Markdown notes".to_owned()),
            icon: None,
            media: Vec::new(),
        }
    }

    /// Plugin settings commands (log reads and mutations) in the order the UI sent them.
    fn plugin_settings_commands(commands: &Receiver<BridgeCommand>) -> Vec<(&'static str, String)> {
        commands
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::FetchPluginLogs { plugin_id } => Some(("logs", plugin_id)),
                BridgeCommand::EnablePlugin { plugin_id } => Some(("enable", plugin_id)),
                BridgeCommand::DisablePlugin { plugin_id } => Some(("disable", plugin_id)),
                BridgeCommand::ReloadPlugin { plugin_id } => Some(("reload", plugin_id)),
                _ => None,
            })
            .collect()
    }

    /// Selecting a plugin on Settings → プラグイン and tapping its Reload control sends exactly one
    /// `ReloadPlugin` for that id, shows the reload as pending with the controls disabled, and
    /// then shows the bridge's result: the action status, the daemon-refreshed list row, and the
    /// restarted runtime's panel. This mirrors upstream's settings action, which marks the row
    /// pending and disables the item while the reload runs (packages/app/src/plugins/gallery/
    /// menus.tsx:300-306) and then replaces the row with the reloaded plugin and reports success
    /// (packages/app/src/plugins/gallery/actions.ts:52-66).
    #[test]
    fn scripted_tap_on_plugin_settings_reload_sends_reload_and_shows_the_reloaded_plugin() {
        let mut scene_state = State::default();
        scenes::live_plugin_panel_scene(&mut scene_state);
        let mut before_reload = scene_state.plugin_runtime_snapshots.clone();
        before_reload[0].panels[0].tree = Some(scenes::live_counter_tree(3, 2, 3));
        // The reload restarts the client runtime: a fresh first render, and the previous
        // runtime's cleanup ran.
        let mut after_reload = scene_state.plugin_runtime_snapshots;
        after_reload[0].panels[0].tree = Some(scenes::live_counter_tree(1, 0, 1));
        after_reload[0].last_shutdown_cleanup_invoked = true;

        // Another plugin starts out selected, so the script has to select `local-example`.
        prepare_state(|state| state.selected_plugin = "scratch-notes".to_owned());
        let commands = arm_bridge(
            vec![
                BridgeEvent::ConnectionChanged(ConnectionStatus::Connected {
                    endpoint: "scripted test bridge".to_owned(),
                }),
                BridgeEvent::PluginList {
                    plugins: vec![
                        local_example_installation("0.1.0"),
                        scratch_notes_installation(),
                    ],
                },
                BridgeEvent::PluginPanelsUpdated {
                    plugins: before_reload,
                },
            ],
            // The bridge reports the finished mutation, then the authoritative list refresh, and
            // the panel supervisor republishes the restarted runtime.
            vec![
                (
                    0.6,
                    BridgeEvent::PluginActionFinished {
                        plugin_id: "local-example".to_owned(),
                        action: PluginActionKind::Reload,
                        outcome: PluginActionOutcome::Succeeded,
                    },
                ),
                (
                    0.6,
                    BridgeEvent::PluginList {
                        plugins: vec![
                            local_example_installation("0.2.0"),
                            scratch_notes_installation(),
                        ],
                    },
                ),
                (
                    0.6,
                    BridgeEvent::PluginPanelsUpdated {
                        plugins: after_reload,
                    },
                ),
            ],
        );

        let Some(replay) = replay(
            "live-plugin-panel",
            &fixture("plugin_settings_reload.json"),
            &[
                "selected",
                "reload-pending",
                "pending-panel",
                "reloaded",
                "panel",
            ],
        ) else {
            return;
        };

        assert_eq!(
            plugin_settings_commands(&commands),
            [
                ("logs", "scratch-notes".to_owned()),
                ("logs", "local-example".to_owned()),
                ("reload", "local-example".to_owned()),
            ],
            "selecting reads the plugin's logs and the Reload tap sends one reload for its id"
        );

        let selected = &replay.trees_at[0];
        assert!(!has_element(
            selected,
            "plugin-cleanup-status-local-example"
        ));
        assert!(!has_element(
            selected,
            "plugin-client-console-local-example"
        ));
        assert_eq!(
            text(selected, "plugin-detail-title-local-example"),
            Some("Local example")
        );
        assert!(has_element(selected, "plugin-logs-loading-local-example"));
        assert!(!has_element(selected, "plugin-operation-local-example"));
        assert!(focusable(selected, "plugin-reload-local-example"));

        let pending = &replay.trees_at[1];
        assert_eq!(
            text(pending, "plugin-operation-local-example"),
            Some("再読み込み中…")
        );
        assert!(
            !focusable(pending, "plugin-reload-local-example"),
            "Reload is disabled while the reload is in flight"
        );
        assert!(!focusable(pending, "plugin-toggle-local-example"));
        assert_eq!(
            text(pending, "plugin-detail-meta-local-example"),
            Some("plugin-examples/local-plugin")
        );
        // While the reload is in flight the tab keeps showing the old runtime's last render.
        let pending_panel = &replay.trees_at[2];
        assert!(has_element(pending_panel, "workspace-tabs"));
        assert_eq!(
            text(pending_panel, "root-panel-1-status"),
            Some("RPC counter: 2\nplugin subprocess"),
            "the retained panel stays rendered until the restarted runtime publishes"
        );
        assert_eq!(
            label(pending_panel, "root-panel-2-increment"),
            Some("Increment plugin counter, currently 2")
        );

        let reloaded = &replay.trees_at[3];
        assert_eq!(
            text(reloaded, "plugin-cleanup-status-local-example"),
            Some("前回のランタイムのクリーンアップが完了しました")
        );
        assert_eq!(
            text(reloaded, "plugin-operation-local-example"),
            Some("Local example を再読み込みしました")
        );
        assert!(focusable(reloaded, "plugin-reload-local-example"));
        assert_eq!(
            text(reloaded, "plugin-detail-meta-local-example"),
            Some("plugin-examples/local-plugin"),
            "the detail page shows the daemon-refreshed installation"
        );
        assert_eq!(
            text(reloaded, "plugin-status-local-example"),
            Some("実行中 · 有効")
        );
        assert_eq!(
            text(reloaded, "plugin-version-local-example"),
            Some("0.2.0")
        );

        // Back from Settings, the plugin panel tab is still open on the restarted runtime.
        for (tree, when) in [(&replay.trees_at[4], "panel mark"), (&replay.tree, "end")] {
            assert!(!has_element(tree, "plugin-panel"), "{when}");
            assert_eq!(
                text(tree, "root-panel-1-status"),
                Some("RPC counter: 0\nThe RPC has not run yet."),
                "{when}: the panel shows the restarted runtime's first render"
            );
            assert_eq!(
                label(tree, "root-panel-2-increment"),
                Some("Increment plugin counter, currently 0"),
                "{when}"
            );
        }

        let observed = &replay.observed;
        assert_eq!(observed.selected_plugin, "local-example");
        assert_eq!(
            observed.plugin_actions.get("local-example"),
            Some(&PluginActionState {
                action: PluginActionKind::Reload,
                status: PluginActionStatus::Succeeded,
            })
        );
        assert_eq!(observed.visible_error, None);
        assert!(
            observed.outgoing_actions.is_empty(),
            "live reload never records a mock action"
        );
    }

    #[test]
    fn primary_flow_fixture_replays_navigation_prompt_interrupt_and_counter() {
        let script =
            crate::test_paths::manifest_dir().join("../../tests/fixtures/ui/primary_flow.json");
        let Some(replay) = replay(
            "default",
            &script,
            &["prompt-interrupted", "primary-flow-complete"],
        ) else {
            return;
        };

        let observed = &replay.observed;
        assert_eq!(observed.selected_workspace, "ws-paseo");
        assert_eq!(observed.selected_agent, "agent-claude");
        assert_eq!(
            observed.outgoing_actions,
            [
                MockOutgoingAction::PromptSubmitted {
                    workspace_id: "ws-paseo".to_owned(),
                    agent_id: "agent-claude".to_owned(),
                    prompt: "hello from headless".to_owned(),
                },
                MockOutgoingAction::InterruptRequested {
                    workspace_id: "ws-paseo".to_owned(),
                    agent_id: "agent-claude".to_owned(),
                },
                MockOutgoingAction::PluginCounterIncrementRequested {
                    plugin_id: "local-example".to_owned(),
                    input_value: 0,
                },
            ]
        );
        assert_eq!(observed.counter_value, 1);
        assert!(observed.composer_text.is_empty());

        let interrupted = &replay.trees_at[0];
        assert!(any_text(interrupted, |text| text == "hello from headless"));
        let complete = &replay.trees_at[1];
        assert!(has_element(complete, "tab-plugin-local-example-counter"));
        assert_eq!(
            label(complete, "plugin-counter-increment"),
            Some("Increment plugin counter, currently 1")
        );
    }
}

/// The reply renders as one Markdown message under its prompt, the turn's work folds into a
/// summary row that expands into the calls, and the finished turn ends in a footer with its
/// working time.
#[test]
fn a_collapsed_turn_folds_its_work_and_ends_in_a_footer() {
    let mut state = State::default();
    // By default nothing folds.
    state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseTurns;
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("timeline-entry-entry-1").is_some());
    assert!(rt.find("timeline-entry-entry-2").is_some());
    assert!(rt.find("turn-footer-entry-2-copy").is_some());
    assert!(rt.find("turn-footer-entry-2-duration").is_some());
    assert!(rt.find("turn-summary-entry-1-toggle").is_some());
    assert!(
        rt.find("timeline-entry-entry-1-edit-a").is_none(),
        "a folded call is hidden until its summary expands"
    );

    rt.update(|state, _| crate::state::toggle_timeline_row(state, "turn-summary-entry-1"));
    rt.frame(0.0);
    assert!(rt.find("timeline-entry-entry-1-edit-a").is_some());
    assert!(rt.find("entry-1-edit-a-detail").is_none());

    rt.update(|state, _| crate::state::toggle_timeline_row(state, "entry-1-edit-a"));
    rt.frame(0.0);
    assert!(rt.find("entry-1-edit-a-detail").is_some());

    rt.update(|state, _| crate::state::toggle_timeline_row(state, "turn-summary-entry-1"));
    rt.frame(0.0);
    assert!(rt.find("timeline-entry-entry-1-edit-a").is_none());
}

#[test]
fn plugin_external_link_press_only_requests_web_urls() {
    use crate::plugin_view::{PluginPalette, plugin_panel_tab};
    use paseo_plugin_ui::{HostComponentKind, NeutralNode};
    use serde_json::json;

    for live in [false, true] {
        let mut state = State::default();
        scenes::live_plugin_panel_scene(&mut state);
        state.live_mode = live;
        let panel = &mut state.plugin_runtime_snapshots[0].panels[0];
        // Use a distinct panel so mock mode also renders the neutral tree.
        panel.panel_id = "links".to_owned();
        let tree = panel.tree.as_mut().unwrap();
        tree.root = NeutralNode::Element {
            component: HostComponentKind::ExternalLink,
            key: Some("docs".to_owned()),
            props: [
                ("href".to_owned(), json!("HTTPS://Example.com/docs")),
                ("label".to_owned(), json!("Docs")),
            ]
            .into(),
            style: Default::default(),
            accessibility_role: None,
            accessibility_label: None,
            events: Default::default(),
            children: vec![],
        };
        let mut rt = Runtime::new(
            state,
            |state, _| {
                plugin_panel_tab(
                    state,
                    "local-example",
                    "links",
                    None,
                    PluginPalette::new(crate::theme::theme(true)),
                    None,
                )
            },
            (640.0, 480.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click("root-docs");
        rt.update(|state, tx| {
            for url in [
                "http://example.com",
                "mailto:user@example.com",
                "file:///tmp",
            ] {
                crate::sidebar_actions::open_plugin_link(state, tx, url);
            }
        });
        rt.frame(0.0);
        let docs = if live {
            // Rune normalizes the scheme before sending the system request.
            "https://Example.com/docs"
        } else {
            "HTTPS://Example.com/docs"
        };
        let urls = [docs, "http://example.com"];
        if live {
            // Headless Rune captures system requests without starting a browser.
            assert_eq!(rt.take_url_requests(), urls);
        } else {
            assert!(rt.take_url_requests().is_empty());
            assert_eq!(
                rt.state.outgoing_actions,
                urls.map(|url| MockOutgoingAction::ExternalUrlRequested {
                    url: url.to_owned()
                })
            );
        }
    }
}

/// Links in a reply: HTTP(S) links ask for the browser, file paths open the workspace file tab
/// (upstream `openInlineFile`), and other schemes do nothing.
#[test]
fn reply_links_open_urls_and_files_in_mock_mode() {
    let mut state = State::default();
    for target in [
        "http://example.com/docs",
        "HtTpS://example.com/docs",
        "src/query/filter.rs:12",
        "mailto:someone@example.com",
        "javascript:alert(1)",
        "ftp://example.com",
        "http://",
    ] {
        crate::sidebar_actions::open_timeline_link(&mut state, None, target);
    }
    assert_eq!(
        state.outgoing_actions,
        [
            MockOutgoingAction::ExternalUrlRequested {
                url: "http://example.com/docs".to_owned(),
            },
            MockOutgoingAction::ExternalUrlRequested {
                url: "HtTpS://example.com/docs".to_owned(),
            },
        ]
    );
    assert_eq!(
        state.active_tab,
        ActiveTab::Other(crate::state::WorkspaceTab::File {
            path: "src/query/filter.rs".into(),
        })
    );
    assert!(state.file_tab("src/query/filter.rs").is_some());
}

/// A file link outside the workspace opens the file tab (upstream `resolveFilePreviewReadTarget`);
/// a link on another host without a known workspace stays local without opening anything; a
/// directory link reveals the folder in the explorer instead (upstream `openOutsideDirectory`
/// and `openInlineDirectory`).
#[test]
fn file_links_open_outside_workspace_files_in_the_tab_and_reveal_directories() {
    let mut state = State::default();
    crate::sidebar_actions::open_timeline_link(&mut state, None, "/outside/notes.md");
    assert!(state.outgoing_actions.is_empty());
    assert_eq!(
        state.active_tab,
        ActiveTab::Other(crate::state::WorkspaceTab::File {
            path: "/outside/notes.md".into(),
        })
    );
    assert!(state.file_tab("/outside/notes.md").is_some());

    // So does a relative one that leaves the workspace.
    crate::sidebar_actions::open_timeline_link_at(
        &mut state,
        None,
        "../sibling/README.md",
        Some(std::path::Path::new("/elsewhere/app")),
    );
    assert!(state.outgoing_actions.is_empty());
    assert!(state.file_tab("/elsewhere/sibling/README.md").is_some());

    crate::sidebar_actions::open_timeline_link(&mut state, None, "docs/");
    assert!(state.explorer_open);
    assert_eq!(state.explorer_tab(), crate::explorer::ExplorerTab::Files);
    assert_eq!(
        state.explorer_model().unwrap().selected.as_deref(),
        Some("docs")
    );

    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "host".into(),
        ..Default::default()
    });
    let actions_before = state.outgoing_actions.len();
    crate::sidebar_actions::open_timeline_link(&mut state, Some("peer"), "src/remote.rs");
    assert_eq!(state.outgoing_actions.len(), actions_before);
    assert!(state.file_tab("src/remote.rs").is_none());
    assert!(state.visible_error.is_none());

    state.workspaces.clear();
    state.selected_workspace.clear();
    crate::sidebar_actions::open_timeline_link(&mut state, None, "src/main.rs");
    assert!(matches!(
        state.outgoing_actions.last(),
        Some(MockOutgoingAction::OpenFileRequested { path, .. }) if path == "src/main.rs"
    ));
}

/// A running turn's working indicator counts its time from the prompt against a daemon; mock
/// scenes have no wall clock and show the loader alone.
#[test]
fn a_running_turn_shows_its_elapsed_time_only_live() {
    let elapsed_shown = |live: bool| {
        let mut state = State::default();
        state.live_mode = live;
        let (workspace_id, agent_id) = (
            state.selected_workspace.clone(),
            state.selected_agent.clone(),
        );
        if let Some(agent) = state.agent_mut(&workspace_id, &agent_id) {
            agent.turn_open = true;
        }
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.elements().iter().any(|element| {
            element.key.as_deref().is_some_and(|key| {
                key.starts_with("stream-indicator-") && key.ends_with("-elapsed")
            })
        })
    };
    assert!(elapsed_shown(true));
    assert!(!elapsed_shown(false));
}

#[test]
fn fork_menu_captures_the_reply_end_and_correlates_the_draft_response() {
    let mut state = live_agent_state();
    let (commands, received) = std::sync::mpsc::channel();
    let (events, incoming) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(incoming);
    state.live_mode = true;
    for (seq, text) in [(5, "Hello"), (6, " world")] {
        state.append_live_agent_entry("agent-claude", daemon_chunk("e", seq, "reply", text));
    }
    let mut rt = runtime(state);
    rt.frame(0.0);
    let key = "turn-footer-agent-claude-e-5";
    rt.click(&format!("{key}-fork"));
    rt.click(&format!("{key}-fork-new-tab"));
    let BridgeCommand::ForkContext {
        request_id,
        agent_id,
        boundary_cursor,
        boundary_message_id,
    } = received.try_recv().expect("fork command")
    else {
        panic!("expected a context request");
    };
    assert_eq!(agent_id, "agent-claude");
    assert_eq!(
        boundary_cursor,
        Some(paseo_protocol::AgentTimelineCursor {
            epoch: "e".into(),
            seq: 6
        })
    );
    assert_eq!(boundary_message_id.as_deref(), Some("reply"));
    events
        .send(BridgeEvent::ForkContextFinished {
            request_id: "another request".into(),
            result: Err("stale".into()),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    assert!(rt.state.pending_fork.is_some());
    assert!(rt.state.visible_error.is_none());
    let attachment = serde_json::from_value(serde_json::json!({
        "type":"text","mimeType":"text/plain","contextKind":"chat_history","title":"Chat history","text":"previous turn"
    })).unwrap();
    events
        .send(BridgeEvent::ForkContextFinished {
            request_id,
            result: Ok(attachment),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.1, tx);
    });
    rt.frame(0.0);
    assert!(rt.state.pending_fork.is_none());
    assert!(rt.find("composer-chat-history-attachment-pill").is_some());
    let draft = rt.state.selected_composer_key().expect("selected draft");
    let setup = rt.state.compose.drafts[&draft].fork.as_ref().unwrap();
    assert!(setup.new_workspace.is_none());
    assert_eq!(setup.history.as_ref().unwrap().text, "previous turn");
}

#[test]
fn running_fork_omits_both_boundaries_and_unlocks_on_error() {
    let mut state = live_agent_state();
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    state.append_live_agent_entry("agent-claude", daemon_row("e", 1));
    state.agent_by_id_mut("agent-claude").unwrap().turn_open = true;
    for _ in 0..2 {
        crate::state::fork_turn(
            &mut state,
            "stream-indicator-agent-claude-e-1",
            crate::state::ForkTarget::Workspace,
        );
    }
    let BridgeCommand::ForkContext {
        request_id,
        boundary_cursor: None,
        boundary_message_id: None,
        ..
    } = received.try_recv().unwrap()
    else {
        panic!("in-flight request should carry no boundary");
    };
    assert!(received.try_recv().is_err());
    state.finish_fork(
        &request_id,
        Err("これを使用するにはホストを更新してください。".into()),
    );
    assert!(state.pending_fork.is_none());
    let error = state.visible_error.unwrap();
    assert_eq!(error.title, "チャットのフォークに失敗しました");
    assert_eq!(
        error.message,
        "これを使用するにはホストを更新してください。"
    );
}

#[test]
fn past_turn_stats_survive_older_page_refolding_and_a_short_resume_tail() {
    use crate::timeline::{StreamItem, present};

    let mut state = live_agent_state();
    let id = "agent-claude";
    let metrics = vec![paseo_protocol::AgentMetric {
        label: "Model".into(),
        value: "persisted".into(),
        tone: None,
    }];
    let mut tail = daemon_row("e", 3);
    tail.turn_id = Some("new".into());
    let mut first = daemon_chunk("e", 1, "reply", "hel");
    let mut last = daemon_chunk("e", 2, "reply", "lo");
    first.turn_id = Some("old".into());
    last.turn_id = Some("old".into());
    last.turn_metrics = metrics.clone();
    let check = |state: &State| {
        let rows = &state.selected_agent().unwrap().timeline;
        let footers: Vec<_> = present(rows, false)
            .into_iter()
            .filter_map(|item| match item {
                StreamItem::Footer(footer) => Some(footer),
                _ => None,
            })
            .collect();
        assert_eq!(footers.len(), 2);
        assert_eq!(footers[0].copy_text.as_deref(), Some("hello"));
        assert_eq!(footers[0].metrics, metrics);
        assert!(footers[1].metrics.is_empty());
    };

    state.merge_live_agent_history(id, vec![tail.clone()], false);
    state.merge_live_agent_history(id, vec![first.clone(), last.clone()], true);
    check(&state);

    state.clear_live_agent_timeline(id, Some("e"), Some(3));
    state.merge_live_agent_history(id, vec![tail], false);
    last.turn_metrics.clear();
    state.merge_live_agent_history(id, vec![first, last], true);
    check(&state);
}

#[test]
fn completion_before_history_survives_a_same_epoch_resume_reset_only() {
    let mut state = live_agent_state();
    let metrics = vec![paseo_protocol::AgentMetric {
        label: "Model".into(),
        value: "source".into(),
        tone: None,
    }];
    state.complete_turn_metrics("agent-claude".into(), Some("turn".into()), metrics.clone());
    let mut row = daemon_row("e", 7);
    row.turn_id = Some("turn".into());
    state.merge_live_agent_history("agent-claude", vec![row.clone()], false);
    assert_eq!(
        state.selected_agent().unwrap().timeline[0].turn_metrics,
        metrics
    );
    state.clear_live_agent_timeline("agent-claude", Some("e"), Some(7));
    state.merge_live_agent_history("agent-claude", vec![row], false);
    assert_eq!(
        state.selected_agent().unwrap().timeline[0].turn_metrics,
        metrics
    );
    state.clear_live_agent_timeline("agent-claude", Some("other"), None);
    state.merge_live_agent_history("agent-claude", vec![daemon_row("other", 7)], false);
    assert!(
        state.selected_agent().unwrap().timeline[0]
            .turn_metrics
            .is_empty()
    );
}

fn tab_menu_runtime(state: State, key: &str) -> Runtime<State> {
    let mut rt = runtime(state);
    rt.frame(0.);
    let ([x, y, w, h], _) = rt.presented(key).unwrap();
    rt.secondary_down(x + w / 2., y + h / 2.);
    rt.secondary_up(x + w / 2., y + h / 2.);
    rt.frame(0.2);
    rt
}

/// Right-clicks the link of a reply and picks an item of its menu.
fn pick_link_action(rt: &mut Runtime<State>, link: &str, item: &str) {
    let elements = rt.elements();
    let found = elements.iter().find(|e| e.key.as_deref() == Some(link));
    let [x, y, w, h] = found.unwrap_or_else(|| panic!("no {link}")).rect;
    rt.secondary_down(x + w / 2., y + h / 2.);
    rt.secondary_up(x + w / 2., y + h / 2.);
    rt.frame(0.2);
    rt.click(item);
    rt.frame(0.2);
    assert!(rt.state.link_menu.is_none());
}

#[test]
fn a_reply_link_has_a_menu_that_opens_it_to_the_side() {
    use crate::state::{WorkspaceTab, WorkspaceTabSlot};
    let mut state = State::default();
    let agent = state.selected_agent.clone();
    state.agent_by_id_mut(&agent).unwrap().timeline = vec![TimelineEntry {
        id: "reply".into(),
        kind: TimelineKind::Assistant,
        body: "[code](src/query/filter.rs:12), [docs](https://example.com/docs) and \
               [review](paseo://h/local/agent/agent-review)"
            .into(),
        ..Default::default()
    }];
    let mut rt = runtime(state);
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    rt.frame(0.);
    let (code, docs) = ("src/query/filter.rs:12", "https://example.com/docs");

    pick_link_action(&mut rt, code, "link-menu-copy-relative");
    let copied = || clipboard.text().map(|text| text.to_string());
    assert_eq!(copied().as_deref(), Some("src/query/filter.rs"));
    pick_link_action(&mut rt, docs, "link-menu-copy");
    assert_eq!(copied().as_deref(), Some(docs));
    pick_link_action(&mut rt, docs, "link-menu-open");
    assert_eq!(
        rt.state.outgoing_actions,
        [MockOutgoingAction::ExternalUrlRequested { url: docs.into() }]
    );

    let review = "paseo://h/local/agent/agent-review";
    pick_link_action(&mut rt, review, "link-menu-copy");
    assert_eq!(copied().as_deref(), Some(review));

    pick_link_action(&mut rt, code, "link-menu-side");
    let slot = WorkspaceTabSlot::Other(WorkspaceTab::File {
        path: "src/query/filter.rs".into(),
    });
    let layout = rt.state.selected_workspace_layout().unwrap();
    let panes: Vec<_> = layout.panes().collect();
    let [(chat, false), (side, true)] = panes[..] else {
        panic!("{panes:?}")
    };
    assert!(!chat.slots.contains(&slot));
    assert_eq!(side.slots, [slot]);

    // The Files panel shows where the file is.
    pick_link_action(&mut rt, code, "link-menu-reveal");
    assert!(rt.state.explorer_open);
    let model = rt.state.explorer_model().unwrap();
    assert_eq!(model.selected.as_deref(), Some("src/query/filter.rs"));
    assert_eq!(model.reveal.as_deref(), Some("src/query/filter.rs"));
}

#[test]
fn explorer_row_menu_and_delete_confirmation() {
    let mut state = State::default();
    scenes::explorer_files(&mut state);
    let key = "explorer-row-src/main.rs";
    let mut read_only = State::default();
    scenes::explorer_files(&mut read_only);
    read_only.server_info = None;
    let rt = tab_menu_runtime(read_only, key);
    assert!(rt.find("explorer-menu-copy").is_some());
    assert!(rt.find("explorer-menu-relative").is_some());
    assert!(rt.find("explorer-menu-delete").is_none());
    assert!(rt.find("explorer-menu-duplicate").is_none());

    let mut rt = tab_menu_runtime(state, key);
    assert!(rt.find("explorer-menu-duplicate").is_some());
    rt.click("explorer-menu-delete");
    rt.frame(0.2);
    assert!(rt.find("explorer-confirm").is_some());
    rt.click("explorer-cancel");
    rt.frame(0.2);
    assert!(rt.state.explorer_model().unwrap().pending_delete.is_none());
}

#[test]
fn tab_menu_agent_actions_and_boundaries() {
    let mut rt = tab_menu_runtime(State::default(), "tab-agent-claude");
    let keys = rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "menuitem")
        .filter_map(|e| e.key)
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        [
            "tab-menu-resume",
            "tab-menu-id",
            "tab-menu-rename",
            "tab-menu-split-pane-right",
            "tab-menu-split-pane-down",
            "tab-menu-left",
            "tab-menu-right",
            "tab-menu-others",
            "tab-menu-close"
        ]
    );
    rt.click("tab-menu-left");
    assert_eq!(rt.state.selected_workspace_tabs().len(), 2);
    rt.click("tab-menu-right");
    assert_eq!(rt.state.selected_workspace_tabs().len(), 1);
    let mut rt = tab_menu_runtime(rt.state, "tab-agent-claude");
    for key in ["tab-menu-left", "tab-menu-right", "tab-menu-others"] {
        rt.click(key);
        assert!(rt.find("tab-menu-close").is_some());
    }
}

#[test]
fn tab_menu_draft_and_plugin() {
    for plugin in [false, true] {
        let mut state = State::default();
        let key = if plugin {
            crate::state::open_plugin_panel_tab(&mut state, "local-example", "counter");
            "tab-plugin-local-example-counter"
        } else {
            crate::state::open_new_agent_tab(&mut state);
            "tab-new-agent-1"
        };
        let mut rt = tab_menu_runtime(state, key);
        assert!(rt.find("tab-menu-id").is_none());
        assert!(rt.find("tab-menu-rename").is_none());
        assert!(rt.find("tab-menu-resume").is_none());
        rt.click("tab-menu-right");
        rt.click("tab-menu-others");
        assert_eq!(rt.state.selected_workspace_tabs().len(), 1);
        assert!(rt.find(key).is_some());
    }
}

#[test]
fn tab_menu_copy_and_rename() {
    let mut s = State::default();
    s.workspaces[0].agents[0].provider_session_id = Some("provider-id".into());
    for (key, value) in [
        ("tab-menu-id", "agent-claude"),
        ("tab-menu-resume", "claude --resume provider-id"),
    ] {
        let clipboard = rune::clipboard::memory();
        let mut rt = tab_menu_runtime(s, "tab-agent-claude");
        rt.use_clipboard(&clipboard);
        rt.click(key);
        assert_eq!(clipboard.text().as_deref().map(String::as_str), Some(value));
        s = rt.state;
    }
    let mut rt = tab_menu_runtime(s, "tab-agent-claude");
    rt.click("tab-menu-rename");
    rt.frame(0.2);
    assert!(rt.find("tab-name").is_some());
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.focused && e.role == "textbox"),
        "{:?}",
        rt.elements()
            .into_iter()
            .filter(|e| e.focused)
            .map(|e| (e.role, e.key))
            .collect::<Vec<_>>()
    );
    type_text(&mut rt, "  new name  ");
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.selected_agent().unwrap().title, "new name");
}

#[test]
fn tab_menu_rename_cancel_and_live_request() {
    let mut s = State::default();
    let (tx, rx) = std::sync::mpsc::channel();
    s.live_mode = true;
    s.bridge_commands = Some(tx);
    for key in [Key::Escape, Key::Enter] {
        let mut rt = tab_menu_runtime(s, "tab-agent-review");
        rt.click("tab-menu-rename");
        rt.frame(0.2);
        type_text(&mut rt, "  Review  ");
        rt.key(KeyEvent::from(key));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("tab-name").is_none());
        s = rt.state;
    }
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        [BridgeCommand::RenameAgent {
            agent_id: "agent-review".into(),
            name: "Review".into(),
        }]
    );
}

#[test]
fn tab_menu_close_active_and_confirm_batch() {
    let mut s = State::default();
    s.live_mode = true;
    let (tx, rx) = std::sync::mpsc::channel();
    s.bridge_commands = Some(tx);
    assert!(s.close_active_tab());
    assert_eq!(
        rx.try_recv().unwrap(),
        BridgeCommand::ArchiveAgents(vec!["agent-claude".into()])
    );
    assert_eq!(s.selected_agent, "agent-review");
    let mut s = State::default();
    s.workspaces[0].agents[0].turn_open = true;
    assert!(s.close_active_tab());
    let mut rt = runtime(s);
    rt.frame(0.);
    rt.click("tab-cancel");
    assert_eq!(rt.state.selected_workspace_tabs().len(), 2);
    crate::state::open_new_agent_tab(&mut rt.state);
    let mut rt = tab_menu_runtime(rt.state, "tab-new-agent-1");
    rt.click("tab-menu-left");
    assert_eq!(rt.state.selected_workspace_tabs().len(), 3);
    rt.click("tab-archive");
    assert_eq!(rt.state.selected_workspace_tabs().len(), 1);
}

#[test]
fn tab_menu_header_branch() {
    for branch in [None, Some(" "), Some("HEAD"), Some(" main ")] {
        let mut s = State::default();
        s.workspaces[0].branch = branch.map(str::to_owned);
        let mut rt = runtime(s);
        rt.frame(0.);
        rt.click("workspace-menu-button");
        assert_eq!(
            rt.find("workspace-menu-copy-branch").is_some(),
            branch == Some(" main ")
        );
    }
}

#[test]
fn renaming_another_tab_blocks_close_and_focus_shortcuts() {
    let mut rt = tab_menu_runtime(State::default(), "tab-agent-review");
    rt.click("tab-menu-rename");
    rt.frame(0.2);
    assert!(rt.find("tab-name").is_some());
    let tabs = rt.state.selected_workspace_tabs().to_vec();
    rt.on_key = Some(|s, event, tx| {
        let handled = crate::on_key(s, event, tx);
        assert_eq!(handled, event.is_command('w'));
        handled
    });
    for (c, shift) in [('w', false), ('f', true)] {
        rt.key(KeyEvent {
            key: Key::Command(c),
            mods: Mods {
                cmd: true,
                shift,
                ..Default::default()
            },
        });
        rt.frame(0.);
    }
    assert_eq!(rt.state.selected_workspace_tabs(), tabs);
    assert!(!rt.state.focus_mode());
}

#[test]
fn plugin_execution_decisions_survive_restart_and_are_scoped_to_each_host() {
    use crate::preferences::PreferenceStore;

    let home = tempfile::tempdir().unwrap();
    let path = PreferenceStore::default_path(home.path());
    let mut prefs = PreferenceStore::load(path.clone());
    assert_eq!(prefs.plugin_approval("a", "counter"), None);
    prefs.set_plugin_approval("a", "counter", Some(true));
    prefs.set_plugin_approval("b", "counter", Some(false));
    prefs.set_plugin_approval("a", "notes", Some(false));

    let mut prefs = PreferenceStore::load(path.clone());
    assert_eq!(prefs.plugin_approval("a", "counter"), Some(true));
    assert_eq!(prefs.plugin_approval("b", "counter"), Some(false));
    assert_eq!(prefs.plugin_approval("a", "notes"), Some(false));
    assert_eq!(prefs.plugin_approval("b", "notes"), None);
    assert_eq!(prefs.approved_plugin_ids("a"), ["counter".into()].into());
    assert!(prefs.approved_plugin_ids("b").is_empty());

    prefs.set_plugin_approval("a", "counter", None);
    let prefs = PreferenceStore::load(path);
    assert_eq!(prefs.plugin_approval("a", "counter"), None);
    assert_eq!(prefs.plugin_approval("b", "counter"), Some(false));
    assert_eq!(prefs.plugin_approval("a", "notes"), Some(false));
}

#[test]
fn plugin_approval_bypass_uses_the_upstream_storage_key() {
    use crate::preferences::PreferenceStore;

    const KEY: &str = "@paseo:plugin-execution-approval-bypass";
    let home = tempfile::tempdir().unwrap();
    let path = PreferenceStore::default_path(home.path());
    let mut prefs = PreferenceStore::load(path.clone());
    assert!(!prefs.plugin_approval_bypass());
    prefs.set_plugin_approval("a", "counter", Some(false));
    prefs.set_plugin_approval_bypass(true);

    let mut prefs = PreferenceStore::load(path.clone());
    assert!(prefs.plugin_approval_bypass());
    assert_eq!(prefs.get(KEY), Some(&true.into()));
    prefs.set_plugin_approval_bypass(false);
    let prefs = PreferenceStore::load(path);
    assert!(prefs.get(KEY).is_none());
    assert_eq!(prefs.plugin_approval("a", "counter"), Some(false));

    // Enabling must not take effect when it cannot be saved.
    let file = home.path().join("file");
    std::fs::write(&file, "").unwrap();
    let mut prefs = PreferenceStore::load(file.join("storage.json"));
    prefs.set_plugin_approval_bypass(true);
    assert!(!prefs.plugin_approval_bypass());
}

#[test]
fn running_plugins_without_asking_overrides_blocks_until_turned_off() {
    use crate::bridge::PluginGalleryUpdate;
    use crate::state::{Page, SettingsSection};

    let (mut state, received) = plugin_approval_live_state();
    state.replace_live_plugins(vec![
        approval_plugin("alpha", "Alpha"),
        approval_plugin("beta", "Beta"),
    ]);
    state.set_plugin_approval("alpha", false);
    state.page = Page::Settings;
    state.settings_section = SettingsSection::General;
    let sent = || {
        received
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::SetPluginApprovals {
                    allowed, bypass, ..
                } => Some((allowed.len(), bypass)),
                _ => None,
            })
            .last()
    };
    assert_eq!(sent(), Some((0, false)));
    let mut rt = runtime(state);
    rt.frame(0.0);

    // Turning it on needs a confirmation.
    rt.click("settings-plugin-execution-bypass");
    rt.click("plugin-execution-bypass-cancel");
    assert!(!rt.state.plugin_allowed("alpha"));
    assert_eq!(sent(), None);
    rt.click("settings-plugin-execution-bypass");
    rt.click("plugin-execution-bypass-confirm");
    assert!(rt.find("plugin-execution-bypass-confirm-modal").is_none());
    assert_eq!(sent(), Some((0, true)));
    let clients = || PluginGalleryUpdate::Clients(["alpha".into(), "beta".into()].into());
    rt.state.apply_plugin_gallery(clients());
    assert!(rt.state.plugin_approval_request().is_none());
    for id in ["alpha", "beta"] {
        assert!(rt.state.plugin_allowed(id));
        assert_eq!(rt.state.plugin_approval(id), None);
    }

    // Turning it off restores the block and asks about the unreviewed plugin.
    rt.frame(0.0);
    rt.click("settings-plugin-execution-bypass");
    assert_eq!(sent(), Some((0, false)));
    assert_eq!(rt.state.plugin_approval("alpha"), Some(false));
    assert!(!rt.state.plugin_allowed("alpha"));
    assert_eq!(
        rt.state
            .plugin_approval_request()
            .map(|request| request.plugin_id.as_str()),
        Some("beta")
    );
}

#[test]
fn discover_only_marks_the_installed_registry_listing() {
    use crate::state::{PluginRegistryEntry, PluginTab};

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.plugins[0].registry_id = Some("listing".into());
    state.plugin_registry = Some(
        ["listing", &state.plugins[0].id]
            .into_iter()
            .map(|id| PluginRegistryEntry {
                id: id.into(),
                title: id.into(),
                description: String::new(),
                source: state.plugins[0].source.clone(),
                ..Default::default()
            })
            .collect(),
    );
    state.set_plugin_tab(PluginTab::Discover);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let elements = rt.elements();
    for label in ["listing · インストール済み", "local-example · インストール"] {
        assert!(elements.iter().any(|e| e.label.as_deref() == Some(label)));
    }
}

#[test]
fn plugin_gallery_filters_both_tabs_with_the_same_search_field() {
    use crate::state::{PluginRegistryEntry, PluginTab};

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state
        .plugin_descriptions
        .insert("scratch-notes".into(), "Markdown editor".into());
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert_eq!(rt.state.plugin_tab, PluginTab::Installed);
    assert!(rt.find("plugin-select-local-example").is_some());
    rt.click("plugin-search");
    type_text(&mut rt, "MARKdown");
    assert!(rt.find("plugin-select-local-example").is_none());
    assert!(rt.find("plugin-select-scratch-notes").is_some());
    rt.click("segment1");
    assert_eq!(rt.state.plugin_tab, PluginTab::Discover);
    assert!(rt.find("plugin-registry-unavailable").is_some());
    assert!(rt.find("plugin-install-folder").is_some());
    assert!(rt.find("plugin-select-scratch-notes").is_none());
    rt.update(|state, _| {
        state.plugin_registry = Some(vec![
            PluginRegistryEntry {
                id: "preview".into(),
                title: "Viewer".into(),
                description: "Markdown preview".into(),
                source: "preview".into(),
                ..Default::default()
            },
            PluginRegistryEntry {
                id: "timer".into(),
                title: "Clock".into(),
                description: "Track elapsed time".into(),
                source: "timer".into(),
                ..Default::default()
            },
        ]);
    });
    rt.frame(0.0);
    assert!(rt.find("plugin-install-preview").is_some());
    assert!(rt.find("plugin-install-timer").is_none());
    rt.click("segment0");
    assert_eq!(rt.state.plugin_tab, PluginTab::Installed);
    for query in ["LOCAL-EX", "Local Ex"] {
        rt.update(|state, _| state.plugin_search = TextEdit::new(query));
        rt.frame(0.0);
        assert!(rt.find("plugin-select-local-example").is_some());
        assert!(rt.find("plugin-select-scratch-notes").is_none());
    }
}

#[test]
fn plugin_gallery_requires_confirmation_and_sends_device_decisions_to_the_right_host() {
    use crate::state::{ConnectionStatus, ServerInfoView};

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.server_info = Some(ServerInfoView {
        server_id: "test-host".into(),
        ..Default::default()
    });
    state.client_plugins.insert("local-example".into());
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("plugin-global-toggle").is_none());
    rt.click("plugin-select-local-example");
    // An unreviewed plugin asks through the approval prompt, not on its page.
    assert!(rt.find("plugin-deny-local-example").is_none());
    assert!(rt.find("plugin-allow-local-example").is_none());
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::FetchPluginLogs { plugin_id }) if plugin_id == "local-example"
    ));
    rt.state.set_plugin_approval("local-example", false);
    rt.frame(0.0);
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::SetPluginApprovals { allowed, .. }) if allowed.is_empty()
    ));
    rt.click("plugin-allow-local-example");
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::SetPluginApprovals { server_id, allowed, bypass: false })
            if server_id == "test-host" && allowed.contains("local-example")
    ));
    rt.click("plugin-deny-local-example");
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::SetPluginApprovals { server_id, allowed, bypass: false })
            if server_id == "test-host" && allowed.is_empty()
    ));
    rt.click("plugin-remove-local-example");
    rt.click("plugin-remove-cancel");
    assert!(received.try_recv().is_err());
    rt.click("plugin-remove-local-example");
    assert!(received.try_recv().is_err());
    rt.click("plugin-remove-confirm");
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::RemovePlugin { plugin_id }) if plugin_id == "local-example"
    ));
}

pub(crate) fn approval_plugin(id: &str, title: &str) -> crate::state::PluginInstallation {
    crate::state::PluginInstallation {
        id: id.to_owned(),
        registry_id: None,
        title: title.to_owned(),
        version: "1.0.0".to_owned(),
        source: format!("plugins/{id}"),
        enabled: true,
        required: false,
        status: crate::state::PluginStatus::Running,
        directory: format!("plugins/{id}"),
        error: None,
        description: None,
        icon: None,
        media: Vec::new(),
    }
}

pub(crate) fn plugin_approval_live_state() -> (State, std::sync::mpsc::Receiver<BridgeCommand>) {
    use crate::state::{ConnectionStatus, ServerInfoView};

    let mut state = State::default();
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "local".into(),
    };
    state.server_info = Some(ServerInfoView {
        server_id: "srv_test".into(),
        hostname: Some("arietta.local".into()),
        ..Default::default()
    });
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    (state, received)
}

fn approval_decisions(
    received: &std::sync::mpsc::Receiver<BridgeCommand>,
) -> Vec<std::collections::BTreeSet<String>> {
    received
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::SetPluginApprovals {
                server_id,
                allowed,
                bypass,
            } => {
                assert_eq!(server_id, "srv_test");
                assert!(!bypass);
                Some(allowed)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn installing_a_client_plugin_prompts_for_execution_approval() {
    use crate::bridge::PluginGalleryUpdate;
    use std::collections::BTreeSet;

    let (mut state, received) = plugin_approval_live_state();
    state.replace_live_plugins(vec![approval_plugin("paseo-harness", "Paseo Harness")]);
    assert!(state.plugin_approval_request().is_none());
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::from([
        "paseo-harness".to_owned(),
    ])));
    let mut rt = runtime(state);
    rt.frame(0.0);

    let elements = rt.elements();
    let texts: Vec<String> = elements
        .iter()
        .filter_map(|element| element.text.clone())
        .collect();
    for expected in [
        "このアプリでプラグインを許可しますか？",
        "このプラグインは Paseo 内で分離されずにコードを実行し、接続中のホストにアクセスできます。信頼できるプラグインのみ許可してください。",
        "プラグイン",
        "Paseo Harness (paseo-harness)",
        "ホスト",
        "arietta.local (srv_test)",
        "許可しない",
        "許可",
    ] {
        assert!(
            texts.iter().any(|text| text == expected),
            "{expected}: {texts:?}"
        );
    }
    for key in [
        "plugin-execution-approval-dialog",
        "plugin-execution-approval-title",
        "plugin-execution-approval-description",
        "plugin-execution-approval-card",
        "plugin-execution-approval-plugin",
        "plugin-execution-approval-host",
        "plugin-execution-approval-close",
        "plugin-execution-approval-decline",
        "plugin-execution-approval-allow",
    ] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    assert!(rt.find("plugin-execution-approval-progress").is_none());

    let t = crate::theme::theme(true);
    let dialog = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("plugin-execution-approval-dialog"))
        .unwrap();
    assert_eq!(dialog.fill, t.surface0);
    assert_eq!(dialog.border_color, Some(t.border_accent));
    assert_eq!(dialog.radius, 12.0);
    assert_eq!(dialog.rect[2], 520.0);
    assert!((dialog.rect[0] - (1280.0 - 520.0) / 2.0).abs() < 0.5);
    let card = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("plugin-execution-approval-card"))
        .unwrap();
    assert_eq!(card.fill, t.surface1);
    assert_eq!(card.border_color, Some(t.border));
    assert_eq!(card.radius, 8.0);
    let decline = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("plugin-execution-approval-decline"))
        .unwrap();
    let allow = elements
        .iter()
        .find(|element| element.key.as_deref() == Some("plugin-execution-approval-allow"))
        .unwrap();
    assert_eq!(decline.fill, t.surface3);
    assert_eq!(decline.border_color, Some(t.surface3));
    assert_eq!(decline.radius, 16.0);
    assert_eq!(decline.rect[3], 32.0);
    assert_eq!(allow.fill, t.accent);
    assert_eq!(allow.border_color, Some(t.accent));
    assert_eq!(allow.radius, 16.0);
    assert_eq!(allow.rect[3], 32.0);
    assert!((decline.rect[2] - allow.rect[2]).abs() < 0.5);
    assert!((allow.rect[0] - (decline.rect[0] + decline.rect[2]) - 8.0).abs() < 0.5);

    rt.click("plugin-execution-approval-allow");
    assert_eq!(rt.state.plugin_approval("paseo-harness"), Some(true));
    assert!(rt.state.plugin_approval_request().is_none());
    assert!(rt.find("plugin-execution-approval-dialog").is_none());
    assert_eq!(
        approval_decisions(&received),
        [BTreeSet::from(["paseo-harness".to_owned()])]
    );
}

#[test]
fn plugin_approval_queue_advances_and_close_declines_remaining_prompts() {
    use crate::bridge::PluginGalleryUpdate;
    use std::collections::BTreeSet;

    let (mut state, received) = plugin_approval_live_state();
    state.replace_live_plugins(vec![
        approval_plugin("alpha", "Alpha"),
        approval_plugin("beta", "Beta"),
    ]);
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::from([
        "alpha".to_owned(),
        "beta".to_owned(),
    ])));
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert_eq!(rt.state.plugin_approval_progress(), Some((1, 2)));
    assert_eq!(
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("plugin-execution-approval-progress"))
            .and_then(|element| element.text),
        Some("1 / 2".to_owned())
    );
    assert!(rt.find("plugin-execution-approval-plugin").is_some());
    rt.click("plugin-execution-approval-decline");
    rt.frame(0.0);
    assert_eq!(rt.state.plugin_approval("alpha"), Some(false));
    assert_eq!(rt.state.plugin_approval("beta"), None);
    assert_eq!(rt.state.plugin_approval_progress(), Some((2, 2)));
    assert_eq!(
        rt.elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("plugin-execution-approval-plugin"))
            .and_then(|element| element.text),
        Some("Beta (beta)".to_owned())
    );
    rt.click("plugin-execution-approval-close");
    assert_eq!(rt.state.plugin_approval("alpha"), Some(false));
    assert_eq!(rt.state.plugin_approval("beta"), Some(false));
    assert!(rt.state.plugin_approval_request().is_none());
    assert!(rt.find("plugin-execution-approval-dialog").is_none());
    let decisions = approval_decisions(&received);
    assert!(!decisions.is_empty());
    assert!(decisions.iter().all(|allowed| allowed.is_empty()));

    // Escape dismisses the active batch and declines everything still queued.
    let (mut state, _received) = plugin_approval_live_state();
    state.replace_live_plugins(vec![
        approval_plugin("alpha", "Alpha"),
        approval_plugin("beta", "Beta"),
    ]);
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::from([
        "alpha".to_owned(),
        "beta".to_owned(),
    ])));
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plugin_approval("alpha"), Some(false));
    assert_eq!(rt.state.plugin_approval("beta"), Some(false));
    assert!(rt.find("plugin-execution-approval-dialog").is_none());
}

#[test]
fn plugin_approval_skips_decided_and_server_only_plugins_and_clears_on_removal() {
    use crate::bridge::PluginGalleryUpdate;
    use std::collections::BTreeSet;

    let (mut state, _received) = plugin_approval_live_state();
    state.replace_live_plugins(vec![
        approval_plugin("alpha", "Alpha"),
        approval_plugin("beta", "Beta"),
        approval_plugin("server-only", "Server only"),
    ]);
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::from([
        "alpha".to_owned(),
        "beta".to_owned(),
        "missing".to_owned(),
    ])));
    assert_eq!(
        state
            .plugin_approval_request()
            .map(|r| r.plugin_id.as_str()),
        Some("alpha")
    );
    assert_eq!(state.plugin_approval_queue.len(), 2);

    // A direct decision clears that plugin's pending prompt and is not re-queued.
    state.set_plugin_approval("alpha", true);
    assert_eq!(
        state
            .plugin_approval_request()
            .map(|r| r.plugin_id.as_str()),
        Some("beta")
    );
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::from([
        "alpha".to_owned(),
        "beta".to_owned(),
        "missing".to_owned(),
    ])));
    assert_eq!(state.plugin_approval_queue.len(), 1);

    // Removing a plugin drops both its decision and its pending prompt.
    state.apply_plugin_gallery(PluginGalleryUpdate::Removed("beta".into()));
    assert!(state.plugin_approval_request().is_none());
    assert_eq!(state.plugin_approval("beta"), None);
    assert_eq!(state.plugin_approval("alpha"), Some(true));
}

#[test]
fn installed_list_marks_only_enabled_working_plugins_blocked_here() {
    use crate::state::{Page, PluginStatus, SettingsSection};

    let (mut state, _received) = plugin_approval_live_state();
    let mut disabled = approval_plugin("disabled", "Disabled");
    disabled.enabled = false;
    disabled.status = PluginStatus::Disabled;
    let mut failed = approval_plugin("failed", "Failed");
    failed.status = PluginStatus::Failed;
    state.replace_live_plugins(vec![
        approval_plugin("blocked", "Blocked"),
        approval_plugin("allowed", "Allowed"),
        disabled,
        failed,
    ]);
    for id in ["blocked", "disabled", "failed"] {
        state.set_plugin_approval(id, false);
    }
    state.set_plugin_approval("allowed", true);
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Plugins;
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("plugin-card-blocked").is_some());
    let badges = |rt: &rune::Runtime<State>| {
        ["blocked", "allowed", "disabled", "failed"]
            .into_iter()
            .filter(|id| rt.find(&format!("plugin-blocked-{id}")).is_some())
            .collect::<Vec<_>>()
    };
    assert_eq!(badges(&rt), ["blocked"]);
    let badge = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some("plugin-blocked-blocked"))
        .unwrap();
    assert_eq!(badge.text.as_deref(), Some("ブロック中"));

    // Nothing is blocked while plugins run without asking.
    rt.update(|state, _| state.set_plugin_approval_bypass(true));
    rt.frame(0.0);
    assert!(badges(&rt).is_empty());
    rt.update(|state, _| state.set_plugin_approval_bypass(false));
    rt.frame(0.0);
    assert_eq!(badges(&rt), ["blocked"]);
    rt.update(|state, _| state.set_plugin_approval("blocked", true));
    rt.frame(0.0);
    assert!(badges(&rt).is_empty());
}

#[test]
fn plugin_approval_reconciles_only_when_both_plugin_list_and_client_bundle_exist() {
    use crate::bridge::PluginGalleryUpdate;
    use std::collections::BTreeSet;

    let (mut state, _received) = plugin_approval_live_state();
    state.replace_live_plugins(Vec::new());
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::from([
        "paseo-harness".to_owned(),
    ])));
    assert!(state.plugin_approval_request().is_none());
    state.replace_live_plugins(vec![approval_plugin("paseo-harness", "Paseo Harness")]);
    assert_eq!(
        state
            .plugin_approval_request()
            .map(|r| r.plugin_id.as_str()),
        Some("paseo-harness")
    );

    // Catalog refresh without a client bundle prunes an unreviewed prompt.
    let (mut state, _received) = plugin_approval_live_state();
    state.replace_live_plugins(vec![approval_plugin("paseo-harness", "Paseo Harness")]);
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::from([
        "paseo-harness".to_owned(),
    ])));
    assert!(state.plugin_approval_request().is_some());
    state.apply_plugin_gallery(PluginGalleryUpdate::Clients(BTreeSet::new()));
    assert!(state.plugin_approval_request().is_none());
}

#[test]
fn plugin_list_rows_show_configured_icons() {
    use crate::state::{PluginInstallation, PluginRegistryEntry, PluginTab};
    use base64::prelude::*;

    const PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.plugins[0].registry_id = Some("supermomonga/paseo-harness".into());
    state.plugins[0].title = "Paseo Harness".into();
    state.plugins[0].icon = Some("assets/missing.png".into());
    state.plugin_registry = Some(vec![PluginRegistryEntry {
        id: "supermomonga/paseo-harness".into(),
        title: "Paseo Harness".into(),
        description: "An agent harness built for Paseo.".into(),
        source: "supermomonga/paseo-harness".into(),
        icon: Some(PNG_DATA_URL.into()),
        ..Default::default()
    }]);
    let preview: paseo_protocol::PluginUpdatePreview = serde_json::from_value(serde_json::json!({
        "id": "local-example",
        "outcome": "update",
        "proposal": {"id":"local-example"},
        "links": [],
        "current": {"currentRevision": "0123456789abcdef0123456789abcdef01234567"},
        "target": {"kind": "npm", "version": "2.0.0"}
    }))
    .unwrap();
    state.plugin_updates.insert("local-example".into(), preview);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let t = crate::theme::theme(true);
    let elements = rt.elements();
    let tile = |key: &str| {
        elements
            .iter()
            .find(|element| element.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("missing {key}"))
    };
    // The listing icon wins over the manifest icon in both the update and installed lists.
    assert_ne!(tile("plugin-update-icon-local-example").fill, t.surface2);
    assert_ne!(tile("plugin-installed-icon-local-example").fill, t.surface2);
    rt.click("segment1");
    rt.frame(0.0);
    let elements = rt.elements();
    let discover = elements
        .iter()
        .find(|element| {
            element.key.as_deref() == Some("plugin-registry-icon-supermomonga/paseo-harness")
        })
        .expect("discover listing tile");
    assert_ne!(discover.fill, t.surface2);

    // A directory-installed plugin without a listing uses its manifest icon file.
    let plugin_root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(plugin_root.path().join("assets")).unwrap();
    let png = BASE64_STANDARD
        .decode(PNG_DATA_URL.split_once(',').unwrap().1)
        .unwrap();
    std::fs::write(plugin_root.path().join("assets/icon.png"), png).unwrap();
    let mut state = State::default();
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Plugins;
    state.plugin_tab = PluginTab::Installed;
    state.plugins = vec![PluginInstallation {
        id: "local-example".into(),
        registry_id: None,
        title: "Local example".into(),
        version: "0.1.0".into(),
        source: "directory · test".into(),
        enabled: true,
        required: false,
        status: crate::state::PluginStatus::Running,
        directory: plugin_root.path().to_string_lossy().into_owned(),
        error: None,
        description: None,
        icon: Some("assets/icon.png".into()),
        media: Vec::new(),
    }];
    state.plugin_registry = None;
    let mut rt = runtime(state);
    rt.frame(0.0);
    let icon = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some("plugin-installed-icon-local-example"))
        .expect("installed plugin icon tile");
    assert_ne!(icon.fill, t.surface2);

    // Without either icon the neutral initial tile stays.
    let mut state = std::mem::take(&mut rt.state);
    state.plugins[0].icon = None;
    let mut rt = runtime(state);
    rt.frame(0.0);
    let initial = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some("plugin-installed-icon-local-example"))
        .expect("installed plugin initial tile");
    assert_eq!(initial.fill, t.surface2);
    assert_eq!(initial.border_color, Some(t.border));
    rt.update(|state, _| state.plugins[0].icon = Some("assets/icon.png".into()));
    rt.frame(0.0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        rt.update(|state, _| {
            let _ = state
                .compose
                .plugin_media_images
                .poll(&state.compose.image_cache);
        });
        if rt.state.compose.plugin_media_images.version(9_100_000) > 0 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "icon did not decode");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    rt.frame(0.0);
    let loaded = rt
        .elements()
        .into_iter()
        .find(|element| element.key.as_deref() == Some("plugin-installed-icon-local-example"))
        .expect("installed plugin loaded icon tile");
    assert_ne!(loaded.fill, t.surface2);
}

#[test]
fn plugin_gallery_opens_plugin_page_and_back_link_returns_to_the_list() {
    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("plugin-global-toggle").is_none());
    assert!(rt.find("plugin-list-section").is_some());
    assert!(rt.find("plugin-chevron-local-example").is_some());
    assert!(rt.find("plugin-detail-local-example").is_none());
    rt.click("plugin-select-scratch-notes");
    assert!(rt.find("plugin-detail-scratch-notes").is_some());
    assert!(rt.find("plugin-list-section").is_none());
    assert_eq!(rt.state.selected_plugin, "scratch-notes");
    assert!(rt.state.plugin_page);
    rt.click("plugin-page-back");
    assert!(rt.find("plugin-detail-scratch-notes").is_none());
    assert!(rt.find("plugin-list-section").is_some());
    assert!(!rt.state.plugin_page);
}

#[test]
fn local_plugin_updates_render_and_apply_through_the_bridge() {
    use crate::state::{ConnectionStatus, Page};

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Plugins;
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let proposal = serde_json::json!({"id":"local-example","future":{"unchanged":true}});
    let preview: paseo_protocol::PluginUpdatePreview = serde_json::from_value(serde_json::json!({
        "id": "local-example",
        "outcome": "update",
        "proposal": proposal,
        "links": [],
        "current": {"currentRevision": "0123456789abcdef0123456789abcdef01234567"},
        "target": {"kind": "npm", "version": "2.0.0"}
    }))
    .unwrap();
    rt.update(|state, tx| {
        state.plugin_update_preview_pending = false;
        crate::live::poll(state, 0.0, tx);
    });
    // Deliver the preview event through the normal live poll path.
    let (events, incoming) = std::sync::mpsc::channel();
    rt.update(|state, _| state.bridge_events = Some(incoming));
    events
        .send(crate::bridge::BridgeEvent::PluginUpdatePreview {
            result: Ok(vec![preview]),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.0);
    assert!(rt.find("plugin-updates").is_some());
    assert!(rt.find("plugin-update-local-example").is_some());
    assert!(rt.find("plugin-updates-all").is_some());
    let next_command = || {
        received.try_iter().find(|command| {
            !matches!(
                command,
                BridgeCommand::Heartbeat(_) | BridgeCommand::Terminal(_)
            )
        })
    };
    rt.click("plugin-update-local-example");
    assert!(matches!(
        next_command(),
        Some(BridgeCommand::ApplyPluginUpdates { proposals })
            if proposals == vec![serde_json::json!({"id":"local-example","future":{"unchanged":true}})]
    ));
    assert!(rt.state.plugin_update_pending);
}

#[test]
fn listed_plugin_page_shows_upstream_tabs_sidebar_media_scorecard_and_history() {
    use crate::state::{
        PluginHealthDetail, PluginHealthSignalDetail, PluginPageTab, PluginRegistryDetail,
        PluginRegistryEntry, PluginReviewDetail, PluginReviewItemDetail, PluginRevisionDetail,
        PluginRuntimeSnapshot, PluginWorkspacePanelSnapshot,
    };

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Plugins;
    state.selected_plugin = "local-example".into();
    state.plugin_page = true;
    state.plugin_page_tab = PluginPageTab::Settings;
    state.plugins[0].registry_id = Some("supermomonga/paseo-harness".into());
    state.plugins[0].title = "Paseo Harness".into();
    state.plugins[0].version = "0.4.0".into();
    let mut entry = PluginRegistryEntry {
        id: "supermomonga/paseo-harness".into(),
        title: "Paseo Harness".into(),
        description: "An agent harness built for Paseo.".into(),
        source: "supermomonga/paseo-harness".into(),
        author: Some("supermomonga".into()),
        author_github: Some("supermomonga".into()),
        author_npm: Some("supermomonga".into()),
        author_bio: Some("Builds tools for Paseo.".into()),
        author_website: Some("https://example.com".into()),
        media: vec!["data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAFgwJ/lk3M0wAAAABJRU5ErkJggg==".into()],
        installs: Some(32),
        version: Some("0.4.0".into()),
        repository_url: Some("https://github.com/supermomonga/paseo-harness".into()),
        license: Some("MIT".into()),
        requirements_paseo: Some(">=0.18.1".into()),
        categories: vec!["Providers".into(), "Orchestration".into()],
        artifact_kind: "npm".into(),
        npm_package: Some("@supermomonga/paseo-harness-provider".into()),
        review_policy_url: Some("https://example.com/review".into()),
        scorecard_health_grade: Some("excellent".into()),
        review_status: Some("passed".into()),
        review_score: Some(4),
        review_note_count: Some(0),
        published_at: Some("2026-12-15T00:00:00Z".into()),
        updated_at: Some("2026-12-16T00:00:00Z".into()),
        links: vec![crate::state::PluginActionLink {
            label: "Docs".into(),
            url: "https://example.com/docs".into(),
            icon: Some("book".into()),
        }],
        funding: vec![crate::state::PluginFundingLink {
            url: "https://github.com/sponsors/supermomonga".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut related = entry.clone();
    related.id = "supermomonga/other-plugin".into();
    related.title = "Other plugin".into();
    related.description = "Another plugin by the same author.".into();
    related.installs = Some(7);
    entry.review_status = Some("passed".into());
    let detail = PluginRegistryDetail {
        readme: "# Paseo Harness\n\nAgent harness overview.".into(),
        health: Some(PluginHealthDetail {
            grade: "excellent".into(),
            summary: "Well maintained.".into(),
            signals: vec![PluginHealthSignalDetail {
                id: "hygiene".into(),
                label: None,
                summary: "Clean packaging.".into(),
            }],
        }),
        review: Some(PluginReviewDetail {
            status: "passed".into(),
            score: 4,
            reviewed_at: Some("2026-12-15T00:00:00Z".into()),
            review_url: None,
            policy_url: None,
            platforms: vec!["desktop".into(), "web".into()],
            notes: vec![],
            passed: vec![PluginReviewItemDetail {
                id: "manifest".into(),
                label: Some("Manifest".into()),
                summary: "Valid manifest".into(),
                details: None,
            }],
            capabilities: vec![PluginReviewItemDetail {
                id: "network".into(),
                label: None,
                summary: "Uses network access".into(),
                details: None,
            }],
        }),
        history: vec![
            PluginRevisionDetail {
                label: "0.4.0".into(),
                kind: "npm".into(),
                version: Some("0.4.0".into()),
                commit: None,
                tag: None,
                published_at: "2026-12-16T00:00:00Z".into(),
                url: Some(
                    "https://www.npmjs.com/package/@supermomonga/paseo-harness-provider/v/0.4.0"
                        .into(),
                ),
                review_url: None,
            },
            PluginRevisionDetail {
                label: "0.3.0".into(),
                kind: "npm".into(),
                version: Some("0.3.0".into()),
                commit: None,
                tag: None,
                published_at: "2026-12-01T00:00:00Z".into(),
                url: None,
                review_url: None,
            },
        ],
        ..Default::default()
    };
    state.plugin_registry = Some(vec![entry.clone(), related]);
    state
        .plugin_registry_details
        .insert(entry.id.clone(), Ok(detail));
    state.plugin_runtime_snapshots = vec![PluginRuntimeSnapshot {
        plugin_id: "local-example".into(),
        panels: vec![PluginWorkspacePanelSnapshot {
            modified: false,
            min_width: None,
            locations: vec!["settings".into()],
            location: "settings".into(),
            icon: None,
            plugin_id: "local-example".into(),
            panel_id: "runtime".into(),
            agent_id: None,
            workspace_id: String::new(),
            title: "Runtime".into(),
            tree: None,
            error: None,
        }],
        ..Default::default()
    }];
    let mut rt = runtime(state);
    rt.frame(0.0);
    let elements = rt.elements();
    let tabs = elements
        .iter()
        .find(|element| {
            element
                .key
                .as_deref()
                .is_some_and(|key| key.ends_with("plugin-page-tabs"))
        })
        .expect("plugin page tab track");
    assert_eq!(tabs.fill, crate::theme::theme(true).surface2);
    assert!(
        tabs.rect[2] < 700.0,
        "tab track should hug its tabs: {:?}",
        tabs.rect
    );
    for key in [
        "plugin-page-tab-settings",
        "plugin-page-tab-overview",
        "plugin-page-tab-scorecard",
        "plugin-page-tab-updates",
        "plugin-media-0",
        "plugin-glance-card",
        "plugin-details-local-example",
        "plugin-author-card-supermomonga/paseo-harness",
        "plugin-tags-local-example",
        "plugin-page-links",
        "plugin-funding-0",
        "plugin-related-supermomonga/other-plugin",
    ] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|el| el.text).collect();
    for expected in [
        "Paseo Harness",
        "0.4.0",
        "Paseo >=0.18.1",
        "MIT",
        "Providers",
        "Orchestration",
        "GitHub でスポンサー",
        "関連プラグイン",
    ] {
        assert!(
            texts.iter().any(|text| text == expected),
            "{expected}: {texts:?}"
        );
    }
    // The listing's own places, then those its author named.
    rt.click("plugin-page-links");
    rt.frame(0.0);
    let labels = ["リポジトリ", "バグを報告", "npm で表示", "Docs"];
    for (index, label) in labels.into_iter().enumerate() {
        let key = format!("plugin-link-{index}");
        let elements = rt.elements().into_iter();
        let mut item = elements.filter(|element| {
            let own = element.key.as_deref();
            own.is_some_and(|own| own.ends_with(&key))
        });
        assert_eq!(item.next().and_then(|item| item.label), Some(label.into()));
    }
    rt.click("plugin-link-1");
    rt.frame(0.0);
    assert!(rt.find("plugin-link-0").is_none());
    assert!(matches!(
        rt.state.outgoing_actions.last(),
        Some(crate::state::MockOutgoingAction::ExternalUrlRequested { url })
            if url == "https://github.com/supermomonga/paseo-harness/issues/new"
    ));

    rt.click("plugin-page-tab-overview");
    rt.frame(0.0);
    assert_eq!(rt.state.plugin_page_tab, PluginPageTab::Overview);
    assert!(rt.find("plugin-overview-panel").is_some());
    rt.click("plugin-page-tab-scorecard");
    rt.frame(0.0);
    assert!(rt.find("plugin-scorecard-health").is_some());
    assert!(rt.find("plugin-scorecard-review").is_some());
    rt.click("plugin-page-tab-updates");
    rt.frame(0.0);
    assert!(rt.find("plugin-revisions").is_some());
    assert!(rt.find("plugin-revision-0").is_some());
    assert!(rt.find("plugin-revision-1").is_some());
}

#[test]
fn registry_listing_text_and_media_follow_upstream_locale_fallback() {
    use crate::state::{PluginListingTranslation, PluginRegistryEntry, plugin_media_is_video};

    let translation = |name: Option<&str>, description: Option<&str>, media: Option<&[&str]>| {
        PluginListingTranslation {
            name: name.map(str::to_owned),
            description: description.map(str::to_owned),
            media: media.map(|urls| urls.iter().map(|url| (*url).to_owned()).collect()),
        }
    };
    let entry = PluginRegistryEntry {
        title: "Tunnel".into(),
        description: "Expose a port".into(),
        media: vec![
            "https://example.com/demo.mp4".into(),
            "https://example.com/shot.png".into(),
        ],
        translations: std::collections::BTreeMap::from([
            ("en".into(), translation(Some("EN"), Some("EN"), None)),
            (
                "zh".into(),
                translation(Some("隧道"), None, Some(&["https://example.com/zh.webm"])),
            ),
            ("zh-TW".into(), translation(None, Some("公開連接埠"), None)),
            ("ja".into(), translation(None, None, Some(&[]))),
        ]),
        ..Default::default()
    };
    // English locales always use the default fields.
    assert_eq!(entry.localized_title("en"), "Tunnel");
    assert_eq!(entry.localized_description("en-US"), "Expose a port");
    // Exact tag, then base tag, then the default.
    assert_eq!(entry.localized_title("zh-TW"), "隧道");
    assert_eq!(entry.localized_description("zh-TW"), "公開連接埠");
    assert_eq!(entry.localized_description("zh"), "Expose a port");
    assert_eq!(entry.localized_title("fr"), "Tunnel");
    // An empty localized media list falls back to the default media.
    assert_eq!(entry.localized_media("ja"), entry.media.as_slice());
    // Only images are shown; video-only localized media falls back to the default images.
    assert_eq!(
        entry.localized_media("zh"),
        ["https://example.com/zh.webm".to_owned()].as_slice()
    );
    assert_eq!(entry.images("zh"), vec!["https://example.com/shot.png"]);
    assert_eq!(entry.images("en"), vec!["https://example.com/shot.png"]);

    assert!(plugin_media_is_video("https://example.com/a.MP4?x=1"));
    assert!(plugin_media_is_video("https://example.com/v/a.webm#t=2"));
    assert!(!plugin_media_is_video("https://example.com/mp4"));
    assert!(!plugin_media_is_video("https://cdn.mp4/a.png"));
    assert!(!plugin_media_is_video("https://example.com/a.png?f=.mp4"));
}

#[test]
fn listed_plugins_show_localized_listing_text_images_and_the_installed_version() {
    use crate::state::{PluginListingTranslation, PluginRegistryEntry, PluginTab};

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.plugins[0].registry_id = Some("acme/tunnel".into());
    state.plugins[0].title = "Tunnel".into();
    state.plugins[0].version = "abc1234".into();
    state.plugins[0].description = Some("Manifest description".into());
    state.plugin_registry = Some(vec![PluginRegistryEntry {
        id: "acme/tunnel".into(),
        title: "Tunnel".into(),
        description: "Expose a port".into(),
        source: "acme/tunnel".into(),
        author: Some("acme".into()),
        version: Some("def5678".into()),
        media: vec![
            "https://example.com/demo.mp4".into(),
            "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAFgwJ/lk3M0wAAAABJRU5ErkJggg==".into(),
        ],
        translations: std::collections::BTreeMap::from([(
            "ja".into(),
            PluginListingTranslation {
                name: Some("トンネル".into()),
                description: Some("ポートを公開します".into()),
                media: None,
            },
        )]),
        ..Default::default()
    }]);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let texts = |rt: &Runtime<State>| -> Vec<String> {
        rt.elements().into_iter().filter_map(|el| el.text).collect()
    };
    let installed = texts(&rt);
    // Upstream `installedPluginDescription` and `installedMeta`.
    assert!(
        installed.iter().any(|text| text == "ポートを公開します"),
        "{installed:?}"
    );
    assert!(!installed.iter().any(|text| text == "Manifest description"));
    assert!(
        installed.iter().any(|text| text == "acme · abc1234"),
        "{installed:?}"
    );
    assert!(!installed.iter().any(|text| text.contains("def5678")));
    // Upstream `matchesInstalledQuery` searches the localized listing text.
    rt.update(|state, _| state.plugin_search = TextEdit::new("公開"));
    rt.frame(0.0);
    assert!(rt.find("plugin-select-local-example").is_some());
    assert!(rt.find("plugin-select-scratch-notes").is_none());

    rt.update(|state, _| {
        state.plugin_search = TextEdit::new("トンネル");
        state.set_plugin_tab(PluginTab::Discover);
    });
    rt.frame(0.0);
    assert!(rt.find("plugin-install-acme/tunnel").is_some());
    let discover = texts(&rt);
    assert!(
        discover.iter().any(|text| text == "トンネル"),
        "{discover:?}"
    );
    assert!(discover.iter().any(|text| text == "ポートを公開します"));
    // Upstream's `matches` also searches the author.
    rt.update(|state, _| state.plugin_search = TextEdit::new("ACME"));
    rt.frame(0.0);
    assert!(rt.find("plugin-install-acme/tunnel").is_some());

    rt.update(|state, _| {
        state.plugin_search = TextEdit::new("");
        state.set_plugin_tab(PluginTab::Installed);
        crate::state::select_plugin(state, "local-example");
    });
    rt.frame(0.0);
    // Upstream `listingImages`: the video is left out of the media strip.
    assert!(rt.find("plugin-media-0").is_some());
    assert!(rt.find("plugin-media-1").is_none());
}

#[test]
fn plugin_page_mounts_its_settings_screen_whatever_the_installed_search() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    state.selected_workspace.clear();
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Plugins;
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut snapshots = state.plugin_runtime_snapshots.clone();
    let screen = &mut snapshots[0].panels[0];
    screen.location = "settings".into();
    screen.locations = vec![screen.location.clone()];
    screen.workspace_id.clear();
    state.replace_plugin_runtime_snapshots(snapshots);
    // A word that matches neither the plugin's id, title nor manifest description, such as one
    // only found in its registry listing.
    state.plugin_search = TextEdit::new("only-in-the-listing");
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|state, _| crate::state::select_plugin(state, "local-example"));
    rt.frame(0.0);
    let mounted = received
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::PluginWorkspaceInput { open_panels, .. } => Some(
                open_panels
                    .into_iter()
                    .find(|p| p.2 == "settings")
                    .map(|p| p.1.panel_id),
            ),
            _ => None,
        })
        .last();
    assert_eq!(mounted, Some(Some("counter".to_owned())));
}

#[test]
fn the_settings_page_of_another_hosts_plugin_outlives_the_managers_list() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    let mut own = state.plugin_runtime_snapshots.clone();
    let id = crate::state::host_plugin_id("far", "remote");
    own[0].plugin_id.clone_from(&id);
    let screen = &mut own[0].panels[0];
    screen.plugin_id.clone_from(&id);
    screen.location = "settings".into();
    state.plugin_runtime_snapshots.extend(own);
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Plugins;
    state.managed_host = Some("far".into());
    crate::state::select_remote_plugin(&mut state, "remote");
    let shown = |state: &State| {
        let screen = state.shown_settings_screen();
        screen.map(|screen| screen.plugin_id.clone())
    };
    assert_eq!(shown(&state), Some(id.clone()));
    let plugins = state.plugins.clone();
    state.replace_live_plugins(plugins);
    assert_eq!(shown(&state), Some(id));
}

#[test]
fn plugin_detail_mounts_only_the_selected_settings_screen_without_a_workspace() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    state.selected_workspace.clear();
    state.page = Page::Settings;
    state.settings_section = SettingsSection::Plugins;
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut snapshots = state.plugin_runtime_snapshots.clone();
    let screen = &mut snapshots[0].panels[0];
    screen.location = "settings".into();
    screen.locations = vec![screen.location.clone()];
    screen.workspace_id.clear();
    state.replace_plugin_runtime_snapshots(snapshots.clone());
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("plugin-select-local-example");
    assert!(rt.find("plugin-settings-local-example").is_some());
    assert!(rt.find("plugin-settings-tabs").is_none());
    let mounted = || {
        received
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::PluginWorkspaceInput { open_panels, .. } => Some(
                    open_panels
                        .into_iter()
                        .find(|p| p.2 == "settings")
                        .map(|p| p.1.panel_id),
                ),
                _ => None,
            })
            .last()
            .unwrap()
    };
    assert_eq!(mounted().as_deref(), Some("counter"));
    let mut second = snapshots[0].panels[0].clone();
    second.panel_id = "advanced".into();
    second.title = "Advanced".into();
    second.tree = None;
    snapshots[0].panels.push(second);
    rt.update(move |state, _| state.replace_plugin_runtime_snapshots(snapshots.clone()));
    rt.frame(0.1);
    assert!(rt.find("plugin-settings-tabs").is_some());
    rt.click("plugin-settings-tab-advanced");
    assert_eq!(mounted().as_deref(), Some("advanced"));
    rt.update(|state, _| crate::sidebar_actions::open_workspace(state, "workspace"));
    assert_eq!(mounted(), None);
}

#[test]
fn plugin_open_settings_shows_the_requested_settings_screen_on_the_plugin_page() {
    let mut state = State::default();
    scenes::live_plugin_panel_scene(&mut state);
    let (commands, received) = std::sync::mpsc::channel();
    let (events, bridge_events) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(bridge_events);
    let mut snapshots = state.plugin_runtime_snapshots.clone();
    let screen = &mut snapshots[0].panels[0];
    screen.location = "settings".into();
    screen.locations = vec![screen.location.clone()];
    screen.workspace_id.clear();
    let mut second = screen.clone();
    second.panel_id = "advanced".into();
    second.title = "Advanced".into();
    second.tree = None;
    snapshots[0].panels.push(second);
    state.replace_plugin_runtime_snapshots(snapshots);
    // Upstream `buildPluginSettingsRoute` replaces whatever page and tab were shown.
    state.set_plugin_tab(crate::state::PluginTab::Discover);
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert_eq!(rt.state.page, Page::Workspace);
    events
        .send(BridgeEvent::OpenPluginSettings {
            plugin_id: "local-example".into(),
            screen_id: "advanced".into(),
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.016);
    assert_eq!(rt.state.page, Page::Settings);
    assert_eq!(rt.state.settings_section, SettingsSection::Plugins);
    assert_eq!(rt.state.plugin_tab, crate::state::PluginTab::Installed);
    assert!(rt.state.plugin_page);
    assert_eq!(rt.state.selected_plugin, "local-example");
    assert_eq!(
        rt.state
            .active_settings_screen()
            .map(|screen| screen.panel_id.as_str()),
        Some("advanced")
    );
    assert!(rt.find("plugin-settings-local-example").is_some());
    let mounted = received
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::PluginWorkspaceInput { open_panels, .. } => Some(
                open_panels
                    .into_iter()
                    .find(|p| p.2 == "settings")
                    .map(|p| p.1.panel_id),
            ),
            _ => None,
        })
        .last();
    assert_eq!(mounted, Some(Some("advanced".to_owned())));
}

mod permission_cards {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::mpsc::{Receiver, channel};

    fn setup(requests: Vec<Value>) -> (Runtime<State>, Receiver<BridgeCommand>) {
        let mut state = State::default();
        let (send, recv) = channel();
        state.bridge_commands = Some(send);
        state.live_mode = true;
        for value in requests {
            let mut r = sample_permission(&state);
            r.id = value["id"].as_str().unwrap().to_owned();
            if let Some(actions) = value.get("actions") {
                r.actions = serde_json::from_value(actions.clone()).unwrap();
            }
            if let Some(input) = value.get("input") {
                r.kind = paseo_protocol::PermissionRequestKind::Question;
                r.tool_name = "AskUserQuestion".into();
                r.input = serde_json::from_value(input.clone()).unwrap();
            }
            state.workspaces[0].agents[0].pending_permissions.push(r);
        }
        let mut rt = runtime(state);
        rt.frame(0.);
        (rt, recv)
    }

    fn response(rx: &Receiver<BridgeCommand>, id: &str) -> Value {
        let Some(BridgeCommand::RespondPermission {
            agent_id,
            permission_id,
            response,
        }) = rx
            .try_iter()
            .find(|cmd| !matches!(cmd, BridgeCommand::Terminal(_)))
        else {
            panic!("missing response")
        };
        assert_eq!(agent_id, "agent-claude");
        assert_eq!(permission_id, id);
        serde_json::to_value(response).unwrap()
    }

    #[test]
    fn fallback_approval_sends_accept() {
        let (mut rt, rx) = setup(vec![json!({"id":"a","actions":[]})]);
        rt.click("permission-approve-12:agent-claude-a");
        assert_eq!(
            response(&rx, "a"),
            json!({"behavior":"allow","selectedActionId":"accept"})
        );
    }

    #[test]
    fn independent_actions_and_failure() {
        let (mut rt, rx) = setup(vec![
            json!({"id":"a","actions":[
                {"id":"yes","label":"Proceed","behavior":"allow","variant":"primary"},
                {"id":"no","label":"Decline","behavior":"deny","variant":"danger"}
            ]}),
            json!({"id":"b"}),
        ]);
        for id in ["a", "b"] {
            assert!(
                rt.find(&format!("permission-card-12:agent-claude-{id}"))
                    .is_some()
            );
        }
        rt.click("permission-action-0-12:agent-claude-a");
        assert_eq!(
            response(&rx, "a"),
            json!({"behavior":"allow","selectedActionId":"yes"})
        );
        rt.click("permission-deny-12:agent-claude-b");
        assert_eq!(
            response(&rx, "b"),
            json!({"behavior":"deny","message":"Denied by user","selectedActionId":"reject"})
        );
        let (tx, incoming) = channel();
        tx.send(BridgeEvent::PermissionResponseFailed {
            agent_id: "agent-claude".into(),
            permission_id: "a".into(),
        })
        .unwrap();
        rt.update(move |s, tx| {
            s.bridge_events = Some(incoming);
            crate::live::poll(s, 0., tx);
        });
        rt.frame(0.);
        assert!(matches!(
            rx.try_iter()
                .find(|cmd| !matches!(cmd, BridgeCommand::Terminal(_))),
            Some(BridgeCommand::Heartbeat(_))
        ));
        assert!(rt.find("permission-error-12:agent-claude-a").is_some());
        assert!(rt.find("permission-error-12:agent-claude-b").is_none());
        rt.click("permission-action-1-12:agent-claude-a");
        assert_eq!(
            response(&rx, "a"),
            json!({"behavior":"deny","message":"Denied by user","selectedActionId":"no"})
        );
    }

    #[test]
    fn answer_preserves_input_and_uses_both_keys() {
        let mut input = json!({"extra":42,"questions":[
            {"header":"Color","question":"Which colors?","options":[{"label":"Red","preview":"#f00"},{"label":"Blue"}],"multiSelect":true,"allowOther":true},
            {"header":"Name","question":"Your name?","options":[{"label":"Anon","description":"Anonymous"}],"isOther":true}
        ]});
        let (mut rt, rx) = setup(vec![json!({"id":"q","input":input})]);
        rt.click("permission-option-0-0-12:agent-claude-q");
        assert!(
            rt.find("permission-option-preview-0-0-12:agent-claude-q")
                .is_some()
        );
        assert!(
            rt.find("permission-option-preview-0-1-12:agent-claude-q")
                .is_none()
        );
        rt.click("permission-option-0-1-12:agent-claude-q");
        rt.click("permission-answer-0-12:agent-claude-q");
        type_text(&mut rt, " Green ");
        rt.click("permission-Next-12:agent-claude-q");
        assert!(
            !rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some("permission-submit-12:agent-claude-q"))
                .unwrap()
                .focusable
        );
        rt.click("permission-option-1-0-12:agent-claude-q");
        rt.click("permission-answer-1-12:agent-claude-q");
        type_text(&mut rt, " Sam ");
        rt.click("permission-Back-12:agent-claude-q");
        rt.click("permission-Next-12:agent-claude-q");
        rt.click("permission-submit-12:agent-claude-q");
        input["answers"] = json!({"Color":"Red, Blue, Green","Which colors?":"Red, Blue, Green","Name":"Sam","Your name?":"Sam"});
        assert_eq!(
            response(&rx, "q"),
            json!({"behavior":"allow","updatedInput":input})
        );
    }

    #[test]
    fn untouched_optional_questions_allow_next_and_submit() {
        let mut input = json!({"questions":[
            {"header":"Choice","question":"Which?","options":[{"label":"Yes"}]},
            {"header":"Extra","question":"More?","options":[{"label":"Yes"}],"allowOther":true,"allowEmpty":true},
            {"header":"Comment","question":"Any comments?","options":[],"allowEmpty":true},
            {"header":"Details","question":"Anything else?","options":[],"allowEmpty":true}
        ]});
        let (mut rt, rx) = setup(vec![json!({"id":"q","input":input})]);
        rt.click("permission-option-0-0-12:agent-claude-q");
        rt.click("permission-Next-12:agent-claude-q");
        rt.click("permission-Next-12:agent-claude-q");
        rt.click("permission-Next-12:agent-claude-q");
        rt.click("permission-submit-12:agent-claude-q");
        input["answers"] = json!({
            "Choice":"Yes","Which?":"Yes",
            "Comment":"","Any comments?":"",
            "Details":"","Anything else?":""
        });
        assert_eq!(
            response(&rx, "q"),
            json!({"behavior":"allow","updatedInput":input})
        );
    }

    #[test]
    fn plan_toggle_keeps_implementation_button() {
        let mut state = State::default();
        let mut plan = sample_permission(&state);
        plan.kind = paseo_protocol::PermissionRequestKind::Plan;
        plan.plan = Some("## Steps\n- First step".into());
        plan.summary = "Proposed plan".into();
        state.pending_permission = Some(plan);
        let mut rt = runtime(state);
        rt.frame(0.);
        let body = "permission-plan-12:agent-claude-perm-001";
        let toggle = "permission-toggle-12:agent-claude-perm-001";
        assert!(rt.find(body).is_some());
        rt.click(toggle);
        assert!(rt.find(body).is_none());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Implement"))
        );
        rt.click(toggle);
        assert!(rt.find(body).is_some());
    }

    #[test]
    fn dismiss_question() {
        let (mut rt, rx) = setup(vec![
            json!({"id":"q","input":{"questions":[{"header":"Why","question":"Why?","options":[],"allowEmpty":true}]}}),
        ]);
        rt.click("permission-dismiss-12:agent-claude-q");
        assert_eq!(
            response(&rx, "q"),
            json!({"behavior":"deny","message":"Dismissed by user"})
        );
    }
}

#[test]
fn timeline_jump_reuses_loaded_ranges_and_rejects_superseded_windows() {
    use crate::bridge::TimelineWindow;
    use paseo_protocol::AgentTimelineCursor;

    let id = "agent-claude";
    let cursor = |seq| AgentTimelineCursor {
        epoch: "a".into(),
        seq,
    };
    let window = |first, last| TimelineWindow {
        retirements: vec![],
        active_segment_start_seq: None,
        entries: daemon_rows("a", first..=last),
        start_cursor: cursor(first),
        end_cursor: cursor(last),
        has_older: first > 1,
    };
    let mut state = live_agent_state();
    let (commands, sent) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut tail = daemon_rows("a", 81..=90);
    let at = tail.last_mut().unwrap().position.as_mut().unwrap();
    at.seq_end = 95;
    at.covers = vec![(90, 91), (94, 95)];
    state.merge_live_agent_history(id, tail, false);
    assert!(
        state
            .timeline_pages
            .get_mut(id)
            .unwrap()
            .finish(None, Some(cursor(81)), true)
    );
    let mut rt = runtime(state);
    rt.update(|state, tx| state.reveal_timeline_seq(94, tx));
    assert!(sent.try_recv().is_err());
    let jump = |rt: &mut Runtime<State>, seq| {
        rt.update(|state, tx| state.reveal_timeline_seq(seq, tx));
        let BridgeCommand::FetchTimelineWindow {
            request_id,
            cursor: at,
            ..
        } = sent.try_recv().unwrap()
        else {
            panic!("expected jump")
        };
        assert_eq!(at, cursor(seq + 21));
        request_id
    };
    let first = jump(&mut rt, 50);
    let second = jump(&mut rt, 20);
    rt.update(|state, tx| state.finish_window(id, first, Ok(window(31, 70)), tx));
    assert_eq!(
        agent_timeline_seqs(&rt.state),
        (81..=90).collect::<Vec<_>>()
    );
    rt.update(|state, tx| state.finish_window(id, second, Ok(window(1, 40)), tx));
    assert_eq!(rt.state.timeline_pages[id].gaps().next(), Some(81));
    rt.state.append_live_agent_entry(id, daemon_row("a", 96));
    assert!(!rt.state.load_older_timeline());
    assert!(rt.state.load_timeline_before(81));
    let BridgeCommand::FetchOlderTimeline {
        request_id,
        cursor: at,
        ..
    } = sent.try_recv().unwrap()
    else {
        panic!("expected gap page")
    };
    assert_eq!(at, cursor(81));
    let page = rt.state.timeline_pages.get_mut(id).unwrap();
    assert!(page.finish(Some(request_id), Some(cursor(41)), true));
    assert_eq!(page.gaps().next(), None);
    assert_eq!(page.start_cursor, Some(cursor(1)));
    assert!(!page.has_older);
    rt.state
        .merge_live_agent_history(id, daemon_rows("a", 41..=80), true);
    assert_eq!(
        agent_timeline_seqs(&rt.state),
        (1..=90).chain([96]).collect::<Vec<_>>()
    );

    let stale = jump(&mut rt, 93);
    rt.state.clear_live_agent_timeline(id, Some("b"), None);
    rt.update(|state, tx| state.finish_window(id, stale, Ok(window(81, 96)), tx));
    assert!(agent_timeline_seqs(&rt.state).is_empty());
}

#[test]
fn find_reveals_intermediate_replies_and_thinking_inside_completed_turns() {
    let mut state = State::default();
    state.settings.auto_expand_reasoning = true;
    state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseTurns;
    let mut rt = runtime(state);
    rt.frame(0.);
    assert!(rt.find("timeline-entry-entry-1-intro").is_none());
    assert!(rt.find("entry-1-thought-detail").is_none());
    rt.update(|state, tx| state.center_entry("entry-1-intro", true, tx));
    rt.frame(0.);
    assert!(rt.find("timeline-entry-entry-1-intro").is_some());
    assert!(rt.find("entry-1-thought-detail").is_some());
}

#[test]
fn timeline_jump_expands_reasoning_inside_folded_work() {
    let mut state = live_agent_state();
    state.settings.auto_expand_reasoning = false;
    state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseToolCalls;
    let mut rows = daemon_rows("a", 1..=2);
    rows[0].kind = TimelineKind::Tool;
    rows[1].kind = TimelineKind::Reasoning;
    state.merge_live_agent_history("agent-claude", rows, false);
    let mut rt = runtime(state);
    rt.frame(0.);
    assert!(rt.find("timeline-entry-agent-claude-a-2").is_none());
    rt.update(|state, tx| state.reveal_timeline_seq(2, tx));
    rt.frame(0.);
    assert!(rt.find("agent-claude-a-2-detail").is_some());
}

fn rewind_state() -> State {
    let mut state = live_agent_state();
    state.supports_rewind = true;
    let agent = state.agent_by_id_mut("agent-claude").unwrap();
    agent.supports_rewind_conversation = true;
    agent.supports_rewind_files = true;
    agent.supports_rewind_both = true;
    state.append_live_agent_entry(
        "agent-claude",
        TimelineEntry {
            kind: TimelineKind::User,
            client_message_id: Some("client".to_owned()),
            ..daemon_row("e", 5)
        },
    );
    state
}

#[test]
fn rewind_eligibility_checks_host_modes_segment_and_message() {
    use paseo_protocol::AgentRewindMode::*;
    let mut state = rewind_state();
    let mut row = state.selected_agent().unwrap().timeline[0].clone();
    assert_eq!(state.rewind_modes(&row), [Conversation, Files, Both]);
    state.supports_rewind = false;
    assert!(state.rewind_modes(&row).is_empty());
    state.supports_rewind = true;
    let agent = state.agent_by_id_mut("agent-claude").unwrap();
    agent.supports_rewind_conversation = false;
    agent.supports_rewind_files = false;
    assert_eq!(state.rewind_modes(&row), [Both]);
    state
        .timeline_pages
        .get_mut("agent-claude")
        .unwrap()
        .active_segment_start_seq = Some(5);
    assert!(state.rewind_modes(&row).is_empty());
    row.position = None;
    assert_eq!(state.rewind_modes(&row), [Both]);
    row.body = "  ".to_owned();
    assert!(state.rewind_modes(&row).is_empty());
    row.body = "prompt".to_owned();
    row.message_id = None;
    assert!(state.rewind_modes(&row).is_empty());
}

#[test]
fn rewind_menu_sends_wire_message_id_once_and_unlocks_on_error() {
    use paseo_protocol::AgentRewindMode;
    let mut state = rewind_state();
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("timeline-entry-agent-claude-e-5-rewind");
    for label in [
        "この操作は元に戻せません",
        "会話を巻き戻す",
        "ファイルを巻き戻す",
        "会話とファイルを巻き戻す",
    ] {
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some(label)),
            "{label}"
        );
    }
    rt.click("timeline-entry-agent-claude-e-5-rewind-both");
    rt.state
        .rewind_prompt("agent-claude-e-5", AgentRewindMode::Files);
    assert!(
        matches!(received.try_recv().unwrap(), BridgeCommand::Rewind {
        agent_id, message_id, mode: AgentRewindMode::Both,
    } if agent_id == "agent-claude" && message_id == "m5")
    );
    assert!(received.try_recv().is_err());
    assert!(rt.state.pending_rewinds.contains_key("agent-claude"));
    rt.update(|state, tx| state.finish_rewind("agent-claude", Err("failed".into()), tx));
    assert!(rt.state.pending_rewinds.is_empty());
    assert_eq!(rt.state.visible_error.as_ref().unwrap().message, "failed");
    assert!(rt.state.composer.text.is_empty());
}

#[test]
fn rewind_restores_only_empty_conversation_composers_after_retirement() {
    use paseo_protocol::AgentRewindMode::*;
    for (mode, draft, attached, expected) in [
        (Conversation, "", false, "row 5"),
        (Both, "", false, "row 5"),
        (Both, " ", false, " "),
        (Both, "", true, ""),
        (Files, "", false, ""),
    ] {
        let mut state = rewind_state();
        let (commands, _received) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        state.rewind_prompt("agent-claude-e-5", mode);
        state.composer.replace_text(draft.to_owned());
        let key = state.selected_composer_key().unwrap();
        if attached {
            use crate::composer::{AttachmentKind, ComposerAttachment, UploadStatus};
            state.compose.attachments.insert(
                key.clone(),
                vec![ComposerAttachment {
                    id: 1,
                    name: "draft.txt".into(),
                    size: 1,
                    mime_type: "text/plain".into(),
                    kind: AttachmentKind::File {
                        path: "draft.txt".into(),
                        status: UploadStatus::Uploading(1),
                    },
                }],
            );
        }
        state
            .agent_by_id_mut("agent-claude")
            .unwrap()
            .timeline
            .clear();
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.update(|state, tx| state.finish_rewind("agent-claude", Ok(()), tx));
        rt.frame(0.0);
        assert_eq!(rt.state.composer.text, expected);
        assert_eq!(rt.state.composer.focused, expected == "row 5");
        if attached {
            assert_eq!(rt.state.compose.attachments[&key][0].name, "draft.txt");
        }
    }
}

#[test]
fn select_host_switches_the_displayed_host_and_returns_to_the_manager() {
    use crate::state::{
        ServerInfoRole, ServerInfoView, apply_server_info, displayed_host_id, displayed_host_label,
        host_display_label, host_id, select_host,
    };
    let mut state = State::default();
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    let next_host = |received: &std::sync::mpsc::Receiver<BridgeCommand>| {
        received.try_iter().find_map(|command| match command {
            BridgeCommand::SelectHost { server_id, .. } => Some(server_id),
            _ => None,
        })
    };
    apply_server_info(
        &mut state,
        ServerInfoView {
            server_id: "manager".into(),
            hostname: Some("This Mac".into()),
            features: ["connectedHosts".into()].into(),
            ..Default::default()
        },
        ServerInfoRole::Manager,
    );
    let _ = next_host(&received);
    assert_eq!(host_id(&state), Some("manager"));
    assert_eq!(displayed_host_id(&state), "manager");

    select_host(&mut state, "peer");
    assert_eq!(state.active_host.as_deref(), Some("peer"));
    assert_eq!(host_id(&state), Some("manager"));
    assert_eq!(displayed_host_id(&state), "peer");
    assert_eq!(next_host(&received).as_deref(), Some("peer"));

    // The routed host's handshake replaces the session info but keeps the manager identity.
    apply_server_info(
        &mut state,
        ServerInfoView {
            server_id: "peer".into(),
            hostname: Some("Peer Mac".into()),
            features: ["fsEntryOps".into()].into(),
            ..Default::default()
        },
        ServerInfoRole::Routed("peer".into()),
    );
    assert_eq!(state.active_host.as_deref(), Some("peer"));
    assert_eq!(host_id(&state), Some("manager"));
    assert_eq!(displayed_host_id(&state), "peer");
    assert_eq!(host_display_label(&state), "This Mac");
    assert_eq!(displayed_host_label(&state), "Peer Mac");
    assert!(state.host_supports("fsEntryOps"));
    assert!(state.manager_supports("connectedHosts"));
    assert!(!state.manager_supports("fsEntryOps"));

    select_host(&mut state, "manager");
    assert_eq!(state.active_host, None);
    assert_eq!(displayed_host_id(&state), "manager");
    let _ = received.try_iter().count();
    assert_eq!(next_host(&received), None);

    // Selecting the manager again, or an empty id, is a no-op.
    select_host(&mut state, "");
    assert_eq!(state.active_host, None);
    assert_eq!(next_host(&received), None);

    // An empty id also returns from a remote host to the manager.
    select_host(&mut state, "peer");
    assert_eq!(state.active_host.as_deref(), Some("peer"));
    assert_eq!(next_host(&received).as_deref(), Some("peer"));
    select_host(&mut state, "");
    assert_eq!(state.active_host, None);
    assert_eq!(displayed_host_id(&state), "manager");
    assert_eq!(next_host(&received).as_deref(), Some(""));
}

#[test]
fn select_host_keeps_dirty_file_buffers_and_reports_why() {
    use crate::state::select_host;
    let (commands, received) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.bridge_commands = Some(commands);
    let workspaces = state.workspaces.len();
    crate::state::file_tab::open_dirty_file(&mut state, "src/main.rs");
    assert!(
        state
            .file_tab("src/main.rs")
            .is_some_and(crate::state::file_tab::Model::dirty)
    );

    select_host(&mut state, "peer");

    assert_eq!(state.active_host, None);
    assert_eq!(state.workspaces.len(), workspaces);
    assert_eq!(state.file_tab("src/main.rs").unwrap().edit.text, "edited");
    assert!(
        !received
            .try_iter()
            .any(|command| matches!(command, BridgeCommand::SelectHost { .. }))
    );
    let error = state
        .visible_error
        .as_ref()
        .expect("blocked switch is reported");
    assert_eq!(error.title, "未保存の変更");
    assert_eq!(
        error.message,
        "未保存の変更があるためホストを切り替えできません"
    );

    // Once the dirty buffer is gone, the switch proceeds.
    state.visible_error = None;
    crate::state::finish_workspace_tab_close(
        &mut state,
        &crate::state::WorkspaceTab::File {
            path: "src/main.rs".into(),
        },
    );
    assert!(state.files.is_empty());
    select_host(&mut state, "peer");
    assert_eq!(state.active_host.as_deref(), Some("peer"));
    assert!(received.try_iter().any(
        |command| matches!(command, BridgeCommand::SelectHost { server_id, .. } if server_id == "peer")
    ));
}

#[test]
fn first_manager_handshake_keeps_the_initial_project_until_its_directory_arrives() {
    use crate::state::{ServerInfoRole, ServerInfoView, apply_server_info};
    let mut state = State::for_project_window("proj-open".into(), Some("ws-open".into()));
    state.live_mode = true;
    apply_server_info(
        &mut state,
        ServerInfoView {
            server_id: "manager".into(),
            features: ["connectedHosts".into()].into(),
            ..Default::default()
        },
        ServerInfoRole::Manager,
    );
    assert!(
        state.initial_project.is_some(),
        "the first manager handshake confirms the host; it is not a host switch"
    );

    state.replace_live_workspaces(vec![
        Workspace {
            id: "ws-other".into(),
            name: "other".into(),
            project_id: "proj-other".into(),
            project_name: "Other".into(),
            server_id: "manager".into(),
            ..Default::default()
        },
        Workspace {
            id: "ws-open".into(),
            name: "open".into(),
            project_id: "proj-open".into(),
            project_name: "Open".into(),
            server_id: "manager".into(),
            ..Default::default()
        },
    ]);
    assert_eq!(state.selected_workspace, "ws-open");
    assert!(state.initial_project.is_none());
}

#[test]
fn failed_host_switch_reverts_selection_directory_and_pending_link() {
    use crate::state::{ConnectionStatus, ServerInfoView, select_host};
    let (commands, received) = std::sync::mpsc::channel();
    let (events, event_rx) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(event_rx);
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        features: ["connectedHosts".into()].into(),
        ..Default::default()
    });
    state.replace_live_workspaces(vec![Workspace {
        id: "ws-local".into(),
        name: "local".into(),
        project_id: "local-project".into(),
        project_name: "Local".into(),
        server_id: "manager".into(),
        ..Default::default()
    }]);
    state.selected_workspace = "ws-local".into();
    state.pending_agent_link =
        crate::internal_link::parse_agent_link("paseo://h/remote/agent/agent-review");

    select_host(&mut state, "remote");
    let request_id = received
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::SelectHost { request_id, .. } => Some(request_id),
            _ => None,
        })
        .expect("select command");
    assert_eq!(state.active_host.as_deref(), Some("remote"));
    assert!(state.workspaces.is_empty());
    assert!(!state.directory_loaded);

    events
        .send(BridgeEvent::SelectHostFinished {
            request_id,
            result: Err("offline".into()),
            active_host: None,
        })
        .unwrap();
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });

    assert_eq!(rt.state.active_host, None);
    assert_eq!(crate::state::displayed_host_id(&rt.state), "manager");
    assert!(rt.state.directory_loaded);
    assert_eq!(
        rt.state
            .workspaces
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        ["ws-local"]
    );
    assert_eq!(rt.state.selected_workspace, "ws-local");
    assert!(rt.state.pending_agent_link.is_none());
    assert!(rt.state.pending_host_switch.is_none());
}

#[test]
fn failed_host_switch_after_another_pending_switch_restores_the_last_confirmed_host() {
    use crate::state::{ConnectionStatus, ServerInfoView, select_host};
    let (commands, received) = std::sync::mpsc::channel();
    let (events, event_rx) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(event_rx);
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        features: ["connectedHosts".into()].into(),
        ..Default::default()
    });
    state.replace_live_workspaces(vec![Workspace {
        id: "ws-local".into(),
        name: "local".into(),
        project_id: "local-project".into(),
        project_name: "Local".into(),
        server_id: "manager".into(),
        ..Default::default()
    }]);
    state.selected_workspace = "ws-local".into();

    // A -> B: A's directory is saved while the slow host B is still being connected.
    select_host(&mut state, "slow-b");
    let _: Vec<_> = received.try_iter().collect();
    assert_eq!(state.active_host.as_deref(), Some("slow-b"));
    assert!(!state.directory_loaded);
    assert!(
        state
            .pending_host_switch
            .as_ref()
            .is_some_and(|pending| pending.saved_directory)
    );
    assert!(state.host_directories.contains_key("manager"));

    // B's directory is still awaited; choosing offline C must keep A's snapshot.
    select_host(&mut state, "offline-c");
    let request_id = received
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::SelectHost {
                request_id,
                server_id,
            } if server_id == "offline-c" => Some(request_id),
            _ => None,
        })
        .expect("select command for C");
    assert_eq!(state.active_host.as_deref(), Some("offline-c"));
    assert!(
        state
            .pending_host_switch
            .as_ref()
            .is_some_and(|pending| pending.saved_directory)
    );
    let saved = state
        .host_directories
        .get("manager")
        .expect("A's saved directory survives the second switch");
    assert_eq!(
        saved
            .workspaces
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        ["ws-local"]
    );
    assert!(
        !state.host_directories.contains_key("slow-b"),
        "the unconfirmed host has no directory to save"
    );

    events
        .send(BridgeEvent::SelectHostFinished {
            request_id,
            result: Err("offline".into()),
            active_host: None,
        })
        .unwrap();
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });

    assert_eq!(rt.state.active_host, None);
    assert_eq!(crate::state::displayed_host_id(&rt.state), "manager");
    assert!(rt.state.directory_loaded);
    assert_eq!(
        rt.state
            .workspaces
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        ["ws-local"]
    );
    assert_eq!(rt.state.selected_workspace, "ws-local");
    assert!(rt.state.pending_host_switch.is_none());
    assert!(!rt.state.host_directories.contains_key("manager"));
}

#[test]
fn failed_host_switch_after_confirmed_pending_switch_aligns_with_bridge_host() {
    use crate::state::{ConnectionStatus, ServerInfoRole, ServerInfoView, select_host};
    let (commands, received) = std::sync::mpsc::channel();
    let (events, event_rx) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(event_rx);
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        features: ["connectedHosts".into()].into(),
        ..Default::default()
    });
    state.replace_live_workspaces(vec![Workspace {
        id: "ws-local".into(),
        name: "local".into(),
        project_id: "local-project".into(),
        project_name: "Local".into(),
        server_id: "manager".into(),
        ..Default::default()
    }]);
    state.selected_workspace = "ws-local".into();

    // A -> B: the bridge confirms B while the UI has not handled that answer yet.
    select_host(&mut state, "slow-b");
    let _: Vec<_> = received.try_iter().collect();
    assert!(
        state
            .pending_host_switch
            .as_ref()
            .is_some_and(|pending| pending.saved_directory)
    );
    assert!(state.host_directories.contains_key("manager"));

    // B -> C before B's answer: choosing offline C still inherits A's snapshot.
    select_host(&mut state, "offline-c");
    let request_id = received
        .try_iter()
        .find_map(|command| match command {
            BridgeCommand::SelectHost {
                request_id,
                server_id,
            } if server_id == "offline-c" => Some(request_id),
            _ => None,
        })
        .expect("select command for C");
    assert_eq!(state.active_host.as_deref(), Some("offline-c"));

    // C fails; the bridge reports it stayed on the already confirmed host B.
    events
        .send(BridgeEvent::SelectHostFinished {
            request_id,
            result: Err("offline".into()),
            active_host: Some("slow-b".into()),
        })
        .unwrap();
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });

    assert_eq!(rt.state.active_host.as_deref(), Some("slow-b"));
    assert_eq!(crate::state::displayed_host_id(&rt.state), "slow-b");
    assert!(
        !rt.state.directory_loaded,
        "the directory must come from B after the bridge reconnects to it"
    );
    assert!(rt.state.workspaces.is_empty());
    assert!(rt.state.pending_host_switch.is_none());
    assert!(
        !rt.state.host_directories.contains_key("manager"),
        "the snapshot saved for the host the bridge did not stay on is discarded"
    );

    // B's ServerInfo and Directory are accepted for the aligned selection.
    events
        .send(BridgeEvent::ServerInfo(
            ServerInfoView {
                server_id: "slow-b".into(),
                ..Default::default()
            },
            ServerInfoRole::Routed("slow-b".into()),
        ))
        .unwrap();
    events
        .send(BridgeEvent::Directory {
            workspaces: vec![Workspace {
                id: "ws-b".into(),
                name: "b".into(),
                project_id: "proj-b".into(),
                project_name: "B".into(),
                server_id: "slow-b".into(),
                ..Default::default()
            }],
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    assert_eq!(
        rt.state
            .server_info
            .as_ref()
            .map(|info| info.server_id.as_str()),
        Some("slow-b")
    );
    assert!(rt.state.directory_loaded);
    assert_eq!(
        rt.state
            .workspaces
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        ["ws-b"]
    );
}

#[test]
fn stale_directory_from_previous_host_is_ignored_after_switch_starts() {
    use crate::state::{ServerInfoRole, ServerInfoView, select_host};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("desktop-layout.json");
    let (commands, _received) = std::sync::mpsc::channel();
    let (events, event_rx) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(event_rx);
    state.server_info = Some(ServerInfoView {
        server_id: "old".into(),
        features: ["connectedHosts".into()].into(),
        ..Default::default()
    });
    state.set_layout_store_path(&path);
    state.connect_layout("old", "old-endpoint");
    state.replace_live_workspaces(state.workspaces.clone());
    let old_workspace = state.workspaces[0].id.clone();
    let old_agent = state.workspaces[0].agents[0].id.clone();
    crate::state::select_agent(&mut state, &old_workspace, &old_agent);
    state.flush_layout();
    let saved_before = std::fs::read(&path).unwrap();
    assert!(String::from_utf8_lossy(&saved_before).contains("old:"));
    let old_rows = state.workspaces.clone();

    select_host(&mut state, "peer");
    assert!(!state.directory_loaded);
    assert!(state.workspaces.is_empty());

    events
        .send(BridgeEvent::Directory {
            workspaces: old_rows,
        })
        .unwrap();
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    assert!(
        !rt.state.directory_loaded,
        "the previous host's directory must not mark the new host as loaded"
    );
    assert!(rt.state.workspaces.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), saved_before);

    rt.update(|state, _| state.connect_layout("peer", "peer-endpoint"));
    events
        .send(BridgeEvent::ServerInfo(
            ServerInfoView {
                server_id: "peer".into(),
                ..Default::default()
            },
            ServerInfoRole::Routed("peer".into()),
        ))
        .unwrap();
    events
        .send(BridgeEvent::Directory {
            workspaces: vec![Workspace {
                id: "ws-peer".into(),
                name: "peer".into(),
                project_id: "peer-project".into(),
                project_name: "Peer".into(),
                server_id: "peer".into(),
                ..Default::default()
            }],
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    assert!(rt.state.directory_loaded);
    assert_eq!(
        rt.state
            .workspaces
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect::<Vec<_>>(),
        ["ws-peer"]
    );
}

#[test]
fn stale_routed_handshake_does_not_replace_the_manager_or_clear_the_pending_host() {
    use crate::state::{
        ServerInfoRole, ServerInfoView, apply_server_info, displayed_host_id, host_id, select_host,
    };
    let (commands, _received) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(commands);
    apply_server_info(
        &mut state,
        ServerInfoView {
            server_id: "manager".into(),
            hostname: Some("This Mac".into()),
            features: ["connectedHosts".into()].into(),
            ..Default::default()
        },
        ServerInfoRole::Manager,
    );
    select_host(&mut state, "peer");
    state.pending_host_workspace = Some(crate::state::PendingHostWorkspace {
        server_id: "peer".into(),
        workspace_id: "ws-peer".into(),
        file: None,
        terminal: None,
        project: None,
    });

    // A late handshake from another routed host must not be mistaken for the manager.
    apply_server_info(
        &mut state,
        ServerInfoView {
            server_id: "other".into(),
            hostname: Some("Other Mac".into()),
            features: ["fsEntryOps".into()].into(),
            ..Default::default()
        },
        ServerInfoRole::Routed("other".into()),
    );
    assert_eq!(state.active_host.as_deref(), Some("peer"));
    assert_eq!(host_id(&state), Some("manager"));
    assert_eq!(displayed_host_id(&state), "peer");
    assert_eq!(
        state.pending_host_workspace,
        Some(crate::state::PendingHostWorkspace {
            server_id: "peer".into(),
            workspace_id: "ws-peer".into(),
            file: None,
            terminal: None,
            project: None,
        })
    );
    assert_eq!(
        state
            .server_info
            .as_ref()
            .and_then(|info| info.hostname.as_deref()),
        Some("This Mac")
    );
    assert!(state.manager_supports("connectedHosts"));
    assert!(!state.host_supports("fsEntryOps"));

    // The selected host's own routed handshake still replaces the displayed session info.
    apply_server_info(
        &mut state,
        ServerInfoView {
            server_id: "peer".into(),
            hostname: Some("Peer Mac".into()),
            features: ["fsEntryOps".into()].into(),
            ..Default::default()
        },
        ServerInfoRole::Routed("peer".into()),
    );
    assert_eq!(
        state
            .server_info
            .as_ref()
            .and_then(|info| info.hostname.as_deref()),
        Some("Peer Mac")
    );
    assert_eq!(host_id(&state), Some("manager"));
    assert!(state.host_supports("fsEntryOps"));
    assert!(state.manager_supports("connectedHosts"));
    assert_eq!(
        state.pending_host_workspace,
        Some(crate::state::PendingHostWorkspace {
            server_id: "peer".into(),
            workspace_id: "ws-peer".into(),
            file: None,
            terminal: None,
            project: None,
        })
    );
}

#[test]
fn host_directory_fetch_includes_the_manager_while_another_host_is_displayed() {
    use crate::state::{ConnectionStatus, ServerInfoView};
    let (commands, received) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.bridge_commands = Some(commands);
    state.server_info = Some(ServerInfoView {
        server_id: "manager".into(),
        ..Default::default()
    });
    state.connected_hosts = crate::state::sample_connected_hosts();
    let online = state
        .connected_hosts
        .iter()
        .find(|host| host.status == paseo_protocol::HostStatus::Online)
        .and_then(|host| host.server_id.as_option().cloned())
        .expect("online sample host");

    // The displayed manager is read through its own session, not the host directory list.
    state.fetch_host_workspace_directories();
    let targets: Vec<_> = received
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::FetchHostWorkspaceDirectory { server_id } => Some(server_id),
            _ => None,
        })
        .collect();
    assert_eq!(targets, std::slice::from_ref(&online));

    // While a connected host is displayed, the manager's saved snapshot is refreshed too (#622).
    state.active_host = Some(online);
    state.fetch_host_workspace_directories();
    let targets: Vec<_> = received
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::FetchHostWorkspaceDirectory { server_id } => Some(server_id),
            _ => None,
        })
        .collect();
    assert_eq!(targets, ["manager"]);
}

#[test]
fn choosing_another_hosts_workspace_switches_host_and_selects_it_after_directory() {
    let (commands, received) = std::sync::mpsc::channel();
    let (events, event_rx) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(event_rx);
    state.connection = crate::state::ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "manager".into(),
        ..Default::default()
    });
    state.workspaces = vec![Workspace {
        id: "ws-local".into(),
        name: "local".into(),
        project_id: "local-project".into(),
        project_name: "Local".into(),
        server_id: "manager".into(),
        ..Default::default()
    }];
    state.directory_loaded = true;
    state.host_directories.insert(
        "remote".into(),
        crate::state::HostWorkspaceDirectory {
            entities: Default::default(),
            icon_revisions: Default::default(),
            machine_kind: None,
            workspaces: vec![Workspace {
                id: "ws-remote".into(),
                name: "remote".into(),
                project_id: "remote-project".into(),
                project_name: "Remote".into(),
                server_id: "remote".into(),
                ..Default::default()
            }],
            projects: Vec::new(),
            loaded: true,
        },
    );
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.click("workspace-remote-ws-remote");
    rt.frame(0.0);

    let commands: Vec<_> = received.try_iter().collect();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, BridgeCommand::SelectHost { server_id, .. } if server_id == "remote")),
        "{commands:?}"
    );
    assert_eq!(
        rt.state.pending_host_workspace,
        Some(crate::state::PendingHostWorkspace {
            server_id: "remote".into(),
            workspace_id: "ws-remote".into(),
            file: None,
            terminal: None,
            project: None,
        })
    );
    assert_eq!(rt.state.selected_workspace, "");

    events
        .send(BridgeEvent::ServerInfo(
            crate::state::ServerInfoView {
                server_id: "remote".into(),
                ..Default::default()
            },
            crate::state::ServerInfoRole::Routed("remote".into()),
        ))
        .unwrap();
    events
        .send(BridgeEvent::Directory {
            workspaces: vec![Workspace {
                id: "ws-remote".into(),
                name: "remote".into(),
                project_id: "remote-project".into(),
                project_name: "Remote".into(),
                server_id: "remote".into(),
                ..Default::default()
            }],
        })
        .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    rt.frame(0.0);
    assert_eq!(rt.state.pending_host_workspace, None);
    assert_eq!(rt.state.selected_workspace, "ws-remote");
    assert_eq!(rt.state.page, Page::Workspace);
}

#[test]
fn remote_agent_link_opens_its_workspace_and_falls_back_when_missing() {
    let remote_workspace = |agents: &[&str]| Workspace {
        server_id: "remote".into(),
        id: "ws-remote".into(),
        name: "remote".into(),
        project_id: "remote-project".into(),
        project_name: "Remote".into(),
        agents: agents
            .iter()
            .map(|id| crate::state::AgentSession {
                id: (*id).into(),
                title: (*id).into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let linked = || {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "manager".into(),
            features: ["connectedHosts".into()].into(),
            ..Default::default()
        });
        state.connected_hosts.push(
            serde_json::from_value(serde_json::json!({
                "registrationId":"r", "serverId":"remote", "label":"Build",
                "source":{"id":"test","key":"test"}, "metadata":{}, "enabled":true,
                "status":"online", "targetDescription":"remote", "lastOnlineAt":null,
                "nextRetryAt":null, "error":null
            }))
            .unwrap(),
        );
        state.pending_agent_link =
            crate::internal_link::parse_agent_link("paseo://h/remote/agent/agent-review");
        (state, received)
    };

    let (mut state, commands) = linked();
    crate::internal_link::resolve(&mut state);
    let commands: Vec<_> = commands.try_iter().collect();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, BridgeCommand::SelectHost { server_id, .. } if server_id == "remote")),
        "{commands:?}"
    );
    assert!(state.pending_agent_link.is_some());
    assert!(state.remote_agent.is_none());

    state.replace_live_workspaces(vec![remote_workspace(&["agent-review"])]);
    crate::internal_link::resolve(&mut state);
    assert!(state.pending_agent_link.is_none());
    assert!(state.remote_agent.is_none());
    assert_eq!(state.selected_workspace, "ws-remote");
    assert_eq!(state.selected_agent, "agent-review");

    // A missing agent or workspace id keeps the dedicated remote agent view.
    let (mut state, _commands) = linked();
    crate::internal_link::resolve(&mut state);
    state.replace_live_workspaces(vec![remote_workspace(&["someone-else"])]);
    crate::internal_link::resolve(&mut state);
    assert!(state.pending_agent_link.is_none());
    let view = state.remote_agent.as_ref().expect("remote agent view");
    assert_eq!(view.server_id, "remote");
    assert_eq!(view.agent_id, "agent-review");
}

#[test]
fn failed_queued_remote_send_after_leaving_the_view_restores_its_draft_and_attachments() {
    use crate::composer::{AttachmentKind, ComposerAttachment, WorkspaceFileSelection};
    use crate::state::{AgentSession, ComposerDraftKey, ConnectionStatus, RemoteAgentView};
    let (commands, received) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(commands);
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.queue_supported = true;
    state.settings.send_behavior = crate::preferences::SendBehavior::Queue;
    state.remote_host_features.insert(
        "remote".into(),
        ["agentMessageQueue".to_owned()].into_iter().collect(),
    );
    let mut session = AgentSession {
        id: "agent-review".into(),
        title: "agent-review".into(),
        ..Default::default()
    };
    session.status = AgentStatus::Streaming;
    state.remote_agent = Some(RemoteAgentView {
        server_id: "remote".into(),
        agent_id: "agent-review".into(),
        workspace_id: None,
        host_label: "Build".into(),
        request_id: 1,
        loading: false,
        pending_before: None,
        error: None,
        session,
        start_cursor: None,
        has_older: false,
        loaded_older: false,
        retention: Default::default(),
        epoch: None,
        retirements: Default::default(),
        active_segment_start_seq: None,
        live: false,
        pending_permissions: Default::default(),
        supports_rewind: false,
        rewind_applies_live: false,
        sending: false,
        send_request_id: 0,
        send_error: None,
        controls_provider: None,
        controls_model: None,
        controls_loaded: None,
    });
    state.sync_composer_owner();
    let key = ComposerDraftKey::remote("remote", "agent-review");
    state.set_composer_text(&key, "queued for remote".into());
    state.compose.attachments.insert(
        key.clone(),
        vec![ComposerAttachment {
            id: 7,
            name: "queued.txt".into(),
            size: 4,
            mime_type: "text/plain".into(),
            kind: AttachmentKind::WorkspaceFile {
                path: "queued.txt".into(),
                selection: WorkspaceFileSelection::WholeFile,
            },
        }],
    );
    state.send_remote_message();
    let commands: Vec<_> = received.try_iter().collect();
    assert!(
        commands.iter().any(|command| matches!(
            command,
            BridgeCommand::SendRemoteMessage {
                server_id,
                agent_id,
                behavior: crate::composer::SendBehavior::Queue,
                ..
            } if server_id == "remote" && agent_id == "agent-review"
        )),
        "{commands:?}"
    );
    assert!(state.composer_text(&key).is_empty());
    assert!(!state.compose.attachments.contains_key(&key));
    assert_eq!(state.queued_items_for(&key).len(), 1);

    // Moving to Settings closes the remote view while the queued send is still in flight.
    crate::state::open_settings(&mut state);
    assert!(state.remote_agent.is_none());

    // The connection drops before the host answers the send.
    state.fail_in_flight_sidebar_requests("offline");

    assert_eq!(state.composer_text(&key), "queued for remote");
    let attachments = state
        .compose
        .attachments
        .get(&key)
        .expect("the queued attachment is restored");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].name, "queued.txt");
    assert!(state.queued_items_for(&key).is_empty());
}

#[test]
fn the_plugin_directory_is_sorted_filtered_and_paged() {
    use crate::state::{ConnectionStatus, PluginRegistryEntry, PluginTab};

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    let entries = (0..60).map(|index| PluginRegistryEntry {
        id: format!("p{index:02}"),
        title: format!("Plugin {:02}", 59 - index),
        installs: Some(index),
        updated_at: Some(format!("2026-01-01T00:{:02}:00Z", (index + 30) % 60)),
        categories: vec![if index < 3 { "Themes" } else { "Tools" }.into()],
        featured_rank: (index == 5).then_some(0),
        ..Default::default()
    });
    state.plugin_registry = Some(entries.collect());
    // The registry's order, with the categories that nothing is in.
    state.plugin_categories = vec!["Providers".into(), "Tools".into()];
    state.set_plugin_tab(PluginTab::Discover);
    let mut rt = rune::Runtime::new(
        state,
        crate::view,
        (1280., 12_000.),
        rune::Env::new(true, 1.),
    );
    let shown = |rt: &mut rune::Runtime<State>| {
        rt.frame(0.0);
        rt.frame(1.0);
        let mut rows: Vec<_> = (0..60)
            .filter_map(|index| {
                let id = format!("p{index:02}");
                Some((rt.find(&format!("plugin-listing-{id}"))?.1, id))
            })
            .collect();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        rows.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
    };
    let rows = shown(&mut rt);
    assert_eq!((rows.len(), rows[0].as_str()), (50, "p59"));
    rt.click("plugin-directory-more");
    assert_eq!(shown(&mut rt).len(), 60);
    assert!(rt.find("plugin-directory-more").is_none());

    // Another order starts at the first page again.
    for (choice, first) in [(1, "p29"), (2, "p59"), (0, "p59")] {
        rt.click("plugin-sort");
        rt.frame(2.0);
        rt.click(&format!("plugin-sort-{choice}"));
        let rows = shown(&mut rt);
        assert_eq!((rows.len(), rows[0].as_str()), (50, first));
    }
    assert!(rt.find("plugin-featured-p05").is_some());
    rt.click("plugin-category-filter");
    rt.frame(3.0);
    rt.click("plugin-category-filter-1");
    assert!(shown(&mut rt).is_empty());
    rt.click("plugin-category-filter");
    rt.frame(4.0);
    rt.click("plugin-category-filter-3");
    assert_eq!(shown(&mut rt), ["p02", "p01", "p00"]);
    assert!(rt.find("plugin-featured-p05").is_none());
}

#[test]
fn discover_opens_an_uninstalled_listing_and_follows_its_installation() {
    use crate::state::{ConnectionStatus, PluginPageTab, PluginRegistryEntry, PluginTab};

    let mut state = State::default();
    scenes::settings_plugins_scene(&mut state);
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    let entry = |id: &str, featured_rank| PluginRegistryEntry {
        id: id.into(),
        title: id.into(),
        description: format!("{id} description"),
        source: id.into(),
        featured_rank,
        ..Default::default()
    };
    state.plugin_registry = Some(vec![
        entry("acme/one", Some(1)),
        entry("acme/two", None),
        entry("acme/three", Some(0)),
    ]);
    let (commands, received) = std::sync::mpsc::channel();
    state.bridge_commands = Some(commands);
    state.set_plugin_tab(PluginTab::Discover);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let x = |rt: &rune::Runtime<State>, key: &str| rt.find(key).unwrap().0;
    assert!(x(&rt, "plugin-featured-acme/three") < x(&rt, "plugin-featured-acme/one"));
    assert!(rt.find("plugin-featured-acme/two").is_none());

    rt.click("plugin-listing-acme/two");
    rt.frame(0.0);
    assert_eq!(rt.state.open_listing(), Some("acme/two"));
    assert!(rt.find("plugin-detail-title-acme/two").is_some());
    assert!(rt.find("plugin-page-tab-settings").is_none());
    assert!(matches!(
        received.try_recv(),
        Ok(BridgeCommand::FetchPluginRegistryDetail { id }) if id == "acme/two"
    ));
    rt.click("plugin-install-acme/two");
    assert!(received.try_iter().any(|command| matches!(command,
        BridgeCommand::InstallPlugin { source: crate::bridge::PluginInstallSource::Registry(id), .. } if id == "acme/two"
    )));

    // An unrelated list change keeps the page; the installed plugin then takes it over.
    let plugins = rt.state.plugins.clone();
    rt.update(|state, _| state.replace_live_plugins(plugins.clone()));
    assert_eq!(rt.state.open_listing(), Some("acme/two"));
    let mut installed = plugins[0].clone();
    installed.id = "two".into();
    installed.registry_id = Some("acme/two".into());
    rt.update(|state, _| state.replace_live_plugins([plugins, vec![installed]].concat()));
    assert_eq!(rt.state.open_listing(), None);
    assert_eq!(rt.state.selected_plugin, "two");
    assert_eq!(rt.state.plugin_page_tab, PluginPageTab::Overview);
    rt.frame(0.0);
    assert!(rt.find("plugin-detail-title-two").is_some());
    rt.update(|state, _| crate::state::close_plugin_page(state));
    rt.frame(0.0);
    assert!(rt.find("plugin-discover").is_some());
}

#[test]
fn the_required_switch_needs_a_running_plugin_and_a_supporting_daemon() {
    let (mut state, received) = plugin_approval_live_state();
    state.page = Page::Settings;
    state.settings_section = crate::state::SettingsSection::Plugins;
    let mut plugin = approval_plugin("guard", "Guard");
    plugin.status = crate::state::PluginStatus::Failed;
    state.replace_live_plugins(vec![plugin.clone()]);
    let mut rt = runtime(state);
    rt.update(|state, _| select_plugin(state, "guard"));
    rt.frame(0.);
    assert!(rt.find("plugin-required-guard").is_none());

    rt.update(|state, _| {
        let server = state.server_info.as_mut().unwrap();
        server.features.insert("pluginRequired".into());
    });
    rt.frame(0.);
    let set_required = || {
        received.try_iter().find_map(|command| match command {
            BridgeCommand::SetPluginRequired {
                plugin_id,
                required,
            } => Some((plugin_id, required)),
            _ => None,
        })
    };
    rt.click("plugin-required-guard");
    assert_eq!(set_required(), None, "a failed plugin cannot be required");

    plugin.status = crate::state::PluginStatus::Running;
    rt.update(|state, _| state.replace_live_plugins(vec![plugin.clone()]));
    rt.frame(0.);
    rt.click("plugin-required-guard");
    assert_eq!(set_required(), Some(("guard".into(), true)));

    // A required plugin can be released even after it failed.
    plugin.required = true;
    plugin.status = crate::state::PluginStatus::Failed;
    rt.update(|state, _| {
        state.finish_plugin_action(
            "guard",
            PluginActionKind::Require,
            PluginActionOutcome::Succeeded,
        );
        state.replace_live_plugins(vec![plugin.clone()]);
    });
    rt.frame(0.);
    rt.click("plugin-required-guard");
    assert_eq!(set_required(), Some(("guard".into(), false)));
}
