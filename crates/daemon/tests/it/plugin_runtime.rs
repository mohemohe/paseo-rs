use crate::workspace_rpc::Client;
use crate::{plugin_activity, test_paths};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_client::{ClientIdentity, DaemonClient, PluginRpcEvent, PluginRpcOutput};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    ClientType, PluginLogStream, PluginStatus, RpcErrorPayload, SessionOutboundMessage,
    WSOutboundMessage, decode_ws_outbound,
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
    connect_with_capabilities(handle, None).await
}

async fn connect_with_capabilities(
    handle: &DaemonHandle,
    capabilities: Option<Value>,
) -> ClientWebSocket {
    let url = format!("ws://{}/ws", handle.local_addr());
    let mut client = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake should succeed")
        .0;
    let mut hello = json!({
        "type": "hello",
        "clientId": "plugin-runtime-test",
        "clientType": "cli",
        "protocolVersion": 1,
    });
    if let Some(capabilities) = capabilities {
        hello["capabilities"] = capabilities;
    }
    hello["capabilities"]["owned_subscriptions"] = json!(true);
    send_json(&mut client, hello).await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { .. },
        } => {}
        other => panic!("expected server_info status first, received {other:?}"),
    }
    send_session_message(&mut client, plugin_activity::subscription()).await;
    assert!(matches!(
        receive_session_message(&mut client).await,
        SessionOutboundMessage::SessionEventsSetSubscriptionResponse { .. }
    ));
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
    install_directory_plugin(client, plugin_path, request_id, "local-example").await;
}

async fn install_directory_plugin(
    client: &mut ClientWebSocket,
    plugin_path: &str,
    request_id: &str,
    plugin_id: &str,
) {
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
            assert_eq!(payload.plugin.id.as_str(), plugin_id);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_preserves_missing_and_null_input_over_websocket() {
    let home = tempfile::tempdir().unwrap();
    write_config(&home, json!({"version": 1, "pluginsEnabled": true}));
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("local-example");
    let path = copy_local_plugin(&directory);
    fs::write(
        directory.join("index.server.ts"),
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const inspect = defineRpc({
            name: "inspect", input: z.string().nullish(), output: z.string()
        });
        export default function contribute(server) {
            server.handle(inspect, value => value === null ? "null" : typeof value);
            return () => {};
        }"#,
    )
    .unwrap();
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    install_local_plugin(&mut client, &path, "install-inspect").await;

    let mut missing = invoke_request("missing", "inspect", Value::Null);
    missing.as_object_mut().unwrap().remove("input");
    let null = invoke_request("null", "inspect", Value::Null);
    for (request, expected) in [(missing, "undefined"), (null, "null")] {
        send_session_message(&mut client, request).await;
        match receive_session_message(&mut client).await {
            SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
                assert_eq!(payload.output.as_value(), Some(&json!(expected)));
            }
            other => panic!("expected plugin RPC response, received {other:?}"),
        }
    }
    shutdown_cleanly(handle).await;
}

async fn notification_daemon(home: &TempDir, root: &TempDir) -> (DaemonHandle, ClientWebSocket) {
    let path = notification_plugin(home, root);
    let handle = crate::workspace_rpc::start(home.path()).await;
    let admin = install_notifier(&handle, &path).await;
    (handle, admin)
}

async fn install_notifier(handle: &DaemonHandle, path: &str) -> ClientWebSocket {
    let mut admin = connect_client(handle).await;
    install_local_plugin(&mut admin, path, "install-notify").await;
    admin
}

fn notification_plugin(home: &TempDir, root: &TempDir) -> String {
    write_config(home, json!({"version": 1, "pluginsEnabled": true}));
    let directory = root.path().join("local-example");
    let path = copy_local_plugin(&directory);
    fs::write(
        directory.join("index.server.ts"),
        r#"import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        export default function contribute(server) {
            const notify = defineRpc({name: "notify", input: z.unknown(), output: z.unknown()});
            server.handle(notify, async input => {
                if (!Array.isArray(input)) return server.notifications.send(input);
                const results = [];
                for (const item of input) results.push(await server.notifications.send(item));
                return results;
            });
            return () => {};
        }"#,
    )
    .unwrap();
    path
}

