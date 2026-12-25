use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_core::acquire_pid_lock;
use paseo_daemon::integrations::OfflineCommitMessageGenerator;
use paseo_daemon::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonConfig, DaemonHandle,
    DaemonIntegrations, start_daemon, start_daemon_with_hello_timeout,
    start_daemon_with_integrations, start_daemon_with_pid_lock_heartbeat_interval,
    start_daemon_with_websocket_size_limit,
};
use paseo_protocol::{
    DaemonPermission, IsoDateTimeString, SessionOutboundMessage, UuidString, WSOutboundMessage,
    decode_ws_outbound,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const TEST_TIMEOUT: Duration = Duration::from_secs(3);
const TEST_WEBSOCKET_SIZE_LIMIT_BYTES: usize = 64 * 1024;
const TUNGSTENITE_DEFAULT_LIKE_TEST_THRESHOLD_BYTES: usize = 16 * 1024;
const TEST_WEBSOCKET_PAYLOAD_BYTES: usize = 32 * 1024;

pub(super) type ClientWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type ClientHandshakeResponse = tungstenite::handshake::client::Response;

pub(super) async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("test operation timed out")
}

pub(super) fn daemon_config(home: &TempDir) -> DaemonConfig {
    DaemonConfig {
        paseo_home: home.path().to_path_buf(),
        listen: "0".to_owned(),
    }
}

pub(super) async fn start_test_daemon(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon(daemon_config(home)))
        .await
        .expect("daemon should start")
}

async fn start_test_daemon_with_websocket_size_limit(home: &TempDir) -> DaemonHandle {
    bounded(start_daemon_with_websocket_size_limit(
        daemon_config(home),
        TEST_WEBSOCKET_SIZE_LIMIT_BYTES,
    ))
    .await
    .expect("daemon should start")
}

fn websocket_url(addr: SocketAddr, path: &str) -> String {
    format!("ws://{addr}{path}")
}

pub(super) fn client_request(
    addr: SocketAddr,
    path: &str,
    subprotocols: &[&str],
) -> tungstenite::ClientRequestBuilder {
    let uri = websocket_url(addr, path)
        .parse()
        .expect("test WebSocket URL should parse");
    let mut request = tungstenite::ClientRequestBuilder::new(uri);
    for subprotocol in subprotocols {
        request = request.with_sub_protocol(*subprotocol);
    }
    request
}

async fn connect_client_with_response(
    addr: SocketAddr,
    path: &str,
    subprotocols: &[&str],
) -> Result<(ClientWebSocket, ClientHandshakeResponse), tungstenite::Error> {
    bounded(connect_async(client_request(addr, path, subprotocols))).await
}

async fn connect_client(
    addr: SocketAddr,
    path: &str,
) -> Result<ClientWebSocket, tungstenite::Error> {
    connect_client_with_response(addr, path, &[])
        .await
        .map(|(websocket, _response)| websocket)
}

pub(super) async fn send_json(client: &mut ClientWebSocket, value: Value) {
    bounded(client.send(Message::text(value.to_string())))
        .await
        .expect("client write should succeed");
}

async fn receive_message(client: &mut ClientWebSocket) -> Message {
    bounded(client.next())
        .await
        .expect("websocket closed before a message arrived")
        .expect("websocket read should succeed")
}

pub(super) async fn receive_text(client: &mut ClientWebSocket) -> String {
    match receive_message(client).await {
        Message::Text(text) => text.to_string(),
        other => panic!("expected a text message, received {other:?}"),
    }
}

async fn receive_outbound(client: &mut ClientWebSocket) -> WSOutboundMessage {
    let text = receive_text(client).await;
    decode_ws_outbound(&text).expect("server sent a decodable outbound message")
}

async fn receive_outbound_skipping_activity_logs(
    client: &mut ClientWebSocket,
) -> WSOutboundMessage {
    loop {
        let text = receive_text(client).await;
        let is_activity_log = serde_json::from_str::<Value>(&text)
            .ok()
            .is_some_and(|frame| {
                frame.pointer("/message/type").and_then(Value::as_str) == Some("activity_log")
            });
        if !is_activity_log {
            return decode_ws_outbound(&text).expect("server sent a decodable outbound message");
        }
    }
}

