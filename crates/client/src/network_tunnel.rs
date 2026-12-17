//! Multiplexed network tunnel client over a dedicated daemon WebSocket.
//!
//! The tunnel connection mirrors [`crate::DaemonClient::connect`] for endpoint
//! resolution and authentication, performs the `tunnel_hello` / `tunnel_ready`
//! handshake, and then carries binary [`network_tunnel::Frame`]s multiplexed by
//! stream id.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use paseo_protocol::HelloAuth;
use paseo_protocol::TunnelMessage;
use paseo_protocol::binary_frames::MAX_WEBSOCKET_MESSAGE_BYTES;
use paseo_protocol::network_tunnel::{self, CloseReason, Frame, MAX_DATA, Payload};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::transport::DaemonWebSocket;
use crate::{ClientError, ClientIdentity};

const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct Limits {
    max_frame_payload: usize,
    initial_stream_window: u32,
    initial_connection_window: u32,
}

enum StreamEvent {
    Opened,
    Data(Vec<u8>),
    HalfClose,
    Close {
        reason: CloseReason,
        message: Option<String>,
    },
    WireClosed,
}

struct StreamFlow {
    opened: bool,
    send_window: u32,
    recv_pending: u32,
    recv_consumed: u32,
    local_half_closed: bool,
    remote_half_closed: bool,
    inbound_tx: mpsc::UnboundedSender<StreamEvent>,
    waker: Option<Waker>,
}

struct FlowState {
    conn_send: u32,
    conn_recv_consumed: u32,
    next_stream_id: u32,
    streams: HashMap<u32, StreamFlow>,
}

struct Shared {
    limits: Limits,
    closed: AtomicBool,
    writer: mpsc::UnboundedSender<Vec<u8>>,
    shutdown: watch::Sender<bool>,
    inbound_seq: AtomicU64,
    last_inbound: Mutex<Instant>,
    flow: Mutex<FlowState>,
}

fn conn_window_frame(flow: &mut FlowState, limits: &Limits) -> Option<Frame> {
    let threshold = (limits.initial_connection_window / 2).max(1);
    if flow.conn_recv_consumed >= threshold {
        let credit_bytes = std::mem::take(&mut flow.conn_recv_consumed);
        Some(Frame {
            stream_id: 0,
            flags: 0,
            payload: Payload::WindowUpdate { credit_bytes },
        })
    } else {
        None
    }
}

fn take_stream(
    flow: &mut FlowState,
    limits: &Limits,
    id: u32,
) -> (Option<StreamFlow>, Option<Frame>) {
    let removed = flow.streams.remove(&id);
    let mut conn_frame = None;
    if let Some(stream) = &removed
        && stream.recv_pending > 0
    {
        flow.conn_recv_consumed = flow.conn_recv_consumed.saturating_add(stream.recv_pending);
        conn_frame = conn_window_frame(flow, limits);
    }
    (removed, conn_frame)
}

impl Shared {
    fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn terminate(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.shutdown.send(true);
        let streams = {
            let mut flow = self.flow.lock().unwrap();
            std::mem::take(&mut flow.streams)
        };
        for (_, stream) in streams {
            if let Some(waker) = stream.waker {
                waker.wake();
            }
            let _ = stream.inbound_tx.send(StreamEvent::WireClosed);
        }
    }

    fn send_frame(&self, frame: &Frame) -> bool {
        match network_tunnel::encode(frame) {
            Ok(bytes) => self.writer.send(bytes).is_ok(),
            Err(_) => false,
        }
    }

    fn record_inbound(&self) {
        *self.last_inbound.lock().unwrap() = Instant::now();
        self.inbound_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn record_consumed(&self, stream_id: u32, bytes: u32) {
        if bytes == 0 {
            return;
        }
        let frames = {
            let mut flow = self.flow.lock().unwrap();
            let FlowState {
                conn_recv_consumed,
                streams,
                ..
            } = &mut *flow;
            let Some(stream) = streams.get_mut(&stream_id) else {
                return;
            };
            let mut frames = Vec::new();
            *conn_recv_consumed = conn_recv_consumed.saturating_add(bytes);
            let conn_threshold = (self.limits.initial_connection_window / 2).max(1);
            if *conn_recv_consumed >= conn_threshold {
                let credit_bytes = std::mem::take(conn_recv_consumed);
                frames.push(Frame {
                    stream_id: 0,
                    flags: 0,
                    payload: Payload::WindowUpdate { credit_bytes },
                });
            }
            stream.recv_pending = stream.recv_pending.saturating_sub(bytes);
            stream.recv_consumed = stream.recv_consumed.saturating_add(bytes);
            let stream_threshold = (self.limits.initial_stream_window / 2).max(1);
            if stream.recv_consumed >= stream_threshold {
                let credit_bytes = std::mem::take(&mut stream.recv_consumed);
                frames.push(Frame {
                    stream_id,
                    flags: 0,
                    payload: Payload::WindowUpdate { credit_bytes },
                });
            }
            frames
        };
        for frame in &frames {
            let _ = self.send_frame(frame);
        }
    }

    fn allocate_stream_id(flow: &mut FlowState) -> u32 {
        let mut id = flow.next_stream_id;
        loop {
            let next = if id == u32::MAX { 1 } else { id + 1 };
            flow.next_stream_id = next;
            if id != 0 && !flow.streams.contains_key(&id) {
                return id;
            }
            id = next;
        }
    }

    fn timeout_open(&self, stream_id: u32, start_seq: u64) {
        let mut frames = Vec::new();
        let mut wake = None;
        let removed = {
            let mut flow = self.flow.lock().unwrap();
            let (removed, conn_frame) = take_stream(&mut flow, &self.limits, stream_id);
            if let Some(stream) = removed {
                wake = stream.waker;
                frames.push(Frame {
                    stream_id,
                    flags: 0,
                    payload: Payload::Close {
                        reason: CloseReason::Timeout,
                        message: None,
                    },
                });
                if let Some(frame) = conn_frame {
                    frames.push(frame);
                }
                true
            } else {
                false
            }
        };
        if let Some(waker) = wake {
            waker.wake();
        }
        if removed && !self.is_closed() {
            for frame in &frames {
                let _ = self.send_frame(frame);
            }
        }
        if self.inbound_seq.load(Ordering::SeqCst) == start_seq {
            self.terminate();
        }
    }
}

/// One multiplexed tunnel connection over a dedicated daemon WebSocket.
/// Cloning shares the same underlying connection.
#[derive(Clone)]
pub struct NetworkTunnel {
    shared: Arc<Shared>,
}

/// A request to open a remote stream was rejected or failed.
#[derive(Debug, Clone)]
pub struct NetworkTunnelOpenError {
    pub reason: Option<CloseReason>,
    pub message: String,
}

impl fmt::Display for NetworkTunnelOpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            Some(reason) => write!(
                formatter,
                "failed to open tunnel stream ({reason:?}): {}",
                self.message
            ),
            None => write!(formatter, "failed to open tunnel stream: {}", self.message),
        }
    }
}

