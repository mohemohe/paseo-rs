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

const TEST_TIMEOUT: Duration = Duration::from_secs(8);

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
            "clientId": "plugin-runtime-test",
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

fn plugin_id_request(request_type: &str, request_id: &str, plugin_id: &str) -> Value {
    json!({
        "type": request_type,
        "requestId": request_id,
        "pluginId": plugin_id,
    })
}

fn invoke_request(request_id: &str, method: &str, input: Value) -> Value {
    json!({
        "type": "plugin.rpc.invoke.request",
        "requestId": request_id,
        "pluginId": "local-example",
        "method": method,
        "input": input,
    })
}

async fn install_local_plugin(client: &mut ClientWebSocket, plugin_path: &str, request_id: &str) {
    send_session_message(
        client,
        json!({
            "type": "plugin.directory.install.request",
            "requestId": request_id,
            "path": plugin_path,
        }),
    )
    .await;
    match receive_session_message(client).await {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => {
            assert_eq!(payload.request_id, request_id);
            assert_eq!(payload.plugin.id.as_str(), "local-example");
            assert_eq!(payload.plugin.status, PluginStatus::Running);
            assert!(payload.plugin.enabled);
        }
        other => panic!("expected directory install response, received {other:?}"),
    }
}

async fn invoke_increment(client: &mut ClientWebSocket, request_id: &str, value: i64) {
    send_session_message(
        client,
        invoke_request(request_id, "increment", json!({ "value": value })),
    )
    .await;
    match receive_session_message(client).await {
        SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
            assert_eq!(payload.request_id, request_id);
            let expected = json!({
                "value": value + 1,
                "handledBy": "plugin subprocess",
            });
            assert_eq!(payload.output.as_value(), Some(&expected));
        }
        other => panic!("expected plugin RPC invoke response, received {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_invoke_reload_and_disable_local_plugin() {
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

    install_local_plugin(&mut client, &plugin_path, "install-1").await;
    invoke_increment(&mut client, "invoke-1", 1).await;

    send_session_message(
        &mut client,
        invoke_request("invoke-unknown", "missing", json!({})),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "invoke-unknown");
    assert_eq!(
        error.request_type.as_deref(),
        Some("plugin.rpc.invoke.request")
    );
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert_eq!(
        error.error,
        "Request failed: Plugin local-example does not contribute RPC missing"
    );

    send_session_message(
        &mut client,
        plugin_id_request("plugin.reload.request", "reload-1", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginReloadResponse { payload } => {
            assert_eq!(payload.request_id, "reload-1");
            assert_eq!(payload.plugin.id.as_str(), "local-example");
            assert_eq!(payload.plugin.status, PluginStatus::Running);
            assert!(payload.plugin.enabled);
        }
        other => panic!("expected plugin reload response, received {other:?}"),
    }
    invoke_increment(&mut client, "invoke-2", 41).await;

    send_session_message(
        &mut client,
        plugin_id_request("plugin.logs.get.request", "logs-1", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginLogsGetResponse { payload } => {
            assert_eq!(payload.request_id, "logs-1");
            let messages = payload
                .entries
                .iter()
                .map(|entry| entry.message.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                messages,
                vec![
                    "[paseo] Loading plugin",
                    "[paseo] Plugin ready",
                    "[paseo] Stopping plugin",
                    "[paseo] Plugin stopped",
                    "[paseo] Loading plugin",
                    "[paseo] Plugin ready",
                ]
            );
            assert!(
                payload
                    .entries
                    .iter()
                    .all(|entry| entry.stream == PluginLogStream::Stdout)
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
            assert_eq!(payload.plugin.status, PluginStatus::Disabled);
            assert!(!payload.plugin.enabled);
        }
        other => panic!("expected plugin disable response, received {other:?}"),
    }

    send_session_message(
        &mut client,
        invoke_request("invoke-disabled", "increment", json!({ "value": 1 })),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "invoke-disabled");
    assert_eq!(
        error.error,
        "Request failed: Plugin is not available: local-example"
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throwing_server_entry_marks_plugin_failed_and_daemon_still_serves() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_directory = plugin_root.path().join("local-example");
    let plugin_path = copy_local_plugin(&plugin_directory);
    fs::write(
        plugin_directory.join("index.server.ts"),
        "throw new Error(\"server entry exploded\");\nexport default function contribute(server) { return () => {}; }\n",
    )
    .expect("write throwing server entry");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.directory.install.request",
            "requestId": "install-throwing",
            "path": plugin_path,
        }),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "install-throwing");
    assert!(
        error.error.contains("server entry exploded"),
        "startup error should include the plugin failure: {}",
        error.error
    );

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.list.request",
            "requestId": "list-failed",
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginListResponse { payload } => {
            assert_eq!(payload.request_id, "list-failed");
            assert_eq!(payload.plugins.len(), 1);
            let plugin = &payload.plugins[0];
            assert_eq!(plugin.status, PluginStatus::Failed);
            assert!(
                plugin
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("server entry exploded")),
                "failed plugin should retain its startup error: {plugin:?}"
            );
        }
        other => panic!("expected plugin list response, received {other:?}"),
    }

    send_session_message(
        &mut client,
        plugin_id_request("plugin.logs.get.request", "logs-failed", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginLogsGetResponse { payload } => {
            assert_eq!(payload.request_id, "logs-failed");
            assert_eq!(payload.entries.len(), 2);
            assert_eq!(payload.entries[0].message, "[paseo] Loading plugin");
            assert_eq!(payload.entries[0].stream, PluginLogStream::Stdout);
            assert_eq!(payload.entries[1].stream, PluginLogStream::Stderr);
            assert!(
                payload.entries[1]
                    .message
                    .starts_with("[paseo] Plugin failed to load: ")
            );
            assert!(payload.entries[1].message.contains("server entry exploded"));
        }
        other => panic!("expected plugin logs response, received {other:?}"),
    }

    send_session_message(
        &mut client,
        json!({
            "type": "ping",
            "requestId": "ping-after-plugin-failure",
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::Pong { payload } => {
            assert_eq!(payload.request_id, "ping-after-plugin-failure");
        }
        other => panic!("expected daemon pong after plugin failure, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_console_output_is_captured_in_log_tail() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
        }),
    );
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_directory = plugin_root.path().join("local-example");
    let plugin_path = copy_local_plugin(&plugin_directory);
    let increment_path = plugin_directory.join("server").join("increment.ts");
    let increment_source =
        fs::read_to_string(&increment_path).expect("read copied increment handler");
    let instrumented = increment_source.replacen(
        "  return {",
        "  console.log(\"increment stdout\", input.value);\n  console.error(\"increment stderr\");\n  return {",
        1,
    );
    assert_ne!(increment_source, instrumented);
    fs::write(&increment_path, instrumented).expect("write instrumented increment handler");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    install_local_plugin(&mut client, &plugin_path, "install-console").await;
    invoke_increment(&mut client, "invoke-console", 1).await;

    send_session_message(
        &mut client,
        plugin_id_request("plugin.logs.get.request", "logs-console", "local-example"),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginLogsGetResponse { payload } => {
            assert_eq!(payload.request_id, "logs-console");
            let entries = payload
                .entries
                .iter()
                .map(|entry| (entry.stream, entry.message.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(
                entries,
                vec![
                    (PluginLogStream::Stdout, "[paseo] Loading plugin"),
                    (PluginLogStream::Stdout, "[paseo] Plugin ready"),
                    (PluginLogStream::Stdout, "increment stdout 1"),
                    (PluginLogStream::Stderr, "increment stderr"),
                ]
            );
        }
        other => panic!("expected plugin logs response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}
