//! Integration coverage for daemon-backed desktop plugin settings. These tests use only
//! temporary daemon homes, port zero, and bounded waits; no agent process or real `~/.paseo`
//! is involved.

#[path = "../../../tests/support/paths.rs"]
mod test_paths;

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use paseo_client::{ClientIdentity, DaemonClient, new_request_id};
use paseo_daemon::{DaemonConfig, DaemonHandle};
use paseo_desktop::bridge::{self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions};
use paseo_desktop::state::{
    ConnectionStatus, PluginActionKind, PluginActionOutcome, PluginInstallation, PluginStatus,
};
use paseo_protocol::{
    NonEmptyString, PluginDirectoryInstallRequestPayload, SessionInboundMessage,
    SessionOutboundMessage,
};
use tempfile::TempDir;
use tokio::time::timeout;

#[path = "support/offline_daemon.rs"]
mod offline_daemon;

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    paseo_daemon::start_daemon_with_integrations(config, offline_daemon::integrations()).await
}

const TEST_TIMEOUT: Duration = Duration::from_secs(6);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn bridge_options(home: &TempDir) -> BridgeOptions {
    BridgeOptions {
        daemon_integrations: offline_daemon::integrations(),
        home: home.path().to_path_buf(),
        auto_start_daemon: false,
        connect_timeout: Duration::from_secs(5),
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

fn write_plugin_test_config(home: &TempDir) {
    let config = serde_json::json!({
        "version": 1,
        "pluginsEnabled": true,
    });
    fs::write(home.path().join("config.json"), config.to_string())
        .expect("write plugin-enabled test config");
}

fn test_identity() -> ClientIdentity {
    ClientIdentity::new(
        paseo_protocol::ClientType::Browser,
        "desktop-plugin-settings-test",
        "0",
        "desktop-plugin-settings-test-client-id",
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

async fn install_local_plugin(client: &mut DaemonClient, plugin_path: &str) {
    let request_id = new_request_id();
    let response = bounded(
        client.request(
            SessionInboundMessage::PluginDirectoryInstall(Box::new(
                PluginDirectoryInstallRequestPayload {
                    request_id: request_id.clone(),
                    path: NonEmptyString::new(plugin_path.to_owned())
                        .expect("copied plugin path is non-empty"),
                    id: None,
                },
            )),
            &request_id,
        ),
    )
    .await
    .expect("directory install request should complete");
    let payload = match response {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => payload,
        other => panic!("expected directory install response, received {other:?}"),
    };
    assert_eq!(payload.request_id, request_id);
    assert_eq!(payload.plugin.id.as_str(), "local-example");
    assert_eq!(payload.plugin.status, paseo_protocol::PluginStatus::Running);
    assert!(payload.plugin.enabled);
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

fn wait_for_action_success(events: &Receiver<BridgeEvent>, action: PluginActionKind) {
    let event = wait_for_event(events, |event| match event {
        BridgeEvent::PluginActionFinished {
            plugin_id,
            action: actual,
            outcome,
        } => {
            plugin_id.as_str() == "local-example"
                && *actual == action
                && matches!(outcome, &PluginActionOutcome::Succeeded)
        }
        _ => false,
    });
    let BridgeEvent::PluginActionFinished { .. } = event else {
        unreachable!()
    };
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bridge_lists_mutates_reloads_and_reads_logs_for_installed_plugin() {
    let home = tempfile::tempdir().expect("temporary daemon home");
    write_plugin_test_config(&home);
    let plugin_root = tempfile::tempdir().expect("temporary plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();

    let mut installer = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(5),
        &test_identity(),
    ))
    .await
    .expect("installer client should connect");
    install_local_plugin(&mut installer, &plugin_path).await;
    bounded(installer.close()).await;

    let bridge = spawn_test_bridge(&home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });

    let initial = wait_for_local_plugin_list(&bridge.events, |plugin| {
        plugin.enabled && plugin.status == PluginStatus::Running
    });
    assert_eq!(initial.id, "local-example");
    assert_eq!(initial.title, "local-example");
    assert_eq!(initial.directory.as_str(), plugin_path.as_str());
    assert!(
        initial.source.starts_with("directory · "),
        "directory source should be shown: {}",
        initial.source
    );
    assert!(initial.error.is_none());

    bridge
        .commands
        .send(BridgeCommand::DisablePlugin {
            plugin_id: "local-example".to_owned(),
        })
        .expect("send disable command");
    wait_for_action_success(&bridge.events, PluginActionKind::Disable);
    wait_for_local_plugin_list(&bridge.events, |plugin| {
        !plugin.enabled && plugin.status == PluginStatus::Disabled
    });

    bridge
        .commands
        .send(BridgeCommand::EnablePlugin {
            plugin_id: "local-example".to_owned(),
        })
        .expect("send enable command");
    wait_for_action_success(&bridge.events, PluginActionKind::Enable);
    wait_for_local_plugin_list(&bridge.events, |plugin| {
        plugin.enabled && plugin.status == PluginStatus::Running
    });

    bridge
        .commands
        .send(BridgeCommand::ReloadPlugin {
            plugin_id: "local-example".to_owned(),
        })
        .expect("send reload command");
    wait_for_action_success(&bridge.events, PluginActionKind::Reload);
    wait_for_local_plugin_list(&bridge.events, |plugin| {
        plugin.enabled && plugin.status == PluginStatus::Running
    });

    bridge
        .commands
        .send(BridgeCommand::FetchPluginLogs {
            plugin_id: "local-example".to_owned(),
        })
        .expect("send plugin logs command");
    let logs = wait_for_event(&bridge.events, |event| match event {
        BridgeEvent::PluginLogsLoaded { plugin_id, entries } => {
            plugin_id.as_str() == "local-example" && entries.len() <= 100
        }
        _ => false,
    });
    let BridgeEvent::PluginLogsLoaded { entries, .. } = logs else {
        unreachable!()
    };
    assert!(entries.len() <= 100);
    assert!(
        entries
            .iter()
            .any(|entry| entry.message.as_str() == "[paseo] Plugin ready"),
        "fixture plugin lifecycle logs should reach the bridge: {entries:?}"
    );

    bridge
        .commands
        .send(BridgeCommand::ReloadPlugin {
            plugin_id: "missing-plugin".to_owned(),
        })
        .expect("send failing reload command");
    let failure = wait_for_event(&bridge.events, |event| match event {
        BridgeEvent::PluginActionFinished {
            plugin_id,
            action,
            outcome,
        } => {
            plugin_id.as_str() == "missing-plugin"
                && *action == PluginActionKind::Reload
                && matches!(outcome, &PluginActionOutcome::Failed { .. })
        }
        _ => false,
    });
    let BridgeEvent::PluginActionFinished {
        outcome: PluginActionOutcome::Failed { code, message },
        ..
    } = failure
    else {
        unreachable!()
    };
    assert_eq!(code.as_deref(), Some("handler_error"));
    assert!(
        message.contains("Plugin is not configured: missing-plugin"),
        "daemon error message should be preserved: {message}"
    );
    wait_for_local_plugin_list(&bridge.events, |plugin| {
        plugin.enabled && plugin.status == PluginStatus::Running
    });

    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}