impl std::error::Error for NetworkTunnelOpenError {}

impl NetworkTunnel {
    /// Open a tunnel WebSocket with the same endpoint resolution and
    /// credentials as [`crate::DaemonClient::connect`], send `tunnel_hello`,
    /// and wait for `tunnel_ready`. `timeout` covers the whole handshake.
    pub async fn connect(
        listen: &str,
        client_home: &Path,
        timeout: Duration,
        identity: &ClientIdentity,
        ticket: &str,
    ) -> Result<NetworkTunnel, ClientError> {
        let endpoint = crate::parse_daemon_endpoint(listen)
            .map_err(|error| ClientError::connect(error.to_string()))?;
        let auth = crate::client::resolve_auth(&endpoint, identity, client_home);
        let password = match &auth {
            Some(HelloAuth::Password { password }) => Some(password.as_str()),
            _ => None,
        };
        tokio::time::timeout(timeout, async move {
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
                .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES));
            let socket = crate::transport::open(&endpoint, password, identity, config).await?;
            let (mut writer, mut reader) = socket.split();
            let hello = TunnelMessage::Hello {
                ticket: ticket.to_owned(),
            };
            let hello_text =
                serde_json::to_string(&hello).map_err(|error| ClientError::Protocol {
                    message: format!("failed to encode tunnel_hello: {error}"),
                })?;
            writer
                .send(Message::text(hello_text))
                .await
                .map_err(|error| ClientError::Connect {
                    message: format!("failed to send tunnel_hello: {error}"),
                })?;
            let (max_frame, stream_window, conn_window) = loop {
                match reader.next().await {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<TunnelMessage>(&text) {
                            Ok(TunnelMessage::Ready {
                                max_frame_payload_bytes,
                                initial_stream_window_bytes,
                                initial_connection_window_bytes,
                            }) => {
                                break (
                                    max_frame_payload_bytes.get(),
                                    initial_stream_window_bytes.get(),
                                    initial_connection_window_bytes.get(),
                                );
                            }
                            Ok(TunnelMessage::Error { code, message }) => {
                                return Err(ClientError::Connect {
                                    message: format!("tunnel error ({code}): {message}"),
                                });
                            }
                            Ok(TunnelMessage::Hello { .. }) => {
                                return Err(ClientError::Protocol {
                                    message: "unexpected tunnel_hello from daemon".into(),
                                });
                            }
                            Err(error) => {
                                return Err(ClientError::Protocol {
                                    message: format!("invalid tunnel handshake response: {error}"),
                                });
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        return Err(ClientError::Protocol {
                            message: "received binary frame before tunnel_ready handshake".into(),
                        });
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                    Some(Ok(Message::Close(_))) | None => {
                        return Err(ClientError::Closed {
                            message: "tunnel closed before ready".into(),
                        });
                    }
                    Some(Err(error)) => {
                        return Err(ClientError::Connect {
                            message: format!("tunnel transport failed: {error}"),
                        });
                    }
                }
            };
            let limits = Limits {
                max_frame_payload: usize::try_from(max_frame)
                    .unwrap_or(usize::MAX)
                    .clamp(1, MAX_DATA),
                initial_stream_window: u32::try_from(stream_window).unwrap_or(u32::MAX).max(1),
                initial_connection_window: u32::try_from(conn_window).unwrap_or(u32::MAX).max(1),
            };
            let (writer_tx, writer_rx) = mpsc::unbounded_channel();
            let (shutdown, _) = watch::channel(false);
            let shared = Arc::new(Shared {
                limits,
                closed: AtomicBool::new(false),
                writer: writer_tx,
                shutdown,
                inbound_seq: AtomicU64::new(0),
                last_inbound: Mutex::new(Instant::now()),
                flow: Mutex::new(FlowState {
                    conn_send: limits.initial_connection_window,
                    conn_recv_consumed: 0,
                    next_stream_id: 1,
                    streams: HashMap::new(),
                }),
            });
            let writer_shutdown = shared.subscribe_shutdown();
            let reader_shutdown = shared.subscribe_shutdown();
            let heartbeat_shutdown = shared.subscribe_shutdown();
            tokio::spawn(writer_task(
                writer,
                writer_rx,
                Arc::downgrade(&shared),
                writer_shutdown,
            ));
            tokio::spawn(reader_task(
                reader,
                Arc::downgrade(&shared),
                reader_shutdown,
            ));
            tokio::spawn(heartbeat_task(Arc::downgrade(&shared), heartbeat_shutdown));
            Ok(NetworkTunnel { shared })
        })
        .await
        .map_err(|_| ClientError::Timeout {
            message: "timed out connecting to daemon tunnel".into(),
        })?
    }

