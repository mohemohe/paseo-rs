use super::{Network, TunnelAccess, destination_policy, listeners::Manager};
use crate::{router::OutboundSender, services::password::PasswordStore};
use futures_util::{Stream, StreamExt, future::BoxFuture};
use paseo_protocol::{
    DaemonPermission, TunnelMessage,
    network_tunnel::{
        self, CONNECTION_WINDOW, CloseReason as Reason, Frame, MAX_DATA, MAX_STREAMS, Payload,
        STREAM_WINDOW,
    },
};
use std::{
    collections::VecDeque,
    future::poll_fn,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::watch,
    time::{self, Instant},
};
use tokio_tungstenite::tungstenite::{Message, protocol::CloseFrame};

struct Timeouts {
    connect: Duration,
    idle: Duration,
    check: Duration,
}
const DEFAULTS: Timeouts = Timeouts {
    connect: Duration::from_secs(15),
    idle: Duration::from_secs(45),
    check: Duration::from_secs(15),
};

impl Network {
    pub(crate) async fn run_tunnel<E>(
        &self,
        ticket: &str,
        access: TunnelAccess<'_>,
        reader: &mut (impl Stream<Item = Result<Message, E>> + Unpin),
        out: &OutboundSender,
        mut shutdown: watch::Receiver<bool>,
        mut disconnect: watch::Receiver<bool>,
    ) {
        let mut tickets = self.tickets.lock().await;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let identity = tickets.redeem(ticket, now);
        drop(tickets);
        let write = DaemonPermission::WorkspaceWrite;
        let mut policy = SelfListenerPolicy {
            restricted: false,
            password: Arc::clone(&access.password),
        };
        let mut revoked = identity.as_ref().map(|id| id.grant.revoked());
        let identity = identity.filter(|id| !*id.grant.revoked().borrow());
        let failure = match &identity {
            None => Some((
                "invalid_ticket",
                "Tunnel ticket is invalid, expired, or already used",
            )),
            Some(id)
                if access.relay
                    && id.grant.is_unprotected()
                    && access.password.access.requires_auth(true) =>
            {
                Some((
                    "unauthorized",
                    "The relay requires authentication to open network tunnels",
                ))
            }
            Some(id)
                if !id.permissions.contains(&write)
                    || access.ceiling.is_some_and(|p| !p.contains(&write)) =>
            {
                Some((
                    "unauthorized",
                    "Principal is not authorized to open network tunnels",
                ))
            }
            Some(id) => {
                policy.restricted = restricts_self_listener(&id.permissions, &access);
                tracing::debug!(
                    principal = id.grant.key.account_id(),
                    session = id.session_id,
                    "Opening network tunnel"
                );
                None
            }
        };
        if let Some((code, message)) = failure {
            let error = TunnelMessage::Error {
                code: code.into(),
                message: message.into(),
            };
            out.send_text(serde_json::to_string(&error).unwrap()).await;
            out.send_close(4401, message).await;
            return;
        }
        let ready = TunnelMessage::Ready {
            max_frame_payload_bytes: (MAX_DATA as u64).try_into().unwrap(),
            initial_stream_window_bytes: u64::from(STREAM_WINDOW).try_into().unwrap(),
            initial_connection_window_bytes: u64::from(CONNECTION_WINDOW).try_into().unwrap(),
        };
        if !out.send_text(serde_json::to_string(&ready).unwrap()).await {
            return;
        }
        let mut session = Session::new(out, DEFAULTS, self.listeners.clone(), policy);
        tokio::select! {
            _ = shutdown.changed() => {
                out.send_close(1001, "Server shutting down").await;
            }
            _ = disconnect.changed() => {}
            () = async {
                if let Some(revoked) = &mut revoked {
                    let _ = revoked.wait_for(|revoked| *revoked).await;
                }
            } => {
                out.send_close(4401, "Tunnel permission revoked").await;
            }
            result = session.run(reader) => {
                if let Err((code, reason)) = result {
                    // The ordinary close queue accepts only static strings. Wait for
                    // the writer acknowledgement for dynamic codec diagnostics.
                    let close = Message::Close(Some(CloseFrame {
                        code: code.into(),
                        reason: reason.into(),
                    }));
                    let _ = time::timeout(Duration::from_secs(1), out.send_host(close)).await;
                }
            }
        }
    }
}

