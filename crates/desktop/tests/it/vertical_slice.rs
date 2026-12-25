//! Vertical-slice integration coverage for the desktop daemon bridge. The test never uses the
//! real `~/.paseo`: the daemon, bridge, client identities, agent working directory, plugin copy,
//! and fake-Claude recordings all live under one temporary home. Every wait is bounded.

use crate::{fake_claude, offline_daemon, test_paths};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{
    ConnectionStatus, PluginActionKind, PluginActionOutcome, PluginInstallation,
    PluginRuntimeSnapshot, PluginStatus, TimelineEntry, TimelineKind,
};
use paseo_desktop::timeline::{self, ToolStatus};
use paseo_plugin_ui::{NeutralNode, NeutralUiTree};
use paseo_protocol::{
    AgentCreateFields, AgentCreateRequest, AgentSessionConfig, AgentSnapshot,
    AgentStatus as ProtocolAgentStatus, AgentStreamEvent, FetchAgentsRequestPayload,
    NonEmptyString, OptionalNullable, PageLimit, PageRequest, PluginDirectoryInstallRequestPayload,
    PluginId, PluginIdRequestPayload, SessionInboundMessage, SessionOutboundMessage,
    SubscribeRequest, WorkspaceCreateRequestPayload, WorkspaceCreateSource,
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
const FAKE_CLAUDE_SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn bridge_options(home: &TempDir) -> BridgeOptions {
    BridgeOptions {
        daemon_launcher: offline_daemon::launcher(),
        home: home.path().to_path_buf(),
        auto_start_daemon: false,
        connect_timeout: Duration::from_secs(2),
        reconnect_initial: Duration::from_millis(50),
        reconnect_max: Duration::from_millis(200),
        daemon_shutdown_timeout: Duration::from_secs(1),
        usage_reports: true,
    }
}

fn spawn_test_bridge(home: &TempDir) -> BridgeHandle {
    bridge::spawn(bridge_options(home), Arc::new(|| {})).expect("bridge thread should start")
}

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
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected before the expected event")
            }
        }
    }
}

fn shutdown_bridge(bridge: &BridgeHandle) {
    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge should shut down within its bounded timeout"
    );
}

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }))
    .await
    .expect("test daemon should start")
}

async fn shutdown_daemon(handle: DaemonHandle) {
    bounded(handle.shutdown())
        .await
        .expect("test daemon should shut down");
}

fn fake_claude_path() -> Option<PathBuf> {
    fake_claude::find().ok()
}

fn write_vertical_slice_config(home: &TempDir, fake_claude: &Path) {
    let config = serde_json::json!({
        "version": 1,
        "pluginsEnabled": true,
        "agents": {
            "providers": {
                "claude": {
                    "command": [fake_claude.to_string_lossy()]
                }
            }
        },
        "daemon": {
            "listen": "0"
        }
    });
    fs::write(home.path().join("config.json"), config.to_string())
        .expect("write vertical-slice daemon config");
}

fn test_identity() -> ClientIdentity {
    ClientIdentity::new(
        paseo_protocol::ClientType::Cli,
        "vertical-slice-test",
        "0",
        "vertical-slice-test-client-id",
    )
}

fn local_plugin_fixture() -> PathBuf {
    let path = test_paths::manifest_dir()
        .join("../../tests/fixtures/upstream/plugin-examples/local-plugin");
    assert!(path.is_dir(), "local-plugin fixture should exist");
    path
}

fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copied plugin directory");
    for entry in fs::read_dir(source).expect("read plugin source directory") {
        let entry = entry.expect("read plugin source entry");
        let target = destination.join(entry.file_name());
        let file_type = entry.file_type().expect("read plugin source file type");
        if file_type.is_dir() {
            copy_directory(&entry.path(), &target);
        } else if file_type.is_file() {
            fs::copy(entry.path(), target).expect("copy plugin source file");
        } else {
            panic!("plugin fixtures must not contain special files");
        }
    }
}

