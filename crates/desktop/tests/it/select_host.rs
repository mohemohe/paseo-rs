//! Selecting a connected host switches the bridge session to that host's directory.
//!
//! Two in-process daemons stand in for the local manager and a peer host. Selecting the peer
//! replaces the session's workspace directory with the peer's; selecting the manager returns.

use crate::offline_daemon;
#[cfg(debug_assertions)]
use crate::test_paths;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeOptions, ExplorerReply};
use paseo_desktop::state::{ActiveTab, ConnectionStatus, ServerInfoRole, State, WorkspaceTab};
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
    start_host_on(home, "0").await
}

async fn start_host_on(home: &Path, listen: &str) -> DaemonHandle {
    tokio::time::timeout(
        WAIT,
        paseo_daemon::start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.to_owned(),
                listen: listen.to_owned(),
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

async fn connect_to(address: &str, home: &Path) -> DaemonClient {
    DaemonClient::connect(
        address,
        home,
        Duration::from_secs(2),
        &ClientIdentity::new(
            paseo_protocol::ClientType::Cli,
            "host-directory-live-test",
            "0",
            "host-directory-live-test-client",
        ),
    )
    .await
    .expect("test client should connect")
}

pub(crate) async fn create_workspace_at(address: &str, home: &Path, directory: &str) -> String {
    let mut client = connect_to(address, home).await;
    let workspace_path = home.join(directory);
    std::fs::create_dir_all(&workspace_path).expect("create workspace directory");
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
}

fn wait_for_event(
    handle: &bridge::BridgeHandle,
    what: &str,
    mut ready: impl FnMut(&BridgeEvent) -> bool,
) -> BridgeEvent {
    let deadline = Instant::now() + WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match handle.events.recv_timeout(remaining) {
            Ok(event) if ready(&event) => return event,
            Ok(_) => {}
            Err(error) => panic!("timed out waiting for {what}: {error}"),
        }
    }
}

fn wait_for_peer_online(handle: &bridge::BridgeHandle, label: &str) -> String {
    let is_online = |event: &BridgeEvent| {
        matches!(
            event,
            BridgeEvent::ConnectedHosts { result: Ok(directory), .. }
                if directory.hosts.iter().any(|host| {
                    host.enabled
                        && host.status == paseo_protocol::HostStatus::Online
                        && host.label.as_option().map(String::as_str) == Some(label)
                })
        )
    };
    match wait_for_event(handle, "peer online", is_online) {
        BridgeEvent::ConnectedHosts {
            result: Ok(directory),
            ..
        } => directory
            .hosts
            .iter()
            .find(|host| {
                host.enabled
                    && host.status == paseo_protocol::HostStatus::Online
                    && host.label.as_option().map(String::as_str) == Some(label)
            })
            .and_then(|host| host.server_id.as_option().cloned())
            .expect("the peer server id"),
        _ => unreachable!(),
    }
}

fn wait_for_manager_profile(
    handle: &bridge::BridgeHandle,
    manager_id: &str,
    profile_id: &str,
) -> BridgeEvent {
    let deadline = Instant::now() + WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match handle.events.recv_timeout(remaining) {
            Ok(event @ BridgeEvent::ManagerConfigChanged { .. }) => {
                let BridgeEvent::ManagerConfigChanged {
                    server_id, config, ..
                } = &event
                else {
                    unreachable!()
                };
                if server_id == manager_id
                    && config["agentProfiles"].as_array().is_some_and(|profiles| {
                        profiles.iter().any(|profile| profile["id"] == profile_id)
                    })
                {
                    return event;
                }
            }
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("{reason}")
            }
            Ok(_) => {}
            Err(error) => panic!("timed out waiting for manager profile {profile_id}: {error}"),
        }
    }
}

fn set_manager_profile(
    tokio: &tokio::runtime::Runtime,
    admin: &mut DaemonClient,
    profile_id: &str,
    auto_archive: bool,
) {
    let patch = serde_json::json!({
        "autoArchiveAfterMerge": auto_archive,
        "agentProfiles": [{"id": profile_id, "name": profile_id, "provider": "claude"}],
    });
    let patch: paseo_protocol::MutableDaemonConfigPatch =
        serde_json::from_value(patch).expect("daemon config patch");
    tokio
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(2), admin.set_daemon_config(patch)).await
        })
        .expect("daemon config change timed out")
        .expect("daemon config change should apply");
}

