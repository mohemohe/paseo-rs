//! A directory bootstrap subscription the daemon rejects is retried on the same connection: the
//! bridge reports the rejection, keeps the events connection open, resubscribes with a fresh
//! request id after a bounded backoff, and reaches a ready directory once the daemon accepts.
//!
//! The daemon rejects `fetch_workspaces_request` while its project registry file under the
//! temporary home is malformed (the registry loads lazily and retries the load on every request),
//! so the test controls exactly when the daemon starts accepting the subscription. Every wait is
//! bounded.

use crate::offline_daemon;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::ConnectionStatus;
use tempfile::TempDir;
use tokio::time::timeout;

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
}

const TEST_TIMEOUT: Duration = Duration::from_secs(15);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
const WORKSPACE_LIST_UNAVAILABLE: &str = "Workspace list unavailable";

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
            daemon_integrations: offline_daemon::integrations(),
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
