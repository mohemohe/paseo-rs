//! A plugin RPC that outlives the daemon's 30 second RPC deadline
//! (upstream `plugins/runtime.ts:72,1140`) must be visible in the plugin's
//! log tail, not only in the caller's `rpc_error` and `activity_log`.

#[path = "../../../tests/support/paths.rs"]
mod test_paths;

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    PluginLogStream, PluginStatus, SessionOutboundMessage, WSOutboundMessage, decode_ws_outbound,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The daemon's plugin RPC deadline is 30 seconds; the timed-out response
/// must arrive well before this bound.
const RPC_TIMEOUT_BOUND: Duration = Duration::from_secs(45);
/// A successful follow-up RPC must arrive long before this handler could finish.
const HANDLER_BUSY_MS: i64 = 90_000;
/// Distinctive RPC input that must never reach the plugin log.
const SECRET_MARKER: &str = "rpc-input-must-not-be-logged";

#[path = "support/plugin_activity.rs"]
mod plugin_activity;

type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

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
    .expect("daemon should start")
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
            "clientId": "plugin-rpc-timeout-test",
            "capabilities": {"owned_subscriptions": true},
            "clientType": "cli",
            "protocolVersion": 1,
        }),
    )
    .await;
    match receive_outbound(&mut client, TEST_TIMEOUT).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { .. },
        } => {}
        other => panic!("expected server_info status first, received {other:?}"),
    }
    plugin_activity::subscribe(&mut client).await;
    assert!(matches!(
        receive_session_message(&mut client, TEST_TIMEOUT).await,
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

async fn receive_text(client: &mut ClientWebSocket, limit: Duration) -> String {
    let message = timeout(limit, client.next())
        .await
        .expect("test operation timed out")
        .expect("websocket closed before a message arrived")
        .expect("websocket read should succeed");
    match message {
        Message::Text(text) => text.to_string(),
        other => panic!("expected a text message, received {other:?}"),
    }
}

async fn receive_outbound(client: &mut ClientWebSocket, limit: Duration) -> WSOutboundMessage {
    let text = receive_text(client, limit).await;
    decode_ws_outbound(&text).expect("server sent a decodable outbound message")
}

async fn receive_session_message(
    client: &mut ClientWebSocket,
    limit: Duration,
) -> SessionOutboundMessage {
    match receive_outbound(client, limit).await {
        WSOutboundMessage::Session { message } => message,
        other => panic!("expected a session message, received {other:?}"),
    }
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

/// Boa has no blocking primitive for plugins and settles promises
/// synchronously, so a handler that does not answer in time is a busy wait.
/// The wait is split across calls because Boa caps loop iterations per call
/// frame.
const BUSY_INCREMENT_HANDLER: &str = r#"import type { RpcInput } from "@getpaseo/plugin";
import { incrementRpc } from "../shared/increment";

function busySlice(until: number) {
  let iterations = 0;
  while (iterations < 100000 && Date.now() < until) {
    iterations += 1;
  }
}

export function increment(input: RpcInput<typeof incrementRpc>) {
  const until = Date.now() + input.value;
  while (Date.now() < until) {
    busySlice(until);
  }
  return {
    value: input.value + 1,
    handledBy: "plugin subprocess",
  };
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_plugin_rpc_is_recorded_in_plugin_log() {
    let exe = std::env::current_exe().unwrap();
    let host = exe
        .ancestors()
        .find(|dir| dir.ends_with("debug") || dir.ends_with("release"))
        .expect("expected Cargo profile directory")
        .join(format!("paseo-plugin-host{}", std::env::consts::EXE_SUFFIX));
    assert!(
        host.is_file(),
        "missing {}. Run mbxl build -j 3 -p paseo-plugin-runtime --bin paseo-plugin-host first",
        host.display()
    );
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    fs::write(
        home.path().join("config.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "pluginsEnabled": true,
        }))
        .expect("test config serializes")
            + "\n",
    )
    .expect("write test config");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_directory = plugin_root.path().join("local-example");
    copy_directory(&local_plugin_fixture(), &plugin_directory);
    fs::write(
        plugin_directory.join("server").join("increment.ts"),
        BUSY_INCREMENT_HANDLER,
    )
    .expect("write busy increment handler");
    // Make the input schema accept an extra field so the request carries a
    // marker that would show up if the RPC input were logged.
    let shared_path = plugin_directory.join("shared").join("increment.ts");
    let shared = fs::read_to_string(&shared_path).expect("read shared increment contract");
    let widened = shared.replacen(
        "input: z.object({ value: z.number() })",
        "input: z.object({ value: z.number(), note: z.string() })",
        1,
    );
    assert_ne!(shared, widened, "shared increment contract should change");
    fs::write(&shared_path, widened).expect("write widened increment contract");

    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.directory.install.request",
            "requestId": "install-busy",
            "path": plugin_directory.to_string_lossy(),
        }),
    )
    .await;
    match receive_session_message(&mut client, TEST_TIMEOUT).await {
        SessionOutboundMessage::PluginDirectoryInstallResponse { payload } => {
            assert_eq!(payload.request_id, "install-busy");
            assert_eq!(payload.plugin.status, PluginStatus::Running);
        }
        other => panic!("expected directory install response, received {other:?}"),
    }

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.rpc.invoke.request",
            "requestId": "invoke-busy",
            "pluginId": "local-example",
            "method": "increment",
            "input": { "value": HANDLER_BUSY_MS, "note": SECRET_MARKER },
        }),
    )
    .await;
    match receive_session_message(&mut client, RPC_TIMEOUT_BOUND).await {
        SessionOutboundMessage::RpcError { payload } => {
            assert_eq!(payload.request_id, "invoke-busy");
            assert_eq!(
                payload.error,
                "Request failed: Plugin RPC timed out: local-example.increment"
            );
        }
        other => panic!("expected rpc_error for the timed-out RPC, received {other:?}"),
    }
    let activity: Value = serde_json::from_str(&receive_text(&mut client, TEST_TIMEOUT).await)
        .expect("activity log should be valid JSON");
    assert_eq!(activity["message"]["type"], json!("activity_log"));
    assert_eq!(
        activity["message"]["payload"]["content"],
        json!("Error: Plugin RPC timed out: local-example.increment")
    );

    bounded(async {
        loop {
            send_session_message(
                &mut client,
                json!({
                    "type": "plugin.logs.get.request",
                    "requestId": "logs-busy",
                    "pluginId": "local-example",
                }),
            )
            .await;
            let SessionOutboundMessage::PluginLogsGetResponse { payload } =
                receive_session_message(&mut client, TEST_TIMEOUT).await
            else {
                panic!("expected plugin logs response");
            };
            assert_eq!(payload.request_id, "logs-busy");
            let entries = payload
                .entries
                .iter()
                .map(|entry| (entry.stream, entry.message.as_str()))
                .collect::<Vec<_>>();
            assert!(
                entries.starts_with(&[
                    (PluginLogStream::Stdout, "[paseo] Loading plugin"),
                    (PluginLogStream::Stdout, "[paseo] Plugin ready"),
                    (
                        PluginLogStream::Stderr,
                        "[paseo] Plugin RPC timed out: local-example.increment"
                    ),
                ]),
                "{entries:?}"
            );
            assert!(
                entries
                    .iter()
                    .all(|(_, message)| !message.contains(SECRET_MARKER)),
                "plugin log must not contain RPC input"
            );
            if entries.contains(&(PluginLogStream::Stdout, "[paseo] Plugin restarted")) {
                assert_eq!(entries.len(), 5);
                assert_eq!(entries[3].0, PluginLogStream::Stderr);
                assert!(
                    entries[3]
                        .1
                        .contains("Plugin process exited: local-example")
                );
                assert!(entries[3].1.contains("RPC deadline exceeded"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.rpc.invoke.request",
            "requestId": "after-timeout",
            "pluginId": "local-example",
            "method": "increment",
            "input": { "value": 1, "note": SECRET_MARKER },
        }),
    )
    .await;
    match receive_session_message(&mut client, TEST_TIMEOUT).await {
        SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
            assert_eq!(payload.request_id, "after-timeout");
            assert_eq!(
                payload.output.as_value(),
                Some(&json!({
                    "value": 2, "handledBy": "plugin subprocess",
                }))
            );
        }
        other => panic!("expected RPC from replacement host, received {other:?}"),
    }

    timeout(RPC_TIMEOUT_BOUND, handle.shutdown())
        .await
        .expect("daemon shutdown timed out")
        .expect("daemon shutdown should succeed");
}