#[test]
fn other_host_directory_updates_live_when_workspaces_change() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let manager = tokio.block_on(start_host(manager_home.path()));
    let manager_address = manager.local_addr().to_string();
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let handle = spawn_test_bridge(manager_home.path());
    let manager_id = match wait_for_event(&handle, "manager handshake", |event| {
        matches!(event, BridgeEvent::ServerInfo(_, ServerInfoRole::Manager))
    }) {
        BridgeEvent::ServerInfo(info, ServerInfoRole::Manager) => info.server_id,
        _ => unreachable!(),
    };
    handle
        .commands
        .send(BridgeCommand::AddConnectedHost {
            server_id: manager_id.clone(),
            connection: remote_address.clone(),
            label: Some("Second daemon".into()),
        })
        .expect("add the peer host");
    let remote_id = match wait_for_event(&handle, "peer online", |event| {
        matches!(
            event,
            BridgeEvent::ConnectedHosts { result: Ok(directory), .. }
                if directory.hosts.iter().any(|host| {
                    host.enabled
                        && host.status == paseo_protocol::HostStatus::Online
                        && host.label.as_option().map(String::as_str) == Some("Second daemon")
                })
        )
    }) {
        BridgeEvent::ConnectedHosts {
            result: Ok(directory),
            ..
        } => directory
            .hosts
            .iter()
            .find(|host| {
                host.enabled
                    && host.status == paseo_protocol::HostStatus::Online
                    && host.label.as_option().map(String::as_str) == Some("Second daemon")
            })
            .and_then(|host| host.server_id.as_option().cloned())
            .expect("the peer server id"),
        _ => unreachable!(),
    };

    handle
        .commands
        .send(BridgeCommand::FetchHostWorkspaceDirectory {
            server_id: remote_id.clone(),
        })
        .expect("read the peer directory");
    wait_for_event(&handle, "peer directory", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &remote_id && directory.loaded
        )
    });
    // A daemon finds no icons in its own home.
    let remote_folder = tempfile::tempdir().expect("peer project");
    let icon = r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"/>"#;
    std::fs::write(remote_folder.path().join("favicon.svg"), icon).expect("write the project icon");
    let remote_workspace = tokio.block_on(create_workspace_at(
        &remote_address,
        remote_home.path(),
        remote_folder.path().to_str().expect("a UTF-8 path"),
    ));
    let updated = wait_for_event(&handle, "peer directory update", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &remote_id
                    && directory.workspaces.iter().any(|workspace| workspace.id == remote_workspace)
        )
    });

    // The icons of its projects are read without displaying it.
    let BridgeEvent::HostWorkspaceDirectory {
        result: Ok(directory),
        ..
    } = updated
    else {
        unreachable!()
    };
    let (project, _) = directory.icon_revisions.first_key_value().expect("an icon");
    let (reply, icon) = paseo_desktop::bridge::ProjectReply::channel();
    let icons = vec![(project.clone(), reply)];
    let server_id = remote_id.clone();
    let read = BridgeCommand::HostProjectIcons { server_id, icons };
    handle.commands.send(read).expect("read the project icon");
    let icon = icon.recv_timeout(WAIT).expect("the icon is answered");
    assert!(icon.expect("the icon is read").is_some());

    // A project without workspaces shows up as well.
    let empty = tempfile::tempdir().expect("a project without workspaces");
    tokio.block_on(async {
        let mut client = connect_to(&remote_address, remote_home.path()).await;
        let id = new_request_id();
        let path = empty.path().to_str().expect("a UTF-8 path");
        let request = paseo_client::project_add_request(&id, path);
        let added = tokio::time::timeout(WAIT, client.request(request, &id)).await;
        added.expect("adding timed out").expect("add the project");
        client.close().await;
    });
    let name = empty.path().file_name().unwrap().to_str().unwrap();
    wait_for_event(&handle, "the project without workspaces", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &remote_id
                    && directory.projects.iter().any(|project| project.name == name)
        )
    });

    // Switch to the peer: the manager's directory is now a non-displayed host too.
    handle
        .commands
        .send(BridgeCommand::SelectHost {
            server_id: remote_id.clone(),
            request_id: 1,
        })
        .expect("switch to the peer host");
    wait_for_event(&handle, "routed handshake", |event| {
        matches!(
            event,
            BridgeEvent::ServerInfo(_, ServerInfoRole::Routed(host)) if host == &remote_id
        )
    });
    wait_for_event(&handle, "routed directory", |event| {
        matches!(event, BridgeEvent::Directory { .. })
    });
    handle
        .commands
        .send(BridgeCommand::FetchHostWorkspaceDirectory {
            server_id: manager_id.clone(),
        })
        .expect("read the manager directory");
    wait_for_event(&handle, "manager directory", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &manager_id && directory.loaded
        )
    });
    let manager_workspace = tokio.block_on(create_workspace_at(
        &manager_address,
        manager_home.path(),
        "live-manager",
    ));
    wait_for_event(&handle, "manager directory update", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &manager_id
                    && directory.workspaces.iter().any(|workspace| workspace.id == manager_workspace)
        )
    });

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
        tokio::time::timeout(WAIT, manager.shutdown())
            .await
            .expect("manager shutdown timed out")
            .expect("manager daemon should shut down");
    });
}

