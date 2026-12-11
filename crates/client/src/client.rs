use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use paseo_core::{
    NativePidLockSystem, PidLockSystem, ensure_private_directory, write_new_private_file_atomic,
};
use paseo_protocol::{
    ClientType, HelloCapabilities, HelloClientInfo, HelloClientPlatform, MaxUtf16String,
    NonEmptyString, ServerInfoStatusPayload, SessionInboundMessage, SessionOutboundMessage,
    WS_PROTOCOL_VERSION, WSInboundMessage, WSOutboundMessage, decode_ws_outbound,
    encode_ws_inbound,
};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

type DaemonWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type DaemonWriter = SplitSink<DaemonWebSocket, Message>;
type DaemonReader = SplitStream<DaemonWebSocket>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientIdentity {
    /// Hello `clientType`; upstream sends `cli` for the CLI and `browser` for the desktop app.
    pub client_type: ClientType,
    pub app_kind: String,
    pub app_version: String,
    pub client_id_file_name: String,
}

impl ClientIdentity {
    pub fn new(
        client_type: ClientType,
        app_kind: impl Into<String>,
        app_version: impl Into<String>,
        client_id_file_name: impl Into<String>,
    ) -> Self {
        Self {
            client_type,
            app_kind: app_kind.into(),
            app_version: app_version.into(),
            client_id_file_name: client_id_file_name.into(),
        }
    }
}

fn client_display_name(identity: &ClientIdentity) -> String {
    identity.app_kind.to_ascii_uppercase()
}

#[derive(Debug)]
pub enum ClientError {
    Connect {
        message: String,
    },
    Protocol {
        message: String,
    },
    Timeout {
        message: String,
    },
    Closed {
        message: String,
    },
    Rpc {
        code: Option<String>,
        message: String,
    },
}

impl ClientError {
    fn connect(message: impl Into<String>) -> Self {
        Self::Connect {
            message: message.into(),
        }
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol {
            message: message.into(),
        }
    }

