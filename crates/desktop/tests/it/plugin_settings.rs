//! Integration coverage for daemon-backed desktop plugin settings. These tests use only
//! temporary daemon homes, port zero, and bounded waits; no agent process or real `~/.paseo`
//! is involved.

use crate::{offline_daemon, test_paths};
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

/// `paseo_daemon::start_daemon` without the user's `gh` or Claude login.
async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, paseo_daemon::DaemonError> {
    let integrations = offline_daemon::integrations_for(&config.paseo_home);
    paseo_daemon::start_daemon_with_integrations(config, integrations).await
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
        daemon_launcher: offline_daemon::launcher(),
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
async fn catalog_updates_after_install_by_another_client() {
    let home = tempfile::tempdir().unwrap();
    write_plugin_test_config(&home);
    let plugin_root = tempfile::tempdir().unwrap();
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    let daemon = start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home);
    // Consume the initial snapshot before the mutation. No desktop command triggers a refresh.
    wait_for_event(
        &bridge.events,
        |event| matches!(event, BridgeEvent::PluginList { plugins } if plugins.is_empty()),
    );
    let mut other = bounded(DaemonClient::connect(
        &daemon.local_addr().to_string(),
        home.path(),
        Duration::from_secs(5),
        &test_identity(),
    ))
    .await
    .unwrap();
    install_local_plugin(&mut other, &plugin_path).await;
    let installed = wait_for_local_plugin_list(&bridge.events, |plugin| {
        plugin.status == PluginStatus::Running
    });
    assert_eq!(installed.directory, plugin_path);
    bounded(other.close()).await;
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn plugin_notification_reaches_desktop_sink() {
    use paseo_desktop::State;
    use rune::{Env, Runtime};
    use std::sync::Mutex;

    static MESSAGES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let home = tempfile::tempdir().unwrap();
    write_plugin_test_config(&home);
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("local-example");
    let plugin_path = copy_local_plugin(&directory);
    fs::write(
        directory.join("index.server.ts"),
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        export default function contribute(server) {
            const notify = defineRpc({name: "notify", input: z.unknown(), output: z.unknown()});
            server.handle(notify, input => server.notifications.send(input));
            return () => {};
        }"#,
    )
    .unwrap();
    let daemon = start_test_daemon(&home).await;
    let endpoint = daemon.local_addr().to_string();
    let bridge = spawn_test_bridge(&home);
    wait_for_event(&bridge.events, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { .. })
        )
    });

    // Poll the real desktop heartbeat before installing the plugin so this connection is eligible.
    let (incoming, events) = std::sync::mpsc::channel();
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), events);
    state.connection = ConnectionStatus::Connected {
        endpoint: endpoint.clone(),
    };
    state.set_test_notification_sink(|title, body| {
        MESSAGES.lock().unwrap().push((title.into(), body.into()));
    });
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    rt.update(poll);

    let mut admin = bounded(DaemonClient::connect(
        &endpoint,
        home.path(),
        Duration::from_secs(5),
        &test_identity(),
    ))
    .await
    .unwrap();
    assert_eq!(
        admin.server_info().features.as_ref().unwrap()["pluginNotifications"],
        true
    );
    install_local_plugin(&mut admin, &plugin_path).await;
    wait_for_local_plugin_list(&bridge.events, |p| p.status == PluginStatus::Running);
    bounded(admin.invoke_plugin_rpc_output(
        "local-example",
        "notify",
        Some(serde_json::json!({"title": "Build", "body": "完了"})),
    ))
    .await
    .unwrap();
    let event = wait_for_event(&bridge.events, |event| {
        matches!(event, BridgeEvent::PluginNotification(_))
    });
    incoming.send(event).unwrap();
    rt.update(poll);
    assert_eq!(*MESSAGES.lock().unwrap(), [("Build".into(), "完了".into())]);
    bounded(admin.close()).await;
    shutdown_bridge(&bridge);
    shutdown_daemon(daemon).await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn folder_install_approval_global_toggle_and_removal_reach_settings() {
    use paseo_desktop::State;
    use rune::{Env, Runtime};

    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"version":1,"pluginsEnabled":false}"#,
    )
    .unwrap();
    let plugin_root = tempfile::tempdir().unwrap();
    let folder = plugin_root.path().join("local:example");
    let plugin_path = copy_local_plugin(&folder);
    let daemon = start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home);
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), bridge.events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    let wait = |rt: &mut Runtime<State>, ready: fn(&State) -> bool| {
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            rt.update(poll);
            let state = &rt.state;
            assert_eq!(state.plugin_error, None);
            if !state.plugin_busy && ready(state) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "settings timed out: enabled={:?}, plugins={:?}, runtimes={:?}",
                state.plugins_enabled,
                state.plugins,
                state.plugin_runtime_snapshots
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&mut rt, |state| {
        state.is_connected() && state.plugins_enabled == Some(false)
    });
    assert!(rt.state.plugin_registry.is_none());
    rt.state
        .install_plugin_from_folder_with(move || Some(folder));
    wait(&mut rt, |state| {
        state.plugins_enabled == Some(true)
            && state.client_plugins.contains("local-example")
            && state
                .plugins
                .iter()
                .any(|p| p.id == "local-example" && p.status == PluginStatus::Running)
    });
    assert_eq!(rt.state.plugins[0].directory, plugin_path);
    assert_eq!(rt.state.plugin_approval("local-example"), None);
    assert!(rt.state.plugin_runtime_snapshots.is_empty());
    rt.state.set_plugin_approval("local-example", true);
    wait(&mut rt, |state| {
        state.plugin_runtime_snapshots.iter().any(|runtime| {
            runtime.plugin_id == "local-example" && !runtime.command_center_items.is_empty()
        })
    });
    rt.state.set_plugin_approval("local-example", false);
    wait(&mut rt, |state| state.plugin_runtime_snapshots.is_empty());

    rt.state.set_plugins_enabled(false);
    wait(&mut rt, |state| {
        state.plugins_enabled == Some(false)
            && state
                .plugins
                .iter()
                .any(|p| p.enabled && p.status == PluginStatus::Disabled)
    });
    rt.state.set_plugins_enabled(true);
    wait(&mut rt, |state| {
        state.plugins_enabled == Some(true)
            && state
                .plugins
                .iter()
                .any(|p| p.enabled && p.status == PluginStatus::Running)
    });
    assert_eq!(rt.state.plugin_approval("local-example"), Some(false));
    rt.state.pending_plugin_removal = Some("local-example".into());
    rt.state.confirm_plugin_removal();
    wait(&mut rt, |state| state.plugins.is_empty());
    assert_eq!(rt.state.plugin_approval("local-example"), None);
    assert!(Path::new(&plugin_path).is_dir());
    bridge.commands.send(BridgeCommand::Shutdown).unwrap();
    bridge.done.recv_timeout(BRIDGE_SHUTDOWN_TIMEOUT).unwrap();
    shutdown_daemon(daemon).await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn folder_install_shows_execution_approval_prompt_and_allow_starts_client() {
    use paseo_desktop::State;
    use rune::{Env, Runtime};

    let home = tempfile::tempdir().unwrap();
    write_plugin_test_config(&home);
    let plugin_root = tempfile::tempdir().unwrap();
    let folder = plugin_root.path().join("local-example");
    copy_local_plugin(&folder);
    let daemon = start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home);
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), bridge.events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    let wait = |rt: &mut Runtime<State>, ready: &dyn Fn(&State) -> bool| {
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            rt.update(poll);
            if ready(&rt.state) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "approval prompt timed out: connected={} plugins={:?} clients={:?} queue={:?}",
                rt.state.is_connected(),
                rt.state.plugins,
                rt.state.client_plugins,
                rt.state.plugin_approval_request()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&mut rt, &|state| {
        state.is_connected() && state.plugins_enabled == Some(true)
    });
    rt.state
        .install_plugin_from_folder_with(move || Some(folder));
    wait(&mut rt, &|state| {
        state.plugin_approval("local-example").is_none()
            && state
                .plugin_approval_request()
                .is_some_and(|request| request.plugin_id == "local-example")
    });
    assert!(rt.state.plugin_runtime_snapshots.is_empty());
    rt.frame(0.0);
    assert!(rt.find("plugin-execution-approval-dialog").is_some());
    assert!(rt.find("plugin-execution-approval-allow").is_some());
    assert!(rt.find("plugin-execution-approval-decline").is_some());
    rt.click("plugin-execution-approval-allow");
    assert_eq!(rt.state.plugin_approval("local-example"), Some(true));
    assert!(rt.state.plugin_approval_request().is_none());
    assert!(rt.find("plugin-execution-approval-dialog").is_none());
    wait(&mut rt, &|state| {
        state.plugin_runtime_snapshots.iter().any(|runtime| {
            runtime.plugin_id == "local-example" && !runtime.command_center_items.is_empty()
        })
    });
    bridge.commands.send(BridgeCommand::Shutdown).unwrap();
    bridge.done.recv_timeout(BRIDGE_SHUTDOWN_TIMEOUT).unwrap();
    shutdown_daemon(daemon).await;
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

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn paseo_harness_settings_screens_render_in_plugin_page() {
    use paseo_desktop::State;
    use rune::{Env, Runtime};

    let Ok(path) = std::env::var("PASEO_HARNESS_PLUGIN_PATH") else {
        return;
    };
    let path = Path::new(&path);
    if !path.join("paseo-plugin.json").is_file() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        serde_json::json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {
                "paseo-harness": {
                    "source": "directory",
                    "path": path.to_string_lossy(),
                    "enabled": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let daemon = start_test_daemon(&home).await;
    let bridge = spawn_test_bridge(&home);
    let mut state = State::default();
    let poll = bridge::composer_test_channels(&mut state, bridge.commands.clone(), bridge.events);
    let mut rt = Runtime::new(
        state,
        paseo_desktop::view,
        (1280.0, 800.0),
        Env::new(true, 1.0),
    );
    let wait = |rt: &mut Runtime<State>, ready: &dyn Fn(&State) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            rt.update(poll);
            if ready(&rt.state) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for paseo-harness settings: connected={} plugins={:?} clients={:?} runtimes={:?}",
                rt.state.is_connected(),
                rt.state
                    .plugins
                    .iter()
                    .map(|p| (&p.id, p.status, &p.error))
                    .collect::<Vec<_>>(),
                rt.state.client_plugins,
                rt.state
                    .plugin_runtime_snapshots
                    .iter()
                    .map(|r| (
                        &r.plugin_id,
                        &r.error,
                        r.panels
                            .iter()
                            .map(|p| (
                                &p.panel_id,
                                &p.location,
                                &p.title,
                                p.tree.is_some(),
                                &p.error
                            ))
                            .collect::<Vec<_>>()
                    ))
                    .collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&mut rt, &|state| {
        state.is_connected()
            && state.plugins.iter().any(|plugin| {
                plugin.id == "paseo-harness" && plugin.status == PluginStatus::Running
            })
            && state.client_plugins.contains("paseo-harness")
    });
    rt.state.set_plugin_approval("paseo-harness", true);
    wait(&mut rt, &|state| {
        state.plugin_runtime_snapshots.iter().any(|runtime| {
            runtime.plugin_id == "paseo-harness"
                && runtime
                    .panels
                    .iter()
                    .any(|panel| panel.location == "settings" && panel.title == "Runtime")
        })
    });
    rt.frame(0.0);
    if rt.find("onboarding-close").is_some() {
        rt.click("onboarding-close");
        rt.frame(0.0);
    }
    rt.update(|state, _| {
        use paseo_desktop::state::{
            PluginHealthDetail, PluginRegistryDetail, PluginRegistryEntry, PluginReviewDetail,
            PluginRevisionDetail,
        };
        let entry = PluginRegistryEntry {
            id: "supermomonga/paseo-harness".into(),
            title: "Paseo Harness".into(),
            description: "An agent harness built for Paseo.".into(),
            source: "supermomonga/paseo-harness".into(),
            author: Some("supermomonga".into()),
            author_github: Some("supermomonga".into()),
            installs: Some(32),
            version: Some("0.4.0".into()),
            license: Some("MIT".into()),
            requirements_paseo: Some(">=0.18.1".into()),
            categories: vec!["Providers".into()],
            scorecard_health_grade: Some("excellent".into()),
            review_status: Some("passed".into()),
            review_score: Some(4),
            published_at: Some("2026-12-15T00:00:00Z".into()),
            updated_at: Some("2026-12-16T00:00:00Z".into()),
            ..Default::default()
        };
        state.plugin_registry = Some(vec![entry.clone()]);
        state.plugin_registry_details.insert(
            entry.id.clone(),
            Ok(PluginRegistryDetail {
                readme: "# Paseo Harness\n\nAgent harness overview.".into(),
                health: Some(PluginHealthDetail {
                    grade: "excellent".into(),
                    summary: "Well maintained.".into(),
                    signals: Vec::new(),
                }),
                review: Some(PluginReviewDetail {
                    status: "passed".into(),
                    score: 4,
                    platforms: vec!["desktop".into()],
                    ..Default::default()
                }),
                history: vec![PluginRevisionDetail {
                    label: "0.4.0".into(),
                    kind: "npm".into(),
                    published_at: "2026-12-16T00:00:00Z".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        );
        if let Some(plugin) = state
            .plugins
            .iter_mut()
            .find(|plugin| plugin.id == "paseo-harness")
        {
            plugin.registry_id = Some(entry.id);
            plugin.title = "Paseo Harness".into();
            plugin.version = "0.4.0".into();
        }
        state.page = paseo_desktop::state::Page::Settings;
        state.settings_section = paseo_desktop::state::SettingsSection::Plugins;
        state.plugin_page = false;
    });
    rt.frame(0.0);
    rt.click("plugin-select-paseo-harness");
    wait(&mut rt, &|state| {
        state.plugin_runtime_snapshots.iter().any(|runtime| {
            runtime.plugin_id == "paseo-harness"
                && runtime.panels.iter().any(|panel| {
                    panel.location == "settings"
                        && panel.panel_id == "runtime"
                        && panel.tree.is_some()
                })
        })
    });
    rt.frame(0.0);
    for key in [
        "plugin-page-tab-settings",
        "plugin-page-tab-overview",
        "plugin-page-tab-scorecard",
        "plugin-page-tab-updates",
        "plugin-glance-card",
        "plugin-author-card-supermomonga/paseo-harness",
        "plugin-settings-paseo-harness",
        "plugin-settings-tabs",
        "plugin-settings-tab-runtime",
        "plugin-settings-tab-models",
        "plugin-settings-tab-router",
        "plugin-settings-tab-plugins",
    ] {
        assert!(rt.find(key).is_some(), "{key}");
    }
    let texts = rt
        .elements()
        .into_iter()
        .filter_map(|el| el.text)
        .collect::<Vec<_>>();
    assert!(
        texts.iter().any(|text| text.contains("Runtime")),
        "harness Runtime settings should render: {texts:?}"
    );
    rt.click("plugin-page-tab-overview");
    rt.frame(0.0);
    assert!(rt.find("plugin-overview-panel").is_some());
    rt.click("plugin-page-tab-scorecard");
    rt.frame(0.0);
    assert!(rt.find("plugin-scorecard-health").is_some());
    assert!(rt.find("plugin-scorecard-review").is_some());
    rt.click("plugin-page-tab-updates");
    rt.frame(0.0);
    assert!(rt.find("plugin-revisions").is_some());
    rt.click("plugin-page-tab-settings");
    rt.frame(0.0);
    rt.click("plugin-settings-tab-models");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        rt.update(poll);
        rt.frame(0.0);
        if rt
            .elements()
            .iter()
            .any(|el| el.role == "button" && el.label.as_deref() == Some("Add provider"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "Add provider did not render");
        std::thread::sleep(Duration::from_millis(10));
    }
    let add_key = rt
        .elements()
        .into_iter()
        .find(|el| el.role == "button" && el.label.as_deref() == Some("Add provider"))
        .and_then(|el| el.key)
        .expect("Add provider button");
    rt.click(&add_key);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        rt.update(poll);
        rt.frame(0.0);
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|el| el.text).collect();
        if texts.iter().any(|text| text == "What to add")
            && texts.iter().any(|text| text == "API key")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Add provider form did not render: {texts:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let models_revision = |rt: &rune::Runtime<State>| {
        rt.state
            .plugin_runtime_snapshots
            .iter()
            .flat_map(|runtime| runtime.panels.iter())
            .find(|panel| panel.panel_id == "models")
            .and_then(|panel| panel.tree.as_ref().map(|tree| tree.revision))
            .unwrap_or_default()
    };
    let reload_key = rt
        .elements()
        .into_iter()
        .find(|el| el.label.as_deref() == Some("Reload"))
        .and_then(|el| el.key)
        .expect("Reload button");
    let before_reload = models_revision(&rt);
    rt.click(&reload_key);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        rt.update(poll);
        rt.frame(0.0);
        if models_revision(&rt) != before_reload {
            break;
        }
        assert!(Instant::now() < deadline, "Reload did not re-render models");
        std::thread::sleep(Duration::from_millis(10));
    }
    let fold_key = rt
        .elements()
        .into_iter()
        .find(|el| el.label.as_deref() == Some("Customized settings"))
        .and_then(|el| el.key)
        .expect("Customized settings control");
    rt.update(|_, tx| tx.scroll_into_view(fold_key.clone()));
    for _ in 0..30 {
        rt.update(poll);
        rt.frame(1.0 / 60.0);
    }
    rt.click(&fold_key);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        rt.update(poll);
        rt.frame(0.0);
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|el| el.text).collect();
        if texts.iter().any(|text| text == "Base URL")
            && texts.iter().any(|text| text == "Retry policy")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Customized settings did not expand: {texts:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let select_key = rt
        .elements()
        .into_iter()
        .find(|el| {
            el.label
                .as_deref()
                .is_some_and(|label| label.starts_with("Provider: "))
        })
        .and_then(|el| el.key)
        .expect("provider select");
    rt.click(&select_key);
    rt.frame(0.0);
    let option_key = rt
        .elements()
        .into_iter()
        .find(|el| el.label.as_deref() == Some("amazon-bedrock"))
        .and_then(|el| el.key)
        .expect("amazon-bedrock option");
    rt.click(&option_key);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        rt.update(poll);
        rt.frame(0.0);
        let label = rt
            .elements()
            .into_iter()
            .find(|el| {
                el.label
                    .as_deref()
                    .is_some_and(|label| label.starts_with("Provider: "))
            })
            .and_then(|el| el.label);
        if label.as_deref() == Some("Provider: amazon-bedrock") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "provider select did not change: {label:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let input_key = rt
        .elements()
        .into_iter()
        .find(|el| el.role == "textbox" && el.label.as_deref() == Some("API key"))
        .and_then(|el| el.key)
        .expect("API key input");
    rt.update(|_, tx| tx.scroll_into_view(input_key.clone()));
    for _ in 0..30 {
        rt.update(poll);
        rt.frame(1.0 / 60.0);
    }
    rt.click(&input_key);
    rt.frame(0.0);
    assert_eq!(
        rt.presented_focus_key(),
        Some(input_key.as_str()),
        "API key input should focus on click"
    );
    for ch in "sk-test".chars() {
        rt.key(rune::KeyEvent::from(rune::Key::Text(ch.to_string())));
        rt.frame(1.0 / 60.0);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        rt.update(poll);
        rt.frame(0.0);
        let value = rt
            .state
            .plugin_runtime_snapshots
            .iter()
            .flat_map(|runtime| runtime.panels.iter())
            .find(|panel| panel.panel_id == "models")
            .and_then(|panel| panel.tree.as_ref())
            .and_then(|tree| text_input_value(&tree.root, "API key"));
        if value.as_deref() == Some("sk-test") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "typed API key did not reach the plugin: {value:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let close_key = rt
        .elements()
        .into_iter()
        .find(|el| el.role == "button" && el.label.as_deref() == Some("Close"))
        .and_then(|el| el.key)
        .expect("modal close button");
    rt.update(|_, tx| tx.scroll_into_view(close_key.clone()));
    for _ in 0..30 {
        rt.update(poll);
        rt.frame(1.0 / 60.0);
    }
    rt.click(&close_key);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        rt.update(poll);
        rt.frame(1.0 / 60.0);
        let open = rt
            .elements()
            .into_iter()
            .any(|el| !el.exiting && el.text.as_deref() == Some("What to add"));
        if !open {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "modal close did not close the form diagnostics={:?}",
            rt.state
                .plugin_runtime_snapshots
                .iter()
                .flat_map(|r| r.diagnostics.iter().map(|d| (&d.phase, &d.message)))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        rt.state
            .plugin_runtime_snapshots
            .iter()
            .flat_map(|runtime| runtime.panels.iter())
            .all(|panel| panel.error.is_none()),
        "plugin panel errors: {:?}",
        rt.state
            .plugin_runtime_snapshots
            .iter()
            .flat_map(|runtime| runtime.panels.iter())
            .map(|panel| (&panel.panel_id, &panel.error))
            .collect::<Vec<_>>()
    );
    bridge.commands.send(BridgeCommand::Shutdown).unwrap();
    bridge.done.recv_timeout(BRIDGE_SHUTDOWN_TIMEOUT).unwrap();
    shutdown_daemon(daemon).await;
}

fn text_input_value(node: &paseo_plugin_ui::NeutralNode, label: &str) -> Option<String> {
    match node {
        paseo_plugin_ui::NeutralNode::Element {
            component: paseo_plugin_ui::HostComponentKind::TextInput,
            props,
            accessibility_label,
            ..
        } if accessibility_label.as_deref() == Some(label) => props
            .get("value")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        paseo_plugin_ui::NeutralNode::Element { children, .. } => children
            .iter()
            .find_map(|child| text_input_value(child, label)),
        _ => None,
    }
}
