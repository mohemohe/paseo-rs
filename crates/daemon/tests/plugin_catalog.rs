#[path = "../../../tests/support/paths.rs"]
mod test_paths;

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use paseo_protocol::{
    PluginCatalogGetResponsePayload, PluginListItem, PluginLogEntry, PluginStatus, RpcErrorPayload,
    SessionOutboundMessage, WSOutboundMessage, decode_ws_outbound,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(8);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(25);
const NEGATIVE_STARTUP_WAIT: Duration = Duration::from_millis(500);

#[path = "support/plugin_activity.rs"]
mod plugin_activity;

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
            "clientId": "plugin-catalog-test",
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
    plugin_activity::subscribe(&mut client).await;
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

fn write_slow_startup_server_entry(directory: &Path) {
    fs::write(
        directory.join("index.server.ts"),
        r#"import type { PluginServerContext } from "@getpaseo/plugin/server";
import { increment } from "./server/increment";
import { incrementRpc } from "./shared/increment";

// Keep startup slow for the same interval in both a debug host and
// an optimized test runtime. Limit iterations per Boa call frame.
function busySlice(end: number) {
  for (let i = 0; i < 100000 && Date.now() < end; i++) {}
}
const end = Date.now() + 1500;
while (Date.now() < end) busySlice(end);

export default function contribute(server: PluginServerContext) {
  server.handle(incrementRpc, increment);
  return () => {};
}
"#,
    )
    .expect("write slow-starting server entry");
}

fn directory_plugin_config(path: &str, enabled: Option<bool>) -> Value {
    let mut config = json!({
        "source": "directory",
        "path": path,
    });
    if let Some(enabled) = enabled {
        config["enabled"] = json!(enabled);
    }
    config
}

fn write_single_plugin_config(
    home: &TempDir,
    plugin_path: &str,
    plugins_enabled: Option<bool>,
    plugin_enabled: Option<bool>,
) {
    let mut config = json!({
        "version": 1,
        "plugins": {
            "local-example": directory_plugin_config(plugin_path, plugin_enabled),
        },
    });
    if let Some(plugins_enabled) = plugins_enabled {
        config["pluginsEnabled"] = json!(plugins_enabled);
    }
    write_config(home, config);
}

async fn list_plugins(client: &mut ClientWebSocket, request_id: &str) -> Vec<PluginListItem> {
    send_session_message(
        client,
        json!({
            "type": "plugin.list.request",
            "requestId": request_id,
        }),
    )
    .await;
    match receive_session_message(client).await {
        SessionOutboundMessage::PluginListResponse { payload } => {
            assert_eq!(payload.request_id, request_id);
            payload.plugins
        }
        other => panic!("expected plugin list response, received {other:?}"),
    }
}

async fn get_plugin_logs(
    client: &mut ClientWebSocket,
    plugin_id: &str,
    request_id: &str,
) -> Vec<PluginLogEntry> {
    send_session_message(
        client,
        json!({
            "type": "plugin.logs.get.request",
            "requestId": request_id,
            "pluginId": plugin_id,
        }),
    )
    .await;
    match receive_session_message(client).await {
        SessionOutboundMessage::PluginLogsGetResponse { payload } => {
            assert_eq!(payload.request_id, request_id);
            payload.entries
        }
        other => panic!("expected plugin logs response, received {other:?}"),
    }
}

async fn wait_for_plugin_state(
    client: &mut ClientWebSocket,
    plugin_id: &str,
    status: PluginStatus,
    error_fragment: Option<&str>,
) -> PluginListItem {
    bounded(async {
        let mut attempt = 0_u32;
        loop {
            attempt += 1;
            let request_id = format!("wait-{plugin_id}-{attempt}");
            let plugins = list_plugins(client, &request_id).await;
            if let Some(plugin) = plugins
                .into_iter()
                .find(|plugin| plugin.id.as_str() == plugin_id)
            {
                let error_matches = match error_fragment {
                    Some(fragment) => plugin
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains(fragment)),
                    None => true,
                };
                if plugin.status == status && error_matches {
                    return plugin;
                }
            }
            sleep(STARTUP_POLL_INTERVAL).await;
        }
    })
    .await
}

async fn invoke_increment(client: &mut ClientWebSocket, plugin_id: &str, request_id: &str) {
    send_session_message(
        client,
        json!({
            "type": "plugin.rpc.invoke.request",
            "requestId": request_id,
            "pluginId": plugin_id,
            "method": "increment",
            "input": { "value": 1 },
        }),
    )
    .await;
    match receive_session_message(client).await {
        SessionOutboundMessage::PluginRpcInvokeResponse { payload } => {
            assert_eq!(payload.request_id, request_id);
            let expected = json!({
                "value": 2,
                "handledBy": "plugin subprocess",
            });
            assert_eq!(payload.output.as_value(), Some(&expected));
        }
        other => panic!("expected plugin RPC invoke response, received {other:?}"),
    }
}