    fn closed(message: impl Into<String>) -> Self {
        Self::Closed {
            message: message.into(),
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect { message }
            | Self::Protocol { message }
            | Self::Timeout { message }
            | Self::Closed { message }
            | Self::Rpc { message, .. } => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ClientError {}

pub struct DaemonClient {
    writer: Option<DaemonWriter>,
    reader: Option<DaemonReader>,
    server_info: ServerInfoStatusPayload,
    request_timeout: Duration,
}

impl DaemonClient {
    pub async fn connect(
        listen: &str,
        client_home: &Path,
        timeout_duration: Duration,
        identity: &ClientIdentity,
    ) -> Result<Self, ClientError> {
        let client_id = get_or_create_client_id(client_home, identity)?;
        let hello = upstream_hello(&client_id, identity);
        timeout(
            timeout_duration,
            Self::connect_and_hello(listen, hello, timeout_duration, identity),
        )
        .await
        .map_err(|_| ClientError::Timeout {
            message: format!("timed out connecting to daemon at {listen}"),
        })?
    }

    async fn connect_and_hello(
        listen: &str,
        hello: WSInboundMessage,
        request_timeout: Duration,
        identity: &ClientIdentity,
    ) -> Result<Self, ClientError> {
        let url = format!("ws://{listen}/ws");
        let (socket, _response) = connect_async(url.as_str()).await.map_err(|error| {
            ClientError::connect(format!("cannot connect to daemon at {listen}: {error}"))
        })?;
        let (mut writer, mut reader) = socket.split();
        let hello_text = encode_ws_inbound(&hello)
            .map_err(|error| ClientError::protocol(format!("failed to encode hello: {error}")))?;
        writer
            .send(Message::text(hello_text))
            .await
            .map_err(|error| ClientError::connect(format!("failed to send hello: {error}")))?;

        loop {
            let Some(incoming) = reader.next().await else {
                return Err(ClientError::closed(
                    "daemon closed the connection before server_info",
                ));
            };
            let message = incoming.map_err(|error| {
                ClientError::connect(format!("failed while waiting for server_info: {error}"))
            })?;
            match message {
                Message::Text(text) => {
                    let outbound = decode_ws_outbound(text.as_str()).map_err(|error| {
                        ClientError::protocol(format!(
                            "invalid daemon handshake frame: {}",
                            error.message
                        ))
                    })?;
                    match outbound {
                        WSOutboundMessage::Session {
                            message: SessionOutboundMessage::Status { payload },
                        } => {
                            return Ok(Self {
                                writer: Some(writer),
                                reader: Some(reader),
                                server_info: *payload,
                                request_timeout,
                            });
                        }
                        WSOutboundMessage::HelloRejected {
                            reason, message, ..
                        } => {
                            let detail = message.unwrap_or_else(|| reason.into_string());
                            return Err(ClientError::connect(format!(
                                "daemon rejected the {display_name} hello: {detail}",
                                display_name = client_display_name(identity)
                            )));
                        }
                        WSOutboundMessage::Pong => {}
                        WSOutboundMessage::Session { .. } => {}
                    }
                }
                Message::Close(frame) => {
                    let detail = frame
                        .map(|frame| frame.reason.to_string())
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| "connection closed before server_info".to_owned());
                    return Err(ClientError::closed(detail));
                }
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            }
        }
    }

    pub fn server_info(&self) -> &ServerInfoStatusPayload {
        &self.server_info
    }

    /// Send a session message without waiting for a response. Used by
    /// streaming commands that interleave requests with unsolicited frames.
    pub async fn send(&mut self, message: SessionInboundMessage) -> Result<(), ClientError> {
        let outbound = WSInboundMessage::Session { message };
        let text = encode_ws_inbound(&outbound).map_err(|error| {
            ClientError::protocol(format!("failed to encode daemon request: {error}"))
        })?;
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| ClientError::closed("daemon connection is already closed"))?;
        writer.send(Message::text(text)).await.map_err(|error| {
            ClientError::connect(format!("failed to send daemon request: {error}"))
        })?;
        Ok(())
    }

    /// Receive the next session message from the daemon, skipping non-session
    /// frames (pongs, binary frames). No timeout is applied here; callers wrap
    /// the call in their own deadline. Unlike `request`, this returns
    /// unsolicited frames such as subscription updates and agent stream events.
    pub async fn next_session_message(&mut self) -> Result<SessionOutboundMessage, ClientError> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| ClientError::closed("daemon connection is already closed"))?;
        loop {
            let Some(incoming) = reader.next().await else {
                return Err(ClientError::closed("daemon closed the connection"));
            };
            let frame = incoming.map_err(|error| {
                ClientError::connect(format!("failed while reading daemon frames: {error}"))
            })?;
            match frame {
                Message::Text(text) => {
                    let outbound = decode_ws_outbound(text.as_str()).map_err(|error| {
                        ClientError::protocol(format!("invalid daemon frame: {}", error.message))
                    })?;
                    match outbound {
                        WSOutboundMessage::Session { message } => {
                            if let SessionOutboundMessage::RpcError { payload } = message {
                                let payload = *payload;
                                return Err(ClientError::Rpc {
                                    code: payload.code,
                                    message: payload.error,
                                });
                            }
                            return Ok(message);
                        }
                        WSOutboundMessage::Pong | WSOutboundMessage::HelloRejected { .. } => {}
                    }
                }
                Message::Close(frame) => {
                    let detail = frame
                        .map(|frame| frame.reason.to_string())
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| "daemon closed the connection".to_owned());
                    return Err(ClientError::closed(detail));
                }
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            }
        }
    }

    pub async fn request(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.send(message).await?;

        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| ClientError::closed("daemon connection is already closed"))?;
        timeout(self.request_timeout, async {
            loop {
                let Some(incoming) = reader.next().await else {
                    return Err(ClientError::closed(
                        "daemon closed the connection before the request completed",
                    ));
                };
                let frame = incoming.map_err(|error| {
                    ClientError::connect(format!(
                        "failed while waiting for a daemon response: {error}"
                    ))
                })?;
                match frame {
                    Message::Text(text) => {
                        let ResponseFrame::Matched(message) =
                            classify_response_frame(text.as_str(), request_id)?
                        else {
                            continue;
                        };
                        if let SessionOutboundMessage::RpcError { payload } = message {
                            let payload = *payload;
                            return Err(ClientError::Rpc {
                                code: payload.code,
                                message: payload.error,
                            });
                        }
                        return Ok(message);
                    }
                    Message::Close(frame) => {
                        let detail = frame
                            .map(|frame| frame.reason.to_string())
                            .filter(|reason| !reason.is_empty())
                            .unwrap_or_else(|| "daemon closed the connection".to_owned());
                        return Err(ClientError::closed(detail));
                    }
                    Message::Ping(_)
                    | Message::Pong(_)
                    | Message::Binary(_)
                    | Message::Frame(_) => {}
                }
            }
        })
        .await
        .map_err(|_| ClientError::Timeout {
            message: format!("daemon request {request_id} timed out"),
        })?
    }

    pub async fn close(mut self) {
        if let Some(mut writer) = self.writer.take() {
            let _ = timeout(CLOSE_TIMEOUT, writer.close()).await;
        }
        self.reader.take();
    }
}

