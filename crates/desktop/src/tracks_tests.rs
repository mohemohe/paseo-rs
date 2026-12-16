//! Composer tracks exercised through Rune and a local bridge channel.

use std::sync::mpsc::{Receiver, channel};

use paseo_protocol::{AgentBackgroundWorkItem, AgentTimelineCursor, ProviderSubagentDescriptor};
use rune::{Env, Runtime};

use crate::bridge::{BridgeCommand, TrackCommand, TrackEvent};
use crate::state::{State, TimelineEntry, TimelineKind, TimelinePosition};

const PARENT: &str = "agent-claude";
const CHILDREN: &str = "composer-subagents-pill";
const WORK: &str = "composer-background-pill";

fn runtime() -> (Runtime<State>, Receiver<BridgeCommand>) {
    let (tx, rx) = channel();
    let mut state = State::default();
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    state.apply_track(TrackEvent::Features {
        detach: true,
        provider: true,
        background: true,
        projected: true,
        stop: true,
    });
    rx.try_iter().for_each(drop);
    let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
    rt.frame(0.0);
    (rt, rx)
}

fn receive(rt: &mut Runtime<State>, event: TrackEvent) {
    rt.update(move |state, _| state.apply_track(event));
    rt.frame(1.0 / 60.0);
}

fn assert_label(rt: &Runtime<State>, key: &str, expected: &str) {
    let element = rt
        .elements()
        .into_iter()
        .find(|el| !el.exiting && el.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("missing {key}"));
    assert_eq!(element.label.as_deref(), Some(expected), "{key}");
}

fn provider() -> TrackEvent {
    let descriptor: ProviderSubagentDescriptor = serde_json::from_value(serde_json::json!({
        "id": "research", "parentAgentId": PARENT, "provider": "claude",
        "title": null, "description": null, "status": "running", "toolCallId": null,
        "createdAt": "2026-12-12T12:00:00Z", "updatedAt": "2026-12-12T12:00:00Z"
    }))
    .unwrap();
    TrackEvent::Upsert(descriptor)
}

fn work(ids: &[&str]) -> TrackEvent {
    TrackEvent::Background {
        parent: PARENT.into(),
        items: ids
            .iter()
            .map(|id| AgentBackgroundWorkItem {
                id: (*id).into(),
                kind: "shell".into(),
                description: None,
                command: Some("echo hello".into()),
                started_at: "2026-12-12T12:00:00Z".into(),
                can_stop: Some(true),
                stop_token: Some(format!("token-{id}")),
            })
            .collect(),
    }
}

#[test]
fn tracks_hide_when_empty_and_count_both_kinds_of_children() {
    let (mut rt, _rx) = runtime();
    assert!(rt.find(CHILDREN).is_none());
    assert!(rt.find(WORK).is_none());
    receive(&mut rt, provider());
    receive(&mut rt, work(&["job"]));
    assert_label(&rt, CHILDREN, "1 subagent");
    assert_label(&rt, WORK, "1 background task");
    rt.update(|state, _| {
        state
            .agent_by_id_mut("agent-review")
            .unwrap()
            .parent_agent_id = Some(PARENT.into());
    });
    receive(&mut rt, provider());
    receive(&mut rt, work(&["job", "build"]));
    assert_label(&rt, CHILDREN, "2 subagents");
    assert_label(&rt, WORK, "2 background tasks");
    receive(
        &mut rt,
        TrackEvent::Remove {
            parent: PARENT.into(),
            child: "research".into(),
        },
    );
    assert_label(&rt, CHILDREN, "1 subagent");
    rt.click(CHILDREN);
    rt.frame(1.0 / 60.0);
    rt.click("child-row-agent-review");
    assert_eq!(rt.state.selected_agent, "agent-review");
    rt.frame(1.0 / 60.0);
    assert!(rt.find(WORK).is_none());
}