async fn notify(admin: &mut ClientWebSocket, input: Value) -> Value {
    send_session_message(admin, invoke_request("send", "notify", input)).await;
    match receive_session_message(admin).await {
        SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
            payload.output.as_value().unwrap().clone()
        }
        other => panic!("expected notification RPC response, received {other:?}"),
    }
}

async fn subscribe_notifications(client: &mut Client, notifications: bool) -> Value {
    let reply = client
        .request(
            json!({
                "type":"session.events.set_subscription.request",
                "events":["plugin.notification"], "notifications":notifications
            }),
            "session.events.set_subscription.response",
        )
        .await;
    assert!(reply["subscriptionId"].is_string(), "{reply}");
    reply["subscriptionId"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_notification_fans_out_only_to_authorized_subscriptions_with_one_winner() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let (handle, mut admin) = notification_daemon(&home, &root).await;
    let (mut client, info) =
        Client::connect_with_options(&handle, Some(json!(["workspace.read"])), true).await;
    client
        .send_session(json!({
            "type":"client_heartbeat", "deviceType":"web", "focusedAgentId":"focused",
            "lastActivityAt":"2099-01-01T09:00:00.000+0900", "appVisible":true
        }))
        .await;
    let muted = subscribe_notifications(&mut client, false).await;
    let eligible = [
        subscribe_notifications(&mut client, true).await,
        subscribe_notifications(&mut client, true).await,
    ];
    let mut denied = Client::connect(&handle, Some(json!(["daemon.read"]))).await;
    subscribe_notifications(&mut denied, true).await;
    let (mut legacy, _) = Client::connect_with_options(&handle, None, false).await;

    for (agent, expected_winners) in [("other", 1), ("focused", 0)] {
        let input = json!({
            "title":" Hello ", "body":" World ", "key":"private",
            "open":{"type":"agent", "agentId":agent}, "data":{"count":1}
        });
        let result = notify(&mut admin, input).await;
        let mut id = result["notificationId"].clone();
        if expected_winners == 0 {
            assert_eq!(result, json!({"status":"suppressed","reason":"focused"}));
        } else {
            uuid::Uuid::parse_str(id.as_str().unwrap()).unwrap();
            assert_eq!(result, json!({"status":"sent","notificationId":id}));
        }
        let mut seen = vec![];
        let mut winners = 0;
        for _ in 0..3 {
            let event = client.event("plugin.notification").await;
            if id.is_null() {
                id = event["notificationId"].clone();
            }
            let subscription = &event["subscriptionId"];
            assert!(*subscription == muted || eligible.contains(subscription));
            assert!(!seen.contains(subscription));
            seen.push(subscription.clone());
            let should_notify = event["shouldNotify"].as_bool().unwrap();
            if should_notify {
                assert!(eligible.contains(subscription));
                winners += 1;
            }
            assert_eq!(
                event,
                json!({
                    "subscriptionId":subscription, "serverId":info["serverId"],
                    "pluginId":"local-example", "notificationId":id,
                    "title":"Hello", "body":"World", "shouldNotify":should_notify,
                    "open":{"type":"agent", "agentId":agent}, "data":{"count":1}
                })
            );
        }
        assert_eq!(winners, expected_winners);
    }
    // Nobody got the suppressed one, so its key is still free once the user looks elsewhere.
    client
        .send_session(json!({
            "type":"client_heartbeat", "deviceType":"web", "focusedAgentId":null,
            "lastActivityAt":"2099-01-01T09:00:00.000+0900", "appVisible":true
        }))
        .await;
    subscribe_notifications(&mut client, false).await;
    for expected in ["sent", "deduplicated"] {
        let input = json!({
            "title":"Hello", "body":"World", "key":"private",
            "open":{"type":"agent", "agentId":"focused"}
        });
        assert_eq!(notify(&mut admin, input).await["status"], expected);
    }
    // The send RPC awaits delivery. A pong drains any earlier, unwanted frames.
    for observer in [&mut denied, &mut legacy] {
        observer.request(json!({"type":"ping"}), "pong").await;
        assert!(
            observer
                .events
                .iter()
                .all(|e| e["type"] != "plugin.notification")
        );
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_notification_is_pushed_while_no_client_is_active() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = notification_plugin(&home, &root);
    let (config, integrations) = crate::workspace_rpc::offline(home.path());
    let (tx, mut pushes) = tokio::sync::mpsc::unbounded_channel();
    let sender = std::sync::Arc::new(crate::agent_attention::Recorder(tx));
    let handle = paseo_daemon::start_daemon_with_push_sender(config, integrations, sender)
        .await
        .unwrap();
    let mut admin = install_notifier(&handle, &path).await;
    let mut phone = Client::connect(&handle, None).await;
    for (token, preferences) in [
        ("open", json!({})),
        ("private", json!({"hidePreviews":true})),
        ("muted", json!({"plugins":{"muted":["local-example"]}})),
    ] {
        phone
            .send_session(
                json!({"type":"register_push_token","token":token,"preferences":preferences}),
            )
            .await;
    }
    phone.request(json!({"type":"ping"}), "pong").await;

    let input = json!({
        "title":"Hello", "body":"World", "data":{"count":1},
        "open":{"type":"workspace", "workspaceId":"w"},
    });
    let result = notify(&mut admin, input).await;
    let (tokens, push) = pushes.recv().await.unwrap();
    assert_eq!(tokens, ["open"]);
    assert_eq!(
        (push.title.as_str(), push.body.as_str()),
        ("Hello", "World")
    );
    let mut data = json!({
        "kind":"plugin", "serverId":push.data["serverId"], "pluginId":"local-example",
        "notificationId":result["notificationId"],
        "open":{"type":"workspace", "workspaceId":"w"}, "data":{"count":1},
    });
    assert!(push.data["serverId"].is_string());
    assert_eq!(push.data, data);
    let (tokens, push) = pushes.recv().await.unwrap();
    assert_eq!(tokens, ["private"]);
    assert_eq!(push.title, "Plugin notification");
    data.as_object_mut().unwrap().remove("data");
    assert_eq!(push.data, data);
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_notification_deduplicates_before_limiting_the_non_agent_burst() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let (handle, mut admin) = notification_daemon(&home, &root).await;
    let keyed = json!({"title":"Hello", "body":"World", "key":"same"});
    let mut batch = vec![keyed.clone()];
    batch.extend(vec![json!({"title":"Hello", "body":"World"}); 9]);
    batch.push(keyed);
    batch.push(
        json!({"title":"Hello", "body":"World", "open":{"type":"workspace","workspaceId":"w"}}),
    );
    let results = notify(&mut admin, json!(batch)).await;
    let results = results.as_array().unwrap();
    assert_eq!(results.len(), 12);
    assert!(results[..10].iter().all(|r| r["status"] == "sent"));
    assert_eq!(results[10], json!({"status":"deduplicated"}));
    assert_eq!(results[11], json!({"status":"rate_limited"}));
    shutdown_cleanly(handle).await;
}

async fn start_subscription_daemon(home: &TempDir) -> (DaemonHandle, ClientWebSocket) {
    write_config(home, json!({"version": 1, "pluginsEnabled": true}));
    let handle = start_test_daemon(home).await;
    let mut admin = connect_client(&handle).await;
    let path = test_paths::manifest_dir().join("tests/fixtures/subscriptions");
    install_directory_plugin(
        &mut admin,
        path.to_str().unwrap(),
        "install",
        "subscriptions",
    )
    .await;
    (handle, admin)
}

async fn connect_rust_client(handle: &DaemonHandle, home: &TempDir) -> DaemonClient {
    let identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "test-client-id");
    DaemonClient::connect(
        &handle.local_addr().to_string(),
        home.path(),
        TEST_TIMEOUT,
        &identity,
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_client_preserves_missing_and_null_subscription_inputs() {
    let home = tempfile::tempdir().unwrap();
    let (handle, _admin) = start_subscription_daemon(&home).await;
    let mut client = connect_rust_client(&handle, &home).await;
    for (method, input, expected) in [
        ("optional", None, "undefined"),
        ("watch", Some(Value::Null), "null"),
    ] {
        let (_, mut events) = client
            .subscribe_plugin_rpc("subscriptions", method, input)
            .await
            .unwrap();
        assert_eq!(
            bounded(events.recv(&mut client)).await.unwrap(),
            Some(PluginRpcEvent::Json(json!(expected)))
        );
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_ack_precedes_early_pushes_and_failed_setup_discards_them() {
    let home = tempfile::tempdir().unwrap();
    let (handle, mut client) = start_subscription_daemon(&home).await;
    let subscribe = |id: &str, input: Value| {
        json!({
            "type": "plugin.rpc.subscribe.request", "requestId": id,
            "pluginId": "subscriptions", "method": "watch", "input": input,
        })
    };
    for (id, input, reason) in [
        ("invalid", json!(123), "input"),
        ("throw", json!("throw"), "setup failed"),
    ] {
        send_session_message(&mut client, subscribe(id, input)).await;
        let error = receive_rpc_error_and_activity(&mut client).await;
        assert_eq!(error.request_id, id);
        assert_eq!(
            error.request_type.as_deref(),
            Some("plugin.rpc.subscribe.request")
        );
        assert!(error.error.contains(reason), "{error:?}");
    }
    send_session_message(&mut client, subscribe("watch", Value::Null)).await;
    let SessionOutboundMessage::PluginRpcSubscribeResponse { payload } =
        receive_session_message(&mut client).await
    else {
        panic!("subscription acknowledgement must be first");
    };
    assert_eq!(payload.request_id, "watch");
    let id = payload.subscription_id;
    assert!(!id.is_empty());
    for expected in ["null", "ready"] {
        let SessionOutboundMessage::PluginRpcEvent { payload } =
            receive_session_message(&mut client).await
        else {
            panic!("expected an early subscription event");
        };
        assert_eq!(payload.subscription_id, id);
        assert_eq!(payload.event.as_value(), Some(&json!(expected)));
    }

    // This hello omits plugin_binary_payloads.
    send_session_message(
        &mut client,
        json!({
            "type": "plugin.rpc.invoke.request", "requestId": "legacy",
            "pluginId": "subscriptions", "method": "bytes", "input": {},
        }),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "legacy");
    assert_eq!(
        error.request_type.as_deref(),
        Some("plugin.rpc.invoke.request")
    );
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert_eq!(
        error.error,
        "Request failed: Update Paseo to receive the binary output of plugin RPC subscriptions.bytes"
    );

    send_session_message(&mut client, subscribe("legacy-events", json!("mixed"))).await;
    let SessionOutboundMessage::PluginRpcSubscribeResponse { payload } =
        receive_session_message(&mut client).await
    else {
        panic!("expected acknowledgement");
    };
    let id = payload.subscription_id;
    assert!(matches!(receive_session_message(&mut client).await,
        SessionOutboundMessage::PluginRpcEvent {payload}
        if payload.subscription_id == id && payload.event.as_value() == Some(&json!("mixed"))
    ));
    let frame =
        paseo_protocol::binary_frames::encode_plugin_event_frame(&id, &[1, 0, 254]).unwrap();
    assert_eq!(receive_message(&mut client).await, Message::binary(frame));
    assert!(matches!(receive_session_message(&mut client).await,
        SessionOutboundMessage::PluginRpcEvent {payload}
        if payload.subscription_id == id && payload.event.as_value() == Some(&json!("ready"))
    ));
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_frame_is_the_only_invoke_response() {
    let home = tempfile::tempdir().unwrap();
    let (handle, _admin) = start_subscription_daemon(&home).await;
    let mut client =
        connect_with_capabilities(&handle, Some(json!({"plugin_binary_payloads": true}))).await;
    send_session_message(
        &mut client,
        json!({
            "type": "plugin.rpc.invoke.request", "requestId": "out",
            "pluginId": "subscriptions", "method": "bytes", "input": {},
        }),
    )
    .await;
    assert_eq!(
        receive_message(&mut client).await,
        Message::binary(vec![0x21, 3, b'o', b'u', b't', 0, 255])
    );
    send_session_message(
        &mut client,
        json!({"type": "ping", "requestId": "after-output"}),
    )
    .await;
    assert!(matches!(receive_session_message(&mut client).await,
        SessionOutboundMessage::Pong {payload} if payload.request_id == "after-output"
    ));
    shutdown_cleanly(handle).await;
}

async fn wait_for_subscription_cleanup(admin: &mut ClientWebSocket, aborted: &str, cleaned: u32) {
    bounded(async {
        loop {
            send_session_message(
                admin,
                json!({
                    "type": "plugin.rpc.invoke.request", "requestId": "stats",
                    "pluginId": "subscriptions", "method": "stats", "input": {},
                }),
            )
            .await;
            let SessionOutboundMessage::PluginRpcInvokeResponse { payload } =
                receive_session_message(admin).await
            else {
                panic!("expected subscription stats");
            };
            if payload.output.as_value() == Some(&json!({"aborted": aborted, "cleaned": cleaned})) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_client_binary_rpc_mixed_events_release_and_disconnect() {
    let home = tempfile::tempdir().unwrap();
    let (handle, mut admin) = start_subscription_daemon(&home).await;
    let mut client = connect_rust_client(&handle, &home).await;
    let (id, mut events) = client
        .subscribe_plugin_rpc("subscriptions", "watch", Some(json!("mixed")))
        .await
        .unwrap();
    assert_eq!(
        client
            .invoke_plugin_rpc_output("subscriptions", "bytes", Some(json!({})))
            .await
            .unwrap(),
        PluginRpcOutput::Binary(vec![0, 255]),
    );
    for expected in [
        PluginRpcEvent::Json(json!("mixed")),
        PluginRpcEvent::Binary(vec![1, 0, 254]),
        PluginRpcEvent::Json(json!("ready")),
        PluginRpcEvent::Json(json!("live")),
    ] {
        assert_eq!(
            bounded(events.recv(&mut client)).await.unwrap(),
            Some(expected)
        );
    }
    let (other, mut remaining) = client
        .subscribe_plugin_rpc("subscriptions", "watch", Some(json!("second")))
        .await
        .unwrap();
    assert_ne!(other, id);
    client.release_subscription(&id).await.unwrap();
    assert_eq!(bounded(events.recv(&mut client)).await.unwrap(), None);
    wait_for_subscription_cleanup(&mut admin, "mixed", 1).await;
    assert_eq!(
        bounded(remaining.recv(&mut client)).await.unwrap(),
        Some(PluginRpcEvent::Json(json!("second")))
    );
    client.close().await;
    wait_for_subscription_cleanup(&mut admin, "second", 2).await;
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_failure_invalid_push_and_plugin_reload_close_subscriptions() {
    let home = tempfile::tempdir().unwrap();
    let (handle, mut admin) = start_subscription_daemon(&home).await;
    let mut client = connect_rust_client(&handle, &home).await;
    let (_, mut finite) = client
        .subscribe_plugin_rpc("subscriptions", "watch", Some(json!("finite")))
        .await
        .unwrap();
    for expected in [
        PluginRpcEvent::Json(json!("last")),
        PluginRpcEvent::Closed(None),
    ] {
        assert_eq!(
            bounded(finite.recv(&mut client)).await.unwrap(),
            Some(expected)
        );
    }
    for mode in ["reject", "invalid-event"] {
        let (_, mut events) = client
            .subscribe_plugin_rpc("subscriptions", "watch", Some(json!(mode)))
            .await
            .unwrap();
        let Some(PluginRpcEvent::Closed(Some(error))) =
            bounded(events.recv(&mut client)).await.unwrap()
        else {
            panic!("expected subscription error for {mode}");
        };
        if mode == "reject" {
            assert!(error.contains("stream failed"), "{error}");
        }
        assert_eq!(bounded(events.recv(&mut client)).await.unwrap(), None);
    }
    let (_, mut events) = client
        .subscribe_plugin_rpc("subscriptions", "watch", Some(json!("reload")))
        .await
        .unwrap();
    for expected in ["reload", "ready"] {
        assert_eq!(
            bounded(events.recv(&mut client)).await.unwrap(),
            Some(PluginRpcEvent::Json(json!(expected)))
        );
    }
    send_session_message(
        &mut admin,
        plugin_id_request("plugin.reload.request", "reload", "subscriptions"),
    )
    .await;
    assert!(matches!(
        receive_session_message(&mut admin).await,
        SessionOutboundMessage::PluginReloadResponse { .. }
    ));
    assert_eq!(
        bounded(events.recv(&mut client)).await.unwrap(),
        Some(PluginRpcEvent::Closed(Some(
            "Plugin stopped: subscriptions".into()
        )))
    );
    client.close().await;
    shutdown_cleanly(handle).await;
}
