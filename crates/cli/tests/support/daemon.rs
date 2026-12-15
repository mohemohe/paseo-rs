use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon_with_integrations};
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
const DAEMON_TIMEOUT: Duration = Duration::from_secs(8);

#[path = "../../../desktop/tests/support/offline_daemon.rs"]
mod offline_daemon;

pub async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    timeout(
        DAEMON_TIMEOUT,
        start_daemon_with_integrations(
            DaemonConfig {
                paseo_home: home.path().to_path_buf(),
                listen: "0".to_owned(),
            },
            offline_daemon::integrations(),
        ),
    )
    .await
    .expect("daemon start should be bounded")
    .expect("daemon should start")
}

pub async fn shutdown_test_daemon(handle: DaemonHandle) {
    timeout(DAEMON_TIMEOUT, handle.shutdown())
        .await
        .expect("daemon shutdown should be bounded")
        .expect("daemon shutdown should succeed");
}
