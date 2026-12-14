//! Opt-in interop check of the desktop bridge against a real upstream (TypeScript) Paseo daemon.
//!
//! The test is skipped unless `PASEO_RS_UPSTREAM_PASEO_HOME` names the state home of a running,
//! disposable upstream daemon. The bridge finds the daemon through that home's `paseo.pid`, like
//! the desktop app does with `~/.paseo`, and never starts a daemon itself. The test creates one
//! workspace on that daemon, so it refuses to run against the default `~/.paseo`. Every wait is
//! bounded. See `docs/development.md` for how to start a disposable upstream daemon.
//!
//! When that home's `config.json` replaces the Claude provider command with this workspace's
//! `paseo-agent-fake-claude` (spec: `agents.providers.claude.command`), the test also creates
//! fake-Claude agents and checks that the bridge shows the selected agent's live timeline and a
//! permission request, which a modern daemon delivers only through the bridge's owned timeline and
//! session-event subscriptions. Without that config the agent part is skipped, so the real Claude
//! CLI is never started.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{ConnectionStatus, TimelineEntry, TimelineKind};
use paseo_protocol::{
    AgentCreateFields, AgentCreateRequest, AgentSessionConfig, OptionalNullable,
    SessionEventSubscription, SessionInboundMessage, SessionOutboundMessage,
    WorkspaceCreateRequestPayload, WorkspaceCreateSource,
};
use tokio::time::timeout;

#[path = "support/offline_daemon.rs"]
mod offline_daemon;

const UPSTREAM_HOME_ENV: &str = "PASEO_RS_UPSTREAM_PASEO_HOME";
const TEST_TIMEOUT: Duration = Duration::from_secs(20);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

/// Returns the upstream daemon home, or `None` when the opt-in variable is unset.
fn upstream_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os(UPSTREAM_HOME_ENV)?);
    let home = home
        .canonicalize()
        .unwrap_or_else(|error| panic!("{UPSTREAM_HOME_ENV}={} : {error}", home.display()));
    if let Some(user_home) = std::env::var_os("HOME") {
        let default_home = Path::new(&user_home).join(".paseo");
        if default_home.canonicalize().ok().as_deref() == Some(home.as_path()) {
            panic!(
                "{UPSTREAM_HOME_ENV} must name a disposable daemon home, not {}",
                default_home.display()
            );
        }
    }
    Some(home)
}

fn spawn_bridge(home: &Path) -> BridgeHandle {
    bridge::spawn(
        BridgeOptions {
            daemon_integrations: offline_daemon::integrations(),
            home: home.to_path_buf(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(5),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            // The upstream daemon was not started by the bridge, so its usage source would read
            // the user's real Claude login (the Keychain item is per user, not per HOME) and
            // reach Anthropic's usage endpoint: never ask it for usage reports.
            usage_reports: false,
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start")
}

/// Returns the next bridge event before `deadline`. Any disconnect or error event fails the
/// test: against a healthy upstream daemon the bridge must neither drop the connection nor have
/// a request rejected.
fn next_event(events: &Receiver<BridgeEvent>, deadline: Instant, waiting_for: &str) -> BridgeEvent {
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {waiting_for}"
        );
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("the bridge disconnected from the upstream daemon: {reason}")
            }
            Ok(BridgeEvent::Error { title, message }) => {
                panic!(
                    "the bridge reported an error against the upstream daemon: {title}: {message}"
                )
            }
            Ok(event) => return event,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected while waiting for {waiting_for}")
            }
        }
    }
}

fn workspace_create_request(request_id: String, path: &Path) -> SessionInboundMessage {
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

/// Whether the daemon home's config replaces the Claude command with the fake Claude binary.
fn uses_fake_claude(home: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(home.join("config.json")) else {
        return false;
    };
    let Ok(config) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    config["agents"]["providers"]["claude"]["command"][0]
        .as_str()
        .is_some_and(|command| {
            Path::new(command)
                .file_stem()
                .is_some_and(|stem| stem == "paseo-agent-fake-claude")
        })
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
    // The fake's own "Hello world", whatever reply the daemon's provider env sets for the
    // desktop's live check.
    env.insert("PASEO_FAKE_CLAUDE_REPLY".to_owned(), String::new());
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
    cwd: &Path,
    script: &str,
) -> String {
    let request_id = new_request_id();
    let response = bounded(client.request(
        agent_create_request(request_id.clone(), workspace_id, cwd, script),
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

/// Waits until `predicate` matches; any disconnect or error fails the test.
fn wait_for(
    events: &Receiver<BridgeEvent>,
    waiting_for: &str,
    predicate: impl Fn(&BridgeEvent) -> bool,
) -> BridgeEvent {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let event = next_event(events, deadline, waiting_for);
        if predicate(&event) {
            return event;
        }
    }
}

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
        } => actual == agent_id && entries.iter().any(matches),
        _ => false,
    }
}

fn select_and_prompt(bridge: &BridgeHandle, agent_id: &str, text: &str) {
    bridge
        .commands
        .send(BridgeCommand::SelectAgent {
            agent_id: agent_id.to_owned(),
        })
        .expect("select the agent");
    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: agent_id.to_owned(),
            text: text.to_owned(),
        })
        .expect("send the prompt");
}