impl Drop for DaemonClient {
    fn drop(&mut self) {
        if let Some(mut writer) = self.writer.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            drop(runtime.spawn(async move {
                let _ = writer.close().await;
            }));
        }
    }
}

/// What a pending [`DaemonClient::request`] does with one daemon text frame.
enum ResponseFrame {
    /// The frame answers the pending request.
    Matched(SessionOutboundMessage),
    /// The frame is an event, answers another request, or uses an envelope type
    /// from a newer daemon; keep waiting.
    Unrelated,
}

/// Upstream `extractCorrelatedResponseIdentity`
/// (`packages/client/src/daemon-client-core.ts`): `rpc_error` and
/// `*_response` / `*.response` / `*/response` session messages answer requests.
fn is_response_message_type(message_type: &str) -> bool {
    message_type == "rpc_error"
        || message_type.ends_with("_response")
        || message_type.ends_with(".response")
        || message_type.ends_with("/response")
}

/// Classifies a text frame received while `request_id` is pending.
///
/// Upstream rejects a pending request with `DaemonProtocolError` ("Response
/// validation failed for ...") when its correlated response fails validation.
/// A frame that cannot be correlated at all (invalid JSON, no envelope or
/// session message type, or a response-shaped message without a request id) is
/// only traced or logged upstream and the request runs into its timeout. This
/// client reads one connection serially with a single request in flight, so
/// such a frame fails the pending request immediately with a protocol error
/// instead of surfacing later as a timeout. Well-formed events and responses to
/// other requests are skipped, as upstream does.
fn classify_response_frame(text: &str, request_id: &str) -> Result<ResponseFrame, ClientError> {
    let value = serde_json::from_str::<Value>(text).map_err(|error| {
        ClientError::protocol(format!(
            "daemon sent a malformed frame (invalid JSON) while request {request_id} was pending: {error}"
        ))
    })?;
    let Some(envelope_type) = value.get("type").and_then(Value::as_str) else {
        return Err(ClientError::protocol(format!(
            "daemon sent a malformed frame without an envelope type while request {request_id} was pending"
        )));
    };
    if envelope_type != "session" {
        return Ok(ResponseFrame::Unrelated);
    }
    let message = value.get("message");
    let Some(message_type) = message
        .and_then(|message| message.get("type"))
        .and_then(Value::as_str)
    else {
        return Err(ClientError::protocol(format!(
            "daemon sent a malformed session frame without a message type while request {request_id} was pending"
        )));
    };
    let frame_request_id = message
        .and_then(|message| message.get("payload"))
        .and_then(|payload| payload.get("requestId"));
    match frame_request_id {
        Some(Value::String(id)) if id == request_id => {
            let outbound = decode_ws_outbound(text).map_err(|error| {
                ClientError::protocol(format!(
                    "Response validation failed for {message_type}: {}",
                    error.message
                ))
            })?;
            match outbound {
                WSOutboundMessage::Session { message } => Ok(ResponseFrame::Matched(message)),
                WSOutboundMessage::Pong | WSOutboundMessage::HelloRejected { .. } => {
                    Ok(ResponseFrame::Unrelated)
                }
            }
        }
        Some(Value::String(_)) => Ok(ResponseFrame::Unrelated),
        _ if is_response_message_type(message_type) => match decode_ws_outbound(text) {
            Ok(_) => Ok(ResponseFrame::Unrelated),
            Err(error) => Err(ClientError::protocol(format!(
                "daemon sent an invalid {message_type} frame without a request id while request {request_id} was pending: {}",
                error.message
            ))),
        },
        _ => Ok(ResponseFrame::Unrelated),
    }
}

