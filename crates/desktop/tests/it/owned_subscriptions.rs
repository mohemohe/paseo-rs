//! The desktop bridge subscribes like the upstream modern client: it never chooses a
//! subscription id (a modern daemon rejects that with "Subscription IDs are assigned by the
//! host"), routes updates by the id the daemon assigned in its response, and owns the session
//! events and the visible agents' timelines, which a modern daemon delivers only through such
//! subscriptions. Everything runs against an in-process daemon under a temporary home; every wait
//! is bounded.

use crate::{fake_claude, offline_daemon};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{
    self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions, ViewedAgents,
};
use paseo_desktop::state::{ConnectionStatus, TimelineEntry, TimelineKind};
use paseo_protocol::{
    AgentCreateFields, AgentCreateRequest, AgentSessionConfig, OptionalNullable,
    SessionInboundMessage, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource,
};
use tempfile::TempDir;
use tokio::time::timeout;

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
}

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }))
    .await
    .expect("test daemon should start")
}

fn spawn_test_bridge(home: &TempDir) -> BridgeHandle {
    bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            home: home.path().to_path_buf(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(2),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            usage_reports: true,
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start")
}

/// Waits for a matching event and fails on any disconnect or rejected directory request seen
/// on the way.
fn wait_for_event(
    events: &Receiver<BridgeEvent>,
    predicate: impl Fn(&BridgeEvent) -> bool,
) -> BridgeEvent {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bridge event"
        );
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) if predicate(&event) => return event,
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("the bridge must stay connected, but disconnected: {reason}")
            }
            Ok(BridgeEvent::Error { title, message })
                if title.contains("list unavailable") || title.contains("rejected") =>
            {
                panic!("the daemon rejected a directory subscription: {title}: {message}")
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected before the expected event")
            }
        }
    }
}

fn workspace_create_request(request_id: String, path: &std::path::Path) -> SessionInboundMessage {
    SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
        workspace_id: None,
        agent: None,
        subscribe: None,
        request_id,
        idempotency_key: None,
        title: None,
        metadata: None,
        first_agent_context: None,
        internal: None,
        background: None,
        caller_agent_id: None,
        source: WorkspaceCreateSource::Directory {
            path: path.to_string_lossy().into_owned(),
            project_id: None,
        },
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_receives_directory_updates_under_host_assigned_subscription_ids() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let workspace_dir = tempfile::tempdir().expect("temporary workspace directory");
    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();

    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(2),
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "owned-subscriptions-test",
            "0",
            "owned-subscriptions-test-client-id",
        ),
    ))
    .await
    .expect("test client should connect");
    assert!(
        client.owned_subscriptions(),
        "the daemon must negotiate host-owned subscriptions with the Rust client"
    );
    assert_eq!(
        client.subscribe_request().subscription_id,
        None,
        "a modern client must not choose subscription ids"
    );

    let bridge = spawn_test_bridge(&home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    // The bootstrap directory arrives only after both subscriptions were accepted.
    wait_for_event(
        &bridge.events,
        |event| matches!(event, BridgeEvent::Directory { workspaces } if workspaces.is_empty()),
    );

    let request_id = new_request_id();
    let response = bounded(client.request(
        workspace_create_request(request_id.clone(), workspace_dir.path()),
        &request_id,
    ))
    .await
    .expect("workspace create should be answered");
    let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
        panic!("unexpected workspace create response: {response:?}");
    };
    let workspace_id = payload
        .workspace
        .as_option()
        .map(|workspace| workspace.id.clone())
        .expect("created workspace descriptor");

    // The update reaches the bridge tagged with the subscription id the daemon assigned.
    wait_for_event(&bridge.events, |event| match event {
        BridgeEvent::Directory { workspaces } => workspaces
            .iter()
            .any(|workspace| workspace.id == workspace_id),
        _ => false,
    });

    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge should shut down within its bounded timeout"
    );
    client.close().await;
    bounded(daemon.shutdown())
        .await
        .expect("test daemon should shut down");
}