/// The selected fake-Claude agent's live turn and a permission request reach the bridge.
async fn check_fake_claude_agents(
    bridge: &BridgeHandle,
    client: &mut DaemonClient,
    workspace_id: &str,
    cwd: &Path,
) {
    let stream_agent = create_agent(client, workspace_id, cwd, "stream").await;
    wait_for(
        &bridge.events,
        "the stream agent in the directory",
        |event| directory_has_agent(event, &stream_agent),
    );
    select_and_prompt(bridge, &stream_agent, "say hello");
    wait_for(
        &bridge.events,
        "the stream agent's assistant text",
        |event| {
            shows_timeline_entry(event, &stream_agent, |entry| {
                entry.kind == TimelineKind::Assistant && entry.body.contains("Hello")
            })
        },
    );

    let permission_agent = create_agent(client, workspace_id, cwd, "permission-allow").await;
    wait_for(
        &bridge.events,
        "the permission agent in the directory",
        |event| directory_has_agent(event, &permission_agent),
    );
    select_and_prompt(bridge, &permission_agent, "run the tool");
    let requested = wait_for(&bridge.events, "the permission request", |event| {
        matches!(
            event,
            BridgeEvent::AgentPermissionRequested { agent_id, .. } if *agent_id == permission_agent
        )
    });
    let BridgeEvent::AgentPermissionRequested { request, .. } = requested else {
        unreachable!()
    };
    bridge
        .commands
        .send(BridgeCommand::RespondPermission {
            agent_id: permission_agent.clone(),
            permission_id: request.id.clone(),
            approved: true,
        })
        .expect("answer the permission request");
    wait_for(&bridge.events, "the permission resolution", |event| {
        matches!(
            event,
            BridgeEvent::AgentPermissionResolved { agent_id, permission_id }
                if *agent_id == permission_agent && *permission_id == request.id
        )
    });
}

/// The daemon accepts the owned timeline and session-event subscriptions the bridge and the CLI
/// send, assigns each a distinct id, and echoes their release. A timeline subscription may name
/// an agent that does not exist (yet).
async fn check_owned_subscriptions(client: &mut DaemonClient) {
    // `new_request_id` mints a fresh UUID, which no agent on the daemon has.
    let unknown_agent = new_request_id();
    let timeline = bounded(client.observe_timeline(vec![unknown_agent]))
        .await
        .expect("timeline subscription should be accepted")
        .expect("a modern daemon takes timeline subscriptions");
    let events = bounded(client.observe_events(
        &[
            SessionEventSubscription::AgentPermissionRequest,
            SessionEventSubscription::AgentPermissionResolved,
            SessionEventSubscription::AgentAttentionRequired,
        ],
        Some(true),
    ))
    .await
    .expect("session events subscription should be accepted")
    .expect("a modern daemon takes session event subscriptions");
    let timeline_id = timeline
        .subscription_id
        .expect("the timeline subscription response should carry the host id");
    let events_id = events
        .subscription_id
        .expect("the events subscription response should carry the host id");
    assert_ne!(timeline_id, events_id, "each subscription gets its own id");
    for id in [timeline_id, events_id] {
        bounded(client.release_subscription(&id))
            .await
            .expect("the daemon should echo the release");
    }
    assert_eq!(
        client.unrecognized_frames(),
        0,
        "the test client should decode every frame the daemon sent"
    );
}

fn directory_has_agent(event: &BridgeEvent, agent_id: &str) -> bool {
    match event {
        BridgeEvent::Directory { workspaces } => workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .any(|agent| agent.id == agent_id),
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_stays_connected_to_an_upstream_daemon() {
    let Some(home) = upstream_home() else {
        eprintln!("skipping upstream interop check: {UPSTREAM_HOME_ENV} is not set");
        return;
    };
    let workspace_dir = tempfile::tempdir().expect("temporary workspace directory");
    let bridge = spawn_bridge(&home);

    // Connected, then the bootstrap directory (both directory subscriptions accepted) and the
    // installed-plugin list, in whatever order the two connections deliver them.
    let deadline = Instant::now() + TEST_TIMEOUT;
    let endpoint = loop {
        if let BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }) =
            next_event(&bridge.events, deadline, "the bridge to connect")
        {
            break endpoint;
        }
    };
    let (mut saw_directory, mut saw_plugins) = (false, false);
    while !(saw_directory && saw_plugins) {
        match next_event(
            &bridge.events,
            deadline,
            "the bootstrap directory and plugin list",
        ) {
            BridgeEvent::Directory { .. } => saw_directory = true,
            BridgeEvent::PluginList { .. } => saw_plugins = true,
            _ => {}
        }
    }

    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        &home,
        Duration::from_secs(5),
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "upstream-interop-test",
            "0",
            "upstream-interop-test-client-id",
        ),
    ))
    .await
    .expect("test client should connect to the upstream daemon");
    assert!(
        client.owned_subscriptions(),
        "the upstream daemon should negotiate host-owned subscriptions"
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
        .unwrap_or_else(|| panic!("workspace create failed: {payload:?}"));

    // The workspace_update reaches the bridge under the subscription id the daemon assigned.
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if let BridgeEvent::Directory { workspaces } =
            next_event(&bridge.events, deadline, "the created workspace")
            && workspaces
                .iter()
                .any(|workspace| workspace.id == workspace_id)
        {
            break;
        }
    }

    check_owned_subscriptions(&mut client).await;

    if uses_fake_claude(&home) {
        check_fake_claude_agents(&bridge, &mut client, &workspace_id, workspace_dir.path()).await;
    } else {
        eprintln!(
            "skipping the fake-Claude agent checks: {}/config.json does not use paseo-agent-fake-claude",
            home.display()
        );
    }

    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge should shut down within its bounded timeout"
    );
    client.close().await;
}