pub(super) async fn receive_close(client: &mut ClientWebSocket) -> (u16, String) {
    loop {
        match receive_message(client).await {
            Message::Close(Some(frame)) => {
                return (u16::from(frame.code), frame.reason.to_string());
            }
            Message::Close(None) => panic!("expected a close code, received a bare close frame"),
            Message::Text(_) => continue,
            other => panic!("expected a close frame, received {other:?}"),
        }
    }
}

pub(super) fn valid_hello() -> Value {
    json!({
        "type": "hello",
        "clientId": "transport-test",
        "clientType": "cli",
        "protocolVersion": 1,
    })
}

fn hello_with_session_permissions(session_permissions: Value) -> Value {
    let mut hello = valid_hello();
    hello
        .as_object_mut()
        .expect("hello is an object")
        .insert("sessionPermissions".to_owned(), session_permissions);
    hello
}

fn owner_permissions() -> Vec<DaemonPermission> {
    vec![
        DaemonPermission::DaemonRead,
        DaemonPermission::DaemonManage,
        DaemonPermission::TunnelManage,
        DaemonPermission::AccessManage,
        DaemonPermission::WorkspaceRead,
        DaemonPermission::WorkspaceWrite,
        DaemonPermission::WorkspaceManage,
        DaemonPermission::AutomationManage,
        DaemonPermission::HubExecute,
    ]
}

pub(super) async fn connect_with_hello_message(addr: SocketAddr, hello: Value) -> ClientWebSocket {
    let mut client = connect_client(addr, "/ws")
        .await
        .expect("/ws handshake should succeed");
    send_json(&mut client, hello).await;
    client
}

pub(super) async fn connect_with_hello(addr: SocketAddr) -> ClientWebSocket {
    connect_with_hello_message(addr, valid_hello()).await
}

pub(super) async fn shutdown_cleanly(handle: DaemonHandle) {
    bounded(handle.shutdown())
        .await
        .expect("daemon shutdown should succeed");
}

fn foreign_lock_json(pid: u64) -> String {
    let foreign_home = tempfile::tempdir().expect("temp foreign PASEO_HOME");
    acquire_pid_lock(foreign_home.path(), None, Some(pid)).expect("write foreign lock");
    fs::read_to_string(foreign_home.path().join("paseo.pid")).expect("read foreign lock")
}

#[cfg(unix)]
struct ForeignProcess {
    child: std::process::Child,
}