type Failure = (Reason, String);
type SessionResult = Result<(), (u16, String)>;

fn restricts_self_listener(permissions: &[DaemonPermission], access: &TunnelAccess<'_>) -> bool {
    let restricted = |candidate: &[DaemonPermission]| {
        !access
            .unprotected_permissions
            .iter()
            .all(|permission| candidate.contains(permission))
    };
    restricted(permissions) || access.ceiling.is_some_and(restricted)
}

/// Fixed permission verdict for the tunnel plus the live password state,
/// evaluated at each dial so a password change applies to new streams.
#[derive(Clone)]
struct SelfListenerPolicy {
    restricted: bool,
    password: Arc<PasswordStore>,
}

impl SelfListenerPolicy {
    fn blocks_dial(&self) -> bool {
        self.restricted && !self.password.access.is_protected()
    }
}

fn socket_error(err: io::Error) -> Failure {
    use io::ErrorKind::*;
    let reason = match err.kind() {
        ConnectionRefused => Reason::ConnectRefused,
        HostUnreachable | NetworkUnreachable | AddrNotAvailable => Reason::HostUnreachable,
        TimedOut => Reason::Timeout,
        ConnectionReset | BrokenPipe => Reason::Reset,
        _ => Reason::InternalError,
    };
    (reason, err.to_string())
}

async fn dial(
    host: String,
    port: u16,
    timeout: Duration,
    listeners: Arc<Manager>,
    policy: SelfListenerPolicy,
) -> Result<TcpStream, Failure> {
    let addresses = destination_policy::resolve(&host, port).await?;
    if policy.blocks_dial() && listeners.owns_destination(&addresses) {
        return Err((
            Reason::PolicyDenied,
            "Daemon listener is blocked by tunnel policy".into(),
        ));
    }
    let deadline = Instant::now() + timeout;
    let mut last = (Reason::InternalError, "No addresses to dial".into());
    for address in addresses {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(100));
        match time::timeout(remaining, TcpStream::connect(address)).await {
            Ok(Ok(socket)) => {
                socket.set_nodelay(true).map_err(socket_error)?;
                return Ok(socket);
            }
            Ok(Err(err)) => last = socket_error(err),
            Err(_) => {
                last = (
                    Reason::Timeout,
                    format!("TCP connect timed out after {}ms", remaining.as_millis()),
                )
            }
        }
    }
    Err(last)
}

struct Window {
    send: u32,
    receive: u32,
    consumed: u32,
    threshold: u32,
}
impl Window {
    fn new(size: u32) -> Self {
        Self {
            send: size,
            receive: size,
            consumed: 0,
            threshold: size / 4,
        }
    }
    fn grant(&mut self, credit: u32) -> bool {
        if credit > i32::MAX as u32 - self.send {
            return false;
        }
        self.send += credit;
        true
    }
    fn consume(&mut self, n: u32) -> Option<Payload> {
        self.consumed += n;
        if self.consumed < self.threshold {
            return None;
        }
        let credit_bytes = std::mem::take(&mut self.consumed);
        self.receive += credit_bytes;
        Some(Payload::WindowUpdate { credit_bytes })
    }
}