pub fn new_request_id() -> String {
    Uuid::new_v4().to_string()
}

fn get_or_create_client_id(home: &Path, identity: &ClientIdentity) -> Result<String, ClientError> {
    let display_name_string = client_display_name(identity);
    let display_name = display_name_string.as_str();
    ensure_private_directory(home).map_err(|error| {
        ClientError::connect(format!(
            "failed to prepare {display_name} client state in {}: {error}",
            home.display()
        ))
    })?;
    let path = home.join(identity.client_id_file_name.as_str());
    match fs::read_to_string(&path) {
        Ok(existing) => {
            let normalized = existing.trim();
            if !normalized.is_empty() {
                return Ok(normalized.to_owned());
            }
        }
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(ClientError::connect(format!(
                "failed to read {display_name} client id at {}: {error}",
                path.display()
            )));
        }
        Err(_) => {}
    }

    let generated = format!("cid_{}", Uuid::new_v4().simple());
    match write_new_private_file_atomic(&path, generated.as_bytes()) {
        Ok(()) => Ok(generated),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let existing = fs::read_to_string(&path).map_err(|read_error| {
                ClientError::connect(format!(
                    "failed to read {display_name} client id at {}: {read_error}",
                    path.display()
                ))
            })?;
            let normalized = existing.trim();
            if normalized.is_empty() {
                Err(ClientError::connect(format!(
                    "{display_name} client id at {} is empty",
                    path.display()
                )))
            } else {
                Ok(normalized.to_owned())
            }
        }
        Err(error) => Err(ClientError::connect(format!(
            "failed to write {display_name} client id at {}: {error}",
            path.display()
        ))),
    }
}

fn upstream_hello(client_id: &str, identity: &ClientIdentity) -> WSInboundMessage {
    WSInboundMessage::Hello {
        session_permissions: None,
        routed: None,
        host_link: None,
        producer: None,
        client_id: NonEmptyString::new(client_id).unwrap_or_else(|_| {
            panic!(
                "generated {display_name} client ids are non-empty",
                display_name = client_display_name(identity)
            )
        }),
        client_type: identity.client_type,
        protocol_version: WS_PROTOCOL_VERSION,
        auth: None,
        app_version: Some(identity.app_version.clone()),
        client_info: Some(Box::new(client_info(identity))),
        capabilities: Some(Box::new(default_capabilities())),
    }
}

fn client_info(identity: &ClientIdentity) -> HelloClientInfo {
    HelloClientInfo {
        name: hostname_for_client_info().and_then(|name| MaxUtf16String::<128>::new(name).ok()),
        platform: Some(client_platform()),
        app_kind: MaxUtf16String::<32>::new(identity.app_kind.clone()).ok(),
        os_name: os_name().and_then(|name| MaxUtf16String::<48>::new(name).ok()),
        os_version: None,
        device_model: None,
        browser_name: None,
    }
}

fn hostname_for_client_info() -> Option<String> {
    let hostname = NativePidLockSystem.hostname();
    let trimmed = hostname.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_local = if trimmed.to_ascii_lowercase().ends_with(".local") {
        &trimmed[..trimmed.len().saturating_sub(".local".len())]
    } else {
        trimmed
    };
    let normalized = without_local.trim();
    (!normalized.is_empty()).then(|| normalized.to_owned())
}

fn client_platform() -> HelloClientPlatform {
    if cfg!(target_os = "macos") {
        HelloClientPlatform::Macos
    } else if cfg!(target_os = "linux") {
        HelloClientPlatform::Linux
    } else if cfg!(target_os = "windows") {
        HelloClientPlatform::Windows
    } else {
        HelloClientPlatform::Unknown
    }
}