async fn get_catalog(
    client: &mut ClientWebSocket,
    request_id: &str,
    cached_client_bundles: Option<Value>,
) -> PluginCatalogGetResponsePayload {
    let mut request = json!({
        "type": "plugin.catalog.get.request",
        "requestId": request_id,
    });
    if let Some(cached_client_bundles) = cached_client_bundles {
        request["cachedClientBundles"] = cached_client_bundles;
    }
    send_session_message(client, request).await;
    match receive_session_message(client).await {
        SessionOutboundMessage::PluginCatalogGetResponse { payload } => {
            assert_eq!(payload.request_id, request_id);
            *payload
        }
        other => panic!("expected plugin catalog response, received {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_plugin_auto_starts_and_accepts_rpc_without_enable_request() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    write_single_plugin_config(&home, &plugin_path, Some(true), Some(true));
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    let plugin =
        wait_for_plugin_state(&mut client, "local-example", PluginStatus::Running, None).await;
    assert!(plugin.enabled);
    assert!(plugin.error.is_none());
    invoke_increment(&mut client, "local-example", "invoke-auto-started").await;

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_configured_plugin_does_not_delay_other_auto_start_or_plugin_list() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let slow_directory = plugin_root.path().join("a-slow");
    let slow_path = copy_local_plugin(&slow_directory);
    write_slow_startup_server_entry(&slow_directory);
    let good_path = copy_local_plugin(&plugin_root.path().join("z-good"));
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {
                "a-slow": directory_plugin_config(&slow_path, Some(true)),
                "z-good": directory_plugin_config(&good_path, Some(true)),
            },
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    let slow_status_when_good_started = bounded(async {
        let mut attempt = 0_u32;
        loop {
            attempt += 1;
            let request_id = format!("list-concurrent-start-{attempt}");
            let plugins = list_plugins(&mut client, &request_id).await;
            if plugins.iter().any(|plugin| {
                plugin.id.as_str() == "z-good" && plugin.status == PluginStatus::Running
            }) {
                return plugins
                    .iter()
                    .find(|plugin| plugin.id.as_str() == "a-slow")
                    .map(|plugin| plugin.status)
                    .expect("slow plugin should be listed");
            }
            sleep(STARTUP_POLL_INTERVAL).await;
        }
    })
    .await;
    assert_ne!(slow_status_when_good_started, PluginStatus::Running);

    invoke_increment(&mut client, "z-good", "invoke-healthy-during-slow-start").await;
    let plugins = list_plugins(&mut client, "list-after-healthy-rpc").await;
    assert!(plugins.iter().any(|plugin| {
        plugin.id.as_str() == "a-slow" && plugin.status != PluginStatus::Running
    }));
    wait_for_plugin_state(&mut client, "a-slow", PluginStatus::Running, None).await;

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_list_reads_manifest_without_compiling_source_graph() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let broken_directory = plugin_root.path().join("broken-source");
    let broken_path = copy_local_plugin(&broken_directory);
    fs::write(
        broken_directory.join("paseo-plugin.json"),
        serde_json::to_string_pretty(&json!({
            "id": "broken-source",
            "name": "Broken Source",
            "description": "Manifest metadata remains listable",
            "icon": "assets/icon.png",
            "media": [
                "assets/screenshot.png",
                "https://example.com/demo.mp4",
            ],
            "requirements": {
                "paseo": ">=0.8.0",
            },
        }))
        .expect("serialize plugin manifest")
            + "\n",
    )
    .expect("write plugin manifest");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {
                "broken-source": directory_plugin_config(&broken_path, Some(true)),
            },
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    wait_for_plugin_state(&mut client, "broken-source", PluginStatus::Running, None).await;
    fs::write(
        broken_directory.join("index.server.ts"),
        r#"import { readdirSync } from "node:fs";

export default function contribute() {
  void readdirSync;
  return () => {};
}
"#,
    )
    .expect("write uncompilable server entry");

    let plugins = list_plugins(&mut client, "list-after-source-break").await;
    let plugin = plugins
        .into_iter()
        .find(|plugin| plugin.id.as_str() == "broken-source")
        .expect("configured plugin should be listed");
    assert_eq!(plugin.status, PluginStatus::Running);
    assert!(plugin.error.is_none());
    assert_eq!(plugin.name.as_deref(), Some("Broken Source"));
    assert_eq!(
        plugin.description.as_deref(),
        Some("Manifest metadata remains listable")
    );
    assert_eq!(plugin.icon.as_deref(), Some("assets/icon.png"));
    assert_eq!(
        plugin
            .media
            .as_ref()
            .map(|media| { media.iter().map(String::as_str).collect::<Vec<_>>() }),
        Some(vec![
            "assets/screenshot.png",
            "https://example.com/demo.mp4"
        ])
    );
    assert!(plugin.enabled);

    fs::write(
        broken_directory.join("index.server.ts"),
        r#"import type { PluginServerContext } from "@getpaseo/plugin/server";
import { increment } from "./server/increment";
import { incrementRpc } from "./shared/increment";

export default function contribute(server: PluginServerContext) {
  server.handle(incrementRpc, increment);
  return () => {};
}
"#,
    )
    .expect("restore valid server entry");
    fs::write(broken_directory.join("paseo-plugin.json"), "{not json")
        .expect("write invalid plugin manifest");
    let invalid_manifest_plugins = list_plugins(&mut client, "list-invalid-manifest").await;
    let invalid_manifest_plugin = invalid_manifest_plugins
        .into_iter()
        .find(|plugin| plugin.id.as_str() == "broken-source")
        .expect("configured plugin should remain listed");
    assert_eq!(invalid_manifest_plugin.status, PluginStatus::Running);
    assert!(invalid_manifest_plugin.error.is_none());
    assert!(invalid_manifest_plugin.name.is_none());
    assert!(invalid_manifest_plugin.description.is_none());
    assert!(invalid_manifest_plugin.icon.is_none());
    assert!(invalid_manifest_plugin.media.is_none());

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_during_slow_plugin_start_is_bounded_and_releases_pid_lock() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let slow_directory = plugin_root.path().join("slow-shutdown");
    let slow_path = copy_local_plugin(&slow_directory);
    write_slow_startup_server_entry(&slow_directory);
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {
                "slow-shutdown": directory_plugin_config(&slow_path, Some(true)),
            },
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    bounded(async {
        let mut attempt = 0_u32;
        loop {
            attempt += 1;
            let request_id = format!("logs-slow-start-{attempt}");
            let entries = get_plugin_logs(&mut client, "slow-shutdown", &request_id).await;
            if entries
                .iter()
                .any(|entry| entry.message.contains("[paseo] Loading plugin"))
            {
                break;
            }
            sleep(STARTUP_POLL_INTERVAL).await;
        }
    })
    .await;

    shutdown_cleanly(handle).await;

    assert!(
        !home.path().join("paseo.pid").exists(),
        "plugin-aware teardown must complete before the pid lock is released"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_plugin_does_not_auto_start_when_plugins_enabled_is_false_or_absent() {
    for plugins_enabled in [Some(false), None] {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let plugin_root = tempfile::tempdir().expect("temp plugin root");
        let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
        write_single_plugin_config(&home, &plugin_path, plugins_enabled, Some(true));
        let handle = start_test_daemon(&home).await;
        let mut client = connect_client(&handle).await;

        sleep(NEGATIVE_STARTUP_WAIT).await;
        let plugins = list_plugins(&mut client, "list-not-started").await;
        let plugin = plugins
            .iter()
            .find(|plugin| plugin.id.as_str() == "local-example")
            .expect("configured plugin should be listed");
        assert_eq!(plugin.status, PluginStatus::Disabled);

        send_session_message(
            &mut client,
            json!({
                "type": "plugin.rpc.invoke.request",
                "requestId": "invoke-not-started",
                "pluginId": "local-example",
                "method": "increment",
                "input": { "value": 1 },
            }),
        )
        .await;
        let error = receive_rpc_error_and_activity(&mut client).await;
        assert_eq!(error.request_id, "invoke-not-started");
        assert_eq!(
            error.error,
            "Request failed: Plugin is not available: local-example"
        );

        shutdown_cleanly(handle).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_returns_client_bundle_and_omits_it_only_for_matching_cached_hash() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    write_single_plugin_config(&home, &plugin_path, Some(true), Some(true));
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    wait_for_plugin_state(&mut client, "local-example", PluginStatus::Running, None).await;

    let catalog = get_catalog(&mut client, "catalog-initial", None).await;
    assert_eq!(catalog.plugins.len(), 1);
    let entry = &catalog.plugins[0];
    assert_eq!(entry.id.as_str(), "local-example");
    let hash = entry
        .client_bundle_hash
        .as_deref()
        .expect("catalog entry should include a client bundle hash");
    assert_eq!(hash.len(), 64);
    assert!(
        hash.chars()
            .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase())
    );
    assert_eq!(
        entry
            .requirements
            .as_ref()
            .and_then(|requirements| requirements.paseo.as_deref()),
        Some(">=0.8.0")
    );
    let client_bundle = entry
        .client_bundle
        .as_deref()
        .expect("uncached catalog entry should include the client bundle");
    assert!(client_bundle.starts_with("(function(require) {"));
    assert!(client_bundle.ends_with("})"));
    assert!(client_bundle.contains("react/jsx-runtime"));
    assert!(!client_bundle.contains("@paseo/plugin-jsx"));
    assert_eq!(
        hash,
        format!("{:x}", Sha256::digest(client_bundle.as_bytes()))
    );

    let cached_catalog = get_catalog(
        &mut client,
        "catalog-matching-cache",
        Some(json!([
            {
                "id": "local-example",
                "clientBundleHash": hash,
            }
        ])),
    )
    .await;
    assert_eq!(cached_catalog.plugins.len(), 1);
    assert_eq!(
        cached_catalog.plugins[0].client_bundle_hash.as_deref(),
        Some(hash)
    );
    assert!(cached_catalog.plugins[0].client_bundle.is_none());

    let wrong_hash = "0".repeat(64);
    let uncached_catalog = get_catalog(
        &mut client,
        "catalog-wrong-cache",
        Some(json!([
            {
                "id": "local-example",
                "clientBundleHash": wrong_hash,
            }
        ])),
    )
    .await;
    assert_eq!(uncached_catalog.plugins.len(), 1);
    assert_eq!(
        uncached_catalog.plugins[0].client_bundle.as_deref(),
        Some(client_bundle)
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_configured_plugin_is_failed_while_other_plugin_runs_and_daemon_serves() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let good_path = copy_local_plugin(&plugin_root.path().join("good"));
    let broken_directory = plugin_root.path().join("broken");
    let broken_path = copy_local_plugin(&broken_directory);
    fs::write(
        broken_directory.join("index.server.ts"),
        "throw new Error(\"server entry exploded\");\nexport default function contribute(server) { return () => {}; }\n",
    )
    .expect("write throwing server entry");
    write_config(
        &home,
        json!({
            "version": 1,
            "pluginsEnabled": true,
            "plugins": {
                "broken": directory_plugin_config(&broken_path, Some(true)),
                "good": directory_plugin_config(&good_path, Some(true)),
            },
        }),
    );
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;

    let broken = wait_for_plugin_state(
        &mut client,
        "broken",
        PluginStatus::Failed,
        Some("server entry exploded"),
    )
    .await;
    assert!(
        broken
            .error
            .as_deref()
            .is_some_and(|error| error.contains("server entry exploded"))
    );
    let good = wait_for_plugin_state(&mut client, "good", PluginStatus::Running, None).await;
    assert!(good.enabled);
    invoke_increment(&mut client, "good", "invoke-good-after-broken").await;

    send_session_message(
        &mut client,
        json!({
            "type": "ping",
            "requestId": "ping-after-startup-failure",
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::Pong { payload } => {
            assert_eq!(payload.request_id, "ping-after-startup-failure");
        }
        other => panic!("expected daemon pong after plugin failure, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_subscribe_returns_unknown_method_error_without_subscribe_response() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let plugin_root = tempfile::tempdir().expect("temp plugin root");
    let plugin_path = copy_local_plugin(&plugin_root.path().join("local-example"));
    write_single_plugin_config(&home, &plugin_path, Some(true), Some(true));
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(&handle).await;
    wait_for_plugin_state(&mut client, "local-example", PluginStatus::Running, None).await;

    send_session_message(
        &mut client,
        json!({
            "type": "plugin.rpc.subscribe.request",
            "requestId": "subscribe-unsupported",
            "pluginId": "local-example",
            "method": "increment",
            "input": {},
        }),
    )
    .await;
    let error = receive_rpc_error_and_activity(&mut client).await;
    assert_eq!(error.request_id, "subscribe-unsupported");
    assert_eq!(
        error.request_type.as_deref(),
        Some("plugin.rpc.subscribe.request")
    );
    assert_eq!(error.code.as_deref(), Some("handler_error"));
    assert_eq!(
        error.error,
        "Request failed: Plugin local-example does not contribute subscription increment"
    );

    send_session_message(
        &mut client,
        json!({
            "type": "ping",
            "requestId": "ping-after-subscribe",
        }),
    )
    .await;
    match receive_session_message(&mut client).await {
        SessionOutboundMessage::Pong { payload } => {
            assert_eq!(payload.request_id, "ping-after-subscribe");
        }
        other => panic!("expected pong immediately after the subscribe error, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}