    /// Open a new remote stream and wait up to 15 seconds for `Opened`.
    pub async fn open_stream(
        &self,
        host: &str,
        port: u16,
    ) -> Result<NetworkTunnelStream, NetworkTunnelOpenError> {
        if self.shared.is_closed() {
            return Err(NetworkTunnelOpenError {
                reason: Some(CloseReason::HostUnreachable),
                message: "Tunnel connection is closed".into(),
            });
        }
        let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel();
        let stream_id = {
            let mut flow = self.shared.flow.lock().unwrap();
            let stream_id = Shared::allocate_stream_id(&mut flow);
            flow.streams.insert(
                stream_id,
                StreamFlow {
                    opened: false,
                    send_window: 0,
                    recv_pending: 0,
                    recv_consumed: 0,
                    local_half_closed: false,
                    remote_half_closed: false,
                    inbound_tx,
                    waker: None,
                },
            );
            stream_id
        };
        let open_frame = Frame {
            stream_id,
            flags: 0,
            payload: Payload::Open {
                host: host.to_owned(),
                port,
            },
        };
        let open_bytes = match network_tunnel::encode(&open_frame) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.shared.flow.lock().unwrap().streams.remove(&stream_id);
                return Err(NetworkTunnelOpenError {
                    reason: Some(CloseReason::InternalError),
                    message: error.to_string(),
                });
            }
        };
        if self.shared.writer.send(open_bytes).is_err() {
            self.shared.flow.lock().unwrap().streams.remove(&stream_id);
            return Err(NetworkTunnelOpenError {
                reason: Some(CloseReason::InternalError),
                message: "Tunnel connection is closed".into(),
            });
        }
        let mut open_guard = OpenGuard {
            shared: Arc::clone(&self.shared),
            stream_id,
            armed: true,
        };
        let start_seq = self.shared.inbound_seq.load(Ordering::SeqCst);
        let deadline = tokio::time::Instant::now() + OPEN_TIMEOUT;
        loop {
            match tokio::time::timeout_at(deadline, inbound_rx.recv()).await {
                Ok(Some(StreamEvent::Opened)) => {
                    open_guard.disarm();
                    return Ok(NetworkTunnelStream::new(
                        Arc::clone(&self.shared),
                        stream_id,
                        inbound_rx,
                    ));
                }
                Ok(Some(StreamEvent::Close { reason, message })) => {
                    return Err(NetworkTunnelOpenError {
                        reason: Some(reason),
                        message: message.unwrap_or_default(),
                    });
                }
                Ok(Some(StreamEvent::WireClosed)) | Ok(None) => {
                    return Err(NetworkTunnelOpenError {
                        reason: Some(CloseReason::HostUnreachable),
                        message: "Tunnel connection closed".into(),
                    });
                }
                Ok(Some(StreamEvent::Data(_) | StreamEvent::HalfClose)) => continue,
                Err(_) => {
                    self.shared.timeout_open(stream_id, start_seq);
                    return Err(NetworkTunnelOpenError {
                        reason: Some(CloseReason::Timeout),
                        message: "Timed out opening remote tunnel stream".into(),
                    });
                }
            }
        }
    }

    /// True after the WebSocket closed, the heartbeat timed out, or `close()` ran.
    pub fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    /// Close the tunnel and terminate every stream.
    pub fn close(&self) {
        self.shared.terminate();
    }
}

/// A single stream on a [`NetworkTunnel`], implementing tokio's
/// `AsyncRead + AsyncWrite + Unpin + Send + 'static`.
pub struct NetworkTunnelStream {
    shared: Arc<Shared>,
    stream_id: u32,
    inbound: mpsc::UnboundedReceiver<StreamEvent>,
    read_buf: Vec<u8>,
    read_pos: usize,
    remote_eof: bool,
    local_shutdown: bool,
}

impl NetworkTunnelStream {
    fn new(
        shared: Arc<Shared>,
        stream_id: u32,
        inbound: mpsc::UnboundedReceiver<StreamEvent>,
    ) -> Self {
        Self {
            shared,
            stream_id,
            inbound,
            read_buf: Vec::new(),
            read_pos: 0,
            remote_eof: false,
            local_shutdown: false,
        }
    }