#[test]
fn other_host_directory_resubscribes_after_connection_loss() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let manager = tokio.block_on(start_host(manager_home.path()));
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let handle = spawn_test_bridge(manager_home.path());
    let manager_id = match wait_for_event(&handle, "manager handshake", |event| {
        matches!(event, BridgeEvent::ServerInfo(_, ServerInfoRole::Manager))
    }) {
        BridgeEvent::ServerInfo(info, ServerInfoRole::Manager) => info.server_id,
        _ => unreachable!(),
    };
    handle
        .commands
        .send(BridgeCommand::AddConnectedHost {
            server_id: manager_id,
            connection: remote_address.clone(),
            label: Some("Second daemon".into()),
        })
        .expect("add the peer host");
    let remote_id = wait_for_peer_online(&handle, "Second daemon");

    handle
        .commands
        .send(BridgeCommand::FetchHostWorkspaceDirectory {
            server_id: remote_id.clone(),
        })
        .expect("read the peer directory");
    wait_for_event(&handle, "peer directory", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &remote_id && directory.loaded
        )
    });
    let before = tokio.block_on(create_workspace_at(
        &remote_address,
        remote_home.path(),
        "before-restart",
    ));
    wait_for_event(&handle, "live peer directory update", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &remote_id
                    && directory.workspaces.iter().any(|workspace| workspace.id == before)
        )
    });

    // Restart the peer on the same address so only the peer's subscription socket drops while
    // the displayed manager session stays up.
    tokio.block_on(async {
        tokio::time::timeout(WAIT, remote.shutdown())
            .await
            .expect("remote shutdown timed out")
            .expect("remote daemon should shut down");
    });
    let remote = tokio.block_on(start_host_on(remote_home.path(), &remote_address));
    assert_eq!(
        remote.local_addr().to_string(),
        remote_address,
        "the peer restarted on the same address"
    );
    assert_eq!(
        wait_for_peer_online(&handle, "Second daemon"),
        remote_id,
        "the manager sees the same peer come back online"
    );

    let after = tokio.block_on(create_workspace_at(
        &remote_address,
        remote_home.path(),
        "after-restart",
    ));
    wait_for_event(&handle, "peer directory update after reconnect", |event| {
        matches!(
            event,
            BridgeEvent::HostWorkspaceDirectory { server_id, result: Ok(directory) }
                if server_id == &remote_id
                    && directory.workspaces.iter().any(|workspace| workspace.id == after)
        )
    });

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
        tokio::time::timeout(WAIT, manager.shutdown())
            .await
            .expect("manager shutdown timed out")
            .expect("manager daemon should shut down");
    });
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

    // Rejecting a host while a routed session is shown must keep that routed session.
    pump_until(
        &mut rt,
        started,
        "the routed host's connected hosts",
        |rt| support::connected_hosts_loaded(&rt.state),
    );
    rt.update(|state, _| support::select_host(state, "missing-host"));
    pump_until(&mut rt, started, "the rejected host switch", |rt| {
        rt.state.visible_error.is_some()
            && support::displayed_host_id(&rt.state) == remote_server_id
            && support::directory_loaded(&rt.state)
            && rt.state.workspaces.iter().any(|ws| ws.id == workspace_id)
    });
    assert_eq!(
        support::displayed_host_id(&rt.state),
        remote_server_id,
        "a rejected switch must keep the routed host displayed"
    );
    assert_eq!(
        rt.state
            .server_info
            .as_ref()
            .map(|info| info.server_id.as_str()),
        Some(remote_server_id.as_str()),
        "a rejected switch must keep the routed ServerInfo"
    );
    assert_eq!(
        support::host_id(&rt.state),
        Some(manager_server_id.as_str())
    );
    rt.state.visible_error = None;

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

/// A reply link from another host's agent routes its suggestion lookup to that host and opens
/// the file in that host's workspace file tab (upstream `openInlineFile`).
#[test]
fn another_hosts_reply_link_opens_in_that_hosts_workspace_file_tab() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();
    let remote_workspace_root = tempfile::tempdir().expect("remote workspace root");
    let workspace_id = tokio.block_on(create_workspace_at(
        &remote_address,
        remote_workspace_root.path(),
        "remote-link-workspace",
    ));
    let workspace_path = remote_workspace_root.path().join("remote-link-workspace");
    std::fs::create_dir_all(workspace_path.join("docs")).expect("create docs directory");
    std::fs::write(workspace_path.join("docs/note.md"), "remote note\n")
        .expect("write remote note");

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

    // Load the peer's directory while it is displayed, then return to the manager so the link
    // originates from another host and the peer's workspace is in the sidebar directory.
    rt.update(|state, _| support::select_host(state, &remote_server_id));
    pump_until(&mut rt, started, "the peer's directory", |rt| {
        support::displayed_host_id(&rt.state) == remote_server_id
            && support::directory_loaded(&rt.state)
            && rt.state.workspaces.iter().any(|ws| ws.id == workspace_id)
    });
    rt.update(|state, _| support::select_host(state, &manager_server_id));
    pump_until(&mut rt, started, "the manager's directory", |rt| {
        support::displayed_host_id(&rt.state) == manager_server_id
            && support::directory_loaded(&rt.state)
            && rt.state.workspaces.iter().all(|ws| ws.id != workspace_id)
    });

    rt.update(|state, _| {
        support::open_timeline_link_at(
            state,
            Some(&remote_server_id),
            "docs/note.md:1",
            Some(workspace_path.as_path()),
        );
    });
    pump_until(&mut rt, started, "the peer workspace file tab", |rt| {
        support::displayed_host_id(&rt.state) == remote_server_id
            && rt.state.selected_workspace == workspace_id
            && rt.state.active_tab
                == ActiveTab::Other(WorkspaceTab::File {
                    path: "docs/note.md".into(),
                })
            && support::file_tab_text(&rt.state, "docs/note.md").as_deref() == Some("remote note\n")
    });
    assert!(rt.state.visible_error.is_none());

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

fn spawn_test_bridge(home: &Path) -> bridge::BridgeHandle {
    bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            usage_reports: false,
            ..BridgeOptions::for_home(home, true)
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start")
}