fn os_name() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("macOS")
    } else if cfg!(target_os = "linux") {
        Some("Linux")
    } else if cfg!(target_os = "windows") {
        Some("Windows")
    } else {
        None
    }
}

fn default_capabilities() -> HelloCapabilities {
    let mut extra = BTreeMap::new();
    for key in [
        "agent_active_turn_behaviors",
        "terminal_chunked_replay",
        "binary_chunking_v1",
        "owned_subscriptions",
        "projected_subagent_timeline",
        "workspace_setup_blocked",
        "workspace_setup_observation",
        "plugin_binary_payloads",
    ] {
        extra.insert(key.to_owned(), Value::Bool(true));
    }
    HelloCapabilities {
        voice: None,
        hello_rejection: Some(true),
        evolvable_hello_rejection: Some(true),
        push_notifications: None,
        explicit_event_subscriptions: Some(true),
        all_providers: Some(true),
        reasoning_merge_enum: Some(true),
        selective_agent_timeline: Some(true),
        custom_mode_icons: Some(true),
        terminal_reflowable_snapshot: Some(true),
        provider_subagents: Some(true),
        project_updates: Some(true),
        compact_provider_snapshots: Some(true),
        provider_snapshot_references: Some(true),
        timeline_replacement_invalidation: Some(true),
        timeline_rewind_operations: Some(true),
        timeline_notifications: Some(true),
        plugin_timeline_items: Some(true),
        timeline_provider_switches: Some(true),
        background_agents: Some(true),
        browser_host: None,
        frame_codecs: None,
        extra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello_json(identity: &ClientIdentity) -> serde_json::Value {
        serde_json::to_value(upstream_hello("client-1", identity)).expect("hello serializes")
    }

    #[test]
    fn hello_uses_the_caller_client_type_and_app_kind() {
        let cli = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        let desktop =
            ClientIdentity::new(ClientType::Browser, "desktop", "1.0.0", "desktop-client-id");

        let cli_hello = hello_json(&cli);
        assert_eq!(cli_hello["clientType"], "cli");
        assert_eq!(cli_hello["clientInfo"]["appKind"], "cli");

        let desktop_hello = hello_json(&desktop);
        assert_eq!(desktop_hello["clientType"], "browser");
        assert_eq!(desktop_hello["clientInfo"]["appKind"], "desktop");
    }

    const SERVER_INFO_FRAME: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/protocol/server_info_session.json"
    ));
    const ACTIVITY_LOG_FRAME: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/protocol/activity_log.json"
    ));
    const REQUEST_ID: &str = "req-1";
    /// Long enough that a skipped frame surfaces as `ClientError::Timeout`
    /// rather than the protocol error these tests expect.
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// One-connection fake daemon on an ephemeral loopback port: it answers the
    /// hello with `server_info`, waits for one client frame, sends `frames`,
    /// then keeps the connection open until the client closes it.
    async fn fake_daemon(frames: Vec<String>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake daemon");
        let listen = listener
            .local_addr()
            .expect("fake daemon address")
            .to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let mut socket = tokio_tungstenite::accept_async(stream)
                .await
                .expect("websocket handshake");
            let hello = socket.next().await;
            assert!(matches!(hello, Some(Ok(Message::Text(_)))), "hello frame");
            socket
                .send(Message::text(SERVER_INFO_FRAME.trim()))
                .await
                .expect("send server_info");
            let request = socket.next().await;
            assert!(
                matches!(request, Some(Ok(Message::Text(_)))),
                "request frame"
            );
            for frame in frames {
                socket.send(Message::text(frame)).await.expect("send frame");
            }
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        });
        (listen, server)
    }

    async fn connect_fake(listen: &str, home: &Path) -> DaemonClient {
        let identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id");
        DaemonClient::connect(listen, home, TEST_TIMEOUT, &identity)
            .await
            .expect("connect to fake daemon")
    }

    fn ping() -> SessionInboundMessage {
        SessionInboundMessage::Ping {
            request_id: REQUEST_ID.to_owned(),
            client_sent_at: None,
        }
    }

    fn pong(request_id: &str) -> String {
        serde_json::json!({
            "type": "session",
            "message": {
                "type": "pong",
                "payload": {
                    "requestId": request_id,
                    "serverReceivedAt": 1,
                    "serverSentAt": 2,
                },
            },
        })
        .to_string()
    }

    async fn request_with_frames(
        frames: Vec<String>,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = fake_daemon(frames).await;
        let mut client = connect_fake(&listen, home.path()).await;
        let result = client.request(ping(), REQUEST_ID).await;
        client.close().await;
        server.await.expect("fake daemon task");
        result
    }

    async fn assert_protocol_error(frame: &str, expected: &str) {
        match request_with_frames(vec![frame.to_owned()]).await {
            Err(ClientError::Protocol { message }) => {
                assert!(
                    message.contains(expected),
                    "protocol error {message:?} should mention {expected:?}"
                );
            }
            other => panic!("expected a protocol error for {frame:?}, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_json_frame_fails_the_pending_request_with_a_protocol_error() {
        assert_protocol_error("{not json", "malformed frame (invalid JSON)").await;
    }

    #[tokio::test]
    async fn frames_without_envelope_or_message_type_fail_the_pending_request() {
        assert_protocol_error(r#"{"message":{"type":"pong"}}"#, "without an envelope type").await;
        assert_protocol_error(r#"[1,2,3]"#, "without an envelope type").await;
        assert_protocol_error(
            r#"{"type":"session","message":{"payload":{"requestId":"req-1"}}}"#,
            "without a message type",
        )
        .await;
    }

    #[tokio::test]
    async fn invalid_response_without_request_id_fails_the_pending_request() {
        assert_protocol_error(
            r#"{"type":"session","message":{"type":"fetch_agents_response","payload":{"entries":[]}}}"#,
            "invalid fetch_agents_response frame without a request id",
        )
        .await;
        assert_protocol_error(
            r#"{"type":"session","message":{"type":"rpc_error","payload":{"requestId":7,"error":"x"}}}"#,
            "invalid rpc_error frame without a request id",
        )
        .await;
    }

    #[tokio::test]
    async fn invalid_correlated_response_fails_with_response_validation_error() {
        assert_protocol_error(
            r#"{"type":"session","message":{"type":"pong","payload":{"requestId":"req-1"}}}"#,
            "Response validation failed for pong",
        )
        .await;
    }

    #[tokio::test]
    async fn events_and_other_responses_are_skipped_until_the_matching_response() {
        let frames = vec![
            ACTIVITY_LOG_FRAME.trim().to_owned(),
            r#"{"type":"session","message":{"type":"future.event","payload":{}}}"#.to_owned(),
            r#"{"type":"session","message":{"type":"status","payload":{"status":"error","message":"bad frame"}}}"#.to_owned(),
            r#"{"type":"future.envelope"}"#.to_owned(),
            r#"{"type":"session","message":{"type":"pong","payload":{"requestId":"req-other"}}}"#.to_owned(),
            pong("req-other"),
            pong(REQUEST_ID),
        ];
        let response = request_with_frames(frames)
            .await
            .expect("matching response");
        let SessionOutboundMessage::Pong { payload } = response else {
            panic!("expected pong, got {response:?}");
        };
        assert_eq!(payload.request_id, REQUEST_ID);
    }

    #[tokio::test]
    async fn next_session_message_decodes_activity_log() {
        let home = tempfile::tempdir().expect("client home");
        let (listen, server) = fake_daemon(vec![ACTIVITY_LOG_FRAME.trim().to_owned()]).await;
        let mut client = connect_fake(&listen, home.path()).await;
        client.send(ping()).await.expect("send request");
        let message = timeout(TEST_TIMEOUT, client.next_session_message())
            .await
            .expect("activity_log arrives")
            .expect("activity_log decodes");
        let SessionOutboundMessage::ActivityLog { payload } = message else {
            panic!("expected activity_log, got {message:?}");
        };
        assert_eq!(payload.kind, paseo_protocol::ActivityLogEntryType::Error);
        assert_eq!(
            payload.content,
            "Failed to send agent message: Agent agt_1 not found"
        );
        client.close().await;
        server.await.expect("fake daemon task");
    }
}