fn copy_local_plugin(destination: &Path) -> String {
    copy_directory(&local_plugin_fixture(), destination);
    destination.to_string_lossy().into_owned()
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

pub(crate) fn agent_create_request(
    request_id: String,
    workspace_id: &str,
    cwd: &Path,
    script: &str,
    record_dir: &Path,
) -> SessionInboundMessage {
    let mut env = BTreeMap::new();
    env.insert("PASEO_FAKE_CLAUDE_SCRIPT".to_owned(), script.to_owned());
    env.insert("PASEO_FAKE_CLAUDE_PARTIAL".to_owned(), "1".to_owned());
    env.insert(
        "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS".to_owned(),
        "0".to_owned(),
    );
    env.insert(
        "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
        record_dir.to_string_lossy().into_owned(),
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

fn outbound_request_id(message: &SessionOutboundMessage) -> Option<&str> {
    match message {
        SessionOutboundMessage::RpcError { payload } => Some(payload.request_id.as_str()),
        SessionOutboundMessage::WorkspaceCreateResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        SessionOutboundMessage::AgentCreateResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        SessionOutboundMessage::FetchAgentsResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        SessionOutboundMessage::FetchAgentResponse { payload } => Some(payload.request_id.as_str()),
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        SessionOutboundMessage::PluginEnableResponse { payload }
        | SessionOutboundMessage::PluginDisableResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        _ => None,
    }
}

async fn rpc_stashing(
    client: &mut DaemonClient,
    request: SessionInboundMessage,
    request_id: &str,
    stash: &mut VecDeque<SessionOutboundMessage>,
) -> SessionOutboundMessage {
    bounded(async {
        client
            .send(request)
            .await
            .expect("daemon request should send");
        loop {
            let incoming = client
                .next_session_message()
                .await
                .expect("daemon response should decode");
            if outbound_request_id(&incoming) == Some(request_id) {
                return incoming;
            }
            stash.push_back(incoming);
        }
    })
    .await
}

async fn create_workspace_stashing(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    path: &Path,
) -> (String, String) {
    let request_id = new_request_id();
    let response = rpc_stashing(
        client,
        workspace_create_request(request_id.clone(), path),
        &request_id,
        stash,
    )
    .await;
    let payload = match response {
        SessionOutboundMessage::WorkspaceCreateResponse { payload } => *payload,
        other => panic!("unexpected workspace create response: {other:?}"),
    };
    assert!(
        payload.error.as_option().is_none(),
        "workspace create should not fail: {:?}",
        payload.error
    );
    let workspace = *payload
        .workspace
        .into_option()
        .expect("created workspace descriptor");
    (workspace.id, workspace.name)
}

async fn subscribe_agent_directory(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
) {
    let request_id = new_request_id();
    let response = rpc_stashing(
        client,
        SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
            request_id: request_id.clone(),
            scope: None,
            include_background: None,
            filter: None,
            order: None,
            sort: None,
            page: Some(PageRequest {
                limit: PageLimit::new(1).expect("positive page limit"),
                cursor: None,
            }),
            subscribe: Some(SubscribeRequest {
                subscription_id: None,
            }),
            sync: None,
        })),
        &request_id,
        stash,
    )
    .await;
    let payload = match response {
        SessionOutboundMessage::FetchAgentsResponse { payload } => payload,
        other => panic!("agent-directory subscription should return a fetch response: {other:?}"),
    };
    assert!(
        payload.subscription_id.as_value().is_some(),
        "agent-directory subscription should be accepted"
    );
}

async fn create_fake_agent_stashing(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    workspace_id: &str,
    cwd: &Path,
    script: &str,
    record_dir: &Path,
) -> AgentSnapshot {
    let request_id = new_request_id();
    let response = rpc_stashing(
        client,
        agent_create_request(request_id.clone(), workspace_id, cwd, script, record_dir),
        &request_id,
        stash,
    )
    .await;
    let payload = match response {
        SessionOutboundMessage::AgentCreateResponse { payload } => *payload,
        other => panic!("unexpected agent create response: {other:?}"),
    };
    assert!(
        payload.error.as_option().is_none(),
        "agent create should not fail: {:?}",
        payload.error
    );
    *payload.agent.into_option().expect("created agent snapshot")
}

/// Subscribes the test client to an agent's timeline, as upstream's clients do: a daemon that
/// gates modern connections delivers `agent_stream` only through such a subscription. A daemon
/// that predates the request rejects it and streams implicitly, which is accepted too.
async fn observe_timeline_stashing(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    agent_id: &str,
) {
    let request_id = new_request_id();
    bounded(async {
        client
            .send(paseo_client::timeline_subscription_request(
                &request_id,
                vec![agent_id.to_owned()],
            ))
            .await
            .expect("timeline subscription should send");
        loop {
            match client.next_session_message().await {
                Ok(SessionOutboundMessage::AgentTimelineSetSubscriptionResponse { payload })
                    if payload.request_id == request_id =>
                {
                    assert!(
                        payload.subscription_id.is_some(),
                        "a modern daemon assigns the timeline subscription id"
                    );
                    return;
                }
                Ok(other) => stash.push_back(other),
                Err(paseo_client::ClientError::Rpc {
                    request_id: rejected,
                    ..
                }) if rejected == request_id => return,
                Err(error) => panic!("timeline subscription failed: {error}"),
            }
        }
    })
    .await;
}

async fn fetch_agent_snapshot_stashing(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    agent_id: &str,
) -> AgentSnapshot {
    let request_id = new_request_id();
    let response = rpc_stashing(
        client,
        SessionInboundMessage::FetchAgent {
            request_id: request_id.clone(),
            agent_id: agent_id.to_owned(),
        },
        &request_id,
        stash,
    )
    .await;
    let payload = match response {
        SessionOutboundMessage::FetchAgentResponse { payload } => *payload,
        other => panic!("unexpected fetch-agent response: {other:?}"),
    };
    assert!(
        payload.error.as_option().is_none(),
        "fetch agent should not fail: {:?}",
        payload.error
    );
    *payload.agent.into_option().expect("fetched agent snapshot")
}

fn stream_event_count(
    stash: &VecDeque<SessionOutboundMessage>,
    agent_id: &str,
    predicate: impl Fn(&AgentStreamEvent) -> bool,
) -> usize {
    stash
        .iter()
        .filter(|message| match message {
            SessionOutboundMessage::AgentStream { payload } => {
                payload.agent_id == agent_id && predicate(&payload.event)
            }
            _ => false,
        })
        .count()
}