/// Adds the peer daemon and switches the bridge to its routed session.
fn select_routed_peer(handle: &bridge::BridgeHandle, remote_address: &str) -> (String, String) {
    let manager_id = loop {
        if let BridgeEvent::ServerInfo(info, ServerInfoRole::Manager) = handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the manager handshake")
        {
            break info.server_id;
        }
    };
    handle
        .commands
        .send(BridgeCommand::AddConnectedHost {
            server_id: manager_id.clone(),
            connection: remote_address.to_owned(),
            label: Some("Second daemon".into()),
        })
        .expect("add the peer host");
    let remote_id = loop {
        match handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the connected hosts directory")
        {
            BridgeEvent::ConnectedHosts {
                result: Ok(directory),
                ..
            } => {
                if let Some(host) = directory.hosts.iter().find(|host| {
                    host.enabled
                        && host.status == paseo_protocol::HostStatus::Online
                        && host.label.as_option().map(String::as_str) == Some("Second daemon")
                }) && let Some(id) = host.server_id.as_option()
                {
                    break id.clone();
                }
            }
            BridgeEvent::ConnectedHostChange {
                result: Err(message),
                ..
            } => panic!("{message}"),
            _ => {}
        }
    };
    handle
        .commands
        .send(BridgeCommand::SelectHost {
            server_id: remote_id.clone(),
            request_id: 1,
        })
        .expect("switch to the peer host");
    loop {
        match handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the routed handshake")
        {
            BridgeEvent::ServerInfo(_, ServerInfoRole::Routed(host)) if host == remote_id => break,
            BridgeEvent::SelectHostFinished {
                result: Err(message),
                ..
            } => panic!("{message}"),
            _ => {}
        }
    }
    loop {
        match handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the routed directory")
        {
            BridgeEvent::Directory { .. } => break,
            BridgeEvent::SelectHostFinished {
                result: Err(message),
                ..
            } => panic!("{message}"),
            _ => {}
        }
    }
    (manager_id, remote_id)
}

#[test]
fn routed_host_diagnostics_include_the_manager() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();
    let handle = spawn_test_bridge(manager_home.path());
    let (manager_id, _) = select_routed_peer(&handle, &remote_address);

    handle
        .commands
        .send(BridgeCommand::CollectDiagnostics {
            server_id: manager_id.clone(),
            request_id: "routed-manager-diag".into(),
            supported: true,
        })
        .expect("request manager diagnostics");
    let deadline = Instant::now() + WAIT;
    let mut latency = None;
    let mut report = None;
    while Instant::now() < deadline && (latency.is_none() || report.is_none()) {
        match handle
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(BridgeEvent::DiagnosticsLatency {
                server_id,
                request_id,
                result,
            }) if server_id == manager_id && request_id == "routed-manager-diag" => {
                latency = Some(result);
            }
            Ok(BridgeEvent::DiagnosticsReport {
                server_id,
                request_id,
                result,
            }) if server_id == manager_id && request_id == "routed-manager-diag" => {
                report = Some(result);
            }
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("{reason}")
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        matches!(latency, Some(Ok(_))),
        "the routed session must not mark the manager offline: {latency:?}"
    );
    assert!(
        matches!(report, Some(Ok(_))),
        "the routed session must collect the manager report: {report:?}"
    );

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

#[test]
fn routed_host_explorer_download_uses_the_routed_session() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();
    let handle = spawn_test_bridge(manager_home.path());
    let (_, _) = select_routed_peer(&handle, &remote_address);

    let checkout = tempfile::tempdir().expect("remote checkout");
    let source_dir = checkout.path();
    let contents = b"routed explorer download\n";
    std::fs::write(source_dir.join("routed.txt"), contents).expect("write remote file");
    let downloads = tempfile::tempdir().expect("destination dir");
    let destination = downloads.path().join("saved.txt");
    handle
        .commands
        .send(BridgeCommand::ExplorerDownload {
            workspace: "test".into(),
            cwd: source_dir.to_string_lossy().into_owned(),
            path: "routed.txt".into(),
            generation: 1,
            destination: destination.clone(),
        })
        .expect("request routed download");
    let deadline = Instant::now() + WAIT;
    let result = loop {
        match handle
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(BridgeEvent::Explorer {
                generation: 1,
                result,
                ..
            }) => break result,
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("{reason}")
            }
            Ok(_) => {}
            Err(error) => panic!("timed out waiting for the routed download: {error}"),
        }
    };
    assert_eq!(result, Ok(ExplorerReply::Downloaded));
    assert_eq!(std::fs::read(&destination).expect("saved file"), contents);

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

#[test]
fn switching_hosts_restores_the_unanswered_draft() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let handle = spawn_test_bridge(manager_home.path());
    let mut state = State::default();
    support::enter_live_mode(&mut state);
    support::attach_bridge(&mut state, handle.commands.clone(), handle.events);
    let mut rt = Runtime::new(state, view, (1280.0, 800.0), Env::new(true, 1.0));
    let started = Instant::now();
    pump_until(&mut rt, started, "connected hosts support", |rt| {
        rt.state.is_connected() && support::host_supports(&rt.state, "connectedHosts")
    });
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

    let manager_server_id = support::host_id(&rt.state)
        .expect("the manager id")
        .to_owned();
    // A message was submitted and its send is still unanswered when the host changes.
    rt.update(|state, _| {
        support::seed_pending_send(state, "ws-local", "agent-local", "unsent draft");
    });
    assert_eq!(
        support::composer_draft_text(&rt.state, "ws-local", "agent-local"),
        ""
    );
    rt.update(|state, _| support::select_host(state, &remote_server_id));
    pump_until(&mut rt, started, "the peer's workspace directory", |rt| {
        support::displayed_host_id(&rt.state) == remote_server_id
            && support::directory_loaded(&rt.state)
    });
    assert_eq!(
        support::saved_agent_draft(&rt.state, &manager_server_id, "agent-local").as_deref(),
        Some("unsent draft")
    );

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

