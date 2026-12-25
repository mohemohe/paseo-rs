use super::*;
use crate::router::{iso8601_utc_from_unix_ms, iso8601_utc_now, unix_time_ms};
use futures_util::{SinkExt, StreamExt};
use paseo_protocol::binary_frames::MAX_WEBSOCKET_MESSAGE_BYTES;
use paseo_relay::Io as Stream;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::Mutex as StdMutex,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, ReadBuf},
    process::{Child, ChildStdout, Command},
    sync::{mpsc, oneshot, watch},
    task::{JoinError, JoinHandle},
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

// Upstream DaemonClient liveness heartbeat: ping every 10 s, a probe window of 15 s,
// and reconnect after two consecutive silent windows.
const LIVENESS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const LIVENESS_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);
const LIVENESS_FAILURE_RECONNECT_THRESHOLD: u32 = 2;
// Test-only per-daemon override of the heartbeat timings, read from this file in the
// daemon's Paseo home. Absent in normal operation.
const LIVENESS_TEST_OVERRIDE_FILE: &str = "hosts-liveness-test.json";

#[derive(Clone, Copy)]
pub(super) struct LivenessTiming {
    pub(super) interval: Duration,
    pub(super) timeout: Duration,
}

impl Default for LivenessTiming {
    fn default() -> Self {
        Self {
            interval: LIVENESS_HEARTBEAT_INTERVAL,
            timeout: LIVENESS_HEARTBEAT_TIMEOUT,
        }
    }
}

pub(super) fn liveness_timing(home: &std::path::Path) -> LivenessTiming {
    let Ok(data) = std::fs::read(home.join(LIVENESS_TEST_OVERRIDE_FILE)) else {
        return LivenessTiming::default();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&data) else {
        return LivenessTiming::default();
    };
    let millis = |key: &str, default: Duration| {
        value[key]
            .as_u64()
            .filter(|ms| *ms > 0)
            .map_or(default, Duration::from_millis)
    };
    let default = LivenessTiming::default();
    LivenessTiming {
        interval: millis("intervalMs", default.interval),
        timeout: millis("timeoutMs", default.timeout),
    }
}

fn is_pong(frame: &Message) -> bool {
    matches!(frame, Message::Text(text) if serde_json::from_str::<Value>(text).is_ok_and(|value| value["type"] == "pong"))
}

type Socket = paseo_relay::Socket<paseo_relay::WebSocket>;
type Handler = mpsc::Sender<Result<Message, Error>>;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SshCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

pub(super) fn ssh_command(target: &target::SshTarget, program: &Path) -> SshCommand {
    let mut args = [
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ExitOnForwardFailure=yes",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    if let Some(port) = target.ssh_port {
        args.extend(["-p".into(), port.to_string()]);
    }
    args.extend([
        "-W".into(),
        format!("127.0.0.1:{}", target.daemon_port),
        match &target.user {
            Some(user) => format!("{user}@{}", target.host),
            None => target.host.clone(),
        },
    ]);
    SshCommand {
        program: program.to_path_buf(),
        args,
    }
}