#[cfg(unix)]
impl Drop for ForeignProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn spawn_live_foreign_process() -> ForeignProcess {
    let child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a live foreign process");
    ForeignProcess { child }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_hello_receives_server_info_first() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            assert_eq!(payload.protocol_version, Some(1));
            assert!(!payload.server_id.as_str().is_empty());
            let features = payload.features.expect("server_info features");
            assert_eq!(features["daemonStatusRpc"], true);
            assert_eq!(features["daemonConfigReload"], true);
            assert_eq!(features["plugins"], true);
            assert_eq!(features["pluginManagement"], true);
            assert_eq!(features["pluginGitManagement"], true);
            assert_eq!(features["pluginSourceInstallation"], true);
            assert_eq!(features["pluginSourceUpdates"], true);
            assert_eq!(features["pluginRegistry"], true);
            assert_eq!(features["pluginRegistryScorecards"], true);
            assert_eq!(features["pluginSubscriptions"], true);
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omitted_session_permissions_receive_full_server_info_permissions() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            assert_eq!(payload.permissions, Some(owner_permissions()));
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_session_permissions_intersect_server_info_permissions() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let hello =
        hello_with_session_permissions(json!(["workspace.read", "daemon.read", "tunnel.manage",]));
    let mut client = connect_with_hello_message(handle.local_addr(), hello).await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            assert_eq!(
                payload.permissions,
                Some(vec![
                    DaemonPermission::DaemonRead,
                    DaemonPermission::TunnelManage,
                    DaemonPermission::WorkspaceRead,
                ])
            );
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }

    let mut unrestricted_client = connect_with_hello(handle.local_addr()).await;
    match receive_outbound(&mut unrestricted_client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            assert_eq!(payload.permissions, Some(owner_permissions()));
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_empty_session_permissions_receive_empty_server_info_permissions() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let hello = hello_with_session_permissions(json!([]));
    let mut client = connect_with_hello_message(handle.local_addr(), hello).await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            assert_eq!(payload.permissions, Some(Vec::<DaemonPermission>::new()));
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_read_session_permissions_allow_reads_and_enforce_upstream_denials() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let hello = hello_with_session_permissions(json!(["workspace.read"]));
    let mut client = connect_with_hello_message(handle.local_addr(), hello).await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { payload },
        } => {
            assert_eq!(
                payload.permissions,
                Some(vec![DaemonPermission::WorkspaceRead])
            );
        }
        other => panic!("expected server_info status first, received {other:?}"),
    }

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "fetch_workspaces_request",
                "requestId": "restricted-fetch",
            },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::FetchWorkspacesResponse { payload },
        } => {
            assert_eq!(payload.request_id, "restricted-fetch");
        }
        other => panic!("expected fetch_workspaces_response, received {other:?}"),
    }

    let missing = home.path().join("restricted-missing");
    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "workspace.create.request",
                "requestId": "restricted-create",
                "source": { "kind": "directory", "path": missing.to_string_lossy() },
            },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "restricted-create");
            assert_eq!(
                payload.request_type.as_deref(),
                Some("workspace.create.request")
            );
            assert_eq!(
                payload.error,
                "Session is not authorized for workspace.create.request"
            );
            assert_eq!(payload.code.as_deref(), Some("access_denied"));
        }
        other => panic!("expected workspace.create denial, received {other:?}"),
    }

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "agent_permission_response",
                "agentId": "agent-1",
                "requestId": "restricted-permission",
                "response": { "behavior": "allow" },
            },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "restricted-permission");
            assert_eq!(
                payload.request_type.as_deref(),
                Some("agent_permission_response")
            );
            assert_eq!(
                payload.error,
                "Session is not authorized for agent_permission_response"
            );
            assert_eq!(payload.code.as_deref(), Some("access_denied"));
        }
        other => panic!("expected agent_permission_response denial, received {other:?}"),
    }

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "ping",
                "requestId": "restricted-ping",
                "clientSentAt": 123,
            },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "restricted-ping");
            assert_eq!(payload.request_type.as_deref(), Some("ping"));
            assert_eq!(payload.error, "Session is not authorized for ping");
            assert_eq!(payload.code.as_deref(), Some("access_denied"));
        }
        other => panic!("expected ping denial, received {other:?}"),
    }

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "subscription.release.request",
                "requestId": "restricted-release",
                "subscriptionId": "unknown-subscription",
            },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::SubscriptionReleaseResponse { payload },
        } => {
            assert_eq!(payload.request_id, "restricted-release");
            assert_eq!(payload.subscription_id, "unknown-subscription");
        }
        other => panic!("expected subscription.release.response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrestricted_session_permissions_continue_to_reach_services() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "ping",
                "requestId": "unrestricted-ping",
                "clientSentAt": 123,
            },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Pong { payload },
        } => {
            assert_eq!(payload.request_id, "unrestricted-ping");
        }
        other => panic!("expected session pong, received {other:?}"),
    }

    let missing = home.path().join("unrestricted-missing");
    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "workspace.create.request",
                "requestId": "unrestricted-create",
                "source": { "kind": "directory", "path": missing.to_string_lossy() },
            },
        }),
    )
    .await;
    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "unrestricted-create");
            assert_eq!(
                payload.request_type.as_deref(),
                Some("workspace.create.request")
            );
            assert_eq!(payload.code.as_deref(), Some("directory_not_found"));
        }
        other => panic!("expected workspace service response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_offered_subprotocol_is_selected_and_hello_completes() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let (mut client, response) =
        connect_client_with_response(handle.local_addr(), "/ws", &["paseo.bearer.x", "other"])
            .await
            .expect("/ws handshake with subprotocols should succeed");

    assert_eq!(
        response
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|value| value.to_str().ok()),
        Some("paseo.bearer.x")
    );

    send_json(&mut client, valid_hello()).await;
    assert!(matches!(
        receive_outbound(&mut client).await,
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { .. },
        }
    ));

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_offered_subprotocol_has_no_response_protocol_and_hello_completes() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let (mut client, response) = connect_client_with_response(handle.local_addr(), "/ws", &[])
        .await
        .expect("/ws handshake without subprotocols should succeed");

    assert!(response.headers().get("Sec-WebSocket-Protocol").is_none());

    send_json(&mut client, valid_hello()).await;
    assert!(matches!(
        receive_outbound(&mut client).await,
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Status { .. },
        }
    ));

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_ping_above_default_like_test_threshold_and_below_injected_limit_is_accepted() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon_with_websocket_size_limit(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;
    let padding = "x".repeat(TEST_WEBSOCKET_PAYLOAD_BYTES);
    let request = json!({
        "type": "session",
        "message": {
            "type": "ping",
            "requestId": "large-session-ping",
            "clientSentAt": 123,
            "padding": padding,
        },
    });
    let wire_bytes = request.to_string().len();
    assert!(wire_bytes > TUNGSTENITE_DEFAULT_LIKE_TEST_THRESHOLD_BYTES);
    assert!(wire_bytes < TEST_WEBSOCKET_SIZE_LIMIT_BYTES);

    send_json(&mut client, request).await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Pong { payload },
        } => {
            assert_eq!(payload.request_id, "large-session-ping");
            assert_eq!(payload.client_sent_at, Some(123));
        }
        other => panic!("expected large session ping to receive a pong, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_websocket_frame_closes_with_1009() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon_with_websocket_size_limit(&home).await;
    let mut stream = bounded(TcpStream::connect(handle.local_addr()))
        .await
        .expect("raw client should connect");
    let request = format!(
        "GET /ws HTTP/1.1\r\n\
         Host: {}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         \r\n",
        handle.local_addr()
    );
    bounded(stream.write_all(request.as_bytes()))
        .await
        .expect("raw handshake write should succeed");

    let mut handshake_response = Vec::new();
    let mut byte = [0_u8; 1];
    while !handshake_response.ends_with(b"\r\n\r\n") {
        let read = bounded(stream.read(&mut byte))
            .await
            .expect("raw handshake read should succeed");
        assert!(read > 0, "raw handshake closed before the response ended");
        handshake_response.push(byte[0]);
    }
    assert!(
        handshake_response.starts_with(b"HTTP/1.1 101"),
        "raw handshake should switch protocols, received {}",
        String::from_utf8_lossy(&handshake_response)
    );

    let oversized_len = (TEST_WEBSOCKET_SIZE_LIMIT_BYTES + 1) as u64;
    let mut frame_header = Vec::with_capacity(14);
    frame_header.push(0x82);
    frame_header.push(0xff);
    frame_header.extend_from_slice(&oversized_len.to_be_bytes());
    frame_header.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    bounded(stream.write_all(&frame_header))
        .await
        .expect("oversized frame header write should succeed");

    let mut close_header = [0_u8; 2];
    bounded(stream.read_exact(&mut close_header))
        .await
        .expect("close frame header should be readable");
    assert_eq!(close_header[0], 0x88);
    assert_eq!(close_header[1] & 0x80, 0);
    let close_len = usize::from(close_header[1] & 0x7f);
    assert!(close_len >= 2);
    let mut close_payload = vec![0_u8; close_len];
    bounded(stream.read_exact(&mut close_payload))
        .await
        .expect("close frame payload should be readable");
    assert_eq!(
        u16::from_be_bytes([close_payload[0], close_payload[1]]),
        1009
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_ping_receives_root_pong() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    send_json(&mut client, json!({ "type": "ping" })).await;
    assert_eq!(receive_outbound(&mut client).await, WSOutboundMessage::Pong);

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_ping_receives_session_pong_with_timestamps() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "ping",
                "requestId": "session-ping-1",
                "clientSentAt": 123,
            },
        }),
    )
    .await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::Pong { payload },
        } => {
            assert_eq!(payload.request_id, "session-ping-1");
            assert_eq!(payload.client_sent_at, Some(123));
            assert!(payload.server_received_at > 0);
            assert!(payload.server_sent_at >= payload.server_received_at);
        }
        other => panic!("expected session pong, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_failure_receives_rpc_error_with_request_id() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    let missing = home.path().join("definitely-missing");
    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "workspace.create.request",
                "requestId": "failure-1",
                "source": { "kind": "directory", "path": missing.to_string_lossy() },
            },
        }),
    )
    .await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "failure-1");
            assert_eq!(
                payload.request_type.as_deref(),
                Some("workspace.create.request")
            );
            assert_eq!(payload.code.as_deref(), Some("directory_not_found"));
        }
        other => panic!("expected rpc_error, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn id_less_failed_request_receives_uncorrelated_activity_log() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "cancel_agent_request",
                "agentId": "agent-1",
            },
        }),
    )
    .await;

    let text = receive_text(&mut client).await;
    let frame: Value = serde_json::from_str(&text).expect("uncorrelated error should be JSON");
    assert_eq!(frame["type"], json!("session"));
    assert_eq!(frame["message"]["type"], json!("activity_log"));
    let payload = &frame["message"]["payload"];
    assert_eq!(payload["type"], json!("error"));
    assert!(
        payload["id"]
            .as_str()
            .is_some_and(|id| UuidString::new(id).is_ok()),
        "activity_log id should be a UUID string"
    );
    assert!(
        payload["timestamp"]
            .as_str()
            .is_some_and(|timestamp| IsoDateTimeString::new(timestamp).is_ok()),
        "activity_log timestamp should be an ISO UTC string"
    );
    assert_eq!(
        payload["content"],
        json!("Failed to cancel agent: Agent not found: agent-1")
    );

    send_json(&mut client, json!({ "type": "ping" })).await;
    assert_eq!(receive_outbound(&mut client).await, WSOutboundMessage::Pong);

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_empty_string_request_id_is_preserved_in_rpc_error() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    let missing = home.path().join("definitely-missing");
    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "workspace.create.request",
                "requestId": "",
                "source": { "kind": "directory", "path": missing.to_string_lossy() },
            },
        }),
    )
    .await;

    match receive_outbound_skipping_activity_logs(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "");
            assert_eq!(
                payload.request_type.as_deref(),
                Some("workspace.create.request")
            );
        }
        other => panic!("expected rpc_error, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undecodable_session_message_receives_protocol_error_and_stays_open() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "unknown.request",
                "requestId": "invalid-1",
            },
        }),
    )
    .await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "invalid-1");
            assert_eq!(payload.request_type.as_deref(), Some("unknown.request"));
            assert_eq!(payload.code.as_deref(), Some("unknown_schema"));
            assert!(payload.error.contains("Unknown request"));
        }
        other => panic!("expected protocol-failure rpc_error, received {other:?}"),
    }

    send_json(&mut client, json!({ "type": "ping" })).await;
    assert_eq!(receive_outbound(&mut client).await, WSOutboundMessage::Pong);

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipelined_requests_on_one_connection_both_receive_rpc_errors() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    for request_id in ["pipeline-1", "pipeline-2"] {
        let missing = home.path().join(format!("missing-{request_id}"));
        send_json(
            &mut client,
            json!({
                "type": "session",
                "message": {
                    "type": "workspace.create.request",
                    "requestId": request_id,
                    "source": { "kind": "directory", "path": missing.to_string_lossy() },
                },
            }),
        )
        .await;
    }

    let mut request_ids = Vec::new();
    for _ in 0..2 {
        match receive_outbound(&mut client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::RpcError { payload },
            } => {
                assert_eq!(
                    payload.request_type.as_deref(),
                    Some("workspace.create.request")
                );
                assert_eq!(payload.code.as_deref(), Some("directory_not_found"));
                request_ids.push(payload.request_id);
            }
            other => panic!("expected rpc_error, received {other:?}"),
        }
    }
    request_ids.sort();
    assert_eq!(
        request_ids,
        vec!["pipeline-1".to_owned(), "pipeline-2".to_owned()]
    );

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_subscription_release_receives_upstream_shaped_response() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    send_json(
        &mut client,
        json!({
            "type": "session",
            "message": {
                "type": "subscription.release.request",
                "requestId": "release-1",
                "subscriptionId": "unknown-subscription",
            },
        }),
    )
    .await;

    match receive_outbound(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::SubscriptionReleaseResponse { payload },
        } => {
            assert_eq!(payload.request_id, "release-1");
            assert_eq!(payload.subscription_id, "unknown-subscription");
        }
        other => panic!("expected subscription.release.response, received {other:?}"),
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_arriving_during_shutdown_does_not_hang_teardown() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    let shutdown_task = tokio::spawn(async move { handle.shutdown().await });
    let request = json!({
        "type": "session",
        "message": {
            "type": "fetch_agents_request",
            "requestId": "during-shutdown",
        },
    });
    let _ = bounded(client.send(Message::text(request.to_string()))).await;

    let shutdown_result = bounded(shutdown_task)
        .await
        .expect("daemon shutdown task should join");
    shutdown_result.expect("daemon shutdown should succeed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_hello_closes_with_4002() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(handle.local_addr(), "/ws")
        .await
        .expect("/ws handshake should succeed");

    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": " ",
            "clientType": "cli",
            "protocolVersion": 1,
        }),
    )
    .await;

    let (code, _reason) = receive_close(&mut client).await;
    assert_eq!(code, 4002);

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_protocol_version_closes_with_4003() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_client(handle.local_addr(), "/ws")
        .await
        .expect("/ws handshake should succeed");

    send_json(
        &mut client,
        json!({
            "type": "hello",
            "clientId": "transport-test",
            "clientType": "cli",
            "protocolVersion": 0,
            "capabilities": {
                "hello_rejection": true,
            },
        }),
    )
    .await;

    let (code, reason) = receive_close(&mut client).await;
    assert_eq!(code, 4003);
    assert_eq!(reason, "Incompatible protocol version");

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_timeout_closes_with_4001() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = bounded(start_daemon_with_hello_timeout(
        daemon_config(&home),
        Duration::from_millis(50),
    ))
    .await
    .expect("daemon should start");
    let mut client = connect_client(handle.local_addr(), "/ws")
        .await
        .expect("/ws handshake should succeed");

    let (code, reason) = receive_close(&mut client).await;
    assert_eq!(code, 4001);
    assert_eq!(reason, "Hello timeout");

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_ws_path_is_rejected_during_handshake() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;

    match connect_client(handle.local_addr(), "/not-ws").await {
        Err(tungstenite::Error::Http(response)) => {
            assert_eq!(response.status().as_u16(), 404);
        }
        Err(error) => panic!("expected HTTP handshake rejection, received {error:?}"),
        Ok(_) => panic!("non-/ws handshake unexpectedly succeeded"),
    }

    shutdown_cleanly(handle).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_foreign_pid_lock_blocks_daemon_start() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let foreign_process = spawn_live_foreign_process();
    let foreign_pid = u64::from(foreign_process.child.id());
    acquire_pid_lock(home.path(), None, Some(foreign_pid)).expect("write a live foreign pid lock");

    let error = bounded(start_daemon(daemon_config(&home)))
        .await
        .expect_err("a live foreign pid lock must fail daemon startup");
    match error {
        paseo_daemon::DaemonError::AlreadyRunning => {}
        other => panic!("expected already-running error, received {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pid_lock_ownership_loss_closes_clients_with_1001_and_skips_lock_release() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = bounded(start_daemon_with_pid_lock_heartbeat_interval(
        daemon_config(&home),
        Duration::from_millis(20),
    ))
    .await
    .expect("daemon should start");
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;
    let pid_path = home.path().join("paseo.pid");
    let original_lock = fs::read_to_string(&pid_path).expect("read original pid lock");
    let foreign_pid = u64::from(std::process::id()) + 1;

    fs::write(&pid_path, foreign_lock_json(foreign_pid))
        .expect("replace the pid lock with a different owner");

    let (code, reason) = receive_close(&mut client).await;
    assert_eq!(code, 1001);
    assert_eq!(reason, "Server shutting down");
    bounded(handle.wait_for_teardown()).await;

    fs::write(&pid_path, original_lock.as_bytes())
        .expect("restore the original lock before shutdown");
    timeout(Duration::from_millis(500), handle.shutdown())
        .await
        .expect("ownership-loss shutdown should return quickly")
        .expect("daemon shutdown should succeed");
    assert_eq!(
        fs::read_to_string(&pid_path).expect("pid lock should survive ownership-loss shutdown"),
        original_lock
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_releases_pid_lock_and_closes_clients_with_1001() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    shutdown_cleanly(handle).await;

    let (code, reason) = receive_close(&mut client).await;
    assert_eq!(code, 1001);
    assert_eq!(reason, "Server shutting down");
    assert!(
        !home.path().join("paseo.pid").exists(),
        "shutdown must release the pid lock"
    );
}