#[test]
fn selecting_an_unknown_host_reports_a_failed_result_for_the_request() {
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let handle = spawn_test_bridge(manager_home.path());
    let deadline = Instant::now() + WAIT;
    let mut requested = false;
    let mut finished = None;
    while Instant::now() < deadline && finished.is_none() {
        match handle.events.recv_timeout(Duration::from_millis(200)) {
            Ok(BridgeEvent::ConnectedHosts { result: Ok(_), .. }) if !requested => {
                handle
                    .commands
                    .send(BridgeCommand::SelectHost {
                        server_id: "missing-host".into(),
                        request_id: 42,
                    })
                    .expect("request the missing host");
                requested = true;
            }
            Ok(BridgeEvent::SelectHostFinished {
                request_id,
                result,
                active_host,
            }) => finished = Some((request_id, result, active_host)),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    let (request_id, result, active_host) =
        finished.expect("the rejected switch should be answered");
    assert_eq!(request_id, 42);
    assert!(result.is_err());
    assert_eq!(
        active_host, None,
        "the bridge stayed on the manager after the rejected switch"
    );
    handle
        .commands
        .send(BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
}

#[test]
fn rejected_switch_while_routed_reports_the_routed_host_as_active() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();
    let handle = spawn_test_bridge(manager_home.path());
    let (_, remote_id) = select_routed_peer(&handle, &remote_address);

    handle
        .commands
        .send(BridgeCommand::SelectHost {
            server_id: "missing-host".into(),
            request_id: 7,
        })
        .expect("request the missing host");
    let event = wait_for_event(&handle, "the rejected host switch", |event| {
        matches!(event, BridgeEvent::SelectHostFinished { request_id: 7, .. })
    });
    let BridgeEvent::SelectHostFinished {
        request_id,
        result,
        active_host,
    } = event
    else {
        unreachable!()
    };
    assert_eq!(request_id, 7);
    assert!(result.is_err());
    assert_eq!(
        active_host.as_deref(),
        Some(remote_id.as_str()),
        "the bridge reports the routed host it stayed on"
    );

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

#[test]
fn routed_host_config_change_is_not_attributed_to_the_manager() {
    use paseo_protocol::ClientType;

    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let handle = spawn_test_bridge(manager_home.path());
    let manager_id = loop {
        let event = handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the manager handshake");
        if let BridgeEvent::ServerInfo(info, ServerInfoRole::Manager) = event {
            break info.server_id;
        }
    };
    handle
        .commands
        .send(BridgeCommand::AddConnectedHost {
            server_id: manager_id.clone(),
            connection: remote_address.clone(),
            label: Some("Second daemon".into()),
        })
        .expect("add the peer host");
    let remote_id = loop {
        let event = handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the connected hosts directory");
        if let BridgeEvent::ConnectedHosts {
            result: Ok(directory),
            ..
        } = event
            && let Some(host) = directory.hosts.iter().find(|host| {
                host.enabled
                    && host.status == paseo_protocol::HostStatus::Online
                    && host.label.as_option().map(String::as_str) == Some("Second daemon")
            })
            && let Some(id) = host.server_id.as_option()
        {
            break id.clone();
        }
    };
    handle
        .commands
        .send(BridgeCommand::SelectHost {
            server_id: remote_id.clone(),
            request_id: 1,
        })
        .expect("switch to the peer host");
    loop {
        let event = handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the routed handshake");
        if let BridgeEvent::ServerInfo(_, ServerInfoRole::Routed(host)) = &event
            && host == &remote_id
        {
            break;
        }
    }
    loop {
        let event = handle
            .events
            .recv_timeout(WAIT)
            .expect("bridge should report the routed directory");
        if matches!(event, BridgeEvent::Directory { .. }) {
            break;
        }
    }

    let mut client = tokio
        .block_on(DaemonClient::connect(
            &remote_address,
            remote_home.path(),
            Duration::from_secs(2),
            &ClientIdentity::new(
                ClientType::Cli,
                "routed-config-test",
                "0",
                "routed-config-test-client",
            ),
        ))
        .expect("remote test client should connect");
    let deadline = Instant::now() + WAIT;
    let mut toggle = false;
    let mut delivered = false;
    let mut config_events = Vec::new();
    while Instant::now() < deadline && !delivered {
        toggle = !toggle;
        let patch = serde_json::json!({
            "pluginsEnabled": true,
            "autoArchiveAfterMerge": toggle,
            "agentProfiles": [{"id": "remote-profile", "name": "Remote", "provider": "claude"}],
        });
        let patch: paseo_protocol::MutableDaemonConfigPatch =
            serde_json::from_value(patch).expect("daemon config patch");
        tokio
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(2), client.set_daemon_config(patch)).await
            })
            .expect("daemon config change timed out")
            .expect("daemon config change should apply");
        let wait_until = Instant::now() + Duration::from_millis(200);
        loop {
            let remaining = wait_until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match handle.events.recv_timeout(remaining) {
                Ok(BridgeEvent::PluginGallery(bridge::PluginGalleryUpdate::Config(Some(true)))) => {
                    delivered = true;
                    break;
                }
                Ok(event @ BridgeEvent::ManagerConfigChanged { .. }) => {
                    let BridgeEvent::ManagerConfigChanged { config, .. } = &event else {
                        unreachable!()
                    };
                    if config["agentProfiles"].as_array().is_some_and(|profiles| {
                        profiles
                            .iter()
                            .any(|profile| profile["id"] == "remote-profile")
                    }) {
                        config_events.push(event);
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
    assert!(delivered, "routed daemon config change was not observed");
    assert!(
        !config_events.is_empty(),
        "the routed daemon config change should still be reported for its host"
    );
    for event in &config_events {
        let BridgeEvent::ManagerConfigChanged { server_id, .. } = event else {
            unreachable!()
        };
        assert_ne!(
            server_id, &manager_id,
            "a routed host's config change was attributed to the manager"
        );
        assert_eq!(server_id, &remote_id);
    }
    tokio.block_on(client.close());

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

#[cfg(debug_assertions)]
const PLUGIN_OFFLINE_CONFIG: &str = r#"{"version":1,"pluginsEnabled":true,"daemon":{"listen":"0"},"agents":{"providers":{"claude":{"enabled":false}}}}"#;

fn connect_test_cli(
    tokio: &tokio::runtime::Runtime,
    address: &str,
    home: &Path,
    name: &str,
) -> DaemonClient {
    tokio
        .block_on(DaemonClient::connect(
            address,
            home,
            Duration::from_secs(2),
            &ClientIdentity::new(paseo_protocol::ClientType::Cli, name, "0", name),
        ))
        .expect("test client should connect")
}

/// The current UTC time as the ISO-8601 string a heartbeat carries.
#[cfg(debug_assertions)]
fn iso8601_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let millis = now.subsec_millis();
    let seconds = now.as_secs();
    let days = seconds / 86_400;
    let time = seconds % 86_400;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

#[cfg(debug_assertions)]
fn copy_plugin_directory(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).expect("create copied plugin directory");
    for entry in std::fs::read_dir(source).expect("read plugin source directory") {
        let entry = entry.expect("read plugin source entry");
        let target = destination.join(entry.file_name());
        let file_type = entry.file_type().expect("read plugin source file type");
        if file_type.is_dir() {
            copy_plugin_directory(&entry.path(), &target);
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), target).expect("copy plugin source file");
        } else {
            panic!("plugin fixtures must not contain special files");
        }
    }
}

async fn shutdown_test_host(handle: DaemonHandle) {
    tokio::time::timeout(WAIT, handle.shutdown())
        .await
        .expect("daemon shutdown timed out")
        .expect("daemon should shut down");
}

#[test]
fn routed_session_receives_manager_config_changes() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let manager = tokio.block_on(start_host(manager_home.path()));
    let manager_address = manager.local_addr().to_string();
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();
    let handle = spawn_test_bridge(manager_home.path());
    let (manager_id, _) = select_routed_peer(&handle, &remote_address);

    let mut admin = connect_test_cli(
        &tokio,
        &manager_address,
        manager_home.path(),
        "routed-manager-config-test",
    );
    // Confirm the initial manager config fetch has settled before rewriting it, so a delayed
    // fetch cannot carry the new value into the assertion below.
    set_manager_profile(&tokio, &mut admin, "manager-config-before", false);
    wait_for_manager_profile(&handle, &manager_id, "manager-config-before");

    set_manager_profile(&tokio, &mut admin, "manager-profile", true);
    let event = wait_for_manager_profile(&handle, &manager_id, "manager-profile");
    let BridgeEvent::ManagerConfigChanged { server_id, .. } = &event else {
        unreachable!()
    };
    assert_eq!(
        server_id, &manager_id,
        "the config change was attributed to the manager"
    );
    tokio.block_on(admin.close());

    handle
        .commands
        .send(BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        shutdown_test_host(remote).await;
        shutdown_test_host(manager).await;
    });
}

#[cfg(debug_assertions)]
#[test]
fn routed_session_receives_manager_plugin_notifications() {
    use paseo_protocol::{
        ClientDeviceType, NonEmptyString, OptionalNullable, PluginDirectoryInstallRequestPayload,
        PluginStatus,
    };

    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(
        manager_home.path().join("config.json"),
        PLUGIN_OFFLINE_CONFIG,
    )
    .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let root = tempfile::tempdir().expect("plugin root");
    let directory = root.path().join("local-example");
    copy_plugin_directory(
        &test_paths::manifest_dir()
            .join("../../tests/fixtures/upstream/plugin-examples/local-plugin"),
        &directory,
    );
    std::fs::write(
        directory.join("index.server.ts"),
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        export default function contribute(server) {
            const notify = defineRpc({name: "notify", input: z.unknown(), output: z.unknown()});
            server.handle(notify, input => server.notifications.send(input));
            return () => {};
        }"#,
    )
    .expect("write plugin server");
    let plugin_path = directory.to_string_lossy().into_owned();
    let manager = tokio.block_on(start_host(manager_home.path()));
    let manager_address = manager.local_addr().to_string();
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();
    let handle = spawn_test_bridge(manager_home.path());
    let _ = select_routed_peer(&handle, &remote_address);

    let mut admin = connect_test_cli(
        &tokio,
        &manager_address,
        manager_home.path(),
        "routed-manager-plugin-test",
    );
    let request_id = new_request_id();
    let response = tokio
        .block_on(async {
            tokio::time::timeout(
                WAIT,
                admin.request(
                    SessionInboundMessage::PluginDirectoryInstall(Box::new(
                        PluginDirectoryInstallRequestPayload {
                            request_id: request_id.clone(),
                            path: NonEmptyString::new(plugin_path)
                                .expect("copied plugin path is non-empty"),
                            id: None,
                        },
                    )),
                    &request_id,
                ),
            )
            .await
        })
        .expect("plugin install timed out")
        .expect("plugin install should be answered");
    let SessionOutboundMessage::PluginDirectoryInstallResponse { payload } = response else {
        panic!("unexpected plugin install response: {response:?}");
    };
    assert_eq!(payload.plugin.id.as_str(), "local-example");
    assert_eq!(payload.plugin.status, PluginStatus::Running);

    // A heartbeat on the manager's connection lets the daemon pick it for plugin alerts.
    handle
        .commands
        .send(BridgeCommand::Heartbeat(
            paseo_protocol::ClientHeartbeatPayload {
                device_type: ClientDeviceType::Web,
                focused_agent_id: None.into(),
                focused_terminal_id: OptionalNullable::Null,
                last_activity_at: iso8601_now(),
                app_visible: true,
                app_visibility_changed_at: None,
            },
        ))
        .expect("send heartbeat");
    std::thread::sleep(Duration::from_millis(150));

    let deadline = Instant::now() + WAIT;
    let mut delivered = false;
    while Instant::now() < deadline && !delivered {
        tokio
            .block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    admin.invoke_plugin_rpc_output(
                        "local-example",
                        "notify",
                        Some(serde_json::json!({"title": "Build", "body": "完了"})),
                    ),
                )
                .await
            })
            .expect("plugin notify timed out")
            .expect("plugin notify should run");
        let wait_until = Instant::now() + Duration::from_millis(500);
        loop {
            let remaining = wait_until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match handle.events.recv_timeout(remaining) {
                Ok(BridgeEvent::PluginNotification(payload))
                    if payload.plugin_id == "local-example" =>
                {
                    assert_eq!(payload.title, "Build");
                    // A notification sent before the manager connection's heartbeat lands is
                    // delivered without should_notify; sending again catches the live recipient.
                    if payload.should_notify {
                        delivered = true;
                        break;
                    }
                }
                Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                    panic!("{reason}")
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
    assert!(
        delivered,
        "the manager's plugin notification was not observed while routed"
    );
    tokio.block_on(admin.close());

    handle
        .commands
        .send(BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        shutdown_test_host(remote).await;
        shutdown_test_host(manager).await;
    });
}

