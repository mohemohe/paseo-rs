use crate::plugin_activity;
use std::fs;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    GetProvidersSnapshotResponsePayload, PluginRpcInvokeResponsePayload, SessionOutboundMessage,
    WSOutboundMessage, decode_ws_outbound,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(15);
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

async fn connect_client(handle: &DaemonHandle) -> ClientWebSocket {
    connect_named_client(handle, "plugin-node-host-test").await
}

async fn connect_named_client(handle: &DaemonHandle, client_id: &str) -> ClientWebSocket {
    let url = format!("ws://{}/ws", handle.local_addr());
    let mut client = bounded(connect_async(url.as_str()))
        .await
        .expect("/ws handshake should succeed")
        .0;
    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": client_id,
            "capabilities": {"owned_subscriptions": true},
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

async fn receive_outbound(client: &mut ClientWebSocket) -> WSOutboundMessage {
    let message = receive_message(client).await;
    let Message::Text(text) = message else {
        panic!("expected a text message");
    };
    decode_ws_outbound(&text).expect("server sent a decodable outbound message")
}

async fn receive_session_message(client: &mut ClientWebSocket) -> SessionOutboundMessage {
    match receive_outbound(client).await {
        WSOutboundMessage::Session { message } => message,
        other => panic!("expected a session message, received {other:?}"),
    }
}

async fn wait_for_plugin_running(client: &mut ClientWebSocket, plugin_id: &str) {
    let mut last = String::new();
    for attempt in 0..100 {
        send_session_message(
            client,
            json!({
                "type": "plugin.list.request",
                "requestId": format!("list-{attempt}"),
            }),
        )
        .await;
        match receive_session_message(client).await {
            SessionOutboundMessage::PluginListResponse { payload } => {
                last = format!("{:?}", payload.plugins);
                if let Some(plugin) = payload.plugins.iter().find(|p| p.id.as_str() == plugin_id)
                    && plugin.status == paseo_protocol::PluginStatus::Running
                {
                    return;
                }
            }
            other => panic!("unexpected message while waiting for plugin: {other:?}"),
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("plugin {plugin_id} did not start: {last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_plugin_runs_builtins_provider_and_rpc() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = plugin_root.path().join("node-example");
    fs::create_dir_all(&plugin_path).expect("create plugin dir");
    fs::write(
        plugin_path.join("paseo-plugin.json"),
        r#"{"id":"node-example","requirements":{"paseo":">=0.22.0"}}"#,
    )
    .expect("write manifest");
    fs::write(
        plugin_path.join("index.server.ts"),
        r#"
import { existsSync } from "node:fs";
import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
export default function contribute(server) {
  server.registerProvider({
    id: "node-provider",
    label: "Node Provider",
    async status() { return { available: true }; },
    async connect() {
      const listeners = new Set();
      return {
        version: 1,
        capabilities: ["prompt.message"],
        async send(input) {
          if (input.type !== "catalog") return;
          for (const listener of listeners) listener({
            type: "catalog",
            requestId: input.requestId,
            catalog: {
              models: [{ id: "node-model", label: "Node Model", isDefault: true }],
              modes: [{ id: "safe", label: "Safe", isDefault: true }],
              defaultModel: "node-model",
              defaultMode: "safe"
            }
          });
        },
        onEvent(listener) { listeners.add(listener); return () => listeners.delete(listener); },
        async close() { listeners.clear(); }
      };
    }
  });
  server.handle(defineRpc({
    name: "echo",
    input: z.object({ text: z.string() }),
    output: z.object({ text: z.string(), exists: z.boolean() })
  }), input => ({ text: input.text, exists: existsSync(".") }));
  return () => {};
}
"#,
    )
    .expect("write server entry");
    fs::write(
        home.path().join("config.json"),
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {
                "node-example": {
                    "source": "directory",
                    "path": plugin_path.to_string_lossy(),
                    "enabled": true
                }
            }
        })
        .to_string(),
    )
    .expect("write config");

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    wait_for_plugin_running(&mut client, "node-example").await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.rpc.invoke.request",
            "requestId": "echo-1",
            "pluginId": "node-example",
            "method": "echo",
            "input": {"text": "hi"}
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
            let payload: PluginRpcInvokeResponsePayload = *payload;
            assert_eq!(payload.request_id, "echo-1");
            assert_eq!(
                payload.output.as_value(),
                Some(&json!({"text": "hi", "exists": true}))
            );
        }
        other => panic!("expected plugin RPC response, received {other:?}"),
    }

    send_session_message(
        &mut client,
        json!({"type": "get_providers_snapshot_request", "requestId": "snapshot"}),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::GetProvidersSnapshotResponse { payload } => {
            let payload: GetProvidersSnapshotResponsePayload = *payload;
            let entry = payload
                .entries
                .iter()
                .find(|entry| entry.provider == "node-provider")
                .expect("plugin provider appears in snapshot");
            assert_eq!(entry.label.as_deref(), Some("Node Provider"));
            assert_eq!(entry.status, paseo_protocol::ProviderStatus::Ready);
            assert_eq!(entry.models.as_ref().expect("models")[0].id, "node-model");
            assert_eq!(entry.modes.as_ref().expect("modes")[0].id, "safe");
        }
        other => panic!("expected providers snapshot, received {other:?}"),
    }

    bounded(handle.shutdown()).await.expect("daemon shutdown");
}