    fn shutdown_write(&mut self) {
        if self.local_shutdown {
            return;
        }
        self.local_shutdown = true;
        let mut frames = Vec::new();
        let mut wake = None;
        {
            let mut flow = self.shared.flow.lock().unwrap();
            let (send_half, remote_half) = match flow.streams.get_mut(&self.stream_id) {
                Some(stream) => {
                    stream.local_half_closed = true;
                    (true, stream.remote_half_closed)
                }
                None => (false, false),
            };
            if send_half {
                frames.push(Frame {
                    stream_id: self.stream_id,
                    flags: 0,
                    payload: Payload::HalfClose,
                });
            }
            if remote_half {
                let (removed, conn_frame) =
                    take_stream(&mut flow, &self.shared.limits, self.stream_id);
                if let Some(stream) = removed {
                    wake = stream.waker;
                }
                if let Some(frame) = conn_frame {
                    frames.push(frame);
                }
            }
        }
        for frame in &frames {
            let _ = self.shared.send_frame(frame);
        }
        if let Some(waker) = wake {
            waker.wake();
        }
    }
}

impl Drop for NetworkTunnelStream {
    fn drop(&mut self) {
        remove_stream_locally(&self.shared, self.stream_id);
    }
}

fn remove_stream_locally(shared: &Shared, stream_id: u32) {
    let mut frames = Vec::new();
    let mut wake = None;
    let mut removed = false;
    {
        let mut flow = shared.flow.lock().unwrap();
        let (stream, conn_frame) = take_stream(&mut flow, &shared.limits, stream_id);
        if let Some(stream) = stream {
            removed = true;
            wake = stream.waker;
            if let Some(frame) = conn_frame {
                frames.push(frame);
            }
        }
    }
    if removed && !shared.is_closed() {
        frames.push(Frame {
            stream_id,
            flags: 0,
            payload: Payload::Close {
                reason: CloseReason::Normal,
                message: None,
            },
        });
    }
    for frame in &frames {
        let _ = shared.send_frame(frame);
    }
    if let Some(waker) = wake {
        waker.wake();
    }
}

struct OpenGuard {
    shared: Arc<Shared>,
    stream_id: u32,
    armed: bool,
}

impl OpenGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_stream_locally(&self.shared, self.stream_id);
        }
    }
}

impl AsyncRead for NetworkTunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            if this.read_pos < this.read_buf.len() {
                let n = (this.read_buf.len() - this.read_pos).min(buf.remaining());
                if n == 0 {
                    return Poll::Ready(Ok(()));
                }
                buf.put_slice(&this.read_buf[this.read_pos..this.read_pos + n]);
                this.read_pos += n;
                if this.read_pos == this.read_buf.len() {
                    this.read_buf.clear();
                    this.read_pos = 0;
                }
                this.shared.record_consumed(this.stream_id, n as u32);
                return Poll::Ready(Ok(()));
            }
            if this.remote_eof {
                return Poll::Ready(Ok(()));
            }
            match this.inbound.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(StreamEvent::Data(bytes))) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    this.read_buf = bytes;
                    this.read_pos = 0;
                }
                Poll::Ready(Some(StreamEvent::HalfClose)) => {
                    this.remote_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(StreamEvent::Close { reason, message })) => {
                    this.remote_eof = true;
                    if reason == CloseReason::Normal {
                        return Poll::Ready(Ok(()));
                    }
                    let message =
                        message.unwrap_or_else(|| format!("tunnel stream closed: {reason:?}"));
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        message,
                    )));
                }
                Poll::Ready(Some(StreamEvent::WireClosed)) => {
                    this.remote_eof = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "Tunnel connection closed",
                    )));
                }
                Poll::Ready(Some(StreamEvent::Opened)) => continue,
                Poll::Ready(None) => {
                    this.remote_eof = true;
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }
}

impl AsyncWrite for NetworkTunnelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if this.local_shutdown {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "tunnel stream write side is shut down",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.shared.is_closed() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Tunnel connection is closed",
            )));
        }
        let n = {
            let mut flow = this.shared.flow.lock().unwrap();
            let FlowState {
                conn_send, streams, ..
            } = &mut *flow;
            let max_frame = this.shared.limits.max_frame_payload as u32;
            let Some(stream) = streams.get_mut(&this.stream_id) else {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "tunnel stream is closed",
                )));
            };
            let available = (*conn_send).min(stream.send_window).min(max_frame) as usize;
            if available == 0 {
                match &stream.waker {
                    Some(waker) if waker.will_wake(cx.waker()) => {}
                    _ => stream.waker = Some(cx.waker().clone()),
                }
                return Poll::Pending;
            }
            let n = buf.len().min(available);
            *conn_send -= n as u32;
            stream.send_window -= n as u32;
            n
        };
        let frame = Frame {
            stream_id: this.stream_id,
            flags: 0,
            payload: Payload::Data(buf[..n].to_vec()),
        };
        let Ok(bytes) = network_tunnel::encode(&frame) else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "failed to encode tunnel frame",
            )));
        };
        if this.shared.writer.send(bytes).is_err() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Tunnel connection is closed",
            )));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.shutdown_write();
        Poll::Ready(Ok(()))
    }
}

async fn writer_task<S>(
    mut writer: S,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    shared: Weak<Shared>,
    mut shutdown: watch::Receiver<bool>,
) where
    S: futures_util::Sink<Message> + Unpin,
{
    loop {
        if *shutdown.borrow() {
            break;
        }
        let frame = tokio::select! {
            _ = shutdown.changed() => break,
            frame = rx.recv() => frame,
        };
        let Some(bytes) = frame else {
            break;
        };
        let sent = tokio::select! {
            _ = shutdown.changed() => break,
            sent = writer.send(Message::binary(bytes)) => sent,
        };
        if sent.is_err() {
            if let Some(shared) = shared.upgrade() {
                shared.terminate();
            }
            break;
        }
    }
}

