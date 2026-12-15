//! Fake Claude → offline daemon → desktop bridge → Rune timeline.
#[path = "support/fake_claude.rs"]
mod fake_claude;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::new_request_id;
use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use paseo_desktop::bridge::{BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions, spawn};
use paseo_desktop::composer::NewAgentRequest;
use paseo_desktop::timeline::{self, TimelineKind};
use serde_json::json;
use tokio::time;

#[path = "support/offline_daemon.rs"]
mod offline_daemon;

const TIMEOUT: Duration = Duration::from_secs(15);

fn wait_for<T>(bridge: &BridgeHandle, mut select: impl FnMut(BridgeEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let event = bridge
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("expected bridge event");
        match event {
            BridgeEvent::WorkspaceCreateFailed { message }
            | BridgeEvent::AgentCreateFailed { message, .. }
            | BridgeEvent::Error { message, .. } => panic!("daemon error: {message}"),
            event => {
                if let Some(result) = select(event) {
                    return result;
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn fake_claude_thinking_and_metrics_reach_the_desktop_through_our_daemon() {
    let fake = fake_claude::find().expect("required integration test fixture");
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("workspace");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.to_string_lossy().into_owned();
    std::fs::write(
        home.path().join("config.json"),
        json!({
            "daemon":{"listen":"0"},
            "agents":{"providers":{"claude":{"command":[fake],"env":{
                "PASEO_FAKE_CLAUDE_SCRIPT":"metrics","PASEO_FAKE_CLAUDE_PARTIAL":"1",
                "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS":"0"
            }}}}
        })
        .to_string(),
    )
    .unwrap();
    let daemon = time::timeout(
        TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().into(),
                listen: "0".into(),
            },
            offline_daemon::integrations(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let bridge = spawn(
        BridgeOptions {
            home: home.path().into(),
            auto_start_daemon: false,
            usage_reports: false,
            daemon_integrations: offline_daemon::integrations(),
            connect_timeout: Duration::from_secs(3),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    wait_for(&bridge, |event| {
        matches!(event, BridgeEvent::Directory { .. }).then_some(())
    });
    let send = |cmd| bridge.commands.send(cmd).unwrap();
    send(BridgeCommand::CreateWorkspace {
        project_id: None,
        path: cwd.clone(),
    });
    let workspace_id = wait_for(&bridge, |event| match event {
        BridgeEvent::WorkspaceCreated { workspace_id } => Some(workspace_id),
        _ => None,
    });
    send(BridgeCommand::CreateAgent(Box::new(NewAgentRequest {
        provider: "claude".to_owned(),
        workspace_id,
        draft_id: "draft:1".into(),
        agent_id: new_request_id(),
        cwd,
        model: Some("claude-opus-5-5".into()),
        mode_id: None,
        thinking_option_id: Some("high".into()),
        options: BTreeMap::new(),
        prompt: String::new(),
        images: vec![],
        attachments: vec![],
    })));
    let agent_id = wait_for(&bridge, |event| match event {
        BridgeEvent::AgentCreated { agent_id, .. } => Some(agent_id),
        _ => None,
    });
    send(BridgeCommand::SelectAgent {
        agent_id: agent_id.clone(),
    });
    send(BridgeCommand::SendPrompt {
        agent_id: agent_id.clone(),
        text: "think and reply".into(),
    });
    let mut rows = Vec::new();
    let mut completion = None;
    wait_for(&bridge, |event| {
        match event {
            BridgeEvent::AgentTimeline { entry, .. } => timeline::apply_live_row(&mut rows, entry),
            BridgeEvent::AgentTimelineHistory { entries, .. } => {
                timeline::merge_history(&mut rows, entries)
            }
            BridgeEvent::AgentTurnMetrics {
                turn_id, metrics, ..
            } => completion = Some((turn_id, metrics)),
            _ => return None,
        }
        let (turn, metrics) = completion.as_ref()?;
        (rows
            .iter()
            .any(|entry| entry.kind == TimelineKind::Reasoning)
            && timeline::stamp_completed_turn_metrics(&mut rows, turn.as_deref(), metrics.clone()))
        .then_some(())
    });
    assert!(
        rows.iter()
            .any(|row| row.kind == TimelineKind::Reasoning && row.body == "short reasoning"),
        "{rows:?}"
    );
    let reply = rows
        .iter()
        .rev()
        .find(|row| row.kind == TimelineKind::Assistant)
        .expect("assistant reply");
    assert!(
        reply
            .turn_metrics
            .iter()
            .any(|metric| metric.label == "Cache"
                && metric.value == "60%"
                && metric.tone == Some(paseo_protocol::AgentMetricTone::Ok))
    );
    assert!(
        reply
            .turn_metrics
            .iter()
            .any(|metric| metric.label == "TTFT" && metric.value == "0.8s")
    );
    // Drive the session renderer: a mapped entry alone does not prove the collapsed
    // row and the statistics trigger made it to the view.
    {
        let mut state = paseo_desktop::State::default();
        let stats_key = format!("turn-footer-{}-stats", rows.last().unwrap().id);
        let selected = state.selected_agent.clone();
        state
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.agents)
            .find(|agent| agent.id == selected)
            .unwrap()
            .timeline = rows;
        let mut runtime = rune::Runtime::new(
            state,
            paseo_desktop::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        runtime.frame(0.0);
        assert!(
            runtime
                .elements()
                .iter()
                .any(|element| element.label.as_deref() == Some("Thinking"))
        );
        assert!(runtime.find(&stats_key).is_some());
    }
    assert!(bridge.shutdown(Duration::from_secs(4)));
    time::timeout(TIMEOUT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
}