enum Socket {
    Connecting(BoxFuture<'static, Result<TcpStream, Failure>>),
    Open(TcpStream),
}
struct Channel {
    id: u32,
    socket: Socket,
    window: Window,
    upload: VecDeque<u8>,
    download: VecDeque<u8>,
    client_fin: bool,
    write_done: bool,
    remote_fin: bool,
}
enum Event {
    Connected(TcpStream),
    Written(u32),
    Shutdown,
    Download(Vec<u8>),
    Eof,
}

impl Channel {
    fn new(
        id: u32,
        host: String,
        port: u16,
        timeout: Duration,
        listeners: Arc<Manager>,
        policy: SelfListenerPolicy,
    ) -> Self {
        Self {
            id,
            socket: Socket::Connecting(Box::pin(dial(host, port, timeout, listeners, policy))),
            window: Window::new(STREAM_WINDOW),
            upload: VecDeque::new(),
            download: VecDeque::new(),
            client_fin: false,
            write_done: false,
            remote_fin: false,
        }
    }

    // Poll TCP in the session task. Removing a slot cancels its DNS/connect
    // future or drops its socket, so reused IDs cannot receive stale events.
    fn poll(
        &mut self,
        cx: &mut Context<'_>,
        credit: u32,
        buf: &mut [u8],
    ) -> Poll<Result<Event, Failure>> {
        let socket = match &mut self.socket {
            Socket::Connecting(future) => return future.as_mut().poll(cx).map_ok(Event::Connected),
            Socket::Open(socket) => socket,
        };
        if !self.upload.is_empty() {
            if let Poll::Ready(result) =
                Pin::new(&mut *socket).poll_write(cx, self.upload.as_slices().0)
            {
                let n = result.map_err(socket_error)?;
                if n == 0 {
                    return Poll::Ready(Err(socket_error(io::ErrorKind::WriteZero.into())));
                }
                self.upload.drain(..n);
                return Poll::Ready(Ok(Event::Written(n as u32)));
            }
        } else if self.client_fin
            && !self.write_done
            && let Poll::Ready(result) = Pin::new(&mut *socket).poll_shutdown(cx)
        {
            result.map_err(socket_error)?;
            return Poll::Ready(Ok(Event::Shutdown));
        }
        if self.remote_fin {
            return Poll::Pending;
        }
        // Read at most one chunk ahead, including when exactly out of
        // credit, so a FIN at the window boundary is still observed.
        if self.download.is_empty() {
            let mut read = ReadBuf::new(buf);
            std::task::ready!(Pin::new(socket).poll_read(cx, &mut read)).map_err(socket_error)?;
            if read.filled().is_empty() {
                return Poll::Ready(Ok(Event::Eof));
            }
            self.download.extend(read.filled());
        }
        let n = self
            .download
            .len()
            .min(credit.min(self.window.send) as usize);
        if n == 0 {
            return Poll::Pending;
        }
        Poll::Ready(Ok(Event::Download(self.download.drain(..n).collect())))
    }
}

struct Session<'a> {
    out: &'a OutboundSender,
    streams: Vec<Channel>,
    next_stream: usize,
    listeners: Arc<Manager>,
    self_listener: SelfListenerPolicy,
    connection: Window,
    timeouts: Timeouts,
}

async fn send(out: &OutboundSender, stream_id: u32, payload: Payload) -> SessionResult {
    let bytes = network_tunnel::encode(&Frame {
        stream_id,
        flags: 0,
        payload,
    })
    .map_err(|e| (1011, e.to_string()))?;
    if !out.send_binary(bytes).await {
        return Err((1008, "Outbound buffer limit exceeded".into()));
    }
    Ok(())
}

async fn reject(
    out: &OutboundSender,
    id: u32,
    reason: Reason,
    mut message: String,
) -> SessionResult {
    message.truncate(message.floor_char_boundary(1024));
    send(
        out,
        id,
        Payload::Close {
            reason,
            message: Some(message),
        },
    )
    .await
}