async fn wait_for_agent_stream_event(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    agent_id: &str,
    description: &str,
    predicate: impl Fn(&AgentStreamEvent) -> bool,
) {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if stash.iter().any(|message| match message {
            SessionOutboundMessage::AgentStream { payload } => {
                payload.agent_id == agent_id && predicate(&payload.event)
            }
            _ => false,
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for agent stream event: {description}"
        );
        let _ = fetch_agent_snapshot_stashing(client, stash, agent_id).await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_agent_idle(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    agent_id: &str,
) -> AgentSnapshot {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let snapshot = fetch_agent_snapshot_stashing(client, stash, agent_id).await;
        if matches!(snapshot.status, ProtocolAgentStatus::Idle)
            && snapshot.active_turn.as_value().is_none()
        {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for agent {agent_id} to become idle; last status: {:?}",
            snapshot.status
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn wait_for_agent_in_bridge_directory(
    events: &Receiver<BridgeEvent>,
    workspace_id: &str,
    agent_id: &str,
) {
    wait_for_event(events, |event| match event {
        BridgeEvent::Directory { workspaces } => workspaces.iter().any(|workspace| {
            workspace.id == workspace_id
                && workspace.agents.iter().any(|agent| agent.id == agent_id)
        }),
        _ => false,
    });
}

/// Waits until the bridge shows assistant text for an agent, live or in the history it reads
/// once the agent's timeline subscription is accepted (a prompt sent right after selecting the
/// agent can stream before that).
fn wait_for_assistant_timeline_text(events: &Receiver<BridgeEvent>, agent_id: &str, needle: &str) {
    let shows = |entry: &paseo_desktop::state::TimelineEntry| {
        entry.kind == TimelineKind::Assistant && entry.body.contains(needle)
    };
    wait_for_event(events, |event| match event {
        BridgeEvent::AgentTimeline {
            agent_id: actual,
            entry,
        } => actual == agent_id && shows(entry),
        BridgeEvent::AgentTimelineHistory {
            agent_id: actual,
            entries,
            ..
        } => actual == agent_id && entries.iter().any(shows),
        _ => false,
    });
}

async fn install_local_plugin_stashing(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    plugin_path: &str,
) {
    let request_id = new_request_id();
    let response = rpc_stashing(
        client,
        SessionInboundMessage::PluginDirectoryInstall(Box::new(
            PluginDirectoryInstallRequestPayload {
                request_id: request_id.clone(),
                path: NonEmptyString::new(plugin_path.to_owned())
                    .expect("copied plugin path is non-empty"),
                id: None,
            },
        )),
        &request_id,
        stash,
    )
    .await;
    let payload = match response {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => payload,
        other => panic!("expected directory install response, received {other:?}"),
    };
    assert_eq!(payload.request_id, request_id);
    assert_eq!(payload.plugin.id.as_str(), "local-example");
    assert_eq!(payload.plugin.status, paseo_protocol::PluginStatus::Running);
    assert!(payload.plugin.enabled);
}

/// Mirrors `paseo-rs plugin disable|enable local-example` and returns the daemon's resulting
/// `(enabled, status)` for the plugin.
async fn set_local_plugin_enabled_stashing(
    client: &mut DaemonClient,
    stash: &mut VecDeque<SessionOutboundMessage>,
    enable: bool,
) -> (bool, paseo_protocol::PluginStatus) {
    let request_id = new_request_id();
    let payload = PluginIdRequestPayload {
        request_id: request_id.clone(),
        plugin_id: PluginId::new("local-example").expect("valid plugin id"),
    };
    let request = if enable {
        SessionInboundMessage::PluginEnable(Box::new(payload))
    } else {
        SessionInboundMessage::PluginDisable(Box::new(payload))
    };
    let response = rpc_stashing(client, request, &request_id, stash).await;
    let payload = match (enable, response) {
        (true, SessionOutboundMessage::PluginEnableResponse { payload })
        | (false, SessionOutboundMessage::PluginDisableResponse { payload }) => *payload,
        (_, other) => panic!("expected plugin mutation response, received {other:?}"),
    };
    assert_eq!(payload.request_id, request_id);
    assert_eq!(payload.plugin.id.as_str(), "local-example");
    (payload.plugin.enabled, payload.plugin.status)
}

fn wait_for_action_success(events: &Receiver<BridgeEvent>, action: PluginActionKind) {
    let event = wait_for_event(events, |event| match event {
        BridgeEvent::PluginActionFinished {
            plugin_id,
            action: actual,
            outcome,
        } => {
            plugin_id == "local-example"
                && *actual == action
                && matches!(outcome, PluginActionOutcome::Succeeded)
        }
        _ => false,
    });
    let BridgeEvent::PluginActionFinished { outcome, .. } = event else {
        unreachable!()
    };
    assert!(
        matches!(outcome, PluginActionOutcome::Succeeded),
        "plugin action should succeed"
    );
}

fn wait_for_local_plugin_list(
    events: &Receiver<BridgeEvent>,
    predicate: impl Fn(&PluginInstallation) -> bool,
) -> PluginInstallation {
    let event = wait_for_event(events, |event| match event {
        BridgeEvent::PluginList { plugins } => plugins
            .iter()
            .any(|plugin| plugin.id.as_str() == "local-example" && predicate(plugin)),
        _ => false,
    });
    let BridgeEvent::PluginList { plugins } = event else {
        unreachable!()
    };
    plugins
        .into_iter()
        .find(|plugin| plugin.id.as_str() == "local-example")
        .expect("local plugin in bridge list")
}

fn drain_bridge_events(events: &Receiver<BridgeEvent>) {
    while events.try_recv().is_ok() {}
}

fn collect_text(node: &NeutralNode, output: &mut String) {
    match node {
        NeutralNode::Empty => {}
        NeutralNode::Text { text } => {
            output.push_str(text);
            output.push('\n');
        }
        NeutralNode::Element { children, .. } => {
            for child in children {
                collect_text(child, output);
            }
        }
    }
}

fn tree_text(tree: &NeutralUiTree) -> String {
    let mut output = String::new();
    collect_text(&tree.root, &mut output);
    output
}

fn matching_plugin<'a>(
    plugins: &'a [PluginRuntimeSnapshot],
    needle: &str,
    require_cleanup: bool,
) -> Option<&'a PluginRuntimeSnapshot> {
    plugins.iter().find(|plugin| {
        plugin.plugin_id.as_str() == "local-example"
            && (!require_cleanup || plugin.last_shutdown_cleanup_invoked)
            && plugin.panels.iter().any(|panel| {
                panel
                    .tree
                    .as_ref()
                    .is_some_and(|tree| tree_text(tree).contains(needle))
            })
    })
}

fn settle_counter_plugin(
    events: &Receiver<BridgeEvent>,
    mut latest: PluginRuntimeSnapshot,
) -> PluginRuntimeSnapshot {
    let deadline = Instant::now() + TEST_TIMEOUT;
    while Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(500)) {
            Ok(BridgeEvent::PluginPanelsUpdated { plugins }) => {
                if let Some(plugin) = matching_plugin(&plugins, "RPC counter: 0", false) {
                    latest = plugin.clone();
                }
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return latest,
            Err(RecvTimeoutError::Disconnected) => panic!("bridge event channel disconnected"),
        }
    }
    latest
}

fn wait_for_counter_plugin(
    events: &Receiver<BridgeEvent>,
    needle: &str,
    require_cleanup: bool,
) -> PluginRuntimeSnapshot {
    let event = wait_for_event(events, |event| match event {
        BridgeEvent::PluginPanelsUpdated { plugins } => {
            matching_plugin(plugins, needle, require_cleanup).is_some()
        }
        _ => false,
    });
    let BridgeEvent::PluginPanelsUpdated { plugins } = event else {
        unreachable!()
    };
    matching_plugin(&plugins, needle, require_cleanup)
        .cloned()
        .expect("matched plugin panel snapshot")
}

fn counter_tree(plugin: &PluginRuntimeSnapshot) -> &NeutralUiTree {
    plugin
        .panels
        .iter()
        .find_map(|panel| panel.tree.as_ref())
        .expect("counter panel tree")
}

fn find_counter_press(node: &NeutralNode) -> Option<u64> {
    match node {
        NeutralNode::Empty | NeutralNode::Text { .. } => None,
        NeutralNode::Element {
            accessibility_label,
            events,
            children,
            ..
        } => {
            if accessibility_label
                .as_deref()
                .is_some_and(|label| label.starts_with("Increment plugin counter, currently"))
                && let Some(handler_id) = events.get("onPress")
            {
                return Some(*handler_id);
            }
            children.iter().find_map(find_counter_press)
        }
    }
}

fn has_json_file(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    fs::read_dir(path)
        .expect("read state directory")
        .any(|entry| {
            let entry = entry.expect("read state directory entry");
            let path = entry.path();
            if path.is_dir() {
                has_json_file(&path)
            } else {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            }
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vertical_slice_workspace_agent_interrupt_and_plugin_panel() {
    let Some(fake_claude) = fake_claude_path() else {
        eprintln!(
            "skipping vertical-slice test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };

    let home = tempfile::tempdir().expect("temporary vertical-slice daemon home");
    let home_path = home.path().to_path_buf();
    write_vertical_slice_config(&home, &fake_claude);
    let plugin_path = home_path.join("plugin-fixture").join("local-plugin");
    let plugin_path_string = copy_local_plugin(&plugin_path);
    let workspace_path = home_path.join("workspace");
    fs::create_dir(&workspace_path).expect("create workspace directory");
    let stream_record_dir = workspace_path.join("fake-claude-stream-record");
    let interrupt_record_dir = workspace_path.join("fake-claude-interrupt-record");
    fs::create_dir(&stream_record_dir).expect("create stream fake-Claude record directory");
    fs::create_dir(&interrupt_record_dir).expect("create interrupt fake-Claude record directory");

    let daemon = start_test_daemon(&home).await;
    assert!(daemon.local_addr().ip().is_loopback());
    assert_ne!(
        daemon.local_addr().port(),
        0,
        "port 0 must resolve to an ephemeral port"
    );
    let endpoint = daemon.local_addr().to_string();
    let bridge = spawn_test_bridge(&home);
    let connected = wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    let BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint: actual }) =
        connected
    else {
        unreachable!()
    };
    assert_eq!(actual, endpoint);

    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(2),
        &test_identity(),
    ))
    .await
    .expect("vertical-slice client should connect");
    let mut stash = VecDeque::new();
    let (workspace_id, workspace_name) =
        create_workspace_stashing(&mut client, &mut stash, &workspace_path).await;
    wait_for_event(&bridge.events, |event| match event {
        BridgeEvent::Directory { workspaces } => workspaces
            .iter()
            .any(|workspace| workspace.id == workspace_id),
        _ => false,
    });

    subscribe_agent_directory(&mut client, &mut stash).await;
    let stream_agent = create_fake_agent_stashing(
        &mut client,
        &mut stash,
        &workspace_id,
        &workspace_path,
        "stream",
        &stream_record_dir,
    )
    .await;
    observe_timeline_stashing(&mut client, &mut stash, &stream_agent.id).await;
    wait_for_agent_in_bridge_directory(&bridge.events, &workspace_id, &stream_agent.id);

    // The desktop prompts the selected agent, whose timeline it subscribes to.
    bridge
        .commands
        .send(BridgeCommand::SelectAgent {
            agent_id: stream_agent.id.clone(),
        })
        .expect("select the stream agent");
    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: stream_agent.id.clone(),
            text: "first vertical-slice prompt".to_owned(),
        })
        .expect("send first prompt command");
    wait_for_assistant_timeline_text(&bridge.events, &stream_agent.id, "Hello");
    wait_for_assistant_timeline_text(&bridge.events, &stream_agent.id, " world");
    wait_for_agent_stream_event(
        &mut client,
        &mut stash,
        &stream_agent.id,
        "first turn completion",
        |event| matches!(event, AgentStreamEvent::TurnCompleted { .. }),
    )
    .await;
    let stream_idle = wait_for_agent_idle(&mut client, &mut stash, &stream_agent.id).await;
    assert_eq!(
        stream_idle
            .persistence
            .as_option()
            .map(|handle| handle.session_id.as_str()),
        Some(FAKE_CLAUDE_SESSION_ID),
        "the completed fake-Claude turn should publish its persisted session handle"
    );
    assert_eq!(
        stream_event_count(&stash, &stream_agent.id, |event| {
            matches!(event, AgentStreamEvent::TurnCompleted { .. })
        }),
        1,
        "the first prompt should complete exactly one turn"
    );

    let interrupt_agent = create_fake_agent_stashing(
        &mut client,
        &mut stash,
        &workspace_id,
        &workspace_path,
        "interrupt",
        &interrupt_record_dir,
    )
    .await;
    observe_timeline_stashing(&mut client, &mut stash, &interrupt_agent.id).await;
    wait_for_agent_in_bridge_directory(&bridge.events, &workspace_id, &interrupt_agent.id);

    bridge
        .commands
        .send(BridgeCommand::SelectAgent {
            agent_id: interrupt_agent.id.clone(),
        })
        .expect("select the interrupt agent");
    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: interrupt_agent.id.clone(),
            text: "hold this vertical-slice turn".to_owned(),
        })
        .expect("send held prompt command");
    wait_for_agent_stream_event(
        &mut client,
        &mut stash,
        &interrupt_agent.id,
        "held turn start",
        |event| matches!(event, AgentStreamEvent::TurnStarted { .. }),
    )
    .await;
    assert_eq!(
        stream_event_count(&stash, &interrupt_agent.id, |event| {
            matches!(event, AgentStreamEvent::TurnCompleted { .. })
        }),
        0,
        "the interrupt-script prompt must still be active before cancellation"
    );

    bridge
        .commands
        .send(BridgeCommand::InterruptAgent {
            agent_id: interrupt_agent.id.clone(),
        })
        .expect("send interrupt command");
    wait_for_agent_stream_event(
        &mut client,
        &mut stash,
        &interrupt_agent.id,
        "held turn cancellation",
        |event| matches!(event, AgentStreamEvent::TurnCanceled { .. }),
    )
    .await;
    let canceled_snapshot = wait_for_agent_idle(&mut client, &mut stash, &interrupt_agent.id).await;
    let canceled_persistence = canceled_snapshot
        .persistence
        .as_option()
        .expect("interrupted agent should keep a persistence handle")
        .clone();
    assert_eq!(canceled_persistence.provider, "claude");
    assert_eq!(canceled_persistence.session_id, FAKE_CLAUDE_SESSION_ID);
    assert_eq!(
        stream_event_count(&stash, &interrupt_agent.id, |event| {
            matches!(event, AgentStreamEvent::ThreadStarted { .. })
        }),
        1,
        "cancellation must not restart the provider thread"
    );

    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: interrupt_agent.id.clone(),
            text: "continue the interrupted session".to_owned(),
        })
        .expect("send continuation prompt command");
    wait_for_assistant_timeline_text(&bridge.events, &interrupt_agent.id, "Hello");
    wait_for_assistant_timeline_text(&bridge.events, &interrupt_agent.id, " world");
    wait_for_agent_stream_event(
        &mut client,
        &mut stash,
        &interrupt_agent.id,
        "continuation turn completion",
        |event| matches!(event, AgentStreamEvent::TurnCompleted { .. }),
    )
    .await;
    let continued_snapshot =
        wait_for_agent_idle(&mut client, &mut stash, &interrupt_agent.id).await;
    let continued_persistence = continued_snapshot
        .persistence
        .as_option()
        .expect("continued agent should keep a persistence handle");
    assert_eq!(
        continued_persistence.session_id, canceled_persistence.session_id,
        "the post-interrupt prompt should continue the same persisted provider session"
    );
    assert_eq!(
        stream_event_count(&stash, &interrupt_agent.id, |event| {
            matches!(event, AgentStreamEvent::TurnCanceled { .. })
        }),
        1,
        "exactly one turn should have been canceled"
    );
    assert_eq!(
        stream_event_count(&stash, &interrupt_agent.id, |event| {
            matches!(event, AgentStreamEvent::TurnCompleted { .. })
        }),
        1,
        "exactly one post-interrupt turn should have completed"
    );
    assert_eq!(
        stream_event_count(&stash, &interrupt_agent.id, |event| {
            matches!(event, AgentStreamEvent::ThreadStarted { .. })
        }),
        1,
        "the continuation should reuse the live provider thread rather than starting a replacement"
    );

    // Directory install enables and starts the plugin (a bare enable of a running plugin is
    // rejected by the daemon), so the CLI-side enable is exercised as disable -> enable.
    install_local_plugin_stashing(&mut client, &mut stash, &plugin_path_string).await;
    assert_eq!(
        set_local_plugin_enabled_stashing(&mut client, &mut stash, false).await,
        (false, paseo_protocol::PluginStatus::Disabled),
        "client disable should stop the installed plugin"
    );
    assert_eq!(
        set_local_plugin_enabled_stashing(&mut client, &mut stash, true).await,
        (true, paseo_protocol::PluginStatus::Running),
        "client enable should start the plugin again"
    );
    // The bridge only learns about plugins at connect time and after a user plugin action, so a
    // settings-screen reload is the user action that surfaces the CLI-side install. This first
    // reload starts the first client runtime; the cleanup assertions below prove that the later
    // reload, not this one, is the one that shut a runtime down.
    drain_bridge_events(&bridge.events);
    bridge
        .commands
        .send(BridgeCommand::SetPluginApprovals {
            server_id: client.server_info().server_id.as_str().to_owned(),
            allowed: ["local-example".to_owned()].into(),
            bypass: false,
        })
        .expect("approve the counter on this server");
    bridge
        .commands
        .send(BridgeCommand::ReloadPlugin {
            plugin_id: "local-example".to_owned(),
        })
        .expect("request initial plugin refresh");
    wait_for_action_success(&bridge.events, PluginActionKind::Reload);
    let installation = wait_for_local_plugin_list(&bridge.events, |plugin| {
        plugin.enabled && plugin.status == PluginStatus::Running
    });
    assert_eq!(installation.directory.as_str(), plugin_path_string.as_str());
    assert!(
        installation.source.starts_with("directory · "),
        "directory source should be shown: {}",
        installation.source
    );
    assert!(
        Path::new(&installation.directory).starts_with(&home_path),
        "the installed plugin path must remain inside the temporary home: {}",
        installation.directory
    );

    bridge
        .commands
        .send(BridgeCommand::PluginWorkspaceInput {
            theme: Default::default(),
            host_label: "Fixture host".into(),
            open_panels: [("local-example".into(), "counter".into(), "workspace".into())].into(),
            workspace_id: workspace_id.clone(),
            workspace_name: workspace_name.clone(),
        })
        .expect("send plugin workspace input");
    let initial_plugin = settle_counter_plugin(
        &bridge.events,
        wait_for_counter_plugin(&bridge.events, "RPC counter: 0", false),
    );
    assert!(initial_plugin.error.is_none());
    assert!(initial_plugin.diagnostics.is_empty());
    assert!(
        !initial_plugin.last_shutdown_cleanup_invoked,
        "the first client runtime has never been shut down"
    );
    let initial_tree = counter_tree(&initial_plugin);
    assert_eq!(initial_tree.panel_id, "counter");
    let initial_text = tree_text(initial_tree);
    assert!(initial_text.contains("Workspace plugin panel"));
    assert!(initial_text.contains("The RPC has not run yet."));
    assert!(initial_text.contains(&workspace_name));
    let handler_id = find_counter_press(&initial_tree.root)
        .expect("counter panel should expose an Increment press handler");
    bridge
        .commands
        .send(BridgeCommand::DispatchPluginUiEvent {
            payload: None,
            plugin_id: "local-example".to_owned(),
            panel_id: initial_tree.panel_id.clone(),
            revision: initial_tree.revision,
            handler_id,
        })
        .expect("dispatch counter press");
    let incremented_plugin = wait_for_counter_plugin(&bridge.events, "RPC counter: 1", false);
    let incremented_text = tree_text(counter_tree(&incremented_plugin));
    assert!(
        incremented_text.contains("RPC counter: 1"),
        "the pressed counter panel should render the daemon-RPC increment: {incremented_text}"
    );
    assert!(
        incremented_text.contains("plugin subprocess"),
        "the increment should be handled by the plugin subprocess RPC: {incremented_text}"
    );
    assert!(
        !incremented_plugin.last_shutdown_cleanup_invoked,
        "the press must be handled by the same, never-restarted client runtime"
    );

    drain_bridge_events(&bridge.events);
    bridge
        .commands
        .send(BridgeCommand::ReloadPlugin {
            plugin_id: "local-example".to_owned(),
        })
        .expect("request plugin reload");
    wait_for_action_success(&bridge.events, PluginActionKind::Reload);
    let reloaded_plugin = wait_for_counter_plugin(&bridge.events, "RPC counter: 0", true);
    assert!(
        reloaded_plugin.last_shutdown_cleanup_invoked,
        "plugin reload should observe the previous runtime's cleanup hook"
    );
    assert!(reloaded_plugin.error.is_none());
    assert!(
        tree_text(counter_tree(&reloaded_plugin)).contains("The RPC has not run yet."),
        "the reloaded runtime should restart its counter state"
    );

    bounded(client.close()).await;
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;

    assert!(
        home_path.join("config.json").is_file(),
        "daemon config should be written only in the temporary home"
    );
    assert!(
        home_path.join("desktop-client-id").is_file(),
        "the bridge client identity should be stored in the temporary home"
    );
    assert!(
        home_path.join("vertical-slice-test-client-id").is_file(),
        "the separate client identity should be stored in the temporary home"
    );
    assert!(
        home_path
            .join("projects")
            .join("workspaces.v2.json")
            .is_file(),
        "workspace state should be persisted in the temporary home"
    );
    assert!(
        has_json_file(&home_path.join("agents")),
        "at least one agent record should be persisted under the temporary agents directory"
    );
    assert!(
        home_path.join("paseo.db").is_file(),
        "the daemon database should be created in the temporary home"
    );
    let final_config_text = fs::read_to_string(home_path.join("config.json"))
        .expect("final daemon config should be readable");
    let final_config: serde_json::Value =
        serde_json::from_str(&final_config_text).expect("final daemon config should be valid JSON");
    assert_eq!(
        final_config
            .get("pluginsEnabled")
            .and_then(serde_json::Value::as_bool),
        Some(true),
        "plugin support should remain enabled in the temporary daemon config"
    );
    let configured_plugin_path = final_config
        .get("plugins")
        .and_then(|plugins| plugins.get("local-example"))
        .and_then(|plugin| plugin.get("path"))
        .and_then(serde_json::Value::as_str)
        .expect("local plugin should remain configured");
    assert_eq!(configured_plugin_path, plugin_path_string.as_str());
    assert!(
        Path::new(configured_plugin_path).is_dir(),
        "the configured plugin copy should remain inside the temporary home"
    );
    assert!(
        Path::new(configured_plugin_path).starts_with(&home_path),
        "the configured plugin path must remain inside the temporary home"
    );

    let recorded_cwd = fs::read_to_string(interrupt_record_dir.join("cwd.txt"))
        .expect("fake Claude should record its working directory");
    let recorded_cwd_path = Path::new(recorded_cwd.trim())
        .canonicalize()
        .expect("recorded fake-Claude cwd should canonicalize");
    let workspace_canonical = workspace_path
        .canonicalize()
        .expect("workspace path should canonicalize");
    assert_eq!(
        recorded_cwd_path, workspace_canonical,
        "the fake provider process should run inside the temporary workspace"
    );
    let stdin_recording = fs::read_to_string(interrupt_record_dir.join("stdin.jsonl"))
        .expect("interrupt-script fake Claude should record stdin");
    let user_frame_count = stdin_recording
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|frame| frame.get("type").and_then(serde_json::Value::as_str) == Some("user"))
        .count();
    assert_eq!(
        user_frame_count, 2,
        "the interrupted and continuation prompts should both use the same provider process"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_agent_restarts_with_saved_session() {
    let Some(fake_claude) = fake_claude_path() else {
        eprintln!(
            "skipping interrupt-exit test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    let home = tempfile::tempdir().expect("temporary interrupt-exit daemon home");
    write_vertical_slice_config(&home, &fake_claude);
    let workspace_path = home.path().join("workspace");
    fs::create_dir(&workspace_path).expect("create workspace directory");
    let record_dir = workspace_path.join("interrupt-record");
    fs::create_dir(&record_dir).expect("create interrupt fake-Claude record directory");

    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();
    let bridge = spawn_test_bridge(&home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(2),
        &test_identity(),
    ))
    .await
    .expect("interrupt-exit client should connect");
    let mut stash = VecDeque::new();
    let (workspace_id, _) =
        create_workspace_stashing(&mut client, &mut stash, &workspace_path).await;
    subscribe_agent_directory(&mut client, &mut stash).await;
    let agent = create_fake_agent_stashing(
        &mut client,
        &mut stash,
        &workspace_id,
        &workspace_path,
        "interrupt-exit",
        &record_dir,
    )
    .await;
    observe_timeline_stashing(&mut client, &mut stash, &agent.id).await;
    wait_for_agent_in_bridge_directory(&bridge.events, &workspace_id, &agent.id);

    bridge
        .commands
        .send(BridgeCommand::SelectAgent {
            agent_id: agent.id.clone(),
        })
        .expect("select the interrupt agent");
    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: agent.id.clone(),
            text: "hold this vertical-slice turn".to_owned(),
        })
        .expect("send held prompt command");
    wait_for_agent_stream_event(
        &mut client,
        &mut stash,
        &agent.id,
        "held turn start",
        |event| matches!(event, AgentStreamEvent::TurnStarted { .. }),
    )
    .await;
    stash.clear(); // Only count idle notifications after the held turn started.
    bridge
        .commands
        .send(BridgeCommand::InterruptAgent {
            agent_id: agent.id.clone(),
        })
        .expect("send interrupt command");
    wait_for_agent_stream_event(
        &mut client,
        &mut stash,
        &agent.id,
        "held turn cancellation",
        |event| matches!(event, AgentStreamEvent::TurnCanceled { .. }),
    )
    .await;
    // The terminal result publishes Idle, then EOF immediately publishes Closed.
    // Read the transient idle event from the subscription and wait for teardown
    // before sending, so the second prompt targets a new process.
    let deadline = Instant::now() + TEST_TIMEOUT;
    let canceled_snapshot = loop {
        let snapshot = fetch_agent_snapshot_stashing(&mut client, &mut stash, &agent.id).await;
        if matches!(snapshot.status, ProtocolAgentStatus::Closed) {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "expected closed, got {:?}",
            snapshot.status
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(
        stash.iter().any(|message| match message {
            SessionOutboundMessage::AgentUpdate { payload } => matches!(
                payload.as_ref(),
                paseo_protocol::AgentUpdatePayload::Upsert { agent: snapshot, .. }
                    if snapshot.id == agent.id
                        && matches!(snapshot.status, ProtocolAgentStatus::Idle)
                        && snapshot.active_turn.as_value().is_none()
            ),
            _ => false,
        }),
        "expected idle after cancellation"
    );
    let canceled_persistence = canceled_snapshot
        .persistence
        .as_option()
        .expect("interrupted agent should keep a persistence handle")
        .clone();
    assert_eq!(canceled_persistence.provider, "claude");
    assert_eq!(canceled_persistence.session_id, FAKE_CLAUDE_SESSION_ID);

    let recorded_argv = || {
        serde_json::from_slice::<Vec<String>>(
            &fs::read(record_dir.join("argv.json")).expect("recorded Claude argv"),
        )
        .expect("valid Claude argv")
    };
    fn resume_id(argv: &[String]) -> Option<&str> {
        argv.iter().enumerate().find_map(|(index, arg)| {
            if arg == "--resume" {
                argv.get(index + 1).map(String::as_str)
            } else {
                arg.strip_prefix("--resume=")
            }
        })
    }
    assert_eq!(resume_id(&recorded_argv()), None);

    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: agent.id.clone(),
            text: "continue the interrupted session".to_owned(),
        })
        .expect("send continuation prompt command");
    wait_for_assistant_timeline_text(&bridge.events, &agent.id, "Hello");
    wait_for_agent_stream_event(
        &mut client,
        &mut stash,
        &agent.id,
        "continuation turn completion",
        |event| matches!(event, AgentStreamEvent::TurnCompleted { .. }),
    )
    .await;
    let continued_snapshot = wait_for_agent_idle(&mut client, &mut stash, &agent.id).await;
    let continued_persistence = continued_snapshot
        .persistence
        .as_option()
        .expect("continued agent should keep a persistence handle");
    assert_eq!(
        continued_persistence.session_id, canceled_persistence.session_id,
        "the post-interrupt prompt should continue the same persisted provider session"
    );

    bounded(client.close()).await;
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;

    let argv = recorded_argv();
    assert_eq!(
        resume_id(&argv),
        Some(canceled_persistence.session_id.as_str()),
        "expected resume with the interrupted session: {argv:?}"
    );
    assert!(argv.iter().any(|arg| arg == "--include-partial-messages"));
    assert!(
        !record_dir.join("stdin-2.jsonl").exists(),
        "unexpected third launch"
    );
    for (file, prompt) in [
        ("stdin-1.jsonl", "hold this vertical-slice turn"),
        ("stdin.jsonl", "continue the interrupted session"),
    ] {
        let recording = fs::read_to_string(record_dir.join(file)).expect("recorded Claude stdin");
        let users: Vec<_> = recording
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid frame"))
            .filter(|frame| frame["type"] == "user")
            .collect();
        assert_eq!(users.len(), 1, "{file}: {users:?}");
        assert!(
            users[0]["message"]["content"].to_string().contains(prompt),
            "{file}: {users:?}"
        );
    }
}