fn write_plugin(root: &Path, id: &str, server: &str) -> std::path::PathBuf {
    let path = root.join(id);
    fs::create_dir_all(&path).expect("create plugin dir");
    fs::write(
        path.join("paseo-plugin.json"),
        json!({"id": id, "requirements": {"paseo": ">=0.22.0"}}).to_string(),
    )
    .expect("write manifest");
    fs::write(path.join("index.server.ts"), server).expect("write server entry");
    path
}

fn write_config(home: &TempDir, plugins: &[(&str, &Path)]) {
    let plugins: serde_json::Map<String, Value> = plugins
        .iter()
        .map(|(id, path)| {
            (
                (*id).to_owned(),
                json!({"source": "directory", "path": path.to_string_lossy(), "enabled": true}),
            )
        })
        .collect();
    fs::write(
        home.path().join("config.json"),
        json!({"version": 1, "pluginsEnabled": true, "plugins": plugins}).to_string(),
    )
    .expect("write config");
}

async fn invoke_plugin_rpc(
    client: &mut ClientWebSocket,
    plugin_id: &str,
    method: &str,
    input: Value,
) -> Value {
    let request_id = format!("{plugin_id}:{method}");
    send_session_message(
        client,
        json!({
            "type": "plugin.rpc.invoke.request",
            "requestId": request_id,
            "pluginId": plugin_id,
            "method": method,
            "input": input,
        }),
    )
    .await;
    match receive_session_message(client).await {
        SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
            let payload: PluginRpcInvokeResponsePayload = *payload;
            assert_eq!(payload.request_id, request_id);
            payload
                .output
                .as_value()
                .cloned()
                .unwrap_or_else(|| panic!("{method} failed: {payload:?}"))
        }
        other => panic!("expected plugin RPC response, received {other:?}"),
    }
}

const SETTINGS_SERVER: &str = r#"
import { defineSettings } from "@getpaseo/plugin";
import { z } from "zod";
export default function contribute(server) {
  server.registerSettings(defineSettings({
    id: "display", scope: "host", version: 1,
    schema: z.object({ title: z.string().default("Agent monitor") }),
  }));
  return () => {};
}
"#;