async fn reader_task(
    mut reader: SplitStream<DaemonWebSocket>,
    shared: Weak<Shared>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        let incoming = tokio::select! {
            _ = shutdown.changed() => break,
            incoming = reader.next() => incoming,
        };
        let Some(shared) = shared.upgrade() else {
            break;
        };
        let Some(incoming) = incoming else {
            shared.terminate();
            break;
        };
        let message = match incoming {
            Ok(message) => message,
            Err(_) => {
                shared.terminate();
                break;
            }
        };
        match message {
            Message::Binary(bytes) => {
                shared.record_inbound();
                let Ok(frame) = network_tunnel::decode(&bytes) else {
                    shared.terminate();
                    break;
                };
                handle_inbound(&shared, frame);
            }
            Message::Text(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            Message::Close(_) => {
                shared.terminate();
                break;
            }
        }
    }
}

fn handle_inbound(shared: &Shared, frame: Frame) {
    let id = frame.stream_id;
    match frame.payload {
        Payload::Ping(bytes) => {
            let _ = shared.send_frame(&Frame {
                stream_id: 0,
                flags: 0,
                payload: Payload::Pong(bytes),
            });
        }
        Payload::Pong(_) | Payload::Open { .. } => {}
        Payload::Opened {
            initial_window_bytes,
        } => {
            let mut wake = None;
            let mut tx = None;
            {
                let mut flow = shared.flow.lock().unwrap();
                if let Some(stream) = flow.streams.get_mut(&id)
                    && !stream.opened
                {
                    stream.opened = true;
                    stream.send_window = initial_window_bytes;
                    wake = stream.waker.take();
                    tx = Some(stream.inbound_tx.clone());
                }
            }
            if let Some(waker) = wake {
                waker.wake();
            }
            if let Some(tx) = tx {
                let _ = tx.send(StreamEvent::Opened);
            }
        }
        Payload::Data(data) => {
            if data.is_empty() {
                return;
            }
            let n = data.len() as u32;
            let (tx, conn_frame) = {
                let mut flow = shared.flow.lock().unwrap();
                let tx = match flow.streams.get_mut(&id) {
                    Some(stream) if stream.opened => {
                        stream.recv_pending = stream.recv_pending.saturating_add(n);
                        Some(stream.inbound_tx.clone())
                    }
                    _ => None,
                };
                if tx.is_some() {
                    (tx, None)
                } else {
                    // The stream is gone locally (closed or discarded), but the
                    // daemon already consumed connection credit for these bytes.
                    flow.conn_recv_consumed = flow.conn_recv_consumed.saturating_add(n);
                    (None, conn_window_frame(&mut flow, &shared.limits))
                }
            };
            if let Some(frame) = conn_frame {
                let _ = shared.send_frame(&frame);
            }
            if let Some(tx) = tx {
                let _ = tx.send(StreamEvent::Data(data));
            }
        }
        Payload::WindowUpdate { credit_bytes } => {
            if id == 0 {
                let wakers: Vec<Waker> = {
                    let mut flow = shared.flow.lock().unwrap();
                    flow.conn_send = flow.conn_send.saturating_add(credit_bytes);
                    flow.streams
                        .values_mut()
                        .filter_map(|stream| stream.waker.take())
                        .collect()
                };
                for waker in wakers {
                    waker.wake();
                }
            } else {
                let wake = {
                    let mut flow = shared.flow.lock().unwrap();
                    match flow.streams.get_mut(&id) {
                        Some(stream) if stream.opened => {
                            stream.send_window = stream.send_window.saturating_add(credit_bytes);
                            stream.waker.take()
                        }
                        _ => None,
                    }
                };
                if let Some(waker) = wake {
                    waker.wake();
                }
            }
        }
        Payload::HalfClose => {
            let mut conn_frame = None;
            let mut wake = None;
            let mut tx = None;
            {
                let mut flow = shared.flow.lock().unwrap();
                let mut remove = false;
                if let Some(stream) = flow.streams.get_mut(&id)
                    && stream.opened
                {
                    stream.remote_half_closed = true;
                    tx = Some(stream.inbound_tx.clone());
                    if stream.local_half_closed {
                        remove = true;
                    } else {
                        wake = stream.waker.take();
                    }
                }
                if remove {
                    let (removed, frame) = take_stream(&mut flow, &shared.limits, id);
                    if let Some(stream) = removed {
                        if wake.is_none() {
                            wake = stream.waker;
                        }
                        tx = Some(stream.inbound_tx);
                    }
                    conn_frame = frame;
                }
            }
            if let Some(frame) = conn_frame {
                let _ = shared.send_frame(&frame);
            }
            if let Some(waker) = wake {
                waker.wake();
            }
            if let Some(tx) = tx {
                let _ = tx.send(StreamEvent::HalfClose);
            }
        }
        Payload::Close { reason, message } => {
            let mut conn_frame = None;
            let mut wake = None;
            let mut tx = None;
            {
                let mut flow = shared.flow.lock().unwrap();
                let (removed, frame) = take_stream(&mut flow, &shared.limits, id);
                if let Some(stream) = removed {
                    wake = stream.waker;
                    tx = Some(stream.inbound_tx);
                    conn_frame = frame;
                }
            }
            if let Some(frame) = conn_frame {
                let _ = shared.send_frame(&frame);
            }
            if let Some(waker) = wake {
                waker.wake();
            }
            if let Some(tx) = tx {
                let _ = tx.send(StreamEvent::Close { reason, message });
            }
        }
    }
}

