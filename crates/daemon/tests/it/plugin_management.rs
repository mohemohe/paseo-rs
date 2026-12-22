use crate::{plugin_activity, test_paths};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    PluginLogStream, PluginSourceIdentity, PluginSourceKind, PluginStatus,
    PluginUpdateApplyOutcome, PluginUpdatePreviewOutcome, RpcErrorPayload, SessionOutboundMessage,
    WSOutboundMessage, decode_ws_outbound,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);

type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

fn daemon_config(home: &TempDir) -> DaemonConfig {
    DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }
}

async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(daemon_config(home)))
        .await
        .expect("daemon should start")
}

async fn shutdown_cleanly(handle: DaemonHandle) {
    bounded(handle.shutdown())
        .await
        .expect("daemon shutdown should succeed");
}

async fn connect_client(handle: &DaemonHandle) -> ClientWebSocket {
    let mut client = connect_named_client(handle, "plugin-management-test", true).await;
    send_session_message(&mut client, plugin_activity::subscription()).await;
    assert!(matches!(
        receive_session_message(&mut client).await,
        SessionOutboundMessage::SessionEventsSetSubscriptionResponse { .. }
    ));
    client
}

async fn connect_named_client(handle: &DaemonHandle, id: &str, owned: bool) -> ClientWebSocket {
    let url = format!("ws://{}/ws", handle.local_addr());
    let mut client = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake should succeed")
        .0;
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": id,
            "capabilities": {"owned_subscriptions": owned},
            "clientType": "cli",
            "protocolVersion": 1,
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { .. },
        } => {}
        other => panic!("expected server_info status first, received {other:?}"),
    }
    client
}

async fn send_json(client: &mut ClientWebSocket, value: Value) {
    bounded(client.send(Message::text(value.to_string())))
        .await
        .expect("client write should succeed");
}

async fn send_session_message(client: &mut ClientWebSocket, message: Value) {
    send_json(
        client,
        json!({
            "type": "session",
            "message": message,
        }),
    )
    .await;
}

async fn receive_message(client: &mut ClientWebSocket) -> Message {
    bounded(client.next())
        .await
        .expect("websocket closed before a message arrived")
        .expect("websocket read should succeed")
}

async fn receive_text(client: &mut ClientWebSocket) -> String {
    match receive_message(client).await {
        Message::Text(text) => text.to_string(),
        other => panic!("expected a text message, received {other:?}"),
    }
}

async fn receive_outbound(client: &mut ClientWebSocket) -> WSOutboundMessage {
    let text = receive_text(client).await;
    decode_ws_outbound(&text).expect("server sent a decodable outbound message")
}

async fn receive_session_message(client: &mut ClientWebSocket) -> SessionOutboundMessage {
    match receive_outbound(client).await {
        WSOutboundMessage::Session { message } => message,
        other => panic!("expected a session message, received {other:?}"),
    }
}

async fn receive_session_message_within(
    client: &mut ClientWebSocket,
    limit: Duration,
) -> SessionOutboundMessage {
    let message = timeout(limit, client.next())
        .await
        .expect("timed out waiting for a session message")
        .expect("websocket closed before a message arrived")
        .expect("websocket read should succeed");
    let Message::Text(text) = message else {
        panic!("expected a text message, received {message:?}");
    };
    match decode_ws_outbound(&text).expect("server sent a decodable outbound message") {
        WSOutboundMessage::Session { message } => message,
        other => panic!("expected a session message, received {other:?}"),
    }
}

async fn receive_rpc_error_and_activity(client: &mut ClientWebSocket) -> RpcErrorPayload {
    let payload = match receive_session_message(client).await {
        SessionOutboundMessage::RpcError { payload } => *payload,
        other => panic!("expected rpc_error, received {other:?}"),
    };
    let activity_text = receive_text(client).await;
    let activity: Value =
        serde_json::from_str(&activity_text).expect("activity log should be valid JSON");
    assert_eq!(activity["type"], json!("session"));
    assert_eq!(activity["message"]["type"], json!("activity_log"));
    assert_eq!(activity["message"]["payload"]["type"], json!("error"));
    payload
}

fn write_config(home: &TempDir, config: Value) {
    fs::write(
        home.path().join("config.json"),
        serde_json::to_string_pretty(&config).expect("test config serializes") + "\n",
    )
    .expect("write test config");
}