/// A Claude usage backend without a login: no credentials, no network.
struct NoClaudeLogin;

impl ClaudeUsageBackend for NoClaudeLogin {
    fn read_credentials(&self) -> Option<ClaudeCredentials> {
        None
    }

    fn fetch(&self, _path: &str, _access_token: &str) -> Result<ClaudeHttpResponse, String> {
        Err("no network in tests".to_owned())
    }
}

/// External integrations that never reach the real `gh`, Keychain or network.
fn offline_integrations(home: &TempDir) -> DaemonIntegrations {
    DaemonIntegrations {
        plugin_registry: None,
        network_interfaces: std::sync::Arc::new(
            paseo_daemon::integrations::OfflineNetworkInterfaces::default(),
        ),
        tunnels: Vec::new(),
        gh_program: home.path().join("missing-gh"),
        ssh_program: "/nonexistent/paseo-tests/ssh".into(),
        tea_program: "/nonexistent/paseo-tests/tea".into(),
        glab_program: "/nonexistent/paseo-tests/glab".into(),
        git_poll_interval: Duration::from_secs(60),
        commit_message_generator: std::sync::Arc::new(OfflineCommitMessageGenerator),
        claude_usage: std::sync::Arc::new(NoClaudeLogin),
    }
}

fn sidebar_git_requests(cwd: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "workspace.pin.set.request",
            json!({"workspaceId": "ws-1", "pinned": true}),
        ),
        ("project.list.request", json!({})),
        ("usage.list_reports.request", json!({"forceRefresh": true})),
        ("checkout_status_request", json!({"cwd": cwd})),
        ("checkout_pr_status_request", json!({"cwd": cwd})),
        (
            "checkout_commit_request",
            json!({"cwd": cwd, "addAll": true}),
        ),
        ("checkout_pull_request", json!({"cwd": cwd})),
        ("checkout_push_request", json!({"cwd": cwd})),
    ]
}