#[test]
fn host_flags_gate_track_lists_and_actions_independently() {
    let (mut rt, rx) = runtime();
    receive(&mut rt, provider());
    receive(&mut rt, work(&["job"]));
    receive(
        &mut rt,
        TrackEvent::Features {
            detach: false,
            provider: false,
            background: true,
            projected: true,
            stop: false,
        },
    );
    assert!(rt.find(CHILDREN).is_none());
    rt.click(WORK);
    assert!(rt.find("work-row-job").is_some());
    assert!(rt.find("stop-job").is_none());
    receive(
        &mut rt,
        TrackEvent::Features {
            detach: false,
            provider: true,
            background: false,
            projected: false,
            stop: true,
        },
    );
    assert!(rt.find(WORK).is_none());
    rt.update(|state, _| {
        let child = state.agent_by_id_mut("agent-review").unwrap();
        child.parent_agent_id = Some(PARENT.into());
        child.status = crate::state::AgentStatus::Idle;
        child.turn_open = false;
        child.background_work = true;
    });
    rt.click(CHILDREN);
    assert_eq!(rt.state.track_rows()[1].status, "waiting");
    assert!(rt.find("child-row-agent-review").is_some());
    assert!(rt.find("detach-agent-review").is_none());
    rt.update(|state, _| state.detach_child("agent-review"));
    assert!(
        !rx.try_iter()
            .any(|cmd| matches!(cmd, BridgeCommand::Track(TrackCommand::Detach { .. })))
    );
    assert_label(&rt, "provider-row-research", "Claude subagent");
    let TrackEvent::Upsert(mut descriptor) = provider() else {
        unreachable!()
    };
    descriptor.title = Some("Explore".into());
    descriptor.description = Some("  ".into());
    receive(&mut rt, TrackEvent::Upsert(descriptor.clone()));
    assert_label(&rt, "provider-row-research", "Explore");
    descriptor.description = Some(" Inspect routing ".into());
    receive(&mut rt, TrackEvent::Upsert(descriptor));
    assert_label(&rt, "provider-row-research", "Inspect routing");
    assert_eq!(
        rt.state.track_rows()[0].subtitle.as_deref(),
        Some("Explore")
    );
    rt.click("provider-row-research");
    assert!(rt.state.child_timeline().is_none());
}

#[test]
fn detach_targets_only_a_paseo_child_and_preserves_selection() {
    let (mut rt, rx) = runtime();
    rt.update(|state, _| {
        state
            .agent_by_id_mut("agent-review")
            .unwrap()
            .parent_agent_id = Some(PARENT.into());
    });
    receive(&mut rt, provider());
    rt.click(CHILDREN);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("detach-research").is_none());
    rt.click("detach-agent-review");
    assert_eq!(rt.state.selected_agent, PARENT);
    let command = TrackCommand::Detach {
        parent: PARENT.into(),
        child: "agent-review".into(),
    };
    assert!(matches!(rx.try_recv(), Ok(BridgeCommand::Track(sent)) if sent == command));
    receive(
        &mut rt,
        TrackEvent::Finished {
            command,
            error: Some("Detach failed".into()),
        },
    );
    assert!(
        rt.elements()
            .iter()
            .any(|el| el.label.as_deref() == Some("Detach failed"))
    );
    assert_label(&rt, "detach-agent-review", "Detach");
}

#[test]
fn scheduled_heartbeats_are_neither_listed_nor_stoppable() {
    let (mut rt, rx) = runtime();
    let TrackEvent::Background { parent, mut items } = work(&["job", "schedule"]) else {
        unreachable!()
    };
    items[1].kind = "heartbeat".into();
    let heartbeat = items[1].clone();
    receive(&mut rt, TrackEvent::Background { parent, items });
    assert_label(&rt, WORK, "1 background task");
    rt.click(WORK);
    assert!(rt.find("work-row-job").is_some());
    assert!(rt.find("work-row-schedule").is_none());
    rt.update(move |state, _| state.stop_work(&heartbeat));
    assert!(
        !rx.try_iter()
            .any(|cmd| matches!(cmd, BridgeCommand::Track(TrackCommand::Stop { .. })))
    );
}

#[test]
fn opening_work_refreshes_and_stopping_uses_the_matching_token_once() {
    let (mut rt, rx) = runtime();
    rt.update(|state, _| state.agent_by_id_mut(PARENT).unwrap().background_count = 1);
    rt.frame(1.0 / 60.0);
    assert_label(&rt, WORK, "1 background task");
    rt.click(WORK);
    assert!(
        matches!(rx.try_recv(), Ok(BridgeCommand::Track(TrackCommand::Background(parent))) if parent == PARENT)
    );
    receive(&mut rt, work(&["build", "job"]));
    rt.click("stop-job");
    rt.frame(1.0 / 60.0);
    assert_label(&rt, "stop-job", "Stopping…");
    assert_label(&rt, "stop-build", "Stop");
    let command = TrackCommand::Stop {
        parent: PARENT.into(),
        item: "job".into(),
        token: "token-job".into(),
    };
    assert!(matches!(rx.try_recv(), Ok(BridgeCommand::Track(sent)) if sent == command));
    rt.click("stop-job");
    assert!(rx.try_recv().is_err());
    receive(
        &mut rt,
        TrackEvent::Finished {
            command,
            error: Some("Stop failed".into()),
        },
    );
    assert!(
        rt.elements()
            .iter()
            .any(|el| el.label.as_deref() == Some("Stop failed"))
    );
    assert_label(&rt, "stop-job", "Stop");
}