fn read_config(home: &TempDir) -> Value {
    serde_json::from_str(
        &fs::read_to_string(home.path().join("config.json")).expect("read test config"),
    )
    .expect("test config should remain valid JSON")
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

fn run_git_in(directory: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-c")
        .arg("user.name=Paseo Tests")
        .arg("-c")
        .arg("user.email=paseo@example.test")
        .args(args)
        .current_dir(directory)
        .output()
        .expect("git should run");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn plugin_request(request_type: &str, request_id: &str) -> Value {
    json!({
        "type": request_type,
        "requestId": request_id,
    })
}

fn plugin_id_request(request_type: &str, request_id: &str, plugin_id: &str) -> Value {
    json!({
        "type": request_type,
        "requestId": request_id,
        "pluginId": plugin_id,
    })
}

async fn observe_plugin_event(handle: &DaemonHandle, event: &str) -> (ClientWebSocket, String) {
    let mut observer = connect_named_client(handle, event, true).await;
    send_session_message(
        &mut observer,
        json!({
            "type": "session.events.set_subscription.request",
            "requestId": "subscribe",
            "events": [event],
        }),
    )
    .await;
    let SessionOutboundMessage::SessionEventsSetSubscriptionResponse { payload } =
        receive_session_message(&mut observer).await
    else {
        panic!("expected subscription response");
    };
    (observer, payload.subscription_id.unwrap())
}

async fn expect_status(observer: &mut ClientWebSocket, payload: Value) {
    let message = receive_session_message(observer).await;
    assert_eq!(
        serde_json::to_value(message).unwrap(),
        json!({"type": "status", "payload": payload})
    );
}

// Subscribe afresh so a second runtime transition from an earlier request
// cannot satisfy this assertion. The requesting socket remains unsubscribed
// and must receive only the direct responses checked by the caller.
async fn send_catalog_mutation(
    handle: &DaemonHandle,
    client: &mut ClientWebSocket,
    request: Value,
) {
    send_catalog_mutation_for(handle, client, "local-example", request).await;
}

async fn send_catalog_mutation_for(
    handle: &DaemonHandle,
    client: &mut ClientWebSocket,
    plugin_id: &str,
    request: Value,
) {
    let (mut observer, id) = observe_plugin_event(handle, "status.plugin_catalog_changed").await;
    send_session_message(client, request).await;
    expect_status(
        &mut observer,
        json!({"status": "plugin_catalog_changed", "pluginId": plugin_id, "subscriptionId": id}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_session_receives_untagged_plugin_statuses_without_subscribing() {
    let home = tempfile::tempdir().unwrap();
    write_config(&home, json!({"version": 1, "pluginsEnabled": true}));
    let root = tempfile::tempdir().unwrap();
    let path = copy_local_plugin(&root.path().join("local-example"));
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    let mut legacy = connect_named_client(&handle, "legacy", false).await;
    let mut install = plugin_request("plugin.directory.install.request", "install");
    install["path"] = json!(path);
    send_session_message(&mut client, install).await;
    assert!(matches!(
        receive_session_message(&mut client).await,
        SessionOutboundMessage::PluginDirectoryInstallResponse { .. }
    ));
    let catalog = json!({"status": "plugin_catalog_changed", "pluginId": "local-example"});
    expect_status(&mut legacy, catalog.clone()).await;

    let directory = home.path().join("plugin-settings/local-example");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("preferences.json"), "{}").unwrap();
    send_session_message(
        &mut client,
        plugin_id_request("plugin.remove.request", "remove", "local-example"),
    )
    .await;
    assert!(matches!(
        receive_session_message(&mut client).await,
        SessionOutboundMessage::PluginRemoveResponse { .. }
    ));
    // Additional catalog updates can accompany plugin shutdown.
    loop {
        let SessionOutboundMessage::OtherStatus { payload } =
            receive_session_message(&mut legacy).await
        else {
            panic!("expected plugin status");
        };
        let status = payload.to_value();
        if status != catalog {
            assert_eq!(
                status,
                json!({"status": "plugin_settings_changed", "pluginId": "local-example", "settingsId": "preferences"})
            );
            break;
        }
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_config_fields_reject_the_entire_patch() {
    let home = tempfile::tempdir().unwrap();
    let original = json!({"version": 1, "pluginsEnabled": true});
    write_config(&home, original.clone());
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    for field in ["mcp", "tools", "usage", "plugins"] {
        send_session_message(
            &mut client,
            json!({
                "type": "set_daemon_config_request",
                "requestId": "mixed",
                "config": {"pluginsEnabled": false, (field): false},
            }),
        )
        .await;
        let error = receive_rpc_error_and_activity(&mut client).await;
        assert_eq!(error.request_id, "mixed");
        assert_eq!(
            error.request_type.as_deref(),
            Some("set_daemon_config_request")
        );
        assert_eq!(error.code.as_deref(), Some("handler_error"));
        assert!(error.error.contains(field));
        assert_eq!(read_config(&home), original);
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_toggle_reconciles_running_plugins_and_persists_config() {
    let home = tempfile::tempdir().unwrap();
    write_config(&home, json!({"version": 1, "pluginsEnabled": true}));
    let root = tempfile::tempdir().unwrap();
    let path = copy_local_plugin(&root.path().join("local-example"));
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    let mut install = plugin_request("plugin.directory.install.request", "install");
    install["path"] = json!(path);
    send_catalog_mutation(&handle, &mut client, install).await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => {
            assert_eq!(payload.plugin.status, PluginStatus::Running);
        }
        other => panic!("expected successful install, received {other:?}"),
    }

    let mut disk = read_config(&home);
    disk["pluginsEnabled"] = json!(false);
    write_config(&home, disk.clone());
    send_catalog_mutation(
        &handle,
        &mut client,
        plugin_request("daemon.config.reload.request", "reload"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::DaemonConfigReloadResponse { payload } => {
            assert_eq!(payload.applied_paths, ["pluginsEnabled"]);
            assert!(payload.restart_required_paths.is_empty(), "{payload:?}");
        }
        other => panic!("expected reload response, received {other:?}"),
    }
    // A same-value set must still restart the stopped worker.
    disk["pluginsEnabled"] = json!(true);
    write_config(&home, disk);
    for (enabled, status, last_log) in [
        (true, PluginStatus::Running, "[paseo] Plugin ready"),
        (false, PluginStatus::Disabled, "[paseo] Plugin stopped"),
        (true, PluginStatus::Running, "[paseo] Plugin ready"),
    ] {
        send_catalog_mutation(
            &handle,
            &mut client,
            json!({
                "type": "set_daemon_config_request",
                "requestId": "set",
                "config": {"pluginsEnabled": enabled},
            }),
        )
        .await;
        let updated = match receive_session_message(&mut client).await {
            SessionOutboundMessage::SetDaemonConfigResponse { payload } => {
                assert_eq!(payload.request_id, "set");
                assert_eq!(payload.config["pluginsEnabled"], enabled);
                payload.config
            }
            other => panic!("expected updated config, received {other:?}"),
        };
        let config = read_config(&home);
        assert_eq!(config["pluginsEnabled"], enabled);
        assert_eq!(config["plugins"]["local-example"]["path"], path);
        assert_eq!(config["plugins"]["local-example"]["enabled"], true);

        send_session_message(
            &mut client,
            plugin_request("get_daemon_config_request", "get"),
        )
        .await;
        match receive_session_message(&mut client).await {
            SessionOutboundMessage::GetDaemonConfigResponse { payload } => {
                assert_eq!(payload.request_id, "get");
                assert_eq!(payload.config, updated);
                assert!(payload.config["mcp"].is_object());
            }
            other => panic!("expected current config, received {other:?}"),
        }

        send_session_message(&mut client, plugin_request("plugin.list.request", "list")).await;
        match receive_session_message(&mut client).await {
            SessionOutboundMessage::PluginListResponse { payload } => {
                assert_eq!(payload.plugins.len(), 1);
                assert_eq!(payload.plugins[0].status, status);
                assert!(payload.plugins[0].enabled);
            }
            other => panic!("expected plugin list, received {other:?}"),
        }
        send_session_message(
            &mut client,
            plugin_id_request("plugin.logs.get.request", "logs", "local-example"),
        )
        .await;
        match receive_session_message(&mut client).await {
            SessionOutboundMessage::PluginLogsGetResponse { payload } => {
                assert_eq!(payload.entries.last().unwrap().message, last_log);
            }
            other => panic!("expected runtime logs, received {other:?}"),
        }
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_requests_report_validation_and_transport_errors_without_network() {
    let home = tempfile::tempdir().unwrap();
    let registry_base = std::env::var("PASEO_PLUGIN_REGISTRY")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://plugins.paseo.sh".to_owned())
        .trim_end_matches('/')
        .to_owned();
    let registry_host = registry_base
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next())
        .filter(|host| !host.is_empty())
        .unwrap_or("plugins.paseo.sh")
        .to_owned();
    let mut registries = serde_json::Map::new();
    registries.insert(
        registry_host,
        json!({"authorization": "Bearer invalid\nheader"}),
    );
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginRegistries": registries,
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    let mut invalid_get = plugin_request("plugin.registry.get.request", "get-invalid");
    invalid_get["id"] = json!("INVALID");
    let mut valid_get = plugin_request("plugin.registry.get.request", "get-valid");
    valid_get["id"] = json!("acme/example");
    let cases = [
        (
            plugin_request("plugin.registry.list.request", "list"),
            format!(
                "Request failed: Could not reach plugin registry {registry_base}/index.json. Retry later."
            ),
        ),
        (
            invalid_get,
            "Request failed: Invalid plugin registry ID: INVALID".to_owned(),
        ),
        (
            valid_get,
            format!(
                "Request failed: Could not reach plugin registry {registry_base}/plugins/acme/example.json. Retry later."
            ),
        ),
    ];
    for (request, expected_error) in cases {
        send_session_message(&mut client, request.clone()).await;
        let error = receive_rpc_error_and_activity(&mut client).await;
        assert_eq!(error.request_id, request["requestId"]);
        assert_eq!(error.request_type.as_deref(), request["type"].as_str());
        assert_eq!(error.code.as_deref(), Some("handler_error"));
        assert_eq!(error.error, expected_error);
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_plugin_keeps_the_daemon_from_running_without_it() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let plugin = root.path().join("local-example");
    let path = copy_local_plugin(&plugin);
    let source = |required: bool| json!({"source": "directory", "path": path, "enabled": true, "required": required});
    let write = |enabled: bool, required: bool| {
        write_config(
            &home,
            json!({"version": 1, "pluginsEnabled": enabled, "plugins": {"local-example": source(required)}}),
        )
    };
    write(false, true);
    let error = bounded(start_daemon(daemon_config(&home)))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("because plugins are disabled: local-example")
            && error.contains("paseo plugin unrequire local-example --offline"),
        "{error}"
    );

    write(true, false);
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    let set_required = |required: bool| {
        let mut request =
            plugin_id_request("plugin.set_required.request", "require", "local-example");
        request["required"] = json!(required);
        request
    };
    // Plugins start in the background when none is required.
    let plugin_item = loop {
        send_session_message(&mut client, set_required(true)).await;
        match receive_session_message(&mut client).await {
            SessionOutboundMessage::PluginSetRequiredResponse { payload } => break payload.plugin,
            SessionOutboundMessage::RpcError { payload } => {
                assert!(payload.error.contains("fix and reload it first"));
                receive_text(&mut client).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            other => panic!("expected a required plugin, received {other:?}"),
        }
    };
    assert_eq!(plugin_item.required, Some(true));
    assert_eq!(
        read_config(&home)["plugins"]["local-example"]["required"],
        true
    );

    // Only the plugin commands may change it from here on.
    for (config, expected) in [
        (
            json!({"pluginsEnabled": false}),
            "Cannot disable plugins while required plugins are enabled",
        ),
        (
            json!({"plugins": {"local-example": source(false)}}),
            "use plugin.set_required instead",
        ),
        (json!({"plugins": {}}), "use plugin.set_required instead"),
    ] {
        send_session_message(
            &mut client,
            json!({"type": "set_daemon_config_request", "requestId": "set", "config": config}),
        )
        .await;
        let error = receive_rpc_error_and_activity(&mut client).await.error;
        assert!(error.contains(expected), "{error}");
    }

    // An edit of config.json does not free the running daemon from its plugin either.
    write(false, false);
    for request in [
        plugin_request("daemon.config.reload.request", "reload-config"),
        json!({"type": "set_daemon_config_request", "requestId": "set", "config": {"usage": {"enabled": false}}}),
    ] {
        send_session_message(&mut client, request).await;
        let error = match receive_session_message(&mut client).await {
            SessionOutboundMessage::RpcError { payload } => payload.error,
            other => panic!("expected a refusal, received {other:?}"),
        };
        assert!(
            error.contains("Cannot disable plugins while required plugins are enabled"),
            "{error}"
        );
    }
    // The refused patch also writes an activity log.
    receive_text(&mut client).await;
    write(true, false);

    // A plugin that no longer builds keeps running; one that fails to start stops the daemon.
    let reload = || plugin_id_request("plugin.reload.request", "reload", "local-example");
    fs::write(plugin.join("index.server.ts"), "export default (").unwrap();
    send_session_message(&mut client, reload()).await;
    receive_rpc_error_and_activity(&mut client).await;
    send_session_message(&mut client, plugin_request("plugin.list.request", "list")).await;
    let SessionOutboundMessage::PluginListResponse { payload } =
        receive_session_message(&mut client).await
    else {
        panic!("expected the plugin list");
    };
    assert_eq!(payload.plugins[0].status, PluginStatus::Running);
    fs::write(
        plugin.join("index.server.ts"),
        "export default function contribute() { throw new Error(\"broken plugin\"); }",
    )
    .unwrap();
    send_session_message(&mut client, reload()).await;
    let fatal = bounded(handle.wait_fatal()).await;
    assert!(
        fatal.contains("Required plugin \"local-example\" stopped unexpectedly")
            && fatal.contains("broken plugin"),
        "{fatal}"
    );
    bounded(handle.wait_for_teardown()).await;
    shutdown_cleanly(handle).await;

    write(true, true);
    let error = bounded(start_daemon(daemon_config(&home)))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Required plugin failed to start: local-example (")
            && error.contains("broken plugin"),
        "{error}"
    );
    assert!(!home.path().join("paseo.pid").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_plugin_lifecycle_persists_config_logs_and_removes_settings() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    let mut inspect = plugin_request("plugin.directory.inspect.request", "inspect-1");
    inspect["path"] = json!(plugin_path);
    send_session_message(&mut client, inspect).await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginDirectoryInspectResponse { payload } => {
            assert_eq!(payload.request_id, "inspect-1");
            assert_eq!(payload.id.as_str(), "local-example");
        }
        other => panic!("expected directory inspect response, received {other:?}"),
    }

    let mut install = plugin_request("plugin.directory.install.request", "install-1");
    install["path"] = json!(plugin_path);
    send_session_message(&mut client, install).await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => {
            assert_eq!(payload.request_id, "install-1");
            assert_eq!(payload.plugin.id.as_str(), "local-example");
            assert_eq!(payload.plugin.path, plugin_path);
            assert!(payload.plugin.enabled);
            assert_eq!(payload.plugin.status, PluginStatus::Running);
        }
        other => panic!("expected directory install response, received {other:?}"),
    }

    let config = read_config(&home);
    assert_eq!(
        config["plugins"]["local-example"]["source"],
        json!("directory")
    );
    assert_eq!(
        config["plugins"]["local-example"]["path"],
        json!(plugin_path)
    );
    assert_eq!(config["plugins"]["local-example"]["enabled"], json!(true));

    send_session_message(&mut client, plugin_request("plugin.list.request", "list-1")).await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginListResponse { payload } => {
            assert_eq!(payload.request_id, "list-1");
            assert_eq!(payload.plugins.len(), 1);
            let plugin = &payload.plugins[0];
            assert_eq!(plugin.id.as_str(), "local-example");
            assert_eq!(plugin.status, PluginStatus::Running);
            assert!(plugin.installation.is_some());
        }
        other => panic!("expected plugin list response, received {other:?}"),
    }

    send_session_message(
        &mut client,
        plugin_id_request("plugin.logs.get.request", "logs-1", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginLogsGetResponse { payload } => {
            assert_eq!(payload.request_id, "logs-1");
            assert_eq!(payload.entries.len(), 2);
            assert_eq!(
                payload
                    .entries
                    .iter()
                    .map(|entry| entry.sequence)
                    .collect::<Vec<_>>(),
                vec![1, 2]
            );
            assert!(
                payload
                    .entries
                    .iter()
                    .all(|entry| entry.stream == PluginLogStream::Stdout)
            );
            assert_eq!(
                payload
                    .entries
                    .iter()
                    .map(|entry| entry.message.as_str())
                    .collect::<Vec<_>>(),
                vec!["[paseo] Loading plugin", "[paseo] Plugin ready"]
            );
        }
        other => panic!("expected plugin logs response, received {other:?}"),
    }

    send_catalog_mutation(
        &handle,
        &mut client,
        plugin_id_request("plugin.disable.request", "disable-1", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginDisableResponse { payload } => {
            assert_eq!(payload.request_id, "disable-1");
            assert!(!payload.plugin.enabled);
            assert_eq!(payload.plugin.status, PluginStatus::Disabled);
        }
        other => panic!("expected plugin disable response, received {other:?}"),
    }
    assert_eq!(
        read_config(&home)["plugins"]["local-example"]["enabled"],
        json!(false)
    );

    send_catalog_mutation(
        &handle,
        &mut client,
        plugin_id_request("plugin.enable.request", "enable-1", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginEnableResponse { payload } => {
            assert_eq!(payload.request_id, "enable-1");
            assert!(payload.plugin.enabled);
            assert_eq!(payload.plugin.status, PluginStatus::Running);
        }
        other => panic!("expected plugin enable response, received {other:?}"),
    }
    assert_eq!(
        read_config(&home)["plugins"]["local-example"]["enabled"],
        json!(true)
    );

    send_session_message(
        &mut client,
        plugin_id_request("plugin.logs.get.request", "logs-2", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginLogsGetResponse { payload } => {
            assert_eq!(payload.entries.len(), 6);
            assert_eq!(
                payload
                    .entries
                    .iter()
                    .map(|entry| entry.message.as_str())
                    .collect::<Vec<_>>(),
                vec![
                    "[paseo] Loading plugin",
                    "[paseo] Plugin ready",
                    "[paseo] Stopping plugin",
                    "[paseo] Plugin stopped",
                    "[paseo] Loading plugin",
                    "[paseo] Plugin ready",
                ]
            );
        }
        other => panic!("expected plugin logs response, received {other:?}"),
    }

    let settings_directory = home.path().join("plugin-settings").join("local-example");
    fs::create_dir_all(&settings_directory).expect("create plugin settings directory");
    fs::write(settings_directory.join("preferences.json"), "{}").expect("write plugin settings");

    let (mut settings, id) = observe_plugin_event(&handle, "status.plugin_settings_changed").await;
    send_catalog_mutation(
        &handle,
        &mut client,
        plugin_id_request("plugin.remove.request", "remove-1", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginRemoveResponse { payload } => {
            assert_eq!(payload.request_id, "remove-1");
        }
        other => panic!("expected plugin remove response, received {other:?}"),
    }

    let config = read_config(&home);
    assert!(
        config["plugins"]
            .as_object()
            .is_some_and(|plugins| !plugins.contains_key("local-example")),
        "remove should delete the plugin config entry: {config}"
    );
    assert!(!settings_directory.exists());
    expect_status(
        &mut settings,
        json!({
            "status": "plugin_settings_changed",
            "pluginId": "local-example",
            "settingsId": "preferences",
            "subscriptionId": id,
        }),
    )
    .await;

    send_session_message(&mut client, plugin_request("plugin.list.request", "list-2")).await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginListResponse { payload } => {
            assert!(payload.plugins.is_empty());
        }
        other => panic!("expected plugin list response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_rejects_symlinked_plugin_settings_root_without_touching_target() {
    use std::os::unix::fs::symlink;

    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = plugin_root.path().join("configured-plugin");
    fs::create_dir(&plugin_path).expect("create configured plugin directory");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": false,
            "plugins": {
                "local-example": {
                    "source": "directory",
                    "path": plugin_path,
                    "enabled": true,
                },
            },
        }),
    );
    let outside = tempfile::tempdir().expect("temp outside settings target");
    let outside_settings = outside.path().join("local-example");
    fs::create_dir_all(&outside_settings).expect("create outside plugin settings directory");
    let marker = outside_settings.join("marker");
    fs::write(&marker, "do not delete").expect("write outside marker");
    symlink(outside.path(), home.path().join("plugin-settings"))
        .expect("symlink plugin settings root");

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    send_session_message(
        &mut client,
        plugin_id_request(
            "plugin.remove.request",
            "remove-symlink-root-1",
            "local-example",
        ),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "remove-symlink-root-1");
    assert_eq!(error.request_type.as_deref(), Some("plugin.remove.request"));
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert!(
        error
            .error
            .contains("plugin settings root is not a real directory"),
        "remove should report the unsafe settings root: {}",
        error.error
    );

    assert_eq!(
        fs::read_to_string(&marker).expect("outside marker should remain"),
        "do not delete"
    );
    assert!(
        fs::symlink_metadata(home.path().join("plugin-settings"))
            .expect("plugin settings root symlink should remain")
            .file_type()
            .is_symlink()
    );
    let config = read_config(&home);
    assert!(
        config["plugins"]
            .as_object()
            .is_some_and(|plugins| !plugins.contains_key("local-example")),
        "remove should still delete the plugin config entry: {config}"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_install_directory_variant_installs_with_custom_id() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": false,
        }),
    );
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.install.request",
            "requestId": "source-install-1",
            "source": plugin_path,
            "id": "custom-copy",
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginSourceInstallResponse { payload } => {
            assert_eq!(payload.request_id, "source-install-1");
            assert_eq!(payload.plugin.id.as_str(), "custom-copy");
            assert!(payload.plugin.enabled);
            assert_eq!(payload.plugin.status, PluginStatus::Disabled);
        }
        other => panic!("expected source install response, received {other:?}"),
    }

    let config = read_config(&home);
    assert_eq!(
        config["plugins"]["custom-copy"]["source"],
        json!("directory")
    );
    assert_eq!(config["plugins"]["custom-copy"]["path"], json!(plugin_path));
    assert_eq!(config["plugins"]["custom-copy"]["enabled"], json!(true));

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_get_returns_empty_entries_for_configured_unstarted_plugin() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = plugin_root.path().join("configured-plugin");
    fs::create_dir(&plugin_path).expect("create configured plugin directory");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": false,
            "plugins": {
                "local-example": {
                    "source": "directory",
                    "path": plugin_path,
                    "enabled": true,
                },
            },
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        plugin_id_request("plugin.logs.get.request", "logs-empty-1", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginLogsGetResponse { payload } => {
            assert_eq!(payload.request_id, "logs-empty-1");
            assert_eq!(payload.plugin_id.as_str(), "local-example");
            assert!(payload.entries.is_empty());
        }
        other => panic!("expected plugin logs response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_manifest_returns_rpc_error_without_writing_config() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let plugin_root = tempfile::tempdir().expect("temp invalid plugin root");
    let plugin_path = plugin_root.path().join("invalid-plugin");
    fs::create_dir_all(&plugin_path).expect("create invalid plugin directory");
    fs::write(plugin_path.join("paseo-plugin.json"), "{not json")
        .expect("write invalid plugin manifest");
    let initial_config =
        fs::read_to_string(home.path().join("config.json")).expect("read initial test config");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.directory.install.request",
            "requestId": "invalid-install-1",
            "path": plugin_path,
        }),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "invalid-install-1");
    assert_eq!(
        error.request_type.as_deref(),
        Some("plugin.directory.install.request")
    );
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert!(
        error.error.starts_with("Request failed: "),
        "handler error should use the upstream prefix: {}",
        error.error
    );

    assert_eq!(
        fs::read_to_string(home.path().join("config.json")).expect("read unchanged test config"),
        initial_config
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_install_invalid_source_returns_rpc_error() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.install.request",
            "requestId": "remote-install-1",
            "source": "not-a-source/extra/more",
        }),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "remote-install-1");
    assert_eq!(
        error.request_type.as_deref(),
        Some("plugin.source.install.request")
    );
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert!(error.error.contains(
        "Plugin source is neither an existing directory nor a Git URL: not-a-source/extra/more"
    ));
    assert!(!read_config(&home)["plugins"].is_object());

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_config_is_reported_and_left_untouched() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let malformed = "{not json";
    fs::write(home.path().join("config.json"), malformed).expect("write malformed config");
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        plugin_request("plugin.list.request", "malformed-list-1"),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "malformed-list-1");
    assert_eq!(error.request_type.as_deref(), Some("plugin.list.request"));
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert!(
        error.error.contains("[Config] Invalid JSON"),
        "config parse error should be surfaced: {}",
        error.error
    );
    assert_eq!(
        fs::read_to_string(home.path().join("config.json")).expect("read malformed config"),
        malformed
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_inspection_only_requires_a_valid_manifest() {
    let home = tempfile::tempdir().unwrap();
    write_config(&home, json!({"version": 1, "pluginsEnabled": true}));
    let plugin = tempfile::tempdir().unwrap();
    let manifest = plugin.path().join("paseo-plugin.json");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    let inspect = |id: &str| {
        json!({
            "type": "plugin.directory.inspect.request",
            "requestId": id,
            "path": plugin.path(),
        })
    };
    for id in ["missing-manifest", "invalid-manifest"] {
        if id == "invalid-manifest" {
            fs::write(&manifest, "{").unwrap();
        }
        send_session_message(&mut client, inspect(id)).await;
        let error = receive_rpc_error_and_activity(&mut client).await;
        assert_eq!(error.request_id, id);
        assert_eq!(error.code.as_deref(), Some("handler_error"));
    }
    fs::write(
        manifest,
        r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    for (id, source) in [
        ("missing-entry", None),
        ("syntax-error", Some("export default (")),
        (
            "missing-import",
            Some("import './server/missing'; export default () => {};"),
        ),
    ] {
        if let Some(source) = source {
            fs::write(plugin.path().join("index.server.ts"), source).unwrap();
        }
        send_session_message(&mut client, inspect(id)).await;
        match receive_session_message(&mut client).await {
            SessionOutboundMessage::PluginDirectoryInspectResponse { payload } => {
                assert_eq!(payload.request_id, id);
                assert_eq!(payload.id.as_str(), "local-example");
            }
            other => panic!("expected inspection response, received {other:?}"),
        }
    }
    drop(client);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_install_git_repository_tracks_installation_and_removes() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let repo_root = tempfile::tempdir().expect("temp git repository root");
    let repo = repo_root.path().join("repo");
    fs::create_dir_all(&repo).expect("create repository directory");
    run_git_in(&repo, &["init", "-q", "-b", "main"]);
    fs::write(
        repo.join("paseo-plugin.json"),
        serde_json::to_string(&json!({
            "id": "managed-git",
            "requirements": {"paseo": ">=0.8.0"},
        }))
        .unwrap(),
    )
    .expect("write plugin manifest");
    fs::write(
        repo.join("index.server.ts"),
        "export default function contribute() { return () => {}; }\n",
    )
    .expect("write plugin entry");
    run_git_in(&repo, &["add", "-A"]);
    run_git_in(&repo, &["commit", "-qm", "initial"]);
    let commit = run_git_in(&repo, &["rev-parse", "HEAD"]);
    let remote = format!("file://{}", repo.to_string_lossy());

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.install.request",
            "requestId": "git-install-1",
            "source": remote,
            "id": "managed-git",
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginSourceInstallResponse { payload } => {
            assert_eq!(payload.request_id, "git-install-1");
            assert_eq!(payload.plugin.id.as_str(), "managed-git");
            assert!(payload.plugin.enabled);
            assert_eq!(payload.plugin.status, PluginStatus::Running);
            assert_eq!(payload.plugin.source, Some(PluginSourceKind::Git));
            assert_eq!(payload.plugin.remote.as_deref(), Some(remote.as_str()));
            assert_eq!(payload.plugin.commit.as_deref(), Some(commit.as_str()));
            let installation = payload.plugin.installation.expect("installation identity");
            assert_eq!(
                installation.identity,
                PluginSourceIdentity::Git {
                    remote: remote.clone(),
                    plugin_path: ".".into(),
                    registry: None,
                }
            );
            assert_eq!(
                installation.current_revision.as_deref(),
                Some(commit.as_str())
            );
        }
        other => panic!("expected source install response, received {other:?}"),
    }

    let config = read_config(&home);
    assert_eq!(
        config["plugins"]["managed-git"]["source"],
        json!("directory")
    );
    assert_eq!(config["plugins"]["managed-git"]["enabled"], json!(true));
    let installed_path = config["plugins"]["managed-git"]["path"]
        .as_str()
        .expect("configured installation path")
        .to_owned();
    assert!(
        installed_path.starts_with(&format!("{}/plugins/managed-git/", home.path().display())),
        "unexpected installation path: {installed_path}"
    );
    assert!(
        Path::new(&installed_path)
            .join("paseo-plugin.json")
            .is_file()
    );
    let records: Value = serde_json::from_str(
        &fs::read_to_string(home.path().join("plugins/sources.json"))
            .expect("read managed source records"),
    )
    .expect("records should be valid JSON");
    assert_eq!(
        records["managed-git"],
        json!({"kind": "git", "remote": remote})
    );

    send_session_message(
        &mut client,
        plugin_request("plugin.list.request", "list-git"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginListResponse { payload } => {
            assert_eq!(payload.plugins.len(), 1);
            let plugin = &payload.plugins[0];
            assert_eq!(plugin.source, Some(PluginSourceKind::Git));
            assert_eq!(plugin.remote.as_deref(), Some(remote.as_str()));
            assert_eq!(plugin.commit.as_deref(), Some(commit.as_str()));
            let installation = plugin.installation.as_ref().expect("installation identity");
            assert_eq!(
                installation.current_revision.as_deref(),
                Some(commit.as_str())
            );
        }
        other => panic!("expected plugin list response, received {other:?}"),
    }

    send_catalog_mutation_for(
        &handle,
        &mut client,
        "managed-git",
        plugin_id_request("plugin.remove.request", "remove-git", "managed-git"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginRemoveResponse { payload } => {
            assert_eq!(payload.request_id, "remove-git");
        }
        other => panic!("expected plugin remove response, received {other:?}"),
    }
    let config = read_config(&home);
    assert!(
        config["plugins"]
            .as_object()
            .is_some_and(|plugins| !plugins.contains_key("managed-git")),
        "remove should delete the managed plugin config entry: {config}"
    );
    assert!(!home.path().join("plugins/managed-git").exists());
    let records: Value = serde_json::from_str(
        &fs::read_to_string(home.path().join("plugins/sources.json"))
            .expect("read managed source records"),
    )
    .expect("records should be valid JSON");
    assert!(records.get("managed-git").is_none());

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_update_preview_and_apply_replaces_git_installation() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let repo_root = tempfile::tempdir().expect("temp git repository root");
    let repo = repo_root.path().join("repo");
    fs::create_dir_all(&repo).expect("create repository directory");
    run_git_in(&repo, &["init", "-q", "-b", "main"]);
    fs::write(
        repo.join("paseo-plugin.json"),
        serde_json::to_string(&json!({
            "id": "managed-git",
            "requirements": {"paseo": ">=0.8.0"},
        }))
        .unwrap(),
    )
    .expect("write plugin manifest");
    fs::write(
        repo.join("index.server.ts"),
        "export default function contribute() { return () => {}; }\n",
    )
    .expect("write plugin entry");
    run_git_in(&repo, &["add", "-A"]);
    run_git_in(&repo, &["commit", "-qm", "initial"]);
    let initial_commit = run_git_in(&repo, &["rev-parse", "HEAD"]);
    let remote = format!("file://{}", repo.to_string_lossy());

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.install.request",
            "requestId": "git-install",
            "source": remote,
            "id": "managed-git",
        }),
    )
    .await;
    assert!(matches!(
        receive_session_message(&mut client).await,
        SessionOutboundMessage::PluginSourceInstallResponse { .. }
    ));
    let installed_config = read_config(&home);
    let old_path = installed_config["plugins"]["managed-git"]["path"]
        .as_str()
        .expect("installed plugin path")
        .to_owned();

    fs::write(
        repo.join("index.server.ts"),
        "export default function contribute() { return () => 'updated'; }\n",
    )
    .expect("update plugin entry");
    run_git_in(&repo, &["add", "-A"]);
    run_git_in(&repo, &["commit", "-qm", "update"]);
    let new_commit = run_git_in(&repo, &["rev-parse", "HEAD"]);
    assert_ne!(new_commit, initial_commit);

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.update.preview.request",
            "requestId": "preview-1",
            "pluginId": "managed-git",
        }),
    )
    .await;
    let proposal = match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginUpdatePreviewResponse { payload } => {
            assert_eq!(payload.request_id, "preview-1");
            assert_eq!(payload.plugins.len(), 1);
            let preview = &payload.plugins[0];
            assert_eq!(preview.id.as_str(), "managed-git");
            assert_eq!(preview.outcome, PluginUpdatePreviewOutcome::Update);
            let current = preview.current.as_ref().expect("current installation");
            assert_eq!(current["currentRevision"], json!(initial_commit));
            assert_eq!(current["identity"]["kind"], json!("git"));
            assert_eq!(current["identity"]["remote"], json!(remote));
            assert_eq!(
                preview.target,
                Some(json!({"kind": "git", "commit": new_commit}))
            );
            assert_eq!(preview.links, json!([]));
            let proposal = preview.proposal.clone().expect("update proposal");
            assert_eq!(proposal["id"], json!("managed-git"));
            assert_eq!(proposal["expected"]["revision"], json!(initial_commit));
            let old_version_root = Path::new(&old_path)
                .parent()
                .expect("git checkout lives under its version root")
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                proposal["expected"]["installationRoot"],
                json!(old_version_root)
            );
            assert_eq!(
                proposal["target"],
                json!({"kind": "git", "commit": new_commit})
            );
            proposal
        }
        other => panic!("expected update preview response, received {other:?}"),
    };

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.update.apply.request",
            "requestId": "apply-1",
            "proposals": [proposal],
        }),
    )
    .await;
    let new_path = match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginUpdateApplyResponse { payload } => {
            assert_eq!(payload.request_id, "apply-1");
            assert_eq!(payload.plugins.len(), 1);
            let result = &payload.plugins[0];
            assert_eq!(result.id.as_str(), "managed-git");
            assert_eq!(result.outcome, PluginUpdateApplyOutcome::Updated);
            assert!(result.error.is_none());
            assert!(
                result.warning.is_none(),
                "unexpected warning: {:?}",
                result.warning
            );
            let updated_config = read_config(&home);
            let new_path = updated_config["plugins"]["managed-git"]["path"]
                .as_str()
                .expect("updated plugin path")
                .to_owned();
            let plugin: paseo_protocol::PluginListItem =
                serde_json::from_value(result.plugin.clone().expect("updated plugin item"))
                    .expect("updated plugin item decodes");
            assert_eq!(plugin.status, PluginStatus::Running);
            assert_eq!(plugin.source, Some(PluginSourceKind::Git));
            assert_eq!(plugin.remote.as_deref(), Some(remote.as_str()));
            assert_eq!(plugin.commit.as_deref(), Some(new_commit.as_str()));
            assert_eq!(plugin.path, new_path);
            let installation = plugin.installation.expect("installation identity");
            assert_eq!(
                installation.current_revision.as_deref(),
                Some(new_commit.as_str())
            );
            new_path
        }
        other => panic!("expected update apply response, received {other:?}"),
    };
    assert_ne!(new_path, old_path);
    assert!(
        new_path.starts_with(&format!("{}/plugins/managed-git/", home.path().display())),
        "unexpected updated installation path: {new_path}"
    );
    assert!(!Path::new(&old_path).exists());
    assert!(Path::new(&new_path).join("paseo-plugin.json").is_file());
    assert_eq!(
        fs::read_to_string(Path::new(&new_path).join("index.server.ts")).unwrap(),
        "export default function contribute() { return () => 'updated'; }\n"
    );
    let records: Value = serde_json::from_str(
        &fs::read_to_string(home.path().join("plugins/sources.json"))
            .expect("read managed source records"),
    )
    .expect("records should be valid JSON");
    assert_eq!(
        records["managed-git"],
        json!({"kind": "git", "remote": remote})
    );

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.update.preview.request",
            "requestId": "preview-2",
            "pluginId": "managed-git",
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginUpdatePreviewResponse { payload } => {
            assert_eq!(payload.request_id, "preview-2");
            let preview = &payload.plugins[0];
            assert_eq!(preview.outcome, PluginUpdatePreviewOutcome::Current);
            assert!(preview.proposal.is_none());
            assert_eq!(
                preview.current.as_ref().unwrap()["currentRevision"],
                json!(new_commit)
            );
        }
        other => panic!("expected second update preview response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_install_rejects_invalid_npm_and_registry_requests_without_network() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    let cases = [
        (
            "npm-ref",
            json!({
                "type": "plugin.source.install.request",
                "requestId": "npm-ref",
                "source": "npm:demo-plugin@1.0.0",
                "ref": "main",
            }),
            "Plugin --ref is only valid for Git sources; use npm:package@version for npm",
        ),
        (
            "npm-invalid",
            json!({
                "type": "plugin.source.install.request",
                "requestId": "npm-invalid",
                "source": "npm:INVALID",
            }),
            "Invalid npm plugin source: npm:INVALID.",
        ),
        (
            "registry-ref",
            json!({
                "type": "plugin.source.install.request",
                "requestId": "registry-ref",
                "source": "acme/example",
                "ref": "main",
            }),
            "Registry installs pin the reviewed revision. Drop --ref, or install from an explicit github:owner/repository source to choose a revision.",
        ),
        (
            "registry-path",
            json!({
                "type": "plugin.source.install.request",
                "requestId": "registry-path",
                "source": "acme/example",
                "pluginPath": "nested",
            }),
            "Registry sources use their reviewed artifact path and revision",
        ),
    ];
    for (request_id, request, expected) in cases {
        send_session_message(&mut client, request).await;
        let error = receive_rpc_error_and_activity(&mut client).await;
        assert_eq!(error.request_id, request_id);
        assert_eq!(
            error.request_type.as_deref(),
            Some("plugin.source.install.request")
        );
        assert_eq!(error.code.as_deref(), Some("handler_error"));
        assert!(
            error.error.contains(expected),
            "expected {expected:?}, got {:?}",
            error.error
        );
        assert!(!read_config(&home)["plugins"].is_object());
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_install_and_update_run_build_commands_before_compiling() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let repo_root = tempfile::tempdir().expect("temp git repository root");
    let repo = repo_root.path().join("repo");
    fs::create_dir_all(&repo).expect("create repository directory");
    run_git_in(&repo, &["init", "-q", "-b", "main"]);
    fs::write(
        repo.join("paseo-plugin.json"),
        serde_json::to_string(&json!({
            "id": "built-git",
            "requirements": {"paseo": ">=0.8.0"},
            "build": [["/bin/sh", "-c", "cp entry-template.txt index.server.ts"]],
        }))
        .unwrap(),
    )
    .expect("write plugin manifest");
    let initial_entry = "export default function contribute() { return () => {}; }\n";
    fs::write(repo.join("entry-template.txt"), initial_entry).expect("write entry template");
    run_git_in(&repo, &["add", "-A"]);
    run_git_in(&repo, &["commit", "-qm", "initial"]);
    let remote = format!("file://{}", repo.to_string_lossy());

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.install.request",
            "requestId": "build-install",
            "source": remote,
            "id": "built-git",
        }),
    )
    .await;
    let installed_path = match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginSourceInstallResponse { payload } => {
            assert_eq!(payload.request_id, "build-install");
            assert_eq!(payload.plugin.id.as_str(), "built-git");
            assert_eq!(payload.plugin.status, PluginStatus::Running);
            payload.plugin.path
        }
        other => panic!("expected build-backed install response, received {other:?}"),
    };
    assert_eq!(
        fs::read_to_string(Path::new(&installed_path).join("index.server.ts")).unwrap(),
        initial_entry
    );

    let updated_entry = "export default function contribute() { return () => 'built-update'; }\n";
    fs::write(repo.join("entry-template.txt"), updated_entry).expect("update entry template");
    run_git_in(&repo, &["add", "-A"]);
    run_git_in(&repo, &["commit", "-qm", "update"]);
    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.update.preview.request",
            "requestId": "build-preview",
            "pluginId": "built-git",
        }),
    )
    .await;
    let proposal = match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginUpdatePreviewResponse { payload } => {
            assert_eq!(payload.request_id, "build-preview");
            payload.plugins[0]
                .proposal
                .clone()
                .expect("update proposal")
        }
        other => panic!("expected build-backed update preview, received {other:?}"),
    };
    send_session_message(
        &mut client,
        json!({
            "type": "plugin.source.update.apply.request",
            "requestId": "build-apply",
            "proposals": [proposal],
        }),
    )
    .await;
    let updated_path = match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginUpdateApplyResponse { payload } => {
            assert_eq!(payload.request_id, "build-apply");
            let result = &payload.plugins[0];
            assert_eq!(result.outcome, PluginUpdateApplyOutcome::Updated);
            assert!(
                result.error.is_none(),
                "unexpected error: {:?}",
                result.error
            );
            let plugin: paseo_protocol::PluginListItem =
                serde_json::from_value(result.plugin.clone().expect("updated plugin item"))
                    .expect("updated plugin item decodes");
            plugin.path
        }
        other => panic!("expected build-backed update response, received {other:?}"),
    };
    assert_ne!(updated_path, installed_path);
    assert!(!Path::new(&installed_path).exists());
    assert_eq!(
        fs::read_to_string(Path::new(&updated_path).join("index.server.ts")).unwrap(),
        updated_entry
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn managed_source_mutations_complete_while_plugins_toggle() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let repo_root = tempfile::tempdir().expect("temp git repository root");
    let repo = repo_root.path().join("repo");
    fs::create_dir_all(&repo).expect("create repository directory");
    run_git_in(&repo, &["init", "-q", "-b", "main"]);
    fs::write(
        repo.join("paseo-plugin.json"),
        serde_json::to_string(&json!({
            "id": "managed-git",
            "requirements": {"paseo": ">=0.8.0"},
        }))
        .unwrap(),
    )
    .expect("write plugin manifest");
    fs::write(
        repo.join("index.server.ts"),
        "export default function contribute() { return () => {}; }\n",
    )
    .expect("write plugin entry");
    run_git_in(&repo, &["add", "-A"]);
    run_git_in(&repo, &["commit", "-qm", "initial"]);
    let remote = format!("file://{}", repo.to_string_lossy());

    let handle = start_test_daemon(&home).await;
    let mut installer = connect_client(&handle).await;
    let mut config_client = connect_client(&handle).await;

    let install_request = json!({
        "type": "plugin.source.install.request",
        "requestId": "install-concurrent",
        "source": remote,
        "id": "managed-git",
    });
    let install_future = async {
        send_session_message(&mut installer, install_request).await;
        receive_session_message_within(&mut installer, Duration::from_secs(10)).await
    };
    let toggle_future = async {
        send_session_message(
            &mut config_client,
            json!({
                "type": "set_daemon_config_request",
                "requestId": "toggle-install-off",
                "config": {"pluginsEnabled": false},
            }),
        )
        .await;
        receive_session_message_within(&mut config_client, Duration::from_secs(10)).await
    };
    let (install_response, toggle_response) = timeout(Duration::from_secs(15), async {
        tokio::join!(install_future, toggle_future)
    })
    .await
    .expect("managed install and pluginsEnabled toggle deadlocked");
    match install_response {
        SessionOutboundMessage::PluginSourceInstallResponse { payload } => {
            assert_eq!(payload.request_id, "install-concurrent");
            assert_eq!(payload.plugin.id.as_str(), "managed-git");
        }
        other => panic!("expected concurrent install response, received {other:?}"),
    }
    match toggle_response {
        SessionOutboundMessage::SetDaemonConfigResponse { payload } => {
            assert_eq!(payload.request_id, "toggle-install-off");
        }
        other => panic!("expected concurrent config response, received {other:?}"),
    }

    let config = read_config(&home);
    let old_path = config["plugins"]["managed-git"]["path"]
        .as_str()
        .expect("installed plugin path")
        .to_owned();
    send_session_message(
        &mut config_client,
        json!({
            "type": "set_daemon_config_request",
            "requestId": "toggle-enable",
            "config": {"pluginsEnabled": true},
        }),
    )
    .await;
    match receive_session_message_within(&mut config_client, Duration::from_secs(10)).await {
        SessionOutboundMessage::SetDaemonConfigResponse { payload } => {
            assert_eq!(payload.request_id, "toggle-enable");
        }
        other => panic!("expected config enable response, received {other:?}"),
    }

    fs::write(
        repo.join("index.server.ts"),
        "export default function contribute() { return () => 'updated'; }\n",
    )
    .expect("update plugin entry");
    run_git_in(&repo, &["add", "-A"]);
    run_git_in(&repo, &["commit", "-qm", "update"]);
    send_session_message(
        &mut installer,
        json!({
            "type": "plugin.source.update.preview.request",
            "requestId": "preview-concurrent",
            "pluginId": "managed-git",
        }),
    )
    .await;
    let proposal =
        match receive_session_message_within(&mut installer, Duration::from_secs(10)).await {
            SessionOutboundMessage::PluginUpdatePreviewResponse { payload } => payload.plugins[0]
                .proposal
                .clone()
                .expect("update proposal"),
            other => panic!("expected preview before concurrent update, received {other:?}"),
        };

    let apply_request = json!({
        "type": "plugin.source.update.apply.request",
        "requestId": "apply-concurrent",
        "proposals": [proposal],
    });
    let apply_future = async {
        send_session_message(&mut installer, apply_request).await;
        receive_session_message_within(&mut installer, Duration::from_secs(10)).await
    };
    let toggle_future = async {
        send_session_message(
            &mut config_client,
            json!({
                "type": "set_daemon_config_request",
                "requestId": "toggle-update-off",
                "config": {"pluginsEnabled": false},
            }),
        )
        .await;
        receive_session_message_within(&mut config_client, Duration::from_secs(10)).await
    };
    let (apply_response, toggle_response) = timeout(Duration::from_secs(15), async {
        tokio::join!(apply_future, toggle_future)
    })
    .await
    .expect("managed update and pluginsEnabled toggle deadlocked");
    match apply_response {
        SessionOutboundMessage::PluginUpdateApplyResponse { payload } => {
            assert_eq!(payload.request_id, "apply-concurrent");
            assert_eq!(payload.plugins.len(), 1);
            assert_eq!(
                payload.plugins[0].outcome,
                PluginUpdateApplyOutcome::Updated
            );
            assert!(
                payload.plugins[0].error.is_none(),
                "unexpected update error: {:?}",
                payload.plugins[0].error
            );
        }
        other => panic!("expected concurrent update response, received {other:?}"),
    }
    match toggle_response {
        SessionOutboundMessage::SetDaemonConfigResponse { payload } => {
            assert_eq!(payload.request_id, "toggle-update-off");
        }
        other => panic!("expected concurrent config response, received {other:?}"),
    }
    let updated_path = read_config(&home)["plugins"]["managed-git"]["path"]
        .as_str()
        .expect("updated plugin path")
        .to_owned();
    assert_ne!(updated_path, old_path);
    assert!(!Path::new(&old_path).exists());

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_with_corrupt_managed_sources_leaves_config_for_retry() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = plugin_root.path().join("configured-plugin");
    fs::create_dir(&plugin_path).expect("create configured plugin directory");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": false,
            "plugins": {
                "local-example": {
                    "source": "directory",
                    "path": plugin_path,
                    "enabled": true,
                },
            },
        }),
    );
    fs::create_dir_all(home.path().join("plugins")).expect("create plugins directory");
    fs::write(home.path().join("plugins/sources.json"), "{not json")
        .expect("write corrupt sources.json");

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    send_session_message(
        &mut client,
        plugin_id_request(
            "plugin.remove.request",
            "remove-corrupt-sources-1",
            "local-example",
        ),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "remove-corrupt-sources-1");
    assert_eq!(error.request_type.as_deref(), Some("plugin.remove.request"));
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert!(
        error.error.contains("Invalid plugin sources.json"),
        "remove should report the corrupt sources.json: {}",
        error.error
    );
    let config = read_config(&home);
    assert_eq!(
        config["plugins"]["local-example"]["path"],
        json!(plugin_path),
        "failed remove must leave the plugin configured for retry: {config}"
    );

    fs::write(home.path().join("plugins/sources.json"), "{}\n").expect("repair sources.json");
    send_session_message(
        &mut client,
        plugin_id_request(
            "plugin.remove.request",
            "remove-corrupt-sources-retry",
            "local-example",
        ),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginRemoveResponse { payload } => {
            assert_eq!(payload.request_id, "remove-corrupt-sources-retry");
        }
        other => panic!("expected plugin remove response, received {other:?}"),
    }
    let config = read_config(&home);
    assert!(
        config["plugins"]
            .as_object()
            .is_some_and(|plugins| !plugins.contains_key("local-example")),
        "retried remove should delete the plugin config entry: {config}"
    );

    shutdown_cleanly(handle).await;
}