// Abort a spawned task when its owner is dropped, including when the parent future
// is cancelled mid-connect.
struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(handle)
    }

    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Future for AbortOnDrop {
    type Output = Result<(), JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

const SSH_STDERR_LIMIT: usize = 8192;

// Tie kill_on_drop to the WebSocket lifetime, including cancellation during upgrade.
struct SshOutput {
    stdout: ChildStdout,
    _process: Arc<SshProcess>,
}

impl AsyncRead for SshOutput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

// Owns the ssh child and its stderr reader for the whole connection. Dropping it
// kills and reaps the child and aborts the stderr task, including when the dial
// future is cancelled by its timeout.
struct SshProcess {
    child: StdMutex<Option<Child>>,
    stderr_task: StdMutex<Option<JoinHandle<()>>>,
    detail: Arc<StdMutex<String>>,
    auth_failed: watch::Sender<bool>,
}

impl SshProcess {
    async fn failure_detail(&self) -> String {
        // Keep the handle in an abort-on-drop guard: if the dial is cancelled while
        // waiting, the stderr task is aborted instead of being left detached.
        let task = self
            .stderr_task
            .lock()
            .unwrap()
            .take()
            .map(AbortOnDrop::new);
        if let Some(mut task) = task {
            // The ssh process normally exits before the handshake fails. Bound the wait so a
            // hanging child cannot hold the dial open.
            if timeout(Duration::from_millis(500), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        self.detail.lock().unwrap().clone()
    }

    fn auth_failed(&self) -> bool {
        *self.auth_failed.borrow()
    }

    async fn shutdown(&self) {
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        let task = self.stderr_task.lock().unwrap().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for SshProcess {
    fn drop(&mut self) {
        let child = self
            .child
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let task = self
            .stderr_task
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(task) = task {
            task.abort();
        }
        if let Some(mut child) = child {
            let _ = child.start_kill();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
    }
}

fn spawn_ssh(
    target: &target::SshTarget,
    program: &Path,
) -> Result<(Box<dyn Stream>, Arc<SshProcess>), Error> {
    let command = ssh_command(target, program);
    let mut cmd = Command::new(command.program);
    paseo_core::bounded_command::configure_background_command(cmd.as_std_mut());
    let mut child = cmd
        .args(command.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| offline())?;
    let stdin = child.stdin.take().expect("piped ssh stdin");
    let stdout = child.stdout.take().expect("piped ssh stdout");
    let mut stderr = child.stderr.take().expect("piped ssh stderr");
    let detail = Arc::new(StdMutex::new(String::new()));
    let stderr_detail = Arc::clone(&detail);
    let (auth_failed, _) = watch::channel(false);
    let stderr_auth = auth_failed.clone();
    // Drain stderr so a chatty ssh process cannot block on a full pipe, keeping the
    // same bounded tail upstream uses to classify authentication and host-key failures.
    let stderr_task = tokio::spawn(async move {
        let mut bytes = VecDeque::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stderr.read(&mut buf).await {
            bytes.extend(&buf[..n]);
            bytes.drain(..bytes.len().saturating_sub(4 * SSH_STDERR_LIMIT));
            let text = String::from_utf8_lossy(bytes.make_contiguous());
            let start = text
                .char_indices()
                .rev()
                .nth(SSH_STDERR_LIMIT - 1)
                .map_or(0, |(i, _)| i);
            let tail = text[start..].to_owned();
            // Upstream classifies stderr as it arrives, without waiting for EOF.
            let authentication_failed = is_auth_failure(&tail);
            *stderr_detail.lock().unwrap() = tail;
            if authentication_failed {
                stderr_auth.send_replace(true);
            }
        }
    });
    let process = Arc::new(SshProcess {
        child: StdMutex::new(Some(child)),
        stderr_task: StdMutex::new(Some(stderr_task)),
        detail,
        auth_failed,
    });
    let stream: Box<dyn Stream> = Box::new(tokio::io::join(
        SshOutput {
            stdout,
            _process: Arc::clone(&process),
        },
        stdin,
    ));
    Ok((stream, process))
}

fn is_auth_failure(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    [
        "permission denied",
        "authentication failed",
        "host key verification failed",
        "remote host identification has changed",
    ]
    .iter()
    .any(|pattern| detail.contains(pattern))
}

fn ssh_auth_failure() -> Error {
    error(
        "authentication_failed",
        "SSH authentication or host verification failed. Check the SSH configuration on this daemon.",
    )
}

fn ssh_failure(detail: &str, fallback: Error) -> Error {
    if is_auth_failure(detail) {
        ssh_auth_failure()
    } else {
        fallback
    }
}

async fn dial_failure(process: Option<&Arc<SshProcess>>, fallback: Error) -> Error {
    let Some(process) = process else {
        return fallback;
    };
    let detail = process.failure_detail().await;
    // A match detected earlier must survive later stderr output pushing it out of the tail.
    let failure = if process.auth_failed() {
        ssh_auth_failure()
    } else {
        ssh_failure(&detail, fallback)
    };
    process.shutdown().await;
    failure
}

#[cfg(not(windows))]
pub(super) fn pipe_unsupported() -> Error {
    error(
        "invalid_connection",
        "Windows named pipe targets are not supported on this platform.",
    )
}

// Upstream replaces only the leading `~` before `/` with the home directory, so
// `~//x.sock` stays under home instead of resolving to an absolute `/x.sock`.
fn expand_home_in(path: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home
        && let Some(rest) = path.strip_prefix('~')
        && rest.starts_with('/')
    {
        let mut expanded = home.as_os_str().to_os_string();
        expanded.push(rest);
        return PathBuf::from(expanded);
    }
    PathBuf::from(path)
}

fn expand_home(path: &str) -> PathBuf {
    let home = std::env::home_dir();
    expand_home_in(path, home.as_deref())
}

#[cfg(unix)]
async fn connect_unix(path: &str) -> Result<Box<dyn Stream>, Error> {
    let socket = tokio::net::UnixStream::connect(expand_home(path))
        .await
        .map_err(|_| offline())?;
    Ok(Box::new(socket))
}

#[cfg(not(unix))]
async fn connect_unix(_path: &str) -> Result<Box<dyn Stream>, Error> {
    Err(error(
        "invalid_connection",
        "Unix socket targets are not supported on this platform.",
    ))
}

fn authentication_failed() -> Error {
    error(
        "authentication_failed",
        "Host rejected the credentials. Replace the connection credentials.",
    )
}

fn offline() -> Error {
    error(
        "host_offline",
        "Cannot reach host. Check the connection; retrying automatically.",
    )
}

pub(crate) struct LiveLink {
    pub(super) version: Option<String>,
    pub(super) permissions: Option<Vec<DaemonPermission>>,
    tx: mpsc::Sender<Message>,
    pending: StdMutex<HashMap<String, oneshot::Sender<Value>>>,
    handlers: StdMutex<HashMap<String, Handler>>,
    down: watch::Sender<Option<Error>>,
}

impl LiveLink {
    fn new(info: ServerInfoStatusPayload, tx: mpsc::Sender<Message>) -> Self {
        Self {
            version: info.version,
            permissions: info.permissions,
            tx,
            pending: Default::default(),
            handlers: Default::default(),
            down: watch::channel(None).0,
        }
    }
    pub(super) fn close(&self, reason: Error) {
        self.down.send_replace(Some(reason));
        self.pending.lock().unwrap().clear();
        self.handlers.lock().unwrap().clear();
    }
    fn receive(&self, frame: Message) {
        let (id, event) = if let Message::Text(text) = &frame {
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                return;
            };
            if value["type"] != "session" {
                return;
            }
            if let Some(response) = correlated_response_identity(&value)
                && let Some(waiter) = self.pending.lock().unwrap().remove(&response.request_id)
            {
                let _ = waiter.send(value["message"].clone());
                return;
            }
            let message = &value["message"];
            let payload = &message["payload"];
            let Some(id) = payload["subscriptionId"].as_str() else {
                return;
            };
            let event = match message["type"].as_str() {
                Some("hosts.route.frame") if payload["binary"] == false => {
                    let Some(data) = payload["data"].as_str() else {
                        return;
                    };
                    Ok(Message::text(data.to_owned()))
                }
                Some("hosts.route.closed") => Err(error(
                    payload["code"].as_str().unwrap_or("host_offline"),
                    payload["message"]
                        .as_str()
                        .unwrap_or("Host transport closed"),
                )),
                _ => return,
            };
            (id.to_owned(), event)
        } else if let Message::Binary(bytes) = frame {
            let Some((id, data)) = decode_host_route_frame(&bytes) else {
                return;
            };
            (id, Ok(Message::binary(data.to_vec())))
        } else {
            return;
        };
        // Never block unrelated routes behind one slow receiver.
        let mut handlers = self.handlers.lock().unwrap();
        if let Some(handler) = handlers.get(&id)
            && handler.try_send(event).is_err()
        {
            handlers.remove(&id);
        }
    }

    pub(crate) fn subscribe_down(&self) -> watch::Receiver<Option<Error>> {
        self.down.subscribe()
    }
    pub(super) fn register(&self, id: &str) -> mpsc::Receiver<Result<Message, Error>> {
        let (tx, rx) = mpsc::channel(256);
        self.handlers.lock().unwrap().insert(id.to_owned(), tx);
        rx
    }
    pub(super) fn unregister(&self, id: &str) {
        self.handlers.lock().unwrap().remove(id);
    }
    pub(crate) async fn send_text(&self, text: String) -> Result<(), Error> {
        self.tx
            .send(Message::text(text))
            .await
            .map_err(|_| offline())
    }
    pub(crate) async fn send_binary(&self, bytes: Vec<u8>) -> Result<(), Error> {
        self.tx
            .send(Message::binary(bytes))
            .await
            .map_err(|_| offline())
    }
    /// Accepts and returns the inner session message, including rpc_error.
    pub(super) async fn request(
        &self,
        mut message: Value,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Value, Error> {
        let id = Uuid::new_v4().to_string();
        message["requestId"] = json!(id);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let request = async {
            self.send_text(json!({"type":"session","message":message}).to_string())
                .await?;
            rx.await.map_err(|_| offline())
        };
        let result = tokio::select! {
            result = request => result,
            _ = cancelled => Err(error("host_offline", "Origin session closed or its authority changed")),
            _ = sleep(super::session::CHANNEL_TIMEOUT) => Err(error("host_offline","Host handshake timed out")),
        };
        self.pending.lock().unwrap().remove(&id);
        result
    }
}

impl ConnectedHostsService {
    fn hello(&self, id: &str, password: Option<String>) -> Value {
        let (platform, os) = match std::env::consts::OS {
            "macos" => ("macos", "macOS"),
            "windows" => ("windows", "Windows"),
            "linux" => ("linux", "Linux"),
            _ => ("unknown", ""),
        };
        let mut hello = json!({
            "type":"hello","clientId":format!("host-link-{}-{id}",self.identity.server_id),
            "clientType":"cli","protocolVersion":WS_PROTOCOL_VERSION,"hostLink":true,
            "clientInfo":{"name":self.identity.label,"appKind":"daemon","platform":platform},
            "capabilities":{
                "owned_subscriptions":true,"explicit_event_subscriptions":true,
                "hello_rejection":true,"evolvable_hello_rejection":true,
                "plugin_binary_payloads":true,"agent_active_turn_behaviors":true,
                "projected_subagent_timeline":true,"workspace_setup_blocked":true,
                "workspace_setup_observation":true,"all_providers":true,"reasoning_merge_enum":true,
                "selective_agent_timeline":true,"custom_mode_icons":true,"terminal_reflowable_snapshot":true,
                "provider_subagents":true,"project_updates":true,"compact_provider_snapshots":true,
                "provider_snapshot_references":true,"timeline_replacement_invalidation":true,
                "timeline_notifications":true,"plugin_timeline_items":true,"timeline_provider_switches":true,
                "background_agents":true
            }
        });
        if !os.is_empty() {
            hello["clientInfo"]["osName"] = json!(os);
        }
        if let Some(version) = &self.version {
            hello["appVersion"] = json!(version);
        }
        if let Some(password) = password {
            hello["auth"] = json!({"kind":"password","password":password});
        }
        hello
    }

    async fn dial(
        &self,
        id: &str,
        connection: &str,
        ssh_slot: &StdMutex<Option<Arc<SshProcess>>>,
    ) -> Result<(Socket, ServerInfoStatusPayload, Option<Arc<SshProcess>>), Error> {
        let target = target::parse(connection)?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_WEBSOCKET_MESSAGE_BYTES));
        if let Some(offer) = &target.relay {
            let socket = paseo_relay::dial(&target.url, self.tls_config.clone(), config)
                .await
                .map_err(|_| offline())?;
            let socket = Socket::connect(socket, &offer.daemon_public_key_b64)
                .await
                .map_err(|failure| match failure.security {
                    true => error("authentication_failed", failure.to_string()),
                    false => offline(),
                })?;
            let (socket, info) = self.greet(id, socket, target.password, None).await?;
            return Ok((socket, info, None));
        }
        let mut request = target
            .dial_url()
            .into_client_request()
            .map_err(|_| offline())?;
        if let Some(headers) = paseo_core::auth::bearer_headers(target.password.as_deref()) {
            for (name, value) in headers {
                let mut header =
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&value)
                        .map_err(|_| offline())?;
                header.set_sensitive(true);
                request.headers_mut().insert(name, header);
            }
        }
        let (stream, ssh_process): (Box<dyn Stream>, Option<Arc<SshProcess>>) =
            if let Some(ssh) = &target.ssh {
                let (stream, process) = spawn_ssh(ssh, &self.ssh_program)?;
                *ssh_slot.lock().unwrap() = Some(Arc::clone(&process));
                (stream, Some(process))
            } else if let Some(path) = &target.socket_path {
                let stream = if target.pipe {
                    let pipe = paseo_relay::connect_pipe(path).await;
                    pipe.map_err(|_| offline())?
                } else {
                    connect_unix(path).await?
                };
                (stream, None)
            } else {
                let host = request.uri().host().ok_or_else(offline)?;
                let port = request
                    .uri()
                    .port_u16()
                    .unwrap_or(if target.tls { 443 } else { 80 });
                let tcp = paseo_relay::reach(host, port, target.tls)
                    .await
                    .map_err(|_| offline())?;
                let stream: Box<dyn Stream> = if target.tls {
                    let tls_error = |e: std::io::Error| {
                        error(
                            "host_offline",
                            format!("TLS connection to {host}:{port} failed: {e}"),
                        )
                    };
                    let name = paseo_core::tls::server_name(host).map_err(tls_error)?;
                    let cfg = match &self.tls_config {
                        Some(cfg) => Arc::clone(cfg),
                        None => paseo_core::tls::client_config().map_err(tls_error)?,
                    };
                    Box::new(
                        tokio_rustls::TlsConnector::from(cfg)
                            .connect(name, tcp)
                            .await
                            .map_err(tls_error)?,
                    )
                } else {
                    tcp
                };
                (stream, None)
            };
        // Upstream classifies SSH stderr only after the connection attempt fails. A
        // live ssh process may print "permission denied" (for example from verbose
        // logging) while still forwarding a healthy connection, so stderr alone must
        // not abort the dial.
        let socket = match client_async_with_config(request, stream, Some(config)).await {
            Ok((socket, _)) => Socket::plain(socket),
            Err(_) => return Err(dial_failure(ssh_process.as_ref(), offline()).await),
        };
        let (socket, info) = self
            .greet(id, socket, target.password, ssh_process.as_ref())
            .await?;
        Ok((socket, info, ssh_process))
    }

    /// Says hello to the daemon and waits for what it says about itself.
    async fn greet(
        &self,
        id: &str,
        mut socket: Socket,
        password: Option<String>,
        ssh_process: Option<&Arc<SshProcess>>,
    ) -> Result<(Socket, ServerInfoStatusPayload), Error> {
        if socket
            .send(Message::text(self.hello(id, password).to_string()))
            .await
            .is_err()
        {
            return Err(dial_failure(ssh_process, offline()).await);
        }
        loop {
            let frame = match socket.next().await {
                Some(Ok(frame)) => frame,
                Some(Err(_)) | None => break,
            };
            let text = match frame {
                Message::Text(text) => text,
                Message::Close(Some(close)) if u16::from(close.code) == 4401 => {
                    return Err(dial_failure(ssh_process, authentication_failed()).await);
                }
                _ => continue,
            };
            let value: Value = match serde_json::from_str(&text) {
                Ok(value) => value,
                Err(_) => return Err(dial_failure(ssh_process, offline()).await),
            };
            if value["type"] == "hello.rejected" {
                return Err(dial_failure(ssh_process, authentication_failed()).await);
            }
            if value["type"] == "session"
                && value["message"]["type"] == "status"
                && value["message"]["payload"]["status"] == "server_info"
            {
                let info = match serde_json::from_value(value["message"]["payload"].clone()) {
                    Ok(info) => info,
                    Err(_) => {
                        return Err(dial_failure(
                            ssh_process,
                            error("host_offline", "No daemon identity received"),
                        )
                        .await);
                    }
                };
                return Ok((socket, info));
            }
        }
        Err(dial_failure(ssh_process, offline()).await)
    }

    async fn accept(
        &self,
        id: &str,
        info: ServerInfoStatusPayload,
        tx: mpsc::Sender<Message>,
    ) -> Result<Arc<LiveLink>, Error> {
        let mut state = self.writable().await?;
        let index = state.index(id)?;
        let server = info.server_id.as_str();
        if let Some(pin) = &state.rows[index].host.server_id.0 {
            if pin != server {
                return Err(error(
                    "server_id_mismatch",
                    "Daemon identity changed. Verify the destination and explicitly replace its identity.",
                ));
            }
        } else {
            let mut rows = state.rows.clone();
            rows[index].host.server_id.0 = Some(server.into());
            self.commit(&mut state, rows).await?;
            self.changed(&state);
        }
        if server == self.identity.server_id {
            return Err(error(
                "self_host",
                "This connection reaches this daemon. Remove it or replace the connection.",
            ));
        }
        if state.rows[..index]
            .iter()
            .any(|row| row.host.server_id.0.as_deref() == Some(server))
        {
            return Err(error(
                "duplicate_host",
                "Another registration already owns this daemon. Remove the duplicate registration.",
            ));
        }
        if !info.features.as_ref().is_some_and(|features| {
            ["connectedHosts", "hostMultiplexing"]
                .iter()
                .all(|key| features.get(*key) == Some(&Value::Bool(true)))
        }) {
            return Err(error(
                "unsupported_capability",
                "Update the destination daemon to use connected hosts; retrying automatically.",
            ));
        }
        let mut rows = state.rows.clone();
        let host = &mut rows[index].host;
        host.status = HostStatus::Online;
        host.last_online_at.0 = Some(iso8601_utc_now());
        host.error.0 = None;
        host.next_retry_at.0 = None;
        self.commit(&mut state, rows).await?;
        let link = Arc::new(LiveLink::new(info, tx));
        state.live.insert(id.into(), link.clone());
        self.changed(&state);
        Ok(link)
    }

    async fn connect(&self, id: &str, connection: &str) -> Result<(), Error> {
        let (socket, info, ssh_process) = {
            let ssh_slot: StdMutex<Option<Arc<SshProcess>>> = StdMutex::new(None);
            match timeout(
                Duration::from_secs(10),
                self.dial(id, connection, &ssh_slot),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => {
                    // A dial deadline can fire after authentication failure was already
                    // printed to stderr, so classify what was read before calling it offline.
                    let process = ssh_slot.lock().unwrap().clone();
                    return Err(dial_failure(process.as_ref(), offline()).await);
                }
            }
        };
        let (tx, rx) = mpsc::channel(256);
        let link = match self.accept(id, info, tx.clone()).await {
            Ok(link) => link,
            Err(error) => {
                if let Some(process) = &ssh_process {
                    process.shutdown().await;
                }
                return Err(error);
            }
        };
        // All outbound frames, including liveness pings, share one ordered queue drained
        // by a dedicated writer task so a blocked write cannot stall the receive and
        // heartbeat loop.
        let (mut sink, mut incoming) = socket.split();
        let mut writer = AbortOnDrop::new(tokio::spawn(async move {
            let mut rx = rx;
            while let Some(message) = rx.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        }));
        let timing = self.liveness;
        let mut next_ping = Instant::now() + timing.interval;
        let mut probe_deadline: Option<Instant> = None;
        let mut received_activity = false;
        let mut failures = 0u32;
        let outcome = async {
            loop {
                let ping_due = probe_deadline.is_none().then_some(next_ping);
                let probe_due = probe_deadline;
                tokio::select! {
                    _ = &mut writer => return Ok(()),
                    incoming=incoming.next()=>match incoming{
                        Some(Ok(Message::Close(Some(close)))) if u16::from(close.code) == 4401 => return Err(authentication_failed()),
                        Some(Ok(Message::Close(_)))|None|Some(Err(_))=>return Ok(()),
                        Some(Ok(message))=>{
                            // Any inbound frame proves the link is alive, matching upstream's
                            // transport activity reset. Only a pong settles an outstanding probe.
                            failures = 0;
                            if probe_deadline.is_some() {
                                received_activity = true;
                            }
                            if is_pong(&message) && probe_deadline.take().is_some() {
                                received_activity = false;
                                next_ping = Instant::now() + timing.interval;
                            }
                            link.receive(message);
                        }
                    },
                    _=sleep_until(ping_due.unwrap_or_else(Instant::now)), if ping_due.is_some()=>{
                        // Never await delivery: the probe window starts when the ping is
                        // queued, even if the writer is blocked on a full socket buffer.
                        let ping = Message::text(json!({"type":"ping"}).to_string());
                        match tx.try_send(ping) {
                            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
                        }
                        probe_deadline = Some(Instant::now() + timing.timeout);
                        received_activity = false;
                    },
                    _=sleep_until(probe_due.unwrap_or_else(Instant::now)), if probe_due.is_some()=>{
                        if !received_activity {
                            failures += 1;
                            if failures >= LIVENESS_FAILURE_RECONNECT_THRESHOLD {
                                return Ok(());
                            }
                        }
                        probe_deadline = None;
                        received_activity = false;
                        next_ping = Instant::now() + timing.interval;
                    },
                }
            }
        }
        .await;
        drop(writer);
        drop(incoming);
        if let Some(process) = ssh_process {
            process.shutdown().await;
        }
        outcome
    }

    pub(super) async fn run(self: Arc<Self>, id: String, connection: String) {
        let mut backoff = 1500;
        loop {
            let failure = match self.connect(&id, &connection).await {
                Ok(()) => {
                    backoff = 1500;
                    offline()
                }
                Err(e) => e,
            };
            let terminal = matches!(
                failure.code.as_str(),
                "server_id_mismatch"
                    | "self_host"
                    | "duplicate_host"
                    | "authentication_failed"
                    | "invalid_connection"
            );
            {
                let mut state = self.state.lock().await;
                let Ok(index) = state.index(&id) else { return };
                if let Some(link) = state.live.remove(&id) {
                    let server = state.rows[index]
                        .host
                        .server_id
                        .0
                        .as_deref()
                        .unwrap_or(id.as_str());
                    link.close(error("host_offline", format!("Host {server} disconnected")));
                }
                let host = &mut state.rows[index].host;
                host.status = if terminal {
                    HostStatus::Error
                } else {
                    HostStatus::Offline
                };
                host.error.0 = Some(failure);
                host.next_retry_at.0 =
                    (!terminal).then(|| iso8601_utc_from_unix_ms(unix_time_ms() + backoff));
                self.changed(&state);
            }
            if terminal {
                return;
            }
            sleep(Duration::from_millis(backoff as u64)).await;
            backoff = (backoff * 2).min(30000);
            let mut state = self.state.lock().await;
            let Ok(index) = state.index(&id) else { return };
            state.rows[index].reset();
            self.changed(&state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_command_builds_non_interactive_stdio_tunnel() {
        let target = target::SshTarget {
            user: Some("deploy".into()),
            host: "build-box".into(),
            ssh_port: Some(2222),
            daemon_port: 7777,
        };
        assert_eq!(
            ssh_command(&target, Path::new("/opt/bin/ssh")),
            SshCommand {
                program: PathBuf::from("/opt/bin/ssh"),
                args: [
                    "-T",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ConnectTimeout=10",
                    "-o",
                    "ClearAllForwardings=yes",
                    "-o",
                    "ExitOnForwardFailure=yes",
                    "-p",
                    "2222",
                    "-W",
                    "127.0.0.1:7777",
                    "deploy@build-box",
                ]
                .into_iter()
                .map(String::from)
                .collect()
            }
        );
        let target = target::SshTarget {
            user: None,
            host: "my_ssh-alias".into(),
            ssh_port: None,
            daemon_port: 6767,
        };
        assert_eq!(
            ssh_command(&target, Path::new("/opt/bin/ssh")).args,
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-W",
                "127.0.0.1:6767",
                "my_ssh-alias",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn expand_home_replaces_only_the_leading_tilde() {
        let home = Path::new("/home/deploy");
        assert_eq!(
            expand_home_in("~//x.sock", Some(home)).to_string_lossy(),
            "/home/deploy//x.sock"
        );
        assert_eq!(
            expand_home_in("~/paseo.sock", Some(home)).to_string_lossy(),
            "/home/deploy/paseo.sock"
        );
        assert_eq!(
            expand_home_in("/tmp/paseo.sock", Some(home)).to_string_lossy(),
            "/tmp/paseo.sock"
        );
        assert_eq!(
            expand_home_in("~other/x.sock", Some(home)).to_string_lossy(),
            "~other/x.sock"
        );
        assert_eq!(
            expand_home_in("~/x.sock", None).to_string_lossy(),
            "~/x.sock"
        );
    }

    #[cfg(unix)]
    fn fake_ssh(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.path().join("fake-ssh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        script
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_auth_failure_is_classified_after_connection_failure() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_ssh(
            &dir,
            "printf 'Permission denied (publickey).\\n' >&2\nexit 1",
        );
        let info =
            serde_json::from_value(json!({"status":"server_info","serverId":"local"})).unwrap();
        let service = ConnectedHostsService::new(dir.path(), &info, None, script);
        let slot = StdMutex::new(None);
        let result = timeout(
            Duration::from_secs(3),
            service.dial("h", "ssh://build-box", &slot),
        )
        .await
        .expect("dial settles after ssh exits");
        let failure = result.err().expect("dial fails");
        assert_eq!(failure.code, "authentication_failed");
        assert_eq!(
            failure.message,
            "SSH authentication or host verification failed. Check the SSH configuration on this daemon."
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_debug_permission_denied_does_not_abort_a_healthy_dial() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            let status = json!({
                "type":"session",
                "message":{"type":"status","payload":{"status":"server_info","serverId":"remote"}}
            });
            socket
                .send(Message::text(status.to_string()))
                .await
                .unwrap();
            while socket.next().await.is_some() {}
        });
        let dir = tempfile::tempdir().unwrap();
        // Verbose ssh can report an unreadable known_hosts entry and still connect.
        let script = fake_ssh(
            &dir,
            &format!(
                "printf 'debug1: /etc/ssh/ssh_known_hosts: Permission denied\\n' >&2\nsleep 0.2\nexec nc 127.0.0.1 {port}"
            ),
        );
        let info =
            serde_json::from_value(json!({"status":"server_info","serverId":"local"})).unwrap();
        let service = ConnectedHostsService::new(dir.path(), &info, None, script);
        let slot = StdMutex::new(None);
        let connection = format!("ssh://build-box?daemonPort={port}");
        let result = timeout(
            Duration::from_secs(5),
            service.dial("h", &connection, &slot),
        )
        .await
        .expect("dial settles");
        match result {
            Ok((_socket, server_info, process)) => {
                assert_eq!(server_info.server_id.as_str(), "remote");
                if let Some(process) = process {
                    process.shutdown().await;
                }
            }
            Err(failure) => panic!("healthy ssh dial was aborted: {}", failure.code),
        }
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retained_ssh_auth_failure_survives_stderr_tail_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_ssh(
            &dir,
            "printf 'Permission denied (publickey).\\n' >&2\nsleep 0.05\nprintf '%09000d' 0 >&2\nexit 1",
        );
        let target = target::SshTarget {
            user: None,
            host: "build-box".into(),
            ssh_port: None,
            daemon_port: 6767,
        };
        let (_stream, process) = spawn_ssh(&target, &script).unwrap();
        let failure = dial_failure(Some(&process), offline()).await;
        assert_eq!(failure.code, "authentication_failed");
        assert_eq!(
            failure.message,
            "SSH authentication or host verification failed. Check the SSH configuration on this daemon."
        );
        let detail = process.detail.lock().unwrap().clone();
        assert!(
            !is_auth_failure(&detail),
            "tail should be evicted: {detail}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_auth_failure_is_classified_from_stderr_after_dial_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_ssh(
            &dir,
            "printf 'Permission denied (publickey).\\n' >&2\nsleep 60",
        );
        let target = target::SshTarget {
            user: None,
            host: "build-box".into(),
            ssh_port: None,
            daemon_port: 6767,
        };
        let (_stream, process) = spawn_ssh(&target, &script).unwrap();
        timeout(Duration::from_secs(1), async {
            while process.detail.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stderr is read");
        // A dial deadline uses the stderr already read to classify the failure.
        let failure = timeout(
            Duration::from_secs(3),
            dial_failure(Some(&process), offline()),
        )
        .await
        .expect("dial_failure settles");
        assert_eq!(failure.code, "authentication_failed");
    }

    #[test]
    fn ssh_stderr_classifies_authentication_failures_like_upstream() {
        for detail in [
            "Permission denied (publickey).",
            "permission denied",
            "Authentication failed for user deploy",
            "Host key verification failed.",
            "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @",
        ] {
            let failure = ssh_failure(detail, offline());
            assert_eq!(failure.code, "authentication_failed", "{detail}");
            assert_eq!(
                failure.message,
                "SSH authentication or host verification failed. Check the SSH configuration on this daemon."
            );
        }
        for detail in [
            "",
            "Connection refused",
            "ssh: connect to host build-box port 22: Connection timed out",
            "Connection closed by remote host",
        ] {
            let failure = ssh_failure(detail, offline());
            assert_eq!(failure.code, "host_offline", "{detail}");
            assert_eq!(failure.message, offline().message);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_process_and_stderr_task_are_reclaimed_on_shutdown() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-ssh");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = target::SshTarget {
            user: None,
            host: "build-box".into(),
            ssh_port: None,
            daemon_port: 6767,
        };
        let (_stream, process) = spawn_ssh(&target, &script).unwrap();
        let pid = process
            .child
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .id()
            .unwrap();
        assert!(paseo_core::process::process_exists(pid));
        process.shutdown().await;
        assert!(!paseo_core::process::process_exists(pid));
        assert!(process.child.lock().unwrap().is_none());
        assert!(process.stderr_task.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn cancelled_failure_detail_aborts_stderr_task() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (started_tx, started_rx) = oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let task_finished = Arc::clone(&finished);
        let task = tokio::spawn(async move {
            struct OnDrop(Arc<AtomicBool>);
            impl Drop for OnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _guard = OnDrop(task_finished);
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        let process = SshProcess {
            child: StdMutex::new(None),
            stderr_task: StdMutex::new(Some(task)),
            detail: Arc::new(StdMutex::new("detail".into())),
            auth_failed: watch::channel(false).0,
        };
        // Poll the future once so it has taken the stderr handle and is waiting on it,
        // then drop it as a cancelled dial would.
        let mut future = Box::pin(process.failure_detail());
        assert!(
            timeout(Duration::from_millis(20), future.as_mut())
                .await
                .is_err()
        );
        drop(future);
        timeout(Duration::from_secs(1), async {
            while !finished.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled failure_detail aborts the stderr task");
        assert!(finished.load(Ordering::SeqCst));
        assert!(process.stderr_task.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn correlation_and_route_delivery() {
        let info =
            serde_json::from_value(json!({"status":"server_info","serverId":"remote"})).unwrap();
        let (tx, mut frames) = mpsc::channel(8);
        let link = LiveLink::new(info, tx);
        let mut down = link.subscribe_down();
        let mut received = link.register("r");
        let event=Message::text(json!({"type":"session","message":{"type":"hosts.route.frame","payload":{"subscriptionId":"r","binary":false,"data":"inner"}}}).to_string());
        let binary = Message::binary(encode_host_route_frame("r", &[0, 255]).unwrap());
        let (response, ()) = tokio::join!(
            link.request(
                json!({"type":"hosts.link.open.request","channelId":"c"}),
                std::future::pending()
            ),
            async {
                let frame = frames.recv().await.unwrap();
                let sent: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                link.receive(event.clone());
                link.receive(binary.clone());
                link.receive(Message::text(json!({"type":"session","message":{"type":"hosts.link.open.response","payload":{"requestId":sent["message"]["requestId"],"routeId":"r"}}}).to_string()));
            }
        );
        assert_eq!(response.unwrap()["payload"]["routeId"], "r");
        assert_eq!(
            received.try_recv().unwrap().unwrap(),
            Message::text("inner")
        );
        assert_eq!(
            received.try_recv().unwrap().unwrap(),
            Message::binary(vec![0, 255])
        );
        link.unregister("r");
        link.receive(event);
        assert!(received.try_recv().is_err());
        link.close(offline());
        assert!(down.has_changed().unwrap());
        assert_eq!(
            down.borrow_and_update().as_ref().unwrap().code,
            "host_offline"
        );
    }
}