fn write_fake_claude_config(home: &TempDir, fake_claude: &Path) {
    let config = serde_json::json!({
        "agents": { "providers": { "claude": { "command": [fake_claude.to_string_lossy()] } } },
        "daemon": { "listen": "0" }
    });
    std::fs::write(home.path().join("config.json"), config.to_string())
        .expect("write fake Claude daemon config");
}

fn agent_create_request(
    request_id: String,
    workspace_id: &str,
    cwd: &Path,
    script: &str,
) -> SessionInboundMessage {
    let mut env = BTreeMap::new();
    env.insert("PASEO_FAKE_CLAUDE_SCRIPT".to_owned(), script.to_owned());
    env.insert(
        "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS".to_owned(),
        "0".to_owned(),
    );
    SessionInboundMessage::AgentCreate(Box::new(AgentCreateRequest {
        idempotency_key: None,
        fields: AgentCreateFields {
            config: AgentSessionConfig {
                provider: "claude".to_owned(),
                cwd: cwd.to_string_lossy().into_owned(),
                mode_id: None,
                model: None,
                thinking_option_id: None,
                feature_values: None,
                title: OptionalNullable::Missing,
                provider_options: None,
                tool_policy: None,
                system_prompt: None,
                mcp_servers: None,
            },
            env: Some(env),
            caller_agent_id: None,
            initial_prompt: None,
            client_message_id: None,
            output_schema: None,
            images: None,
            auto_archive: None,
            internal: None,
            background: None,
            detached: false,
            labels: BTreeMap::new(),
            metadata: None,
        },
        workspace_id: Some(workspace_id.to_owned()),
        worktree_name: None,
        git: None,
        worktree: None,
        attachments: None,
        agent_id: None,
        subscribe: None,
        request_id,
    }))
}

async fn create_agent(
    client: &mut DaemonClient,
    workspace_id: &str,
    workspace_path: &Path,
    script: &str,
) -> String {
    let request_id = new_request_id();
    let response = bounded(client.request(
        agent_create_request(request_id.clone(), workspace_id, workspace_path, script),
        &request_id,
    ))
    .await
    .expect("agent create should be answered");
    let SessionOutboundMessage::AgentCreateResponse { payload } = response else {
        panic!("unexpected agent create response: {response:?}");
    };
    payload
        .agent
        .as_option()
        .map(|agent| agent.id.clone())
        .unwrap_or_else(|| panic!("agent create failed: {:?}", payload.error))
}

/// Waits for a matching event; any disconnect or error event fails the test.
fn wait_without_errors(
    events: &Receiver<BridgeEvent>,
    waiting_for: &str,
    predicate: impl Fn(&BridgeEvent) -> bool,
) -> BridgeEvent {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {waiting_for}"
        );
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) if predicate(&event) => return event,
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("the bridge must stay connected, but disconnected: {reason}")
            }
            Ok(BridgeEvent::Error { title, message }) => {
                panic!(
                    "the bridge reported an error while waiting for {waiting_for}: {title}: {message}"
                )
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected before {waiting_for}")
            }
        }
    }
}