fn cursor(seq: u64) -> AgentTimelineCursor {
    AgentTimelineCursor {
        epoch: "epoch".into(),
        seq,
    }
}

fn entry(seq: u64) -> TimelineEntry {
    TimelineEntry {
        id: format!("row-{seq}"),
        body: format!("message {seq}"),
        kind: TimelineKind::User,
        position: Some(Box::new(TimelinePosition {
            epoch: "epoch".into(),
            seq,
            seq_end: seq,
            covers: vec![],
        })),
        ..Default::default()
    }
}

fn page(seq: u64, before: Option<AgentTimelineCursor>) -> TrackEvent {
    TrackEvent::Page {
        parent: PARENT.into(),
        child: "research".into(),
        before,
        epoch: "epoch".into(),
        first: Some(cursor(seq)),
        last: Some(cursor(seq)),
        has_older: seq > 1,
        reset: false,
        entries: vec![entry(seq)],
    }
}

fn live(seq: u64, epoch: &str) -> TrackEvent {
    TrackEvent::Live {
        parent: PARENT.into(),
        child: "research".into(),
        epoch: epoch.into(),
        seq,
        entry: Box::new(entry(seq)),
    }
}

fn assert_fetch(rx: &Receiver<BridgeCommand>, expected: Option<AgentTimelineCursor>) {
    assert!(
        matches!(rx.try_recv(), Ok(BridgeCommand::Track(TrackCommand::Timeline { parent, child, before }))
        if parent == PARENT && child == "research" && before == expected)
    );
}

#[test]
fn running_child_ticks_after_parent_finishes_only_while_visible() {
    let (mut rt, _rx) = runtime();
    rt.update(|state, _| {
        let parent = state.agent_by_id_mut(PARENT).unwrap();
        parent.turn_open = false;
        parent.status = crate::state::AgentStatus::Idle;
    });
    receive(&mut rt, provider());
    rt.click(CHILDREN);
    rt.frame(1.0 / 60.0);
    rt.click("provider-row-research");
    rt.update(|state, tx| assert!(!crate::live::tick_running_elapsed(state, tx)));
    let mut tail = page(1, None);
    let TrackEvent::Page { entries, .. } = &mut tail else {
        unreachable!()
    };
    entries[0].timestamp = Some("2026-12-12T12:00:00Z".into());
    receive(&mut rt, tail);
    rt.update(|state, tx| {
        state.elapsed_second = 0;
        assert!(crate::live::tick_running_elapsed(state, tx));
        state.close_child();
        state.elapsed_second = 0;
        assert!(!crate::live::tick_running_elapsed(state, tx));
    });
}

#[test]
fn expanded_unresolved_child_tool_shows_cancellation_without_settling() {
    use crate::timeline::{ToolCallView, ToolKind, ToolStatus};

    let (mut rt, _rx) = runtime();
    receive(&mut rt, provider());
    rt.click(CHILDREN);
    rt.frame(1.0 / 60.0);
    rt.click("provider-row-research");
    let mut tail = page(1, None);
    let TrackEvent::Page { entries, .. } = &mut tail else {
        unreachable!()
    };
    let row = &mut entries[0];
    row.kind = TimelineKind::Tool;
    row.body = "Tool call running".into();
    row.tool = Some(Box::new(ToolCallView {
        call_id: "call".into(),
        name: "mcp__test__ping".into(),
        display_name: "Ping".into(),
        kind: ToolKind::Unknown,
        status: ToolStatus::Running,
        summary: None,
        detail: None,
        error: None,
        file_path: None,
        unknown: None,
        icon: None,
    }));
    receive(&mut rt, tail);
    rt.click("row-1-toggle");
    let TrackEvent::Upsert(mut child) = provider() else {
        unreachable!()
    };
    child.status = paseo_protocol::ProviderSubagentStatus::Canceled;
    receive(&mut rt, TrackEvent::Upsert(child));
    assert!(
        rt.elements()
            .iter()
            .any(|e| !e.exiting && e.text.as_deref() == Some("Tool call canceled"))
    );
    let stored = &rt.state.child_timeline().unwrap().entries[0];
    assert_eq!(stored.body, "Tool call running");
    assert_eq!(stored.tool.as_ref().unwrap().status, ToolStatus::Running);
}