/// A live relay connection that is known to belong to the manager's own events connection.
struct RelayConnection {
    client: TcpStream,
    upstream: TcpStream,
}

/// Tracks the relay connections that carried the manager's `hosts.list.request`.
#[derive(Default)]
struct ManagerConnections {
    connections: Mutex<Vec<RelayConnection>>,
    changed: Condvar,
}

impl ManagerConnections {
    fn register(&self, connection: RelayConnection) {
        self.connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(connection);
        self.changed.notify_all();
    }

    fn count(&self) -> usize {
        self.connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    fn kill_all(&self) {
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for connection in connections.iter() {
            let _ = connection.client.shutdown(Shutdown::Both);
            let _ = connection.upstream.shutdown(Shutdown::Both);
        }
    }

    fn wait_for_count(&self, count: usize) {
        let deadline = Instant::now() + WAIT;
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while connections.len() < count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for {count} manager relay connection(s), saw {}",
                connections.len()
            );
            let (guard, _) = self
                .changed
                .wait_timeout(connections, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            connections = guard;
        }
    }
}

/// The length of the complete client frame at the start of `bytes`, once all of it has arrived.
fn client_frame_length(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 2 {
        return None;
    }
    let second = bytes[1];
    let (mut header, length) = match second & 0x7f {
        126 if bytes.len() >= 4 => (4, u16::from_be_bytes([bytes[2], bytes[3]]) as usize),
        127 if bytes.len() >= 10 => {
            let mut length = [0_u8; 8];
            length.copy_from_slice(&bytes[2..10]);
            (10, usize::try_from(u64::from_be_bytes(length)).ok()?)
        }
        length @ 0..=125 => (2, length as usize),
        _ => return None,
    };
    if second & 0x80 != 0 {
        header += 4;
    }
    let total = header + length;
    (bytes.len() >= total).then_some(total)
}

