//! Multiplexes one daemon connection across several [`DaemonClient`] handles.
//!
//! A shared connection owns a writer task and a reader task. Requests are
//! correlated by `requestId`, so responses go only to the handle that sent the
//! request; unsolicited frames and transport control frames are copied to every
//! live handle. The desktop's pooled host connections use this to keep one
//! connection per host while serving concurrent callers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_protocol::binary_frames::{PluginFrame, decode_plugin_frame};
use paseo_protocol::frame_transport::{
    FrameDecoder, FrameEncoder, FrameTransportConfig, LogicalMessage, WireFrame,
};
use paseo_protocol::{
    FileTransferFrame, FileTransferOpcode, ServerInfoStatusPayload, decode_file_transfer_frame,
    is_response_message_type,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

use super::transport::{self, RouteReader, RouteWriter};
use super::{CLOSE_TIMEOUT, ClientError, DaemonClient, DaemonReader, DaemonWriter, WarningSink};

/// A daemon connection that can hand out several independent [`DaemonClient`]
/// views over one WebSocket. Cloning shares the same connection.
#[derive(Clone)]
pub struct SharedDaemonConnection {
    inner: Arc<SharedInner>,
}

struct SharedInner {
    writer_tx: mpsc::UnboundedSender<WriteCommand>,
    state: Arc<SharedState>,
    server_info: ServerInfoStatusPayload,
    request_timeout: Duration,
    warning_sink: Option<WarningSink>,
}

impl Drop for SharedInner {
    fn drop(&mut self) {
        self.state.close(None);
    }
}

struct SharedState {
    inner: Mutex<StateInner>,
    stop_tx: watch::Sender<bool>,
}

struct StateInner {
    closed: bool,
    next_id: u64,
    handles: HashMap<u64, mpsc::UnboundedSender<Message>>,
    requests: HashMap<String, u64>,
    close_frame_reason: Option<&'static str>,
}

impl SharedState {
    fn new(stop_tx: watch::Sender<bool>) -> Self {
        Self {
            inner: Mutex::new(StateInner {
                closed: false,
                next_id: 0,
                handles: HashMap::new(),
                requests: HashMap::new(),
                close_frame_reason: None,
            }),
            stop_tx,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StateInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_closed(&self) -> bool {
        self.lock().closed
    }

    fn handle_count(&self) -> usize {
        self.lock().handles.len()
    }

    fn register_handle(&self, sender: mpsc::UnboundedSender<Message>) -> Option<u64> {
        let mut inner = self.lock();
        if inner.closed {
            return None;
        }
        inner.next_id = inner.next_id.wrapping_add(1);
        let id = inner.next_id;
        inner.handles.insert(id, sender);
        Some(id)
    }

    fn remove_handle(&self, handle_id: u64) {
        let mut inner = self.lock();
        inner.handles.remove(&handle_id);
        inner.requests.retain(|_, owner| *owner != handle_id);
    }

    fn register_request(&self, request_id: &str, handle_id: u64) -> bool {
        let mut inner = self.lock();
        if inner.closed || !inner.handles.contains_key(&handle_id) {
            return false;
        }
        inner.requests.insert(request_id.to_owned(), handle_id);
        true
    }

    fn remove_request(&self, request_id: &str) {
        self.lock().requests.remove(request_id);
    }

    fn request_owner(&self, request_id: &str) -> Option<u64> {
        self.lock().requests.get(request_id).copied()
    }

    fn send_to(&self, handle_id: u64, message: Message) {
        let sender = self.lock().handles.get(&handle_id).cloned();
        if let Some(sender) = sender {
            let _ = sender.send(message);
        }
    }

    fn broadcast(&self, message: Message) {
        let senders: Vec<_> = self.lock().handles.values().cloned().collect();
        for sender in senders {
            let _ = sender.send(message.clone());
        }
    }

    fn close(&self, reason: Option<&'static str>) {
        let changed = {
            let mut inner = self.lock();
            if inner.closed {
                false
            } else {
                inner.closed = true;
                if reason.is_some() {
                    inner.close_frame_reason = reason;
                }
                inner.handles.clear();
                inner.requests.clear();
                true
            }
        };
        if changed {
            let _ = self.stop_tx.send(true);
        }
    }

    fn take_close_frame_reason(&self) -> Option<&'static str> {
        self.lock().close_frame_reason.take()
    }
}

pub(super) struct SharedHandle {
    inner: Arc<SharedInner>,
    id: Option<u64>,
    closed: bool,
    receiver: Option<mpsc::UnboundedReceiver<Message>>,
}

impl SharedHandle {
    pub(super) fn is_closed(&self) -> bool {
        self.closed || self.inner.state.is_closed()
    }

    pub(super) async fn write_logical(
        &mut self,
        message: LogicalMessage,
    ) -> Result<(), ClientError> {
        let Some(id) = self.id else {
            return Err(ClientError::closed("daemon connection is already closed"));
        };
        if self.closed || self.inner.state.is_closed() {
            return Err(ClientError::closed("daemon connection is already closed"));
        }
        if let Some(request_id) = outgoing_request_id(&message)
            && !self.inner.state.register_request(&request_id, id)
        {
            return Err(ClientError::closed("daemon connection is already closed"));
        }
        let (reply, reply_rx) = oneshot::channel();
        if self
            .inner
            .writer_tx
            .send(WriteCommand { message, reply })
            .is_err()
        {
            return Err(ClientError::closed("daemon connection is already closed"));
        }
        match reply_rx.await {
            Ok(result) => result,
            Err(_) => Err(ClientError::closed("daemon closed the connection")),
        }
    }

    pub(super) async fn read_logical(&mut self) -> Result<Message, ClientError> {
        if self.closed {
            return Err(ClientError::closed("daemon connection is already closed"));
        }
        let Some(receiver) = self.receiver.as_mut() else {
            return Err(ClientError::closed("daemon connection is already closed"));
        };
        match receiver.recv().await {
            Some(message) => Ok(message),
            None => {
                self.closed = true;
                self.receiver.take();
                Err(ClientError::closed("daemon closed the connection"))
            }
        }
    }

    pub(super) fn disconnect(&mut self) {
        self.close_handle();
    }

    fn close_handle(&mut self) {
        self.closed = true;
        self.receiver.take();
        if let Some(id) = self.id.take() {
            self.inner.state.remove_handle(id);
        }
    }
}

impl Drop for SharedHandle {
    fn drop(&mut self) {
        self.close_handle();
    }
}

impl DaemonClient {
    /// Turn an open connection into a shared connection served by background tasks.
    pub fn into_shared(mut self) -> Result<SharedDaemonConnection, ClientError> {
        if self.shared.is_some() {
            return Err(ClientError::protocol("daemon connection is already shared"));
        }
        if self.writer.is_none() || self.reader.is_none() {
            return Err(ClientError::closed("daemon connection is already closed"));
        }
        let writer = self.writer.take().expect("checked writer");
        let reader = self.reader.take().expect("checked reader");
        let encoder = std::mem::replace(
            &mut self.encoder,
            FrameEncoder::new(FrameTransportConfig::plain()),
        );
        let decoder = std::mem::replace(
            &mut self.decoder,
            FrameDecoder::new(FrameTransportConfig::plain()),
        );
        let (route_writer, route_reader) = match self.route.take() {
            Some(route) => {
                let (writer, reader) = route.split();
                (Some(writer), Some(reader))
            }
            None => (None, None),
        };
        let server_info = self.server_info.clone();
        let request_timeout = self.request_timeout;
        let warning_sink = self.warning_sink.clone();
        let (writer_tx, writer_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let state = Arc::new(SharedState::new(stop_tx));
        let inner = Arc::new(SharedInner {
            writer_tx,
            state: state.clone(),
            server_info,
            request_timeout,
            warning_sink,
        });
        tokio::spawn(writer_task(
            writer,
            encoder,
            route_writer,
            writer_rx,
            state.clone(),
            stop_rx.clone(),
        ));
        tokio::spawn(reader_task(reader, decoder, route_reader, state, stop_rx));
        Ok(SharedDaemonConnection { inner })
    }
}

impl SharedDaemonConnection {
    /// A new independent client view over the shared connection.
    pub fn client(&self) -> DaemonClient {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.inner.state.register_handle(tx);
        DaemonClient {
            encoder: FrameEncoder::new(FrameTransportConfig::plain()),
            decoder: FrameDecoder::new(FrameTransportConfig::plain()),
            warning_sink: self.inner.warning_sink.clone(),
            writer: None,
            reader: None,
            plugin_subscriptions: Default::default(),
            plugin_sequence: 0,
            pending_events: Default::default(),
            server_info: self.inner.server_info.clone(),
            request_timeout: self.inner.request_timeout,
            unrecognized_frames: 0,
            route: None,
            shared: Some(SharedHandle {
                inner: self.inner.clone(),
                id,
                closed: false,
                receiver: Some(rx),
            }),
        }
    }

    /// Whether the reader or writer task saw the connection end.
    pub fn is_closed(&self) -> bool {
        self.inner.state.is_closed()
    }

    pub fn server_info(&self) -> &ServerInfoStatusPayload {
        &self.inner.server_info
    }

    /// Number of live client views handed out by [`Self::client`].
    pub fn handle_count(&self) -> usize {
        self.inner.state.handle_count()
    }
}

struct WriteCommand {
    message: LogicalMessage,
    reply: oneshot::Sender<Result<(), ClientError>>,
}

enum WriteError {
    Frames(&'static str),
    Send(ClientError),
}

async fn writer_task(
    mut writer: DaemonWriter,
    encoder: FrameEncoder,
    route: Option<RouteWriter>,
    mut commands: mpsc::UnboundedReceiver<WriteCommand>,
    state: Arc<SharedState>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let command = tokio::select! {
            biased;
            _ = stop.changed() => break,
            command = commands.recv() => match command {
                Some(command) => command,
                None => break,
            },
        };
        let result = write_command(&mut writer, &encoder, route.as_ref(), command.message).await;
        match result {
            Ok(()) => {
                let _ = command.reply.send(Ok(()));
            }
            Err(WriteError::Frames(reason)) => {
                state.close(Some(reason));
                let _ = command.reply.send(Err(ClientError::protocol(reason)));
                break;
            }
            Err(WriteError::Send(error)) => {
                state.close(None);
                let _ = command.reply.send(Err(error));
                break;
            }
        }
    }
    let reason = state.take_close_frame_reason();
    let route_id = route.map(RouteWriter::into_id);
    match reason {
        Some(reason) => {
            use tokio_tungstenite::tungstenite::protocol::CloseFrame;
            let close = CloseFrame {
                code: 4003.into(),
                reason: reason.into(),
            };
            let _ = timeout(CLOSE_TIMEOUT, writer.send(Message::Close(Some(close)))).await;
        }
        None => {
            transport::close_with_route_id(writer, route_id).await;
        }
    }
    state.close(None);
}

async fn write_command(
    writer: &mut DaemonWriter,
    encoder: &FrameEncoder,
    route: Option<&RouteWriter>,
    message: LogicalMessage,
) -> Result<(), WriteError> {
    let messages = match route {
        Some(route) => route
            .wrap(message)
            .map_err(|_| WriteError::Frames("Transport send failed"))?,
        None => vec![message],
    };
    for message in messages {
        let frames = encoder
            .encode(message)
            .map_err(|_| WriteError::Frames("Transport send failed"))?;
        for frame in frames {
            let message = match frame {
                WireFrame::Text(text) => Message::text(text),
                WireFrame::Binary(bytes) => Message::binary(bytes),
            };
            writer.send(message).await.map_err(|error| {
                WriteError::Send(ClientError::connect(format!(
                    "failed to send daemon request: {error}"
                )))
            })?;
        }
    }
    Ok(())
}

async fn reader_task(
    mut reader: DaemonReader,
    mut decoder: FrameDecoder,
    mut route: Option<RouteReader>,
    state: Arc<SharedState>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let incoming = tokio::select! {
            biased;
            _ = stop.changed() => break,
            incoming = reader.next() => incoming,
        };
        let Some(incoming) = incoming else {
            state.close(None);
            break;
        };
        let incoming = match incoming {
            Ok(message) => message,
            Err(_) => {
                state.close(None);
                break;
            }
        };
        let wire = match incoming {
            Message::Text(text) => WireFrame::Text(text.to_string()),
            Message::Binary(bytes) => WireFrame::Binary(bytes.to_vec()),
            Message::Close(frame) => {
                state.broadcast(Message::Close(frame));
                state.close(None);
                break;
            }
            control => {
                state.broadcast(control);
                continue;
            }
        };
        let mut decoded = decoder.push(wire);
        if let Some(route) = route.as_mut()
            && let Ok(Some(message)) = decoded
        {
            match route.extract(message) {
                Ok(Some(inner)) => decoded = route.decoder.push(inner),
                Ok(None) => continue,
                Err(_) => {
                    state.close(None);
                    break;
                }
            }
        }
        match decoded {
            Ok(None) => continue,
            Ok(Some(LogicalMessage::Text(text))) => route_text(&state, text),
            Ok(Some(LogicalMessage::Binary(bytes))) => route_binary(&state, bytes),
            Err(_) => {
                state.close(Some("Invalid frame transport"));
                break;
            }
        }
    }
}

fn route_text(state: &SharedState, text: String) {
    if let Some((request_id, final_response)) = inspect_incoming_text(&text)
        && let Some(owner) = state.request_owner(&request_id)
    {
        if final_response {
            state.remove_request(&request_id);
        }
        state.send_to(owner, Message::text(text));
        return;
    }
    state.broadcast(Message::text(text));
}

fn route_binary(state: &SharedState, bytes: Vec<u8>) {
    if let Some((request_id, final_frame)) = binary_route_info(&bytes)
        && let Some(owner) = state.request_owner(&request_id)
    {
        if final_frame {
            state.remove_request(&request_id);
        }
        state.send_to(owner, Message::binary(bytes));
        return;
    }
    state.broadcast(Message::binary(bytes));
}

fn outgoing_request_id(message: &LogicalMessage) -> Option<String> {
    let LogicalMessage::Text(text) = message else {
        return None;
    };
    let value = paseo_protocol::json::parse_wire_json(text).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let message = value.get("message")?;
    let message_type = message.get("type").and_then(Value::as_str)?;
    if message_type == "agent_permission_response" || is_response_message_type(message_type) {
        return None;
    }
    let request_id = message
        .get("payload")
        .and_then(|payload| payload.get("requestId"))
        .or_else(|| message.get("requestId"))
        .and_then(Value::as_str)?;
    (!request_id.is_empty()).then(|| request_id.to_owned())
}

fn inspect_incoming_text(text: &str) -> Option<(String, bool)> {
    let value = paseo_protocol::json::parse_wire_json(text).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let message = value.get("message")?;
    let message_type = message.get("type").and_then(Value::as_str)?;
    let request_id = message
        .get("payload")
        .and_then(|payload| payload.get("requestId"))
        .and_then(Value::as_str)?;
    if request_id.is_empty() {
        return None;
    }
    Some((
        request_id.to_owned(),
        is_response_message_type(message_type),
    ))
}

fn binary_route_info(bytes: &[u8]) -> Option<(String, bool)> {
    if bytes
        .first()
        .is_some_and(|&opcode| FileTransferOpcode::from_byte(opcode).is_some())
    {
        let frame = decode_file_transfer_frame(bytes)?;
        let final_frame = matches!(frame, FileTransferFrame::End { .. });
        return Some((frame.request_id().to_owned(), final_frame));
    }
    match decode_plugin_frame(bytes) {
        Ok(PluginFrame::Output { request_id, .. }) => Some((request_id.to_owned(), true)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::{ClientType, SessionInboundMessage, SessionOutboundMessage};
    use std::time::Duration;

    use crate::ClientIdentity;

    static SERVER_INFO_FRAME: &str = r#"{"type":"session","message":{"type":"status","payload":{"status":"server_info","protocolVersion":1,"serverId":"srv_1","hostname":"host","version":"0.20.0"}}}"#;
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    fn identity() -> ClientIdentity {
        ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id")
    }

    fn ping_request(request_id: &str) -> SessionInboundMessage {
        SessionInboundMessage::Ping {
            request_id: request_id.to_owned(),
            client_sent_at: None,
        }
    }

    fn pong_frame(request_id: &str) -> String {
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

    async fn accept_client(
        listener: &tokio::net::TcpListener,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        let (stream, _) = listener.accept().await.expect("accept client");
        let mut socket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("websocket handshake");
        let hello = socket.next().await;
        assert!(matches!(hello, Some(Ok(Message::Text(_)))), "hello frame");
        socket
            .send(Message::text(SERVER_INFO_FRAME))
            .await
            .expect("send server_info");
        socket
    }

    #[tokio::test]
    async fn concurrent_requests_receive_responses_matched_by_request_id() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut socket = accept_client(&listener).await;
            let mut ids = Vec::new();
            for _ in 0..2 {
                let Some(Ok(Message::Text(text))) = socket.next().await else {
                    panic!("expected request frame");
                };
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                ids.push(
                    value["message"]["requestId"]
                        .as_str()
                        .expect("request id")
                        .to_owned(),
                );
            }
            for id in ids.iter().rev() {
                socket
                    .send(Message::text(pong_frame(id)))
                    .await
                    .expect("send pong");
            }
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        });
        let client = DaemonClient::connect(&listen, home.path(), TEST_TIMEOUT, &identity())
            .await
            .expect("connect");
        let shared = client.into_shared().expect("shared");
        let mut first = shared.client();
        let mut second = shared.client();
        let (one, two) = tokio::join!(
            first.request(ping_request("req-a"), "req-a"),
            second.request(ping_request("req-b"), "req-b"),
        );
        let SessionOutboundMessage::Pong { payload: one } = one.unwrap() else {
            panic!("expected pong for first request");
        };
        let SessionOutboundMessage::Pong { payload: two } = two.unwrap() else {
            panic!("expected pong for second request");
        };
        assert_eq!(one.request_id, "req-a");
        assert_eq!(two.request_id, "req-b");
        drop(first);
        drop(second);
        drop(shared);
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn shared_connection_detects_idle_disconnect() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let socket = accept_client(&listener).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(socket);
        });
        let client = DaemonClient::connect(&listen, home.path(), TEST_TIMEOUT, &identity())
            .await
            .expect("connect");
        let shared = client.into_shared().expect("shared");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if shared.is_closed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("idle disconnect is detected");
        server.await.expect("fake daemon task");
    }

    #[tokio::test]
    async fn shared_connection_rejects_pending_request_on_close() {
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut socket = accept_client(&listener).await;
            let request = socket.next().await;
            assert!(
                matches!(request, Some(Ok(Message::Text(_)))),
                "request frame"
            );
            drop(socket);
        });
        let client = DaemonClient::connect(&listen, home.path(), TEST_TIMEOUT, &identity())
            .await
            .expect("connect");
        let shared = client.into_shared().expect("shared");
        let mut handle = shared.client();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            handle.request(ping_request("req-pending"), "req-pending"),
        )
        .await
        .expect("request finishes after close");
        assert!(
            matches!(result, Err(ClientError::Closed { .. })),
            "expected closed error, got {result:?}"
        );
        server.await.expect("fake daemon task");
    }
}