#[test]
fn initial_child_tail_folds_assistant_chunks() {
    let (mut rt, rx) = runtime();
    receive(&mut rt, provider());
    rt.click(CHILDREN);
    rt.frame(1.0 / 60.0);
    rt.click("provider-row-research");
    assert_fetch(&rx, None);
    let mut tail = page(1, None);
    let TrackEvent::Page { entries, last, .. } = &mut tail else {
        unreachable!()
    };
    entries.push(entry(2));
    *last = Some(cursor(2));
    for row in entries {
        row.kind = TimelineKind::Assistant;
    }
    receive(&mut rt, tail);
    let rows = &rt.state.child_timeline().unwrap().entries;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].body, "message 1message 2");
}

#[test]
fn provider_pane_pages_older_and_resyncs_on_a_gap_or_epoch_change() {
    let (mut rt, rx) = runtime();
    receive(&mut rt, provider());
    rt.click(CHILDREN);
    rt.frame(1.0 / 60.0);
    rt.click("provider-row-research");
    assert_fetch(&rx, None);
    receive(&mut rt, page(2, None));
    assert!(rt.find("subagent-pane").is_some());
    assert!(rt.find(crate::view::COMPOSER_INPUT_KEY).is_none());
    rt.click("subagent-load-older");
    assert_fetch(&rx, Some(cursor(2)));
    receive(&mut rt, page(1, Some(cursor(2))));
    for seq in [3, 3, 2] {
        receive(&mut rt, live(seq, "epoch"));
    }
    let child = rt.state.child_timeline().unwrap();
    assert_eq!(
        child
            .entries
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        ["row-1", "row-2", "row-3"]
    );
    assert!(rx.try_recv().is_err());
    receive(&mut rt, live(5, "epoch"));
    assert_fetch(&rx, None);
    receive(&mut rt, page(5, None));
    receive(&mut rt, live(1, "restarted"));
    assert_fetch(&rx, None);
    rt.click("subagent-back");
    rt.frame(1.0 / 60.0);
    assert!(rt.find(crate::view::COMPOSER_INPUT_KEY).is_some());
    assert_eq!(rt.state.selected_agent, PARENT);
}

#[test]
fn reconnect_clears_the_child_and_refreshes_only_supported_tracks() {
    use crate::bridge::BridgeEvent;
    use crate::state::ConnectionStatus;

    let (mut rt, rx) = runtime();
    receive(&mut rt, provider());
    receive(&mut rt, work(&["job"]));
    rt.click(CHILDREN);
    rt.frame(1.0 / 60.0);
    rt.click("provider-row-research");
    assert_fetch(&rx, None);
    let (tx, events) = channel();
    tx.send(BridgeEvent::ConnectionChanged(
        ConnectionStatus::Disconnected {
            reason: "offline".into(),
        },
    ))
    .unwrap();
    rt.update(move |state, tx| {
        state.bridge_events = Some(events);
        crate::live::poll(state, 0.0, tx);
    });
    assert!(rt.state.child_timeline().is_none());
    assert!(rt.state.track_rows().is_empty());
    assert_eq!(rt.state.work_count(), 0);

    tx.send(BridgeEvent::ConnectionChanged(
        ConnectionStatus::Connected {
            endpoint: "127.0.0.1:0".into(),
        },
    ))
    .unwrap();
    tx.send(BridgeEvent::Track(TrackEvent::Features {
        detach: false,
        provider: true,
        background: false,
        projected: true,
        stop: false,
    }))
    .unwrap();
    rt.update(|state, tx| {
        crate::live::poll(state, 0.0, tx);
    });
    assert!(rt.state.track_rows().is_empty());
    let reads: Vec<_> = rx
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::Track(request) => Some(request),
            _ => None,
        })
        .collect();
    assert_eq!(reads, [TrackCommand::List(PARENT.into())]);
}
