#[path = "../../../tests/support/paths.rs"]
mod test_paths;

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    PluginLogStream, PluginStatus, RpcErrorPayload, SessionOutboundMessage, WSOutboundMessage,
    decode_ws_outbound,
};
use serde_json::{Value, json};
use tempfile::TempDir;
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
    let url = format!("ws://{}/ws", handle.local_addr());
    let mut client = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake should succeed")
        .0;
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": "plugin-management-test",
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

    send_session_message(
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

    send_session_message(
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

    send_session_message(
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
async fn remote_source_install_returns_mvp_rpc_error() {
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
            "source": "git:https://example.com/example/plugin.git",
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
    assert_eq!(error.error, "Request failed: not supported by paseo-rs MVP");
    assert!(!read_config(&home)["plugins"].is_object());

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_config_is_reported_and_left_untouched() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let malformed = "{not json";
    fs::write(home.path().join("config.json"), malformed).expect("write malformed config");
    let handle = start_test_daemon(&home).await;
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