/// A real tool call's running updates and its completion reach the desktop as separate live rows.
/// Every update carries the turn the call started in, so folded as upstream's reducer folds them
/// (by call id and turn), they show as one completed tool row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_streamed_tool_call_and_its_result_fold_into_one_completed_row() {
    let Some(fake_claude) = fake_claude_path() else {
        eprintln!(
            "skipping tool-fold test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    let home = tempfile::tempdir().expect("temporary tool-fold daemon home");
    write_vertical_slice_config(&home, &fake_claude);
    let workspace_path = home.path().join("workspace");
    fs::create_dir(&workspace_path).expect("create workspace directory");
    let record_dir = workspace_path.join("fake-claude-tool-record");
    fs::create_dir(&record_dir).expect("create tool fake-Claude record directory");

    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();
    let bridge = spawn_test_bridge(&home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(2),
        &test_identity(),
    ))
    .await
    .expect("tool-fold client should connect");
    let mut stash = VecDeque::new();
    let (workspace_id, _) =
        create_workspace_stashing(&mut client, &mut stash, &workspace_path).await;
    subscribe_agent_directory(&mut client, &mut stash).await;
    let agent = create_fake_agent_stashing(
        &mut client,
        &mut stash,
        &workspace_id,
        &workspace_path,
        "stream-tool",
        &record_dir,
    )
    .await;
    wait_for_agent_in_bridge_directory(&bridge.events, &workspace_id, &agent.id);

    bridge
        .commands
        .send(BridgeCommand::SelectAgent {
            agent_id: agent.id.clone(),
        })
        .expect("select the tool agent");
    bridge
        .commands
        .send(BridgeCommand::SendPrompt {
            agent_id: agent.id.clone(),
            text: "run a tool".to_owned(),
        })
        .expect("send the tool prompt");

    // Fold every row the desktop is sent for the agent, as the UI does, until the call settles.
    let mut rows = Vec::new();
    let mut live_tool_rows = 0;
    let deadline = Instant::now() + TEST_TIMEOUT;
    let settled = |rows: &[TimelineEntry]| {
        rows.iter().any(|row| {
            row.tool
                .as_ref()
                .is_some_and(|tool| tool.status == ToolStatus::Completed)
        })
    };
    while !settled(&rows) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the tool call to complete: {rows:?}"
        );
        match bridge.events.recv_timeout(Duration::from_millis(100)) {
            Ok(BridgeEvent::AgentTimeline { agent_id, entry }) if agent_id == agent.id => {
                if entry.kind == TimelineKind::Tool {
                    live_tool_rows += 1;
                }
                timeline::apply_live_row(&mut rows, entry);
            }
            Ok(BridgeEvent::AgentTimelineHistory {
                agent_id, entries, ..
            }) if agent_id == agent.id => {
                timeline::merge_history(&mut rows, entries);
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected before the tool call completed")
            }
        }
    }
    assert!(
        live_tool_rows >= 2,
        "the call's start and completion arrive as separate live rows: {rows:?}"
    );
    let tools: Vec<&TimelineEntry> = rows
        .iter()
        .filter(|row| row.kind == TimelineKind::Tool)
        .collect();
    assert_eq!(tools.len(), 1, "one row per tool call: {rows:?}");
    assert!(!tools[0].streaming, "the completed call no longer runs");
    assert_eq!(tools[0].body, "Tool call completed");

    bounded(client.close()).await;
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}