/// Both runtimes store host settings in `<home>/plugin-settings/<pluginId>`
/// and report every save so the daemon broadcasts plugin_settings_changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_settings_persist_under_paseo_home_and_broadcast_changes() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    // A value import from node:* routes the plugin to the Node host.
    let node_server =
        format!("import {{ existsSync }} from \"node:fs\";\nexistsSync(\".\");\n{SETTINGS_SERVER}");
    let node = write_plugin(plugin_root.path(), "node-settings", &node_server);
    let boa = write_plugin(plugin_root.path(), "boa-settings", SETTINGS_SERVER);
    write_config(&home, &[("node-settings", &node), ("boa-settings", &boa)]);

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    let mut observer = connect_named_client(&handle, "plugin-settings-observer").await;
    send_session_message(
        &mut observer,
        json!({
            "type": "session.events.set_subscription.request",
            "requestId": "settings",
            "events": ["status.plugin_settings_changed"],
        }),
    )
    .await;
    assert!(matches!(
        receive_session_message(&mut observer).await,
        SessionOutboundMessage::SessionEventsSetSubscriptionResponse { .. }
    ));

    for plugin_id in ["node-settings", "boa-settings"] {
        wait_for_plugin_running(&mut client, plugin_id).await;
        let read = invoke_plugin_rpc(&mut client, plugin_id, "settings.display.read", json!({})).await;
        assert_eq!(
            read,
            json!({"status": "ready", "revision": "missing", "values": {"title": "Agent monitor"}})
        );
        let saved = invoke_plugin_rpc(
            &mut client,
            plugin_id,
            "settings.display.write",
            json!({"revision": "missing", "values": {"title": plugin_id}}),
        )
        .await;
        assert_eq!(saved["status"], "saved", "{saved}");
        let stored = home
            .path()
            .join("plugin-settings")
            .join(plugin_id)
            .join("display.json");
        let stored: Value =
            serde_json::from_str(&fs::read_to_string(&stored).expect("settings file")).unwrap();
        assert_eq!(stored, json!({"version": 1, "values": {"title": plugin_id}}));
        match receive_session_message(&mut observer).await {
            SessionOutboundMessage::OtherStatus { payload } => {
                let mut status = payload.to_value();
                // Owned subscriptions tag each event with their ID.
                status.as_object_mut().unwrap().remove("subscriptionId");
                assert_eq!(
                    status,
                    json!({"status": "plugin_settings_changed", "pluginId": plugin_id, "settingsId": "display"})
                );
            }
            other => panic!("expected plugin_settings_changed, received {other:?}"),
        }
    }

    bounded(handle.shutdown()).await.expect("daemon shutdown");
}

/// ACP sessions are not ported yet, so ACP providers must not look ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_provider_reports_unavailable_until_ported() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let acp = write_plugin(
        plugin_root.path(),
        "acp-example",
        r#"
import { runAcpProvider } from "@getpaseo/plugin/server/acp";
export default function contribute(server) {
  server.registerProvider(runAcpProvider({
    id: "example-acp",
    label: "Example ACP",
    command: ["example-acp", "--stdio"],
  }));
  return () => {};
}
"#,
    );
    write_config(&home, &[("acp-example", &acp)]);
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    wait_for_plugin_running(&mut client, "acp-example").await;
    send_session_message(
        &mut client,
        json!({"type": "get_providers_snapshot_request", "requestId": "snapshot"}),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::GetProvidersSnapshotResponse { payload } => {
            let payload: GetProvidersSnapshotResponsePayload = *payload;
            let entry = payload
                .entries
                .iter()
                .find(|entry| entry.provider == "example-acp")
                .expect("ACP provider appears in snapshot");
            assert_eq!(entry.status, paseo_protocol::ProviderStatus::Unavailable);
            assert_eq!(
                entry.error.as_deref(),
                Some("ACP providers are not supported by paseo-rs yet")
            );
        }
        other => panic!("expected providers snapshot, received {other:?}"),
    }
    bounded(handle.shutdown()).await.expect("daemon shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paseo_harness_loads_when_checkout_is_available() {
    let Ok(path) = std::env::var("PASEO_HARNESS_PLUGIN_PATH") else {
        return;
    };
    let path = Path::new(&path);
    if !path.join("paseo-plugin.json").is_file() {
        return;
    }
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    fs::write(
        home.path().join("config.json"),
        json!({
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
    .expect("write config");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    wait_for_plugin_running(&mut client, "paseo-harness").await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.rpc.invoke.request",
            "requestId": "runtime-status",
            "pluginId": "paseo-harness",
            "method": "runtime.status",
            "input": {}
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
            let output = payload.output.as_value().expect("runtime status output");
            assert_eq!(output["pinned"]["dsh"], "0.3.0-rc.4");
            assert!(output["home"].is_string());
        }
        other => panic!("expected runtime.status response, received {other:?}"),
    }

    send_session_message(
        &mut client,
        json!({"type": "get_providers_snapshot_request", "requestId": "snapshot"}),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::GetProvidersSnapshotResponse { payload } => {
            let entry = payload
                .entries
                .iter()
                .find(|entry| entry.provider == "paseo-harness")
                .expect("paseo-harness provider appears in snapshot");
            assert_eq!(entry.label.as_deref(), Some("Paseo Harness"));
        }
        other => panic!("expected providers snapshot, received {other:?}"),
    }
    bounded(handle.shutdown()).await.expect("daemon shutdown");
}
