//! A directory bootstrap subscription the daemon rejects is retried on the same connection: the
//! bridge reports the rejection, keeps the events connection open, resubscribes with a fresh
//! request id after a bounded backoff, and reaches a ready directory once the daemon accepts.
//!
//! The daemon rejects `fetch_workspaces_request` while its project registry file under the
//! temporary home is malformed (the registry loads lazily and retries the load on every request),
//! so the test controls exactly when the daemon starts accepting the subscription. Every wait is
//! bounded.

use crate::offline_daemon;
use crate::select_host::create_workspace_at;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{ConnectionStatus, ServerInfoRole};
use tempfile::TempDir;
use tokio::time::timeout;

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
}

const TEST_TIMEOUT: Duration = Duration::from_secs(15);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
const WORKSPACE_LIST_UNAVAILABLE: &str = "ワークスペース一覧を取得できません";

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

fn projects_file(home: &Path) -> std::path::PathBuf {
    home.join("projects").join("projects.json")
}

/// Waits for a matching event; any disconnect fails the test, because a rejected directory
/// request must never drop the connection. Returns the matching event and how many workspace
/// list rejections were reported on the way.
fn wait_connected_for(
    events: &Receiver<BridgeEvent>,
    predicate: impl Fn(&BridgeEvent) -> bool,
) -> (BridgeEvent, usize) {
    let deadline = Instant::now() + TEST_TIMEOUT;
    let mut rejections = 0;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bridge event after {rejections} workspace list rejection(s)"
        );
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) if predicate(&event) => return (event, rejections),
            Ok(BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason })) => {
                panic!("the bridge must stay connected, but disconnected: {reason}")
            }
            Ok(BridgeEvent::Error { title, .. }) if title == WORKSPACE_LIST_UNAVAILABLE => {
                rejections += 1;
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("bridge event channel disconnected before the expected event")
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_workspace_subscription_is_retried_until_the_directory_is_ready() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let projects = projects_file(home.path());
    std::fs::create_dir_all(projects.parent().expect("projects directory"))
        .expect("create projects directory");
    std::fs::write(&projects, b"{ not a registry").expect("write malformed project registry");

    let daemon = start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home);

    wait_connected_for(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });
    // The daemon rejects the workspace subscription; the bridge reports it and stays connected.
    let (rejection, _) = wait_connected_for(
        &bridge.events,
        |event| matches!(event, BridgeEvent::Error { title, .. } if title == WORKSPACE_LIST_UNAVAILABLE),
    );
    let BridgeEvent::Error { message, .. } = rejection else {
        unreachable!("the predicate matched an error event");
    };
    assert!(
        message.contains("fetch_workspaces_request"),
        "the rejection names the request: {message}"
    );

    // The daemon accepts from now on; the retried subscription makes the directory ready on the
    // same connection.
    std::fs::write(&projects, b"[]").expect("repair project registry");
    wait_connected_for(
        &bridge.events,
        |event| matches!(event, BridgeEvent::Directory { workspaces } if workspaces.is_empty()),
    );

    assert!(
        bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT),
        "bridge should shut down within its bounded timeout"
    );
    bounded(daemon.shutdown())
        .await
        .expect("test daemon should shut down");
}

/// A host sends at most 200 workspaces at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_longer_than_one_page_is_read_to_its_end() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    let daemon = start_test_daemon(&home).await;
    let address = daemon.local_addr().to_string();
    let created = create_workspace_at(&address, home.path(), "first").await;
    bounded(daemon.shutdown()).await.expect("stop the daemon");
    let registry = home.path().join("projects/workspaces.v2.json");
    let text = std::fs::read_to_string(&registry).expect("workspace registry");
    let mut records: Vec<serde_json::Value> = serde_json::from_str(&text).expect("records");
    let first = records[0].to_string();
    records.extend((1..250).map(|n| {
        let copy = first.replace(&created, &format!("{created}{n:03}"));
        serde_json::from_str(&copy).expect("copied record")
    }));
    std::fs::write(&registry, serde_json::to_vec(&records).unwrap()).expect("write the registry");

    let daemon = start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home);
    let (info, _) = wait_connected_for(&bridge.events, |event| {
        matches!(event, BridgeEvent::ServerInfo(_, ServerInfoRole::Manager))
    });
    let BridgeEvent::ServerInfo(info, _) = info else {
        unreachable!("the predicate matched the server info");
    };
    let (shown, _) = wait_connected_for(&bridge.events, |event| {
        matches!(event, BridgeEvent::Directory { .. })
    });
    assert!(matches!(shown, BridgeEvent::Directory { workspaces } if workspaces.len() == 250));

    // The sidebar reads the hosts that are not shown on their own.
    bridge
        .commands
        .send(BridgeCommand::FetchHostWorkspaceDirectory {
            server_id: info.server_id,
        })
        .expect("read the host's directory");
    let (read, _) = wait_connected_for(&bridge.events, |event| {
        matches!(event, BridgeEvent::HostWorkspaceDirectory { .. })
    });
    let BridgeEvent::HostWorkspaceDirectory { result, .. } = read else {
        unreachable!("the predicate matched the directory");
    };
    assert_eq!(result.expect("directory").workspaces.len(), 250);

    assert!(bridge.shutdown(BRIDGE_SHUTDOWN_TIMEOUT));
    bounded(daemon.shutdown()).await.expect("stop the daemon");
}
