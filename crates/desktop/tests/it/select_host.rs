//! Selecting a connected host switches the bridge session to that host's directory.
//!
//! Two in-process daemons stand in for the local manager and a peer host. Selecting the peer
//! replaces the session's workspace directory with the peer's; selecting the manager returns.

use crate::offline_daemon;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeOptions};
use paseo_desktop::state::State;
use paseo_desktop::test_support as support;
use paseo_desktop::view;
use paseo_protocol::{
    SessionInboundMessage, SessionOutboundMessage, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource,
};
use rune::{Env, Runtime};

const WAIT: Duration = Duration::from_secs(20);

const OFFLINE_CONFIG: &str =
    r#"{"daemon":{"listen":"0"},"agents":{"providers":{"claude":{"enabled":false}}}}"#;

fn test_tokio() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test tokio runtime")
}

async fn start_host(home: &Path) -> DaemonHandle {
    tokio::time::timeout(
        WAIT,
        paseo_daemon::start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.to_owned(),
                listen: "0".to_owned(),
            },
            offline_daemon::integrations_for(home),
        ),
    )
    .await
    .expect("daemon start timed out")
    .expect("test daemon should start")
}

fn pump(rt: &mut Runtime<State>, started: Instant) {
    let seconds = started.elapsed().as_secs_f64();
    rt.update(|state, tx| {
        support::poll(state, seconds, tx);
    });
    rt.frame(1.0 / 60.0);
}

fn pump_until(
    rt: &mut Runtime<State>,
    started: Instant,
    what: &str,
    mut ready: impl FnMut(&Runtime<State>) -> bool,
) {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(rt, started);
        if ready(rt) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; connection {:?}, visible error {:?}, active host {:?}, displayed {:?}, workspaces {:?}",
            rt.state.connection,
            rt.state.visible_error,
            support::displayed_host_id(&rt.state),
            support::host_id(&rt.state),
            rt.state
                .workspaces
                .iter()
                .map(|w| w.id.clone())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(20));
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

#[test]
fn selecting_a_host_switches_the_session_and_returns_to_the_manager() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    // Create a workspace only the peer host knows about.
    let workspace_id = tokio.block_on(async {
        let mut client = DaemonClient::connect(
            &remote_address,
            remote_home.path(),
            Duration::from_secs(2),
            &ClientIdentity::new(
                paseo_protocol::ClientType::Cli,
                "select-host-test",
                "0",
                "select-host-test-client-id",
            ),
        )
        .await
        .expect("remote test client should connect");
        let workspace_path = remote_home.path().join("workspace");
        std::fs::create_dir_all(&workspace_path).expect("create remote workspace directory");
        let request_id = new_request_id();
        let response = tokio::time::timeout(
            WAIT,
            client.request(
                workspace_create_request(request_id.clone(), &workspace_path),
                &request_id,
            ),
        )
        .await
        .expect("workspace create timed out")
        .expect("workspace create should be answered");
        let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
            panic!("unexpected workspace create response: {response:?}");
        };
        let id = payload
            .workspace
            .as_option()
            .map(|workspace| workspace.id.clone())
            .expect("created workspace descriptor");
        client.close().await;
        id
    });

    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(manager_home.path(), true)
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();
    pump_until(&mut rt, started, "connected hosts support", |rt| {
        rt.state.is_connected() && support::host_supports(&rt.state, "connectedHosts")
    });
    let manager_server_id = rt
        .state
        .server_info
        .as_ref()
        .expect("manager handshake")
        .server_id
        .clone();
    assert!(rt.state.workspaces.iter().all(|ws| ws.id != workspace_id));

    rt.update(|state, _| {
        support::add_host(state, remote_address.clone(), "Second daemon");
    });
    pump_until(&mut rt, started, "second daemon online", |rt| {
        assert_eq!(support::host_error(&rt.state), None);
        !support::adding_host(&rt.state)
            && rt.state.connected_hosts.iter().any(|host| {
                host.label.0.as_deref() == Some("Second daemon")
                    && host.server_id.0.is_some()
                    && host.status == paseo_protocol::HostStatus::Online
            })
    });
    let remote_server_id = rt
        .state
        .connected_hosts
        .iter()
        .find(|host| host.label.0.as_deref() == Some("Second daemon"))
        .and_then(|host| host.server_id.0.clone())
        .expect("the peer server id");
    assert_ne!(remote_server_id, manager_server_id);

    rt.update(|state, _| support::select_host(state, &remote_server_id));
    pump_until(&mut rt, started, "the peer's workspace directory", |rt| {
        rt.state.is_connected()
            && support::displayed_host_id(&rt.state) == remote_server_id
            && support::directory_loaded(&rt.state)
            && rt.state.workspaces.iter().any(|ws| ws.id == workspace_id)
    });
    assert_eq!(
        support::host_id(&rt.state),
        Some(manager_server_id.as_str())
    );
    assert!(
        rt.state
            .connected_hosts
            .iter()
            .any(|host| host.label.0.as_deref() == Some("Second daemon"))
    );
    assert_eq!(support::host_error(&rt.state), None);

    rt.update(|state, _| support::select_host(state, &manager_server_id));
    pump_until(&mut rt, started, "the manager's directory again", |rt| {
        rt.state.is_connected()
            && support::displayed_host_id(&rt.state) == manager_server_id
            && support::directory_loaded(&rt.state)
            && rt.state.workspaces.iter().all(|ws| ws.id != workspace_id)
    });
    assert_eq!(
        support::host_id(&rt.state),
        Some(manager_server_id.as_str())
    );
    assert_eq!(support::host_error(&rt.state), None);

    handle
        .commands
        .send(BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        tokio::time::timeout(WAIT, remote.shutdown())
            .await
            .expect("remote shutdown timed out")
            .expect("remote daemon should shut down");
    });
}