/// Whether the bridge shows a timeline row for `agent_id`, live or in history read after the
/// timeline subscription was accepted.
fn shows_timeline_entry(
    event: &BridgeEvent,
    agent_id: &str,
    matches: impl Fn(&TimelineEntry) -> bool,
) -> bool {
    match event {
        BridgeEvent::AgentTimeline {
            agent_id: actual,
            entry,
        } => actual == agent_id && matches(entry),
        BridgeEvent::AgentTimelineHistory {
            agent_id: actual,
            entries,
            ..
        } => actual == agent_id && entries.iter().any(matches),
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_shows_both_visible_agents_live_timelines_and_focused_permissions() {
    let Ok(fake_claude) = fake_claude::find() else {
        eprintln!(
            "skipping owned live delivery test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    let home = tempfile::tempdir().expect("temporary daemon home");
    write_fake_claude_config(&home, &fake_claude);
    let workspace_path = home.path().join("workspace");
    std::fs::create_dir(&workspace_path).expect("create workspace directory");
    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();

    let bridge = spawn_test_bridge(&home);
    wait_without_errors(&bridge.events, "the bridge to connect", |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    wait_without_errors(&bridge.events, "the bootstrap directory", |event| {
        matches!(event, BridgeEvent::Directory { .. })
    });

    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(2),
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "owned-subscriptions-test",
            "0",
            "owned-subscriptions-test-client-id",
        ),
    ))
    .await
    .expect("test client should connect");
    let request_id = new_request_id();
    let response = bounded(client.request(
        workspace_create_request(request_id.clone(), &workspace_path),
        &request_id,
    ))
    .await
    .expect("workspace create should be answered");
    let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
        panic!("unexpected workspace create response: {response:?}");
    };
    let workspace_id = payload
        .workspace
        .as_option()
        .map(|workspace| workspace.id.clone())
        .expect("created workspace descriptor");
    let agent_id = create_agent(
        &mut client,
        &workspace_id,
        &workspace_path,
        "permission-allow",
    )
    .await;
    wait_without_errors(
        &bridge.events,
        "the agent in the directory",
        |event| match event {
            BridgeEvent::Directory { workspaces } => workspaces
                .iter()
                .flat_map(|workspace| workspace.agents.iter())
                .any(|agent| agent.id == agent_id),
            _ => false,
        },
    );
    bridge
        .commands
        .send(BridgeCommand::SelectAgent {
            agent_id: agent_id.clone(),
        })
        .expect("select the agent");
    wait_without_errors(
        &bridge.events,
        "initial focused history",
        |event| matches!(event, BridgeEvent::AgentTimelineHistory { agent_id: actual, .. } if *actual == agent_id),
    );

    // Expand the existing subscription without changing focus. Send both prompts
    // after the initial reads so a history fetch cannot mask missing live delivery.
    let secondary = create_agent(&mut client, &workspace_id, &workspace_path, "stream").await;
    bridge
        .commands
        .send(BridgeCommand::ViewAgents(ViewedAgents {
            focused: Some(agent_id.clone()),
            visible: [agent_id.clone(), secondary.clone()].into(),
        }))
        .expect("show two panes");
    wait_without_errors(
        &bridge.events,
        "initial secondary history",
        |event| matches!(event, BridgeEvent::AgentTimelineHistory { agent_id: actual, .. } if *actual == secondary),
    );
    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: secondary.clone(),
            text: "visible without focus".into(),
        })
        .expect("send to the secondary agent");
    wait_without_errors(&bridge.events, "secondary live response", |event| {
        matches!(event, BridgeEvent::AgentTimeline { agent_id: actual, entry }
            if *actual == secondary && entry.kind == TimelineKind::Assistant)
    });

    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: agent_id.clone(),
            text: "run the tool".to_owned(),
        })
        .expect("send the prompt");

    let requested = wait_without_errors(
        &bridge.events,
        "the permission request",
        |event| matches!(event, BridgeEvent::AgentPermissionRequested { agent_id: actual, .. } if *actual == agent_id),
    );
    let BridgeEvent::AgentPermissionRequested { request, .. } = requested else {
        unreachable!()
    };
    assert_eq!(request.tool_name, "Bash");
    assert_eq!(request.agent_id, agent_id);
    assert_eq!(request.workspace_id, workspace_id);

    bridge
        .commands
        .send(BridgeCommand::RespondPermission {
            agent_id: agent_id.clone(),
            permission_id: request.id.clone(),
            response: paseo_protocol::AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            },
        })
        .expect("answer the permission request");
    wait_without_errors(&bridge.events, "the permission resolution", |event| {
        matches!(
            event,
            BridgeEvent::AgentPermissionResolved { agent_id: actual, permission_id }
                if *actual == agent_id && *permission_id == request.id
        )
    });
    // The tool call of the turn reaches the visible agents' timelines.
    wait_without_errors(&bridge.events, "the tool call in the timeline", |event| {
        shows_timeline_entry(event, &agent_id, |entry| {
            entry.kind == TimelineKind::Tool && entry.title == "Bash"
        })
    });

    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge should shut down within its bounded timeout"
    );
    client.close().await;
    bounded(daemon.shutdown())
        .await
        .expect("test daemon should shut down");
}