/// Reads the first git:// pkt-line sent by the git client and returns the requested path
/// (for example `/slow-b` from `git-upload-pack /slow-b\0host=...\0`).
async fn read_git_upload_pack_path(stream: &mut TcpStream) -> String {
    let mut length_header = [0u8; 4];
    timeout(
        Duration::from_secs(10),
        stream.read_exact(&mut length_header),
    )
    .await
    .expect("git client should send the pkt-line length header in time")
    .expect("read pkt-line length header");
    let header = std::str::from_utf8(&length_header).expect("pkt-line header should be ASCII");
    let length = usize::from_str_radix(header, 16).expect("pkt-line header should be hex");
    assert!(
        length >= 4,
        "invalid pkt-line length {length} in {header:?}"
    );
    let mut payload = vec![0u8; length - 4];
    timeout(Duration::from_secs(10), stream.read_exact(&mut payload))
        .await
        .expect("git client should send the upload-pack request in time")
        .expect("read upload-pack request payload");
    let request = String::from_utf8_lossy(&payload);
    let rest = request
        .strip_prefix("git-upload-pack ")
        .unwrap_or_else(|| panic!("unexpected git request: {request:?}"));
    rest.split(['\0', ' '])
        .next()
        .expect("upload-pack request should start with a path")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn source_update_preview_runs_plugins_concurrently_and_keeps_order() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let local_root = tempfile::tempdir().expect("temp local plugin root");
    let local_path = local_root.path().join("local-plugin");
    fs::create_dir_all(&local_path).expect("create local plugin directory");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock git remote listener");
    let address = listener.local_addr().expect("mock git remote address");
    let (accepted_tx, mut accepted_rx) = tokio::sync::mpsc::channel(4);
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if accepted_tx.send(stream).await.is_err() {
                break;
            }
        }
    });

    let mut plugins = serde_json::Map::new();
    plugins.insert(
        "a-local".to_owned(),
        json!({
            "source": "directory",
            "path": local_path,
            "enabled": true,
        }),
    );
    let mut records = serde_json::Map::new();
    for (id, name) in [
        ("b-slow", "slow-b"),
        ("c-slow", "slow-c"),
        ("d-slow", "slow-d"),
    ] {
        let checkout = home
            .path()
            .join("plugins")
            .join(id)
            .join("11111111-1111-1111-1111-111111111111")
            .join("checkout");
        fs::create_dir_all(&checkout).expect("create installed checkout");
        run_git_in(&checkout, &["init", "-q", "-b", "main"]);
        run_git_in(
            &checkout,
            &["commit", "-q", "--allow-empty", "-m", "installed"],
        );
        plugins.insert(
            id.to_owned(),
            json!({
                "source": "directory",
                "path": checkout,
                "enabled": true,
            }),
        );
        records.insert(
            id.to_owned(),
            json!({"kind": "git", "remote": format!("git://{address}/{name}")}),
        );
    }
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": false,
            "plugins": Value::Object(plugins),
        }),
    );
    fs::write(
        home.path().join("plugins/sources.json"),
        serde_json::to_string_pretty(&Value::Object(records)).expect("serialize records"),
    )
    .expect("write managed source records");

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        plugin_request("plugin.source.update.preview.request", "preview-parallel"),
    )
    .await;
    let mut connections = std::collections::HashMap::new();
    for index in 0..3 {
        let mut connection = timeout(Duration::from_secs(10), accepted_rx.recv())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "slow remote {index} preview did not start while the other previews were pending"
                )
            })
            .expect("mock git remote channel should stay open");
        let path = read_git_upload_pack_path(&mut connection).await;
        assert!(
            connections.insert(path.clone(), connection).is_none(),
            "duplicate git remote connection for {path}"
        );
    }
    let mut connected_paths: Vec<&str> = connections.keys().map(String::as_str).collect();
    connected_paths.sort_unstable();
    assert_eq!(connected_paths, vec!["/slow-b", "/slow-c", "/slow-d"]);
    assert!(
        accepted_rx.try_recv().is_err(),
        "unexpected extra git remote connection"
    );
    // Close remotes in reverse input order with pauses between them so previews finish
    // out of order (d-slow first, b-slow last). The response must still keep input order.
    for (index, name) in ["slow-d", "slow-c", "slow-b"].iter().enumerate() {
        let path = format!("/{name}");
        let connection = connections
            .remove(&path)
            .unwrap_or_else(|| panic!("missing git remote connection for {path}"));
        drop(connection);
        if index < 2 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    accept_task.abort();

    let payload = match receive_session_message_within(&mut client, Duration::from_secs(10)).await {
        SessionOutboundMessage::PluginUpdatePreviewResponse { payload } => payload,
        other => panic!("expected update preview response, received {other:?}"),
    };
    assert_eq!(payload.request_id, "preview-parallel");
    let ids: Vec<&str> = payload
        .plugins
        .iter()
        .map(|preview| preview.id.as_str())
        .collect();
    assert_eq!(ids, vec!["a-local", "b-slow", "c-slow", "d-slow"]);
    assert_eq!(
        payload.plugins[0].outcome,
        PluginUpdatePreviewOutcome::Local
    );
    for preview in &payload.plugins[1..] {
        assert_eq!(
            preview.outcome,
            PluginUpdatePreviewOutcome::Error,
            "closed slow remote should surface a preview error: {preview:?}"
        );
        assert!(preview.error.is_some());
    }

    shutdown_cleanly(handle).await;
}