async fn heartbeat_task(shared: Weak<Shared>, mut shutdown: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
        HEARTBEAT_INTERVAL,
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = ticker.tick() => {
                let Some(shared) = shared.upgrade() else {
                    break;
                };
                if shared.is_closed() {
                    break;
                }
                if shared.last_inbound.lock().unwrap().elapsed() >= HEARTBEAT_TIMEOUT {
                    shared.terminate();
                    break;
                }
                let _ = shared.send_frame(&Frame {
                    stream_id: 0,
                    flags: 0,
                    payload: Payload::Ping(Vec::new()),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use futures_util::{SinkExt, StreamExt};
    use paseo_protocol::ClientType;
    use paseo_protocol::network_tunnel::{self, CloseReason, Frame, Payload};
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    use super::{NetworkTunnel, writer_task};

    const READY_MAX_FRAME: u32 = 16 * 1024;
    const READY_STREAM_WINDOW: u32 = 64 * 1024;
    const READY_CONN_WINDOW: u32 = 96 * 1024;
    const OPENED_WINDOW: u32 = 48 * 1024;

    fn test_identity() -> crate::ClientIdentity {
        crate::ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "cli-client-id")
    }

    fn ready_json() -> String {
        serde_json::json!({
            "type": "tunnel_ready",
            "maxFramePayloadBytes": READY_MAX_FRAME,
            "initialStreamWindowBytes": READY_STREAM_WINDOW,
            "initialConnectionWindowBytes": READY_CONN_WINDOW,
        })
        .to_string()
    }

    async fn send_frame(
        socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        frame: &Frame,
    ) {
        socket
            .send(Message::binary(network_tunnel::encode(frame).unwrap()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn echoes_large_payload_with_window_updates() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let home = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let hello: Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(hello["type"], "tunnel_hello");
            assert_eq!(hello["ticket"], "ticket-123");
            socket.send(Message::text(ready_json())).await.unwrap();

            let mut send_window = READY_STREAM_WINDOW;
            let mut conn_send_window = READY_CONN_WINDOW;
            let mut echo: VecDeque<u8> = VecDeque::new();
            let mut stream_id = None;
            let mut half_closed = false;
            let mut sent_half_close = false;
            while let Some(incoming) = socket.next().await {
                let message = match incoming {
                    Ok(message) => message,
                    Err(_) => break,
                };
                let frame = match message {
                    Message::Binary(bytes) => network_tunnel::decode(&bytes).unwrap(),
                    Message::Text(_) => continue,
                    Message::Close(_) => break,
                    _ => continue,
                };
                match frame.payload {
                    Payload::Open { host, port } => {
                        assert_eq!(host, "localhost");
                        assert_eq!(port, 8080);
                        stream_id = Some(frame.stream_id);
                        send_frame(
                            &mut socket,
                            &Frame {
                                stream_id: frame.stream_id,
                                flags: 0,
                                payload: Payload::Opened {
                                    initial_window_bytes: OPENED_WINDOW,
                                },
                            },
                        )
                        .await;
                    }
                    Payload::Data(data) => {
                        assert!(data.len() <= READY_MAX_FRAME as usize);
                        let id = frame.stream_id;
                        let n = data.len() as u32;
                        send_frame(
                            &mut socket,
                            &Frame {
                                stream_id: id,
                                flags: 0,
                                payload: Payload::WindowUpdate { credit_bytes: n },
                            },
                        )
                        .await;
                        send_frame(
                            &mut socket,
                            &Frame {
                                stream_id: 0,
                                flags: 0,
                                payload: Payload::WindowUpdate { credit_bytes: n },
                            },
                        )
                        .await;
                        echo.extend(data);
                    }
                    Payload::WindowUpdate { credit_bytes } => {
                        if frame.stream_id == 0 {
                            conn_send_window += credit_bytes;
                        } else {
                            send_window += credit_bytes;
                        }
                    }
                    Payload::HalfClose => {
                        half_closed = true;
                    }
                    Payload::Close { reason, .. } => {
                        assert_eq!(reason, CloseReason::Normal);
                        break;
                    }
                    Payload::Ping(_) | Payload::Pong(_) => {}
                    Payload::Opened { .. } => {}
                }
                while !echo.is_empty() {
                    let available = send_window.min(conn_send_window).min(READY_MAX_FRAME) as usize;
                    if available == 0 {
                        break;
                    }
                    let n = echo.len().min(available);
                    let chunk: Vec<u8> = echo.drain(..n).collect();
                    send_window -= n as u32;
                    conn_send_window -= n as u32;
                    send_frame(
                        &mut socket,
                        &Frame {
                            stream_id: stream_id.unwrap(),
                            flags: 0,
                            payload: Payload::Data(chunk),
                        },
                    )
                    .await;
                }
                if half_closed && echo.is_empty() && !sent_half_close {
                    sent_half_close = true;
                    send_frame(
                        &mut socket,
                        &Frame {
                            stream_id: stream_id.unwrap(),
                            flags: 0,
                            payload: Payload::HalfClose,
                        },
                    )
                    .await;
                }
            }
        });

        let tunnel = NetworkTunnel::connect(
            &listen,
            home.path(),
            std::time::Duration::from_secs(10),
            &test_identity(),
            "ticket-123",
        )
        .await
        .unwrap();
        let mut client = tunnel.open_stream("localhost", 8080).await.unwrap();
        client.write_all(&payload).await.unwrap();
        client.shutdown().await.unwrap();
        let mut received = vec![0u8; expected.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.read_exact(&mut received),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, expected);
        let mut extra = [0u8; 1];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut extra))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0);
        drop(client);
        tunnel.close();
        assert!(tunnel.is_closed());
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn open_stream_surfaces_close_reason() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let home = tempfile::tempdir().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let hello: Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(hello["type"], "tunnel_hello");
            socket.send(Message::text(ready_json())).await.unwrap();
            let frame = match socket.next().await.unwrap().unwrap() {
                Message::Binary(bytes) => network_tunnel::decode(&bytes).unwrap(),
                _ => panic!("expected Open frame"),
            };
            assert!(matches!(frame.payload, Payload::Open { .. }));
            send_frame(
                &mut socket,
                &Frame {
                    stream_id: frame.stream_id,
                    flags: 0,
                    payload: Payload::Close {
                        reason: CloseReason::ConnectRefused,
                        message: Some("refused by policy".into()),
                    },
                },
            )
            .await;
            while let Some(Ok(_)) = socket.next().await {}
        });

        let tunnel = NetworkTunnel::connect(
            &listen,
            home.path(),
            std::time::Duration::from_secs(10),
            &test_identity(),
            "ticket-123",
        )
        .await
        .unwrap();
        let error = tunnel
            .open_stream("127.0.0.1", 22)
            .await
            .err()
            .expect("open should fail");
        assert_eq!(error.reason, Some(CloseReason::ConnectRefused));
        assert!(error.message.contains("refused by policy"));
        tunnel.close();
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn connect_rejects_tunnel_error_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let home = tempfile::tempdir().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let hello: Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(hello["type"], "tunnel_hello");
            socket
                .send(Message::text(
                    serde_json::json!({
                        "type": "tunnel_error",
                        "code": "invalid_ticket",
                        "message": "Ticket is invalid",
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
            while let Some(Ok(_)) = socket.next().await {}
        });

        let error = NetworkTunnel::connect(
            &listen,
            home.path(),
            std::time::Duration::from_secs(10),
            &test_identity(),
            "expired",
        )
        .await
        .err()
        .expect("connect should fail");
        let message = error.to_string();
        assert!(message.contains("invalid_ticket"), "{message}");
        assert!(message.contains("Ticket is invalid"), "{message}");
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn dropped_stream_returns_connection_credit_for_late_data() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let home = tempfile::tempdir().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let hello: Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(hello["type"], "tunnel_hello");
            socket.send(Message::text(ready_json())).await.unwrap();
            let frame = match socket.next().await.unwrap().unwrap() {
                Message::Binary(bytes) => network_tunnel::decode(&bytes).unwrap(),
                _ => panic!("expected Open frame"),
            };
            assert!(matches!(frame.payload, Payload::Open { .. }));
            let stream_id = frame.stream_id;
            send_frame(
                &mut socket,
                &Frame {
                    stream_id,
                    flags: 0,
                    payload: Payload::Opened {
                        initial_window_bytes: OPENED_WINDOW,
                    },
                },
            )
            .await;
            loop {
                match socket.next().await {
                    Some(Ok(Message::Binary(bytes))) => {
                        let frame = network_tunnel::decode(&bytes).unwrap();
                        if matches!(frame.payload, Payload::Close { .. }) {
                            break;
                        }
                    }
                    Some(Ok(_)) => continue,
                    _ => panic!("tunnel closed before client sent Close"),
                }
            }
            let half = READY_CONN_WINDOW / 2;
            let chunk = vec![0x55u8; READY_MAX_FRAME as usize];
            let mut sent = 0;
            while sent < half {
                send_frame(
                    &mut socket,
                    &Frame {
                        stream_id,
                        flags: 0,
                        payload: Payload::Data(chunk.clone()),
                    },
                )
                .await;
                sent += READY_MAX_FRAME;
            }
            let credit = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Binary(bytes))) => {
                            let frame = network_tunnel::decode(&bytes).unwrap();
                            if frame.stream_id == 0
                                && let Payload::WindowUpdate { credit_bytes } = frame.payload
                            {
                                return credit_bytes;
                            }
                        }
                        Some(Ok(_)) => continue,
                        _ => panic!("tunnel closed before connection credit was returned"),
                    }
                }
            })
            .await
            .expect("timed out waiting for connection window update");
            assert!(credit >= half, "credit {credit} should cover {half}");
        });

        let tunnel = NetworkTunnel::connect(
            &listen,
            home.path(),
            std::time::Duration::from_secs(10),
            &test_identity(),
            "ticket-123",
        )
        .await
        .unwrap();
        let client = tunnel.open_stream("localhost", 8080).await.unwrap();
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        tunnel.close();
    }

    #[tokio::test]
    async fn shutdown_after_remote_half_close_sends_only_half_close() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let home = tempfile::tempdir().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            socket.send(Message::text(ready_json())).await.unwrap();
            let frame = match socket.next().await.unwrap().unwrap() {
                Message::Binary(bytes) => network_tunnel::decode(&bytes).unwrap(),
                _ => panic!("expected Open frame"),
            };
            assert!(matches!(frame.payload, Payload::Open { .. }));
            let stream_id = frame.stream_id;
            send_frame(
                &mut socket,
                &Frame {
                    stream_id,
                    flags: 0,
                    payload: Payload::Opened {
                        initial_window_bytes: OPENED_WINDOW,
                    },
                },
            )
            .await;
            send_frame(
                &mut socket,
                &Frame {
                    stream_id,
                    flags: 0,
                    payload: Payload::Data(b"reply".to_vec()),
                },
            )
            .await;
            send_frame(
                &mut socket,
                &Frame {
                    stream_id,
                    flags: 0,
                    payload: Payload::HalfClose,
                },
            )
            .await;

            let mut saw_half_close = false;
            while !saw_half_close {
                let message =
                    tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                        .await
                        .expect("timed out waiting for client half close")
                        .unwrap()
                        .unwrap();
                if let Message::Binary(bytes) = message {
                    let frame = network_tunnel::decode(&bytes).unwrap();
                    if frame.stream_id == stream_id {
                        assert!(
                            !matches!(frame.payload, Payload::Close { .. }),
                            "client sent Close before HalfClose completed"
                        );
                        if matches!(frame.payload, Payload::HalfClose) {
                            saw_half_close = true;
                        }
                    }
                }
            }

            send_frame(
                &mut socket,
                &Frame {
                    stream_id: 0,
                    flags: 0,
                    payload: Payload::Ping(b"probe".to_vec()),
                },
            )
            .await;
            loop {
                let message =
                    tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                        .await
                        .expect("timed out waiting for pong")
                        .unwrap()
                        .unwrap();
                let Message::Binary(bytes) = message else {
                    continue;
                };
                let frame = network_tunnel::decode(&bytes).unwrap();
                assert!(
                    !matches!(frame.payload, Payload::Close { .. }),
                    "normal shutdown must not send Close"
                );
                if matches!(frame.payload, Payload::Pong(_)) {
                    break;
                }
            }
        });

        let tunnel = NetworkTunnel::connect(
            &listen,
            home.path(),
            std::time::Duration::from_secs(10),
            &test_identity(),
            "ticket-123",
        )
        .await
        .unwrap();
        let mut client = tunnel.open_stream("localhost", 8080).await.unwrap();
        let mut reply = [0u8; 5];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"reply");
        let mut eof = [0u8; 1];
        let n = client.read(&mut eof).await.unwrap();
        assert_eq!(n, 0);
        client.write_all(b"tail").await.unwrap();
        client.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        tunnel.close();
    }

    #[tokio::test]
    async fn cancelled_open_stream_sends_close_and_removes_registration() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let home = tempfile::tempdir().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            socket.send(Message::text(ready_json())).await.unwrap();
            let frame = match socket.next().await.unwrap().unwrap() {
                Message::Binary(bytes) => network_tunnel::decode(&bytes).unwrap(),
                _ => panic!("expected Open frame"),
            };
            assert!(matches!(frame.payload, Payload::Open { .. }));
            let stream_id = frame.stream_id;
            loop {
                let message =
                    tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                        .await
                        .expect("timed out waiting for Close after cancelled open")
                        .unwrap()
                        .unwrap();
                if let Message::Binary(bytes) = message {
                    let frame = network_tunnel::decode(&bytes).unwrap();
                    if frame.stream_id == stream_id
                        && matches!(frame.payload, Payload::Close { .. })
                    {
                        return;
                    }
                }
            }
        });

        let tunnel = NetworkTunnel::connect(
            &listen,
            home.path(),
            std::time::Duration::from_secs(10),
            &test_identity(),
            "ticket-123",
        )
        .await
        .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tunnel.open_stream("localhost", 8080),
        )
        .await;
        assert!(result.is_err(), "open_stream should still be pending");
        assert!(tunnel.shared.flow.lock().unwrap().streams.is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        tunnel.close();
    }

    #[tokio::test]
    async fn dropping_last_tunnel_handle_closes_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let home = tempfile::tempdir().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            socket.send(Message::text(ready_json())).await.unwrap();
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                    .await
                    .expect("timed out waiting for tunnel socket to close")
                {
                    Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Text(_)))
                    | Some(Ok(Message::Ping(_)))
                    | Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_))) => continue,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                }
            }
        });

        let tunnel = NetworkTunnel::connect(
            &listen,
            home.path(),
            std::time::Duration::from_secs(10),
            &test_identity(),
            "ticket-123",
        )
        .await
        .unwrap();
        drop(tunnel);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    struct BlockingSink {
        entered: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl futures_util::Sink<Message> for BlockingSink {
        type Error = std::io::Error;

        fn poll_ready(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            if let Some(tx) = self.entered.take() {
                let _ = tx.send(());
            }
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn writer_task_stops_when_shutdown_fires_during_blocked_send() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let sink = BlockingSink {
            entered: Some(entered_tx),
        };
        let (frame_tx, frame_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(writer_task(
            sink,
            frame_rx,
            std::sync::Weak::new(),
            shutdown_rx,
        ));
        frame_tx.send(vec![1, 2, 3]).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
}