impl<'a> Session<'a> {
    fn new(
        out: &'a OutboundSender,
        timeouts: Timeouts,
        listeners: Arc<Manager>,
        self_listener: SelfListenerPolicy,
    ) -> Self {
        Self {
            out,
            streams: Vec::new(),
            next_stream: 0,
            listeners,
            self_listener,
            connection: Window::new(CONNECTION_WINDOW),
            timeouts,
        }
    }
    async fn run<E>(
        &mut self,
        reader: &mut (impl Stream<Item = Result<Message, E>> + Unpin),
    ) -> SessionResult {
        let mut last = Instant::now();
        let mut timer = time::interval(self.timeouts.check);
        let mut buffer = vec![0; MAX_DATA];
        loop {
            tokio::select! {
                _ = timer.tick() => {
                    if last.elapsed() >= self.timeouts.idle {
                        return Err((1001, "Tunnel liveness timeout".into()));
                    }
                }
                incoming = reader.next() => {
                    match incoming {
                        Some(Ok(Message::Binary(bytes))) => {
                            let frame = network_tunnel::decode(&bytes)
                                .map_err(|e| (1002, e.to_string()))?;
                            last = Instant::now();
                            self.inbound(frame).await?;
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Ok(()),
                        _ => return Err((1002, "Expected binary tunnel frame".into())),
                    }
                }
                (index, event) = poll_fn(|cx| self.poll_tcp(cx, &mut buffer)) => {
                    self.tcp_event(index, event).await?;
                }
            }
        }
    }

    fn poll_tcp(
        &mut self,
        cx: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<(usize, Result<Event, Failure>)> {
        let len = self.streams.len();
        for offset in 0..len {
            let index = (self.next_stream + offset) % len;
            if let Poll::Ready(event) = self.streams[index].poll(cx, self.connection.send, buffer) {
                // Delay wrapping so a newly appended Open gets a turn too.
                self.next_stream = index + 1;
                return Poll::Ready((index, event));
            }
        }
        Poll::Pending
    }

    async fn consumed(&mut self, n: u32) -> SessionResult {
        if let Some(update) = self.connection.consume(n) {
            send(self.out, 0, update).await?;
        }
        Ok(())
    }
    async fn remove(&mut self, index: usize) -> SessionResult {
        let stream = self.streams.remove(index);
        if index < self.next_stream {
            self.next_stream -= 1;
        }
        // Unwritten bytes no longer occupy connection receive credit.
        self.consumed(stream.upload.len() as u32).await
    }
    async fn fail(&mut self, index: usize, reason: Reason, message: String) -> SessionResult {
        let id = self.streams[index].id;
        self.remove(index).await?;
        reject(self.out, id, reason, message).await
    }
    async fn tcp_event(&mut self, index: usize, result: Result<Event, Failure>) -> SessionResult {
        let stream = &mut self.streams[index];
        let id = stream.id;
        match result {
            Err((reason, message)) => return self.fail(index, reason, message).await,
            Ok(Event::Connected(socket)) => {
                stream.socket = Socket::Open(socket);
                send(
                    self.out,
                    id,
                    Payload::Opened {
                        initial_window_bytes: STREAM_WINDOW,
                    },
                )
                .await?;
            }
            Ok(Event::Written(n)) => {
                if let Some(update) = stream.window.consume(n) {
                    send(self.out, id, update).await?;
                }
                self.consumed(n).await?;
            }
            Ok(Event::Download(bytes)) => {
                let n = bytes.len() as u32;
                self.connection.send -= n;
                stream.window.send -= n;
                send(self.out, id, Payload::Data(bytes)).await?;
            }
            Ok(Event::Shutdown) => {
                stream.write_done = true;
                if stream.remote_fin {
                    self.remove(index).await?;
                }
            }
            Ok(Event::Eof) => {
                stream.remote_fin = true;
                send(self.out, id, Payload::HalfClose).await?;
                if stream.write_done {
                    self.remove(index).await?;
                }
            }
        }
        Ok(())
    }
    async fn inbound(&mut self, frame: Frame) -> SessionResult {
        use Payload::*;
        let id = frame.stream_id;
        let index = self.streams.iter().position(|s| s.id == id);
        let open = index.filter(|&i| matches!(self.streams[i].socket, Socket::Open(_)));
        match frame.payload {
            Ping(bytes) => return send(self.out, 0, Pong(bytes)).await,
            Pong(_) => {}
            Opened { .. } => return Err((1002, "Unexpected Opened frame from client".into())),
            Open { host, port } => {
                if index.is_some() {
                    return reject(
                        self.out,
                        id,
                        Reason::ProtocolError,
                        format!("Duplicate streamId {id}"),
                    )
                    .await;
                }
                if self.streams.len() >= MAX_STREAMS {
                    return reject(
                        self.out,
                        id,
                        Reason::StreamLimitExceeded,
                        format!("Max concurrent streams ({MAX_STREAMS}) exceeded"),
                    )
                    .await;
                }
                self.streams.push(Channel::new(
                    id,
                    host,
                    port,
                    self.timeouts.connect,
                    self.listeners.clone(),
                    self.self_listener.clone(),
                ));
            }
            Close { .. } => {
                if let Some(i) = index {
                    self.remove(i).await?;
                }
            }
            HalfClose => {
                if let Some(i) = open {
                    self.streams[i].client_fin = true;
                }
            }
            WindowUpdate { credit_bytes } => {
                if id == 0 {
                    if !self.connection.grant(credit_bytes) {
                        return Err((1008, "Connection send window overflow".into()));
                    }
                } else if let Some(i) = open
                    && !self.streams[i].window.grant(credit_bytes)
                {
                    return self
                        .fail(
                            i,
                            Reason::FlowControlError,
                            format!("Stream {id} send window overflow"),
                        )
                        .await;
                }
            }
            Data(bytes) => {
                let Some(i) = open else {
                    return reject(
                        self.out,
                        id,
                        Reason::ProtocolError,
                        format!("Data for unknown or unopened stream {id}"),
                    )
                    .await;
                };
                let stream = &mut self.streams[i];
                if stream.client_fin {
                    return self
                        .fail(
                            i,
                            Reason::ProtocolError,
                            format!("Data received after HalfClose on stream {id}"),
                        )
                        .await;
                }
                let n = bytes.len() as u32;
                if n > self.connection.receive {
                    return Err((1008, "Connection receive window exceeded".into()));
                }
                if n > stream.window.receive {
                    return self
                        .fail(
                            i,
                            Reason::FlowControlError,
                            format!("Stream {id} receive window exceeded"),
                        )
                        .await;
                }
                self.connection.receive -= n;
                stream.window.receive -= n;
                stream.upload.extend(bytes);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::{OutboundFrame, outbound_channel};

    const ALL_PERMISSIONS: &[DaemonPermission] = &[
        DaemonPermission::DaemonRead,
        DaemonPermission::DaemonManage,
        DaemonPermission::TunnelManage,
        DaemonPermission::AccessManage,
        DaemonPermission::WorkspaceRead,
        DaemonPermission::WorkspaceWrite,
        DaemonPermission::WorkspaceManage,
        DaemonPermission::AutomationManage,
        DaemonPermission::HubExecute,
    ];

    fn password_hash() -> String {
        paseo_core::auth::bcrypt_hash("secret", 4).unwrap()
    }

    fn password_store(configured: bool) -> Arc<PasswordStore> {
        let home = tempfile::tempdir().unwrap();
        let store = PasswordStore::load(home.path(), None).unwrap();
        if configured {
            store.install(Some(password_hash()), None);
        }
        Arc::new(store)
    }

    fn policy(
        permissions: &[DaemonPermission],
        ceiling: Option<&[DaemonPermission]>,
        password: Arc<PasswordStore>,
    ) -> SelfListenerPolicy {
        let access = TunnelAccess {
            ceiling,
            unprotected_permissions: ALL_PERMISSIONS,
            password,
            relay: false,
        };
        SelfListenerPolicy {
            restricted: restricts_self_listener(permissions, &access),
            password: Arc::clone(&access.password),
        }
    }

    fn unblocked() -> SelfListenerPolicy {
        SelfListenerPolicy {
            restricted: false,
            password: password_store(false),
        }
    }

    #[test]
    fn self_listener_policy_requires_unprotected_password_and_narrow_permissions() {
        let write = &[DaemonPermission::WorkspaceWrite];
        assert!(policy(write, Some(ALL_PERMISSIONS), password_store(false)).blocks_dial());
        assert!(!policy(write, Some(ALL_PERMISSIONS), password_store(true)).blocks_dial());
        assert!(
            !policy(
                ALL_PERMISSIONS,
                Some(ALL_PERMISSIONS),
                password_store(false)
            )
            .blocks_dial()
        );
        assert!(!policy(ALL_PERMISSIONS, None, password_store(false)).blocks_dial());
        assert!(policy(ALL_PERMISSIONS, Some(write), password_store(false)).blocks_dial());
        assert!(!policy(ALL_PERMISSIONS, Some(write), password_store(true)).blocks_dial());
    }

    #[tokio::test]
    async fn self_listener_policy_reads_password_state_per_dial() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let listeners = Arc::new(Manager::new(Some(addr)));
        let write = &[DaemonPermission::WorkspaceWrite];
        let accept = |listener: tokio::net::TcpListener| async move {
            let (stream, _) = listener.accept().await.unwrap();
            (listener, stream)
        };

        // Started while a password was set: restricted access may dial.
        let password = password_store(true);
        let active = policy(write, Some(ALL_PERMISSIONS), Arc::clone(&password));
        assert!(!active.blocks_dial());
        let accepting = tokio::spawn(accept(listener));
        let socket = dial(
            addr.ip().to_string(),
            addr.port(),
            DEFAULTS.connect,
            listeners.clone(),
            active.clone(),
        )
        .await
        .unwrap();
        drop(socket);
        let (listener, _stream) = accepting.await.unwrap();

        // Clearing the password after the tunnel started blocks the next dial.
        password.install(None, None);
        assert!(active.blocks_dial());
        let failure = dial(
            addr.ip().to_string(),
            addr.port(),
            DEFAULTS.connect,
            listeners.clone(),
            active,
        )
        .await
        .unwrap_err();
        assert_eq!(
            failure,
            (
                Reason::PolicyDenied,
                "Daemon listener is blocked by tunnel policy".into()
            )
        );

        // Reverse: started without a password, then a password is configured.
        let password = password_store(false);
        let reversed = policy(write, Some(ALL_PERMISSIONS), Arc::clone(&password));
        assert!(reversed.blocks_dial());
        password.install(Some(password_hash()), None);
        assert!(!reversed.blocks_dial());
        let accepting = tokio::spawn(accept(listener));
        let socket = dial(
            addr.ip().to_string(),
            addr.port(),
            DEFAULTS.connect,
            listeners,
            reversed,
        )
        .await
        .unwrap();
        drop(socket);
        accepting.await.unwrap();
    }

    #[tokio::test]
    async fn idle_timeout() {
        let (_cancel, rx) = watch::channel(false);
        let (out, _messages) = outbound_channel(4, rx);
        let mut session = Session::new(
            &out,
            Timeouts {
                idle: Duration::from_millis(15),
                check: Duration::from_millis(5),
                ..DEFAULTS
            },
            Default::default(),
            unblocked(),
        );
        let mut input = futures_util::stream::pending::<Result<Message, ()>>();
        assert_eq!(
            session.run(&mut input).await,
            Err((1001, "Tunnel liveness timeout".into()))
        );
    }

    #[tokio::test]
    async fn busy_stream_yields_to_open() {
        let (_cancel, rx) = watch::channel(false);
        let (out, _messages) = outbound_channel(4, rx);
        let mut session = Session::new(&out, DEFAULTS, Default::default(), unblocked());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let channel = |id| {
            Channel::new(
                id,
                addr.ip().to_string(),
                addr.port(),
                DEFAULTS.connect,
                Default::default(),
                unblocked(),
            )
        };
        let mut busy = channel(1);
        busy.socket = Socket::Open(TcpStream::connect(addr).await.unwrap());
        busy.download.extend(b"abc");
        busy.window.send = 1;
        session.streams.push(busy);
        let mut buffer = [0; 16];
        assert_eq!(poll_fn(|cx| session.poll_tcp(cx, &mut buffer)).await.0, 0);
        let mut opening = channel(2);
        let connected = TcpStream::connect(addr).await.unwrap();
        opening.socket = Socket::Connecting(Box::pin(async move { Ok(connected) }));
        session.streams.push(opening);
        assert_eq!(poll_fn(|cx| session.poll_tcp(cx, &mut buffer)).await.0, 1);
        assert_eq!(poll_fn(|cx| session.poll_tcp(cx, &mut buffer)).await.0, 0);
    }

    #[tokio::test]
    async fn dial_loopback_listener_is_allowed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let socket = dial(
            addr.ip().to_string(),
            addr.port(),
            DEFAULTS.connect,
            Default::default(),
            unblocked(),
        )
        .await
        .unwrap();
        drop(socket);
        accept.await.unwrap();
    }

    #[tokio::test]
    async fn dial_blocked_self_listener_is_denied() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let listeners = Arc::new(Manager::new(Some(addr)));
        let blocked = policy(
            &[DaemonPermission::WorkspaceWrite],
            Some(ALL_PERMISSIONS),
            password_store(false),
        );
        let failure = dial(
            addr.ip().to_string(),
            addr.port(),
            DEFAULTS.connect,
            listeners,
            blocked,
        )
        .await
        .unwrap_err();
        assert_eq!(failure.0, Reason::PolicyDenied);
        assert_eq!(failure.1, "Daemon listener is blocked by tunnel policy");
    }

    #[tokio::test]
    async fn reserve_before_dns() {
        let (_cancel, rx) = watch::channel(false);
        let (out, mut messages) = outbound_channel(4, rx);
        let mut session = Session::new(&out, DEFAULTS, Default::default(), unblocked());
        let open = |stream_id| Frame {
            stream_id,
            flags: 0,
            payload: Payload::Open {
                host: "localhost".into(),
                port: 80,
            },
        };
        for id in 1..=MAX_STREAMS as u32 {
            session.inbound(open(id)).await.unwrap();
        }
        for (id, expected) in [
            (1, Reason::ProtocolError),
            (257, Reason::StreamLimitExceeded),
        ] {
            session.inbound(open(id)).await.unwrap();
            let OutboundFrame::Binary(bytes) = messages.try_recv().unwrap() else {
                panic!()
            };
            let frame = network_tunnel::decode(&bytes).unwrap();
            assert_eq!(frame.stream_id, id);
            assert!(matches!(frame.payload,Payload::Close{reason,..} if reason==expected));
        }
        assert_eq!(session.streams.len(), MAX_STREAMS);
    }

    #[tokio::test]
    async fn both_windows_gate_data_before_fin() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        peer.write_all(b"abcdef").await.unwrap();
        peer.shutdown().await.unwrap();
        let mut stream = Channel::new(
            1,
            "localhost".into(),
            80,
            DEFAULTS.connect,
            Default::default(),
            unblocked(),
        );
        stream.socket = Socket::Open(client);
        stream.window.send = 3;
        let mut buffer = [0; 16];
        let mut received = Vec::new();
        let mut credit = 2;
        loop {
            match poll_fn(|cx| stream.poll(cx, credit, &mut buffer))
                .await
                .unwrap()
            {
                Event::Download(bytes) => {
                    credit -= bytes.len() as u32;
                    stream.window.send -= bytes.len() as u32;
                    received.extend(bytes);
                    if credit == 0 {
                        assert_eq!(received, b"ab");
                        credit = 10;
                    }
                    if stream.window.send == 0 {
                        assert_eq!(received, b"abc");
                        assert!(stream.window.grant(10));
                    }
                }
                Event::Eof => break,
                _ => panic!(),
            }
        }
        assert_eq!(received, b"abcdef");
    }
}