/// Watches client-to-server WebSocket frames for the `hosts.list.request` that only the
/// manager's own events connection sends (routed connections open a route instead).
struct ManagerSniffer {
    headers_done: bool,
    buffer: Vec<u8>,
}

impl ManagerSniffer {
    fn new() -> Self {
        Self {
            headers_done: false,
            buffer: Vec::new(),
        }
    }

    fn sees_manager_request(&mut self, data: &[u8]) -> bool {
        self.buffer.extend_from_slice(data);
        if !self.headers_done {
            let Some(position) = self
                .buffer
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            else {
                return false;
            };
            self.buffer.drain(..position + 4);
            self.headers_done = true;
        }
        loop {
            let Some(total) = client_frame_length(&self.buffer) else {
                return false;
            };
            let frame: Vec<u8> = self.buffer.drain(..total).collect();
            if frame[0] & 0x0f != 0x1 {
                continue;
            }
            let second = frame[1];
            let (mut offset, payload_len) = match second & 0x7f {
                126 => (4, u16::from_be_bytes([frame[2], frame[3]]) as usize),
                127 => {
                    let mut length = [0_u8; 8];
                    length.copy_from_slice(&frame[2..10]);
                    (
                        10,
                        usize::try_from(u64::from_be_bytes(length)).unwrap_or(usize::MAX),
                    )
                }
                length => (2, length as usize),
            };
            let mask = (second & 0x80 != 0).then(|| {
                let key = [
                    frame[offset],
                    frame[offset + 1],
                    frame[offset + 2],
                    frame[offset + 3],
                ];
                offset += 4;
                key
            });
            let payload: Vec<u8> = frame[offset..offset + payload_len]
                .iter()
                .enumerate()
                .map(|(index, byte)| mask.map_or(*byte, |key| *byte ^ key[index % 4]))
                .collect();
            if String::from_utf8_lossy(&payload).contains("hosts.list.request") {
                return true;
            }
        }
    }
}

