//! Integration tests for the desktop daemon bridge. These tests never use the real
//! `~/.paseo`; every daemon home is a temporary directory and every timeout is bounded.

use crate::{fake_claude, offline_daemon};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{ConnectionStatus, GitAction, GitRequest};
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

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn bridge_options(home: &TempDir, auto_start_daemon: bool) -> BridgeOptions {
    BridgeOptions {
        daemon_launcher: offline_daemon::launcher(),
        home: home.path().to_path_buf(),
        auto_start_daemon,
        connect_timeout: Duration::from_secs(2),
        reconnect_initial: Duration::from_millis(50),
        reconnect_max: Duration::from_millis(200),
        daemon_shutdown_timeout: Duration::from_secs(1),
        usage_reports: true,
    }
}

fn spawn_test_bridge(home: &TempDir, auto_start_daemon: bool) -> BridgeHandle {
    bridge::spawn(bridge_options(home, auto_start_daemon), Arc::new(|| {}))
        .expect("bridge thread should start")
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
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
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

fn write_zero_port_config(home: &TempDir) {
    std::fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"listen":"0"}}"#,
    )
    .expect("write test daemon listen config");
}

fn fake_claude_path() -> Option<PathBuf> {
    fake_claude::find().ok()
}

fn write_fake_claude_config(home: &TempDir, fake_claude: &Path) {
    let config = serde_json::json!({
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
    std::fs::write(home.path().join("config.json"), config.to_string())
        .expect("write fake Claude daemon config");
}

fn test_identity() -> ClientIdentity {
    ClientIdentity::new(
        paseo_protocol::ClientType::Browser,
        "bridge-test",
        "0",
        "bridge-test-client-id",
    )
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

fn agent_create_request(
    request_id: String,
    workspace_id: &str,
    cwd: &Path,
) -> SessionInboundMessage {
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
            env: None,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_connects_and_emits_workspace_directory() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();
    let bridge = spawn_test_bridge(&home, false);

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

    let directory = wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::Directory { .. })
    });
    let BridgeEvent::Directory { workspaces } = directory else {
        unreachable!()
    };
    assert!(workspaces.is_empty());

    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_runs_sidebar_requests_against_the_daemon() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let daemon = start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home, false);
    // The directory and the usage read on connect arrive in either order. Without a Claude
    // login, usage answers without reports or fails.
    let (mut directory, mut usage) = (false, false);
    while !(directory && usage) {
        match wait_for_event(&bridge.events, |event| {
            matches!(
                event,
                BridgeEvent::Directory { .. }
                    | BridgeEvent::UsageReports { .. }
                    | BridgeEvent::UsageFailed { .. }
            )
        }) {
            BridgeEvent::Directory { .. } => directory = true,
            _ => usage = true,
        }
    }

    let workspace_path = home.path().join("sidebar-workspace");
    std::fs::create_dir(&workspace_path).expect("create workspace directory");
    bridge
        .commands
        .send(BridgeCommand::CreateWorkspace {
            project_id: None,
            path: workspace_path.to_string_lossy().into_owned(),
        })
        .expect("bridge accepts commands");
    let BridgeEvent::WorkspaceCreated { workspace_id } = wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::WorkspaceCreated { .. } | BridgeEvent::WorkspaceCreateFailed { .. }
        )
    }) else {
        panic!("the workspace was not created")
    };
    // The bridge lists a created workspace before it reports the creation.

    bridge
        .commands
        .send(BridgeCommand::SetWorkspacePinned {
            workspace_id: workspace_id.clone(),
            pinned: true,
        })
        .expect("bridge accepts commands");
    // The answer and the directory update carrying `pinnedAt` arrive in either order.
    let (mut answered, mut listed) = (false, false);
    while !(answered && listed) {
        match wait_for_event(&bridge.events, |event| match event {
            BridgeEvent::WorkspacePinFinished { .. } => true,
            BridgeEvent::Directory { workspaces } => workspaces
                .iter()
                .any(|workspace| workspace.id == workspace_id && workspace.pinned_at.is_some()),
            _ => false,
        }) {
            BridgeEvent::WorkspacePinFinished {
                workspace_id: id,
                error,
            } => {
                assert_eq!(id, workspace_id);
                assert_eq!(error, None);
                answered = true;
            }
            _ => listed = true,
        }
    }

    bridge
        .commands
        .send(BridgeCommand::FetchHistory)
        .expect("bridge accepts commands");
    wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::History { .. })
    });

    bridge
        .commands
        .send(BridgeCommand::GitAction {
            workspace_id: workspace_id.clone(),
            cwd: workspace_path.to_string_lossy().into_owned(),
            request: GitRequest::Push,
        })
        .expect("bridge accepts commands");
    let finished = wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::GitActionFinished { .. })
    });
    assert!(
        matches!(
            &finished,
            BridgeEvent::GitActionFinished {
                action: GitAction::Push,
                error: Some(_),
                ..
            }
        ),
        "a push outside a git checkout fails: {finished:?}"
    );

    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_auto_starts_daemon_when_home_has_none() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    write_zero_port_config(&home);
    let bridge = spawn_test_bridge(&home, true);

    let connected = wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    let BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }) = connected else {
        unreachable!()
    };
    assert!(
        endpoint.parse::<std::net::SocketAddr>().is_ok(),
        "auto-started endpoint should be a loopback socket address: {endpoint}"
    );
    wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::Directory { .. })
    });

    shutdown_bridge(&bridge);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_reports_distinct_error_when_daemon_is_missing() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let bridge = spawn_test_bridge(&home, false);

    let disconnected = wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { .. })
        )
    });
    let BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }) = disconnected
    else {
        unreachable!()
    };
    assert!(
        reason.starts_with("デーモンに接続できません:"),
        "missing daemon should be distinct from startup failure: {reason}"
    );
    assert!(
        reason.contains("daemon is not running"),
        "missing daemon reason should explain the cause: {reason}"
    );

    shutdown_bridge(&bridge);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_emits_updates_for_workspace_and_agent_created_by_another_client() {
    let Some(fake_claude) = fake_claude_path() else {
        eprintln!(
            "skipping bridge update test: paseo-agent-fake-claude is not present next to the test target directory"
        );
        return;
    };
    let home = tempfile::tempdir().expect("temporary daemon home");
    write_fake_claude_config(&home, &fake_claude);
    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();
    let bridge = spawn_test_bridge(&home, false);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::Directory { .. })
    });

    let mut client = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(2),
        &test_identity(),
    ))
    .await
    .expect("test client should connect");
    let workspace_path = home.path().join("workspace");
    std::fs::create_dir(&workspace_path).expect("create workspace directory");

    let workspace_request_id = new_request_id();
    let workspace_response = bounded(client.request(
        workspace_create_request(workspace_request_id.clone(), &workspace_path),
        &workspace_request_id,
    ))
    .await
    .expect("workspace create request should complete");
    let payload = match workspace_response {
        SessionOutboundMessage::WorkspaceCreateResponse { payload } => *payload,
        other => panic!("unexpected workspace create response: {other:?}"),
    };
    assert!(
        payload.error.as_option().is_none(),
        "workspace create should not fail: {:?}",
        payload.error
    );
    let workspace = payload
        .workspace
        .into_option()
        .expect("created workspace descriptor");

    wait_for_event(&bridge.events, |event| match event {
        BridgeEvent::Directory { workspaces } => {
            workspaces.iter().any(|entry| entry.id == workspace.id)
        }
        _ => false,
    });

    let agent_request_id = new_request_id();
    let agent_response = bounded(client.request(
        agent_create_request(agent_request_id.clone(), &workspace.id, &workspace_path),
        &agent_request_id,
    ))
    .await
    .expect("agent create request should complete");
    let payload = match agent_response {
        SessionOutboundMessage::AgentCreateResponse { payload } => *payload,
        other => panic!("unexpected agent create response: {other:?}"),
    };
    assert!(
        payload.error.as_option().is_none(),
        "agent create should not fail: {:?}",
        payload.error
    );
    let agent = payload.agent.into_option().expect("created agent snapshot");

    wait_for_event(&bridge.events, |event| match event {
        BridgeEvent::Directory { workspaces } => workspaces.iter().any(|entry| {
            entry.id == workspace.id && entry.agents.iter().any(|session| session.id == agent.id)
        }),
        _ => false,
    });

    bounded(client.close()).await;
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_reports_why_its_daemon_stopped_itself() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let plugin = home.path().join("source");
    let server = plugin.join("index.server.ts");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(
        plugin.join("paseo-plugin.json"),
        r#"{"id":"guard","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        &server,
        "export default function contribute() { return () => {}; }",
    )
    .unwrap();
    std::fs::write(
        home.path().join("config.json"),
        serde_json::json!({
            "version": 1,
            "daemon": {"listen": "0"},
            "pluginsEnabled": true,
            "plugins": {"guard": {"source": "directory", "path": plugin, "enabled": true}},
        })
        .to_string(),
    )
    .unwrap();
    let bridge = spawn_test_bridge(&home, true);
    let running = |event: &BridgeEvent, required: bool| {
        matches!(event, BridgeEvent::PluginList { plugins } if plugins.iter().any(|plugin| {
            plugin.required == required
                && plugin.status == paseo_desktop::state::PluginStatus::Running
        }))
    };
    let deadline = Instant::now() + TEST_TIMEOUT;
    // Plugins that are not required start in the background.
    loop {
        assert!(Instant::now() < deadline, "the plugin did not start");
        bridge.commands.send(BridgeCommand::RefreshPlugins).unwrap();
        let listed = wait_for_event(&bridge.events, |event| {
            matches!(event, BridgeEvent::PluginList { .. })
        });
        if running(&listed, false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bridge
        .commands
        .send(BridgeCommand::SetPluginRequired {
            plugin_id: "guard".into(),
            required: true,
        })
        .unwrap();
    wait_for_event(&bridge.events, |event| running(event, true));

    std::fs::write(
        &server,
        "export default function contribute() { throw new Error('guard is broken'); }",
    )
    .unwrap();
    bridge
        .commands
        .send(BridgeCommand::ReloadPlugin {
            plugin_id: "guard".into(),
        })
        .unwrap();
    // The reason stays on every later attempt: the daemon is not started again.
    for _ in 0..3 {
        wait_for_event(&bridge.events, |event| {
            matches!(event, BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })
                if reason.starts_with("デーモンが停止しました: Required plugin \"guard\"")
                    && reason.contains("guard is broken"))
        });
    }
    shutdown_bridge(&bridge);
}