fn session_request(request_type: &str, request_id: &str, fields: &Value) -> Value {
    let mut message = fields.clone();
    let object = message.as_object_mut().expect("request fields object");
    object.insert("type".to_owned(), json!(request_type));
    object.insert("requestId".to_owned(), json!(request_id));
    json!({ "type": "session", "message": message })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sidebar_git_requests_decode_and_route_with_upstream_permissions() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let checkout = tempfile::tempdir().expect("non-git directory");
    let cwd = checkout.path().to_string_lossy().into_owned();
    let handle = bounded(start_daemon_with_integrations(
        daemon_config(&home),
        offline_integrations(&home),
    ))
    .await
    .expect("daemon should start");

    // An owner session reaches the router for every request (no
    // unknown_schema), and each request settles with a correlated answer.
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;
    for (request_type, fields) in sidebar_git_requests(&cwd) {
        let request_id = format!("owner-{request_type}");
        send_json(
            &mut client,
            session_request(request_type, &request_id, &fields),
        )
        .await;
        match receive_outbound_skipping_activity_logs(&mut client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::RpcError { payload },
            } => {
                assert_eq!(payload.request_id, request_id);
                assert_eq!(payload.request_type.as_deref(), Some(request_type));
                assert!(
                    !matches!(
                        payload.code.as_deref(),
                        Some("unknown_schema" | "invalid_message" | "access_denied")
                    ),
                    "{request_type} was not routed: {payload:?}"
                );
            }
            WSOutboundMessage::Session { .. } => {}
            other => panic!("expected {request_type} to be routed, received {other:?}"),
        }
    }

    // Upstream operation permissions: a workspace.read session may read
    // checkout status but may not pin, commit, push or read usage.
    let mut reader = connect_with_hello_message(
        handle.local_addr(),
        hello_with_session_permissions(json!(["workspace.read"])),
    )
    .await;
    let _server_info = receive_outbound(&mut reader).await;
    for (request_type, fields) in sidebar_git_requests(&cwd) {
        let request_id = format!("reader-{request_type}");
        send_json(
            &mut reader,
            session_request(request_type, &request_id, &fields),
        )
        .await;
        let denied = match receive_outbound_skipping_activity_logs(&mut reader).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::RpcError { payload },
            } => {
                assert_eq!(payload.request_id, request_id);
                payload.code.as_deref() == Some("access_denied")
            }
            WSOutboundMessage::Session { .. } => false,
            other => panic!("expected an answer to {request_type}, received {other:?}"),
        };
        let readable = matches!(
            request_type,
            "project.list.request" | "checkout_status_request" | "checkout_pr_status_request"
        );
        assert_eq!(denied, !readable, "{request_type}");
    }

    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_execute_allows_recovery_inspection_but_denies_worktree_archive() {
    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    let hello = hello_with_session_permissions(json!(["hub.execute"]));
    let mut client = connect_with_hello_message(handle.local_addr(), hello).await;
    let _server_info = receive_outbound(&mut client).await;

    send_json(
        &mut client,
        session_request(
            "workspace.recovery.inspect.request",
            "inspect",
            &json!({"workspaceId": "missing"}),
        ),
    )
    .await;
    match receive_outbound_skipping_activity_logs(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::WorkspaceRecoveryInspectResponse { payload },
        } => assert_eq!(payload.request_id, "inspect"),
        other => panic!("expected recovery inspection, received {other:?}"),
    }

    send_json(
        &mut client,
        session_request(
            "paseo_worktree_archive_request",
            "archive",
            &json!({"scope": "worktree", "worktreePath": home.path().join("missing")}),
        ),
    )
    .await;
    match receive_outbound_skipping_activity_logs(&mut client).await {
        WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError { payload },
        } => {
            assert_eq!(payload.request_id, "archive");
            assert_eq!(payload.code.as_deref(), Some("access_denied"));
        }
        other => panic!("expected worktree archive denial, received {other:?}"),
    }
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_reading_client_is_closed_when_outbound_queue_exceeds_byte_limit() {
    const OUTBOUND_LIMIT_BYTES: usize = 64 * 1024;
    const PING_PADDING_BYTES: usize = 16 * 1024;
    // 1024 * 16 KiB of pongs exceeds loopback socket buffers plus the queue limit.
    const PING_COUNT: usize = 1024;

    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    handle.set_outbound_queue_limit_for_tests(OUTBOUND_LIMIT_BYTES);
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    // The client stops reading after hello. It only sends pings; once the
    // socket buffer fills, the writer blocks and pongs accumulate in the
    // connection's outbound queue until its byte limit fails the connection.
    let (mut sink, mut stream) = client.split();
    let mut sender = tokio::spawn(async move {
        let padding = "x".repeat(PING_PADDING_BYTES);
        for index in 0..PING_COUNT {
            let request = json!({
                "type": "session",
                "message": {
                    "type": "ping",
                    "requestId": format!("{index}-{padding}"),
                    "clientSentAt": index,
                },
            });
            if sink.send(Message::text(request.to_string())).await.is_err() {
                break;
            }
        }
    });
    if timeout(Duration::from_secs(10), &mut sender).await.is_err() {
        sender.abort();
        let _ = sender.await;
    }

    let closed = timeout(Duration::from_secs(10), async {
        loop {
            match stream.next().await {
                Some(Ok(Message::Text(_))) => continue,
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return true,
                Some(Ok(other)) => panic!("unexpected frame before close: {other:?}"),
            }
        }
    })
    .await;
    assert_eq!(
        closed,
        Ok(true),
        "connection should close after the outbound queue exceeds its byte limit"
    );
    shutdown_cleanly(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_client_is_not_closed_when_total_outbound_bytes_exceed_queue_limit() {
    const OUTBOUND_LIMIT_BYTES: usize = 64 * 1024;
    const PING_PADDING_BYTES: usize = 16 * 1024;
    // 8 * 16 KiB passes the limit in total, but each response is consumed
    // before the next request so queued bytes return to zero in between.
    const PING_COUNT: usize = 8;

    let home = tempfile::tempdir().expect("temp PASEO_HOME");
    let handle = start_test_daemon(&home).await;
    handle.set_outbound_queue_limit_for_tests(OUTBOUND_LIMIT_BYTES);
    let mut client = connect_with_hello(handle.local_addr()).await;
    let _server_info = receive_outbound(&mut client).await;

    let padding = "x".repeat(PING_PADDING_BYTES);
    for index in 0..PING_COUNT {
        let request_id = format!("{index}-{padding}");
        send_json(
            &mut client,
            json!({
                "type": "session",
                "message": {
                    "type": "ping",
                    "requestId": request_id,
                    "clientSentAt": index,
                },
            }),
        )
        .await;
        match receive_outbound(&mut client).await {
            WSOutboundMessage::Session {
                message: SessionOutboundMessage::Pong { payload },
            } => assert_eq!(payload.request_id, request_id),
            other => panic!("expected pong, received {other:?}"),
        }
    }

    shutdown_cleanly(handle).await;
}