fn relay_client_direction(
    mut client: TcpStream,
    mut upstream: TcpStream,
    connection: RelayConnection,
    registry: Arc<ManagerConnections>,
) {
    let mut sniffer = ManagerSniffer::new();
    let mut connection = Some(connection);
    let mut buffer = [0_u8; 8192];
    loop {
        match client.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if upstream.write_all(&buffer[..read]).is_err() {
                    break;
                }
                if connection.is_some()
                    && sniffer.sees_manager_request(&buffer[..read])
                    && let Some(connection) = connection.take()
                {
                    registry.register(connection);
                }
            }
        }
    }
    let _ = upstream.shutdown(Shutdown::Both);
}

/// A loopback relay in front of the manager daemon that can pause new connections and cut the
/// manager's own events connection without touching the routed session's connections.
fn start_manager_relay(daemon: String) -> (String, Arc<ManagerConnections>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind manager relay");
    let address = listener
        .local_addr()
        .expect("manager relay address")
        .to_string();
    let connections = Arc::new(ManagerConnections::default());
    let paused = Arc::new(AtomicBool::new(false));
    let registry = connections.clone();
    let pause_flag = paused.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            if pause_flag.load(Ordering::SeqCst) {
                continue;
            }
            let Ok(upstream) = TcpStream::connect(&daemon) else {
                continue;
            };
            let (
                Ok(client_reader),
                Ok(client_writer),
                Ok(client_kill),
                Ok(upstream_reader),
                Ok(upstream_writer),
                Ok(upstream_kill),
            ) = (
                client.try_clone(),
                client.try_clone(),
                client.try_clone(),
                upstream.try_clone(),
                upstream.try_clone(),
                upstream.try_clone(),
            )
            else {
                continue;
            };
            let registry = registry.clone();
            std::thread::spawn(move || {
                relay_client_direction(
                    client_reader,
                    upstream_writer,
                    RelayConnection {
                        client: client_kill,
                        upstream: upstream_kill,
                    },
                    registry,
                );
            });
            std::thread::spawn(move || {
                let mut reader = upstream_reader;
                let mut writer = client_writer;
                let _ = std::io::copy(&mut reader, &mut writer);
                let _ = writer.shutdown(Shutdown::Both);
            });
        }
    });
    (address, connections, paused)
}

#[test]
fn routed_manager_events_reconnect_after_connection_loss() {
    let tokio = test_tokio();
    let manager_home = tempfile::tempdir().expect("manager home");
    std::fs::write(manager_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write manager config");
    let remote_home = tempfile::tempdir().expect("remote home");
    std::fs::write(remote_home.path().join("config.json"), OFFLINE_CONFIG)
        .expect("write remote config");
    let manager = tokio.block_on(start_host(manager_home.path()));
    let manager_address = manager.local_addr().to_string();
    let remote = tokio.block_on(start_host(remote_home.path()));
    let remote_address = remote.local_addr().to_string();

    let (relay, manager_connections, paused) = start_manager_relay(manager_address.clone());
    let bridge_home = tempfile::tempdir().expect("bridge home");
    paseo_core::acquire_pid_lock(
        bridge_home.path(),
        Some(relay.as_str()),
        Some(u64::from(std::process::id())),
    )
    .expect("publish the relay as the bridge home's daemon");
    let handle = bridge::spawn(
        BridgeOptions {
            daemon_launcher: offline_daemon::launcher(),
            home: bridge_home.path().to_path_buf(),
            auto_start_daemon: false,
            connect_timeout: Duration::from_secs(2),
            reconnect_initial: Duration::from_millis(50),
            reconnect_max: Duration::from_millis(200),
            daemon_shutdown_timeout: Duration::from_secs(1),
            usage_reports: false,
        },
        Arc::new(|| {}),
    )
    .expect("bridge thread should start");
    let (manager_id, _) = select_routed_peer(&handle, &remote_address);

    // The non-routed session's events connection also sent a hosts list; the routed session's
    // manager events connection is the second one.
    manager_connections.wait_for_count(2);
    assert!(
        manager_connections.count() >= 2,
        "the routed manager events connection went through the relay"
    );

    // Cut only the manager events connection and keep new connections out while the manager
    // config changes, so the change can only arrive through the refetch on reconnect.
    paused.store(true, Ordering::SeqCst);
    manager_connections.kill_all();
    let mut admin = connect_test_cli(
        &tokio,
        &manager_address,
        manager_home.path(),
        "routed-manager-reconnect-test",
    );
    set_manager_profile(&tokio, &mut admin, "manager-reconnected", false);
    paused.store(false, Ordering::SeqCst);
    manager_connections.wait_for_count(3);
    wait_for_manager_profile(&handle, &manager_id, "manager-reconnected");

    // The resubscribed status stream keeps delivering later manager config changes.
    set_manager_profile(&tokio, &mut admin, "manager-live", true);
    wait_for_manager_profile(&handle, &manager_id, "manager-live");
    tokio.block_on(admin.close());

    handle
        .commands
        .send(BridgeCommand::Shutdown)
        .expect("shut down the bridge");
    handle.done.recv_timeout(WAIT).expect("bridge should stop");
    tokio.block_on(async {
        shutdown_test_host(remote).await;
        shutdown_test_host(manager).await;
    });
}
