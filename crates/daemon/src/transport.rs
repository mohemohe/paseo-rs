use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use paseo_core::{
    NativePidLockSystem, PidLockError, PidLockHeartbeat, PidLockSystem, PidLockUpdate,
    acquire_pid_lock_with, ensure_private_directory, ensure_private_file, get_pid_lock_info,
    release_pid_lock, start_pid_lock_heartbeat, update_pid_lock, write_new_private_file_atomic,
};
use paseo_protocol::frame_transport::{
    DAEMON_OUTBOUND_FRAME_BYTES, FrameDecoder, FrameEncoder, FrameTransportConfig, LogicalMessage,
    WireFrame, select_frame_codec, supported_frame_codecs,
};
use paseo_protocol::{
    DaemonPermission, NonEmptyString, OptionalNullable, PluginId, RpcErrorPayload,
    ServerInfoStatusLiteral, ServerInfoStatusPayload, SessionInboundMessage,
    SessionOutboundMessage, TrimmedNonEmptyString, WS_PROTOCOL_VERSION, WSInboundMessage,
    WSOutboundMessage, WirePathSegment, decode_file_transfer_frame, encode_ws_outbound,
    read_ws_inbound,
};
use serde_json::Value;
mod hub;
pub(crate) mod listener;
mod relay;
mod rights;
use listener::Listener;
use tokio::io::DuplexStream;
use tokio::sync::{Mutex as AsyncMutex, OnceCell, mpsc, watch};
use tokio_tungstenite::WebSocketStream;

use crate::integrations::{DaemonIntegrations, PushSender};
use crate::router::{
    DeliveryCapabilities, MAX_OUTBOUND_QUEUE_BYTES, MAX_PHYSICAL_SOCKET_BUFFERED_BYTES,
    OutboundConnectionReceiver, OutboundFrame, OutboundSender, SessionContext,
    outbound_connection_channel, physical_socket_has_capacity,
};
use crate::services::access::grant::Grant;
use crate::services::access::{Device, Principal};
use crate::services::clients::Peer;
use crate::services::file_download;
use crate::services::password::{AuthMethod, PasswordStore};
use crate::services::plugin::caller::Caller;
use crate::services::plugin::{Admission, Connecting, Limits, Refusal, Via};
use crate::services::provider_installation::ProviderInstallationService;
use crate::services::upload::ConnectionUploads;
use crate::services::{DaemonServices, ExtraListener};
use paseo_protocol::HelloAuth;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{self, Instant};
use tokio_tungstenite::accept_hdr_async_with_config;
use tokio_tungstenite::tungstenite::error::CapacityError;
use tokio_tungstenite::tungstenite::handshake::server::{
    Request as HandshakeRequest, Response as HandshakeResponse,
};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{Message, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{self, Error as WsError};

const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
/// Upstream `CLIENT_CAPS.ownedSubscriptions` hello capability key.
const OWNED_SUBSCRIPTIONS_CAPABILITY: &str = "owned_subscriptions";
/// Upstream `CLIENT_CAPS.deviceAuth` hello capability key.
const DEVICE_AUTH_CAPABILITY: &str = "device_auth";
/// Upstream server_info feature advertising host-owned subscriptions.
const OWNED_SUBSCRIPTIONS_FEATURE: &str = "ownedSubscriptions";
/// Upstream server_info feature: the daemon answers
/// `agent.timeline.set_subscription.request`.
const SELECTIVE_AGENT_TIMELINE_FEATURE: &str = "selectiveAgentTimeline";
/// Upstream server_info feature: the daemon answers
/// `session.events.set_subscription.request`.
const EXPLICIT_EVENT_SUBSCRIPTIONS_FEATURE: &str = "explicitEventSubscriptions";
/// Upstream server_info feature: the daemon answers `usage.list_reports.request`.
const USAGE_SOURCES_FEATURE: &str = "usageSources";
/// Upstream server_info feature: the daemon accepts
/// `status.usage_report_changed` event subscriptions.
const USAGE_REPORT_UPDATES_FEATURE: &str = "usageReportUpdates";
/// Upstream server_info feature: the daemon answers `project.list.request`
/// and publishes `project.update` events.
const PROJECT_LIST_FEATURE: &str = "projectList";
/// Upstream server_info feature: the daemon answers
/// `workspace.pin.set.request`.
const WORKSPACE_PINNING_FEATURE: &str = "workspacePinning";
const PROVIDERS_SNAPSHOT_FEATURE: &str = "providersSnapshot";
const AGENT_THINKING_UPDATE_FEATURE: &str = "agentThinkingUpdate";
const AGENT_CONFIG_APPLY_FEATURE: &str = "agentConfigApply";
const PROVIDER_OPTION_CONTROLS_FEATURE: &str = "providerOptionControls";
const UPLOADED_IMAGE_ATTACHMENTS_FEATURE: &str = "uploadedImageAttachments";
const SHUTDOWN_SOCKET_CLOSE_GRACE: Duration = Duration::from_secs(1);
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);
const WS_CLOSE_HELLO_TIMEOUT: u16 = 4001;
const WS_CLOSE_INVALID_HELLO: u16 = 4002;
const WS_CLOSE_INCOMPATIBLE_PROTOCOL: u16 = 4003;
const WS_CLOSE_SERVER_SHUTDOWN: u16 = 1001;
const WS_CLOSE_MESSAGE_TOO_LARGE: u16 = 1009;

/// Matches upstream `MAX_WEBSOCKET_MESSAGE_BYTES` (`100 * 1024 * 1024`).
const MAX_WEBSOCKET_MESSAGE_BYTES: usize = 100 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonConfig {
    pub paseo_home: PathBuf,
    pub listen: String,
}

#[derive(Clone, Default)]
pub struct DaemonLaunchOptions {
    /// Optional startup override for change request polling and digest delivery.
    pub change_request_watch_timing: Option<crate::integrations::ChangeRequestWatchTiming>,
    /// Override system trust for outbound connected-host TLS links.
    pub connected_hosts_tls_config: Option<Arc<rustls::ClientConfig>>,
    /// Deployment override from the launcher. Ignored for managed launches.
    pub password_env: Option<String>,
    pub request_policy_env: paseo_core::config::RequestPolicyEnv,
    /// Listen came from --listen or PASEO_LISTEN.
    pub listen_override: bool,
    /// The daemon runs inside the desktop process.
    pub desktop_managed: bool,
    /// The user's agent configuration files, which `enableTerminalAgentHooks` edits. Without
    /// them the setting is only stored, so tests never touch the real ones.
    pub agent_hooks: Option<paseo_core::agent_hooks::AgentHookFiles>,
    /// Lets the OpenCode service of the user run agents, which installs a plugin in the user's
    /// OpenCode configuration. Off for the same reason.
    pub opencode_service: bool,
    /// Lets clients reach the daemon over the relay that the config and these overrides name.
    /// Without them it never connects to one, so tests do not either.
    pub relay: Option<paseo_relay::Overrides>,
}

impl fmt::Debug for DaemonLaunchOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonLaunchOptions")
            .field("listen_override", &self.listen_override)
            .field("desktop_managed", &self.desktop_managed)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum DaemonError {
    AlreadyRunning,
    Bind {
        listen: String,
        source: io::Error,
    },
    PidLockIo {
        source: io::Error,
    },
    PidLockState {
        message: String,
    },
    /// The listen string is malformed under upstream listen syntax
    /// (`packages/server/src/server/listeners.ts` `parseListenString` /
    /// `splitListen`), so upstream would reject it too.
    InvalidListen {
        listen: String,
        reason: String,
    },
    /// The listen string names an unsupported transport, such as a Windows pipe.
    UnsupportedListen {
        listen: String,
        reason: String,
    },
    Internal {
        message: String,
    },
}

impl fmt::Display for DaemonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => formatter.write_str("another Paseo daemon is already running"),
            Self::Bind { listen, source } => {
                write!(
                    formatter,
                    "failed to bind daemon listener `{listen}`: {source}"
                )
            }
            Self::PidLockIo { source } => write!(formatter, "pid lock I/O error: {source}"),
            Self::PidLockState { message } => formatter.write_str(message),
            Self::InvalidListen { listen, reason } => {
                write!(
                    formatter,
                    "invalid daemon listen target `{listen}`: {reason}"
                )
            }
            Self::UnsupportedListen { listen, reason } => {
                write!(
                    formatter,
                    "unsupported daemon listen target `{listen}`: {reason}"
                )
            }
            Self::Internal { message } => formatter.write_str(message),
        }
    }
}

impl Error for DaemonError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Bind { source, .. } => Some(source),
            Self::PidLockIo { source } => Some(source),
            _ => None,
        }
    }
}

struct DaemonTasks {
    scheduler: JoinHandle<()>,
    accept_tasks: JoinSet<()>,
    heartbeat: Option<PidLockHeartbeat>,
}

struct DaemonRuntime {
    request_tasks: Arc<AsyncMutex<JoinSet<()>>>,
    ownership_lost: AtomicBool,
    fatal: watch::Sender<Option<String>>,
    shutdown_tx: watch::Sender<bool>,
    teardown_complete_tx: watch::Sender<bool>,
    teardown_once: OnceCell<()>,
    tasks: AsyncMutex<DaemonTasks>,
    connections: Arc<AsyncMutex<JoinSet<()>>>,
    services: Arc<DaemonServices>,
    paseo_home: PathBuf,
    lock_started_at: String,
}

/// An acknowledged restart request for the daemon owner.
#[derive(Clone, Debug)]
pub struct RestartRequest {
    pub reason: Option<String>,
}

#[derive(Clone)]
pub(crate) struct DaemonSignals {
    endpoint: Option<SocketAddr>,
    request_tasks: Arc<AsyncMutex<JoinSet<()>>>,
    gh_program: Arc<PathBuf>,
    shutdown: watch::Receiver<bool>,
    restart: watch::Sender<Option<RestartRequest>>,
    shutdown_request: watch::Sender<bool>,
    outbound_queue_limit: Arc<AtomicUsize>,
}

pub struct DaemonHandle {
    signals: DaemonSignals,
    server_info: Arc<ServerInfoStatusPayload>,
    local_addr: Option<SocketAddr>,
    restart_listen: String,
    runtime: Arc<DaemonRuntime>,
}

impl fmt::Debug for DaemonHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonHandle")
            .field("listen", &self.listen_address())
            .field("paseo_home", &self.runtime.paseo_home)
            .finish()
    }
}

impl DaemonHandle {
    pub fn browser_tools(&self) -> &crate::BrowserToolsBroker {
        &self.runtime.services.browser
    }

    #[doc(hidden)]
    pub fn set_client_session_retention_for_tests(&self, retention: Duration) {
        self.runtime.services.clients.set_retention(retention);
    }

    /// What an agent of this daemon sends to the internal MCP endpoint.
    #[doc(hidden)]
    pub fn agent_mcp_authorization_for_tests(&self, agent_id: &str) -> String {
        let token = self.runtime.services.password.agent_mcp_token(agent_id);
        format!("Bearer {token}")
    }

    /// Per-daemon outbound queue byte limit override for integration tests.
    #[doc(hidden)]
    pub fn set_outbound_queue_limit_for_tests(&self, bytes: usize) {
        self.signals
            .outbound_queue_limit
            .store(bytes, Ordering::SeqCst);
    }

    /// Per-daemon timing override for integration tests, before sending any peers.
    #[doc(hidden)]
    pub async fn set_peer_window_for_tests(&self, quiet: Duration, maximum: Duration) {
        self.runtime
            .services
            .agent
            .set_peer_window(quiet, maximum)
            .await;
    }

    /// Per-daemon interrupt response timeout override for integration tests.
    #[doc(hidden)]
    pub fn set_interrupt_session_timeout_for_tests(&self, timeout: Duration) {
        self.runtime
            .services
            .agent
            .set_interrupt_session_timeout(timeout);
    }

    /// Test-only gate: pauses persistence of withdrawn turns' cancellation reports until
    /// the test drops or sends on each `proceed` sender it receives.
    #[doc(hidden)]
    pub fn gate_cancel_withdrawn_turns_for_tests(
        &self,
        reached: mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
    ) {
        let hook: crate::services::agent::BeforeCancelWithdrawnTurnsHook = Arc::new(move || {
            let reached = reached.clone();
            Box::pin(async move {
                let (proceed, proceeding) = tokio::sync::oneshot::channel();
                if reached.send(proceed).is_ok() {
                    let _ = proceeding.await;
                }
            })
        });
        self.runtime
            .services
            .agent
            .set_before_cancel_withdrawn_turns_hook(Some(hook));
    }

    /// The main TCP listener. Panics for a Unix listener, where callers should
    /// use [Self::listen_address] instead.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
            .expect("local_addr requires a TCP main listener")
    }

    /// The primary endpoint advertised in paseo.pid.
    pub fn listen_address(&self) -> String {
        self.runtime.services.bound_listen().to_owned()
    }

    /// The main endpoint with its allocated port, plus all configured extras,
    /// including those still waiting to bind.
    pub fn restart_listen(&self) -> String {
        self.runtime
            .services
            .network
            .restart_listen(&self.restart_listen)
    }

    pub fn extra_local_addrs(&self) -> Vec<SocketAddr> {
        self.runtime.services.network.extra_local_addrs()
    }

    /// Attach a private plugin socket, as upstream attachPluginSocket does. Only
    /// the daemon owner can bind an identity. The peer still has to send hello.
    pub async fn attach_plugin_socket(
        &self,
        plugin_id: PluginId,
    ) -> Result<WebSocketStream<DuplexStream>, DaemonError> {
        let (server, client) = tokio::io::duplex(64 * 1024);
        let server =
            WebSocketStream::from_raw_socket(server, Role::Server, Some(websocket_config())).await;
        let mut connections = self.runtime.connections.lock().await;
        if *self.signals.shutdown.borrow() {
            return Err(DaemonError::Internal {
                message: format!("Cannot attach plugin session while shutting down: {plugin_id}"),
            });
        }
        while connections.try_join_next().is_some() {}
        let (writer, reader) = server.split();
        connections.spawn(run_session(
            reader,
            writer,
            self.server_info.clone(),
            self.runtime.services.clone(),
            self.signals.clone(),
            HELLO_TIMEOUT,
            SessionAdmission {
                plugin_id: Some(plugin_id),
                ..Default::default()
            },
        ));
        drop(connections);
        Ok(WebSocketStream::from_raw_socket(client, Role::Client, Some(websocket_config())).await)
    }

    /// Wait until a shutdown acknowledgement has been flushed to a client.
    pub async fn wait_shutdown_request(&self) {
        let mut requests = self.signals.shutdown_request.subscribe();
        requests
            .wait_for(|requested| *requested)
            .await
            .expect("handle keeps shutdown request channel open");
    }

    /// Wait until the daemon stops itself because it cannot go on, and return the reason.
    pub async fn wait_fatal(&self) -> String {
        self.runtime
            .fatal
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .expect("the runtime keeps the fatal channel open")
            .clone()
            .expect("wait_for matched a reason")
    }

    /// Wait for a restart acknowledgement to be flushed to a client. The latest
    /// request remains available until shutdown. Only the owner decides whether
    /// to shut down this daemon and start a replacement.
    pub async fn wait_restart_request(&self) -> RestartRequest {
        let mut requests = self.signals.restart.subscribe();
        requests
            .wait_for(Option::is_some)
            .await
            .expect("the handle keeps the restart channel open")
            .clone()
            .expect("wait_for matched a restart request")
    }

    /// Makes the shutdown that follows leave the terminals to the next daemon of this home,
    /// where the platform can (upstream's desktop does so for an update of itself).
    pub fn keep_terminals(&self) {
        self.runtime
            .services
            .workspace
            .terminals()
            .keep_on_shutdown(true);
    }

    pub async fn shutdown(self) -> Result<(), DaemonError> {
        teardown_daemon(Arc::clone(&self.runtime)).await;
        Ok(())
    }

    #[doc(hidden)]
    pub async fn wait_for_teardown(&self) {
        let mut teardown_complete = self.runtime.teardown_complete_tx.subscribe();
        let _ = teardown_complete.wait_for(|complete| *complete).await;
    }
}

async fn teardown_daemon(runtime: Arc<DaemonRuntime>) {
    let teardown_runtime = Arc::clone(&runtime);
    runtime
        .teardown_once
        .get_or_init(move || perform_daemon_teardown(teardown_runtime))
        .await;
}

async fn perform_daemon_teardown(runtime: Arc<DaemonRuntime>) {
    let _ = runtime.shutdown_tx.send_replace(true);
    runtime.services.agent.close_peer_windows().await;
    runtime.services.change_requests.shutdown().await;
    runtime.services.provider_installation.shutdown().await;

    let (mut accept_tasks, heartbeat) = {
        let mut tasks = runtime.tasks.lock().await;
        let _ = (&mut tasks.scheduler).await;
        (
            std::mem::take(&mut tasks.accept_tasks),
            tasks.heartbeat.take(),
        )
    };

    accept_tasks.shutdown().await;

    let connections = Arc::clone(&runtime.connections);
    let close_wait = time::timeout(SHUTDOWN_SOCKET_CLOSE_GRACE, async {
        let mut tasks = connections.lock().await;
        while tasks.join_next().await.is_some() {}
    })
    .await;
    if close_wait.is_err() {
        let mut tasks = runtime.connections.lock().await;
        tasks.shutdown().await;
    }
    // No connection can admit more requests. Drain handlers that survived
    // their socket before shutting down services and releasing the home.
    runtime.request_tasks.lock().await.shutdown().await;

    // An agent creation outlives the connection that asked for it: it must not persist an agent
    // or start its prompt once the home is released.
    runtime
        .services
        .agent
        .finish_creations(SHUTDOWN_SOCKET_CLOSE_GRACE)
        .await;

    runtime.services.workspace.terminals().shut_down().await;
    runtime.services.workspace.shutdown_scripts().await;
    runtime.services.mcp_server.stop().await;
    runtime.services.workspace.tunnels().shutdown().await;
    runtime.services.workspace.shutdown_setups().await;
    runtime.services.workspace.stop_reconciliation().await;
    runtime.services.workspace.finish_archives().await;
    runtime.services.shutdown_plugins().await;

    if let Some(heartbeat) = heartbeat {
        let _ = tokio::task::spawn_blocking(move || heartbeat.stop()).await;
    }

    if !runtime.ownership_lost.load(Ordering::SeqCst) {
        let home = runtime.paseo_home.clone();
        let started_at = runtime.lock_started_at.clone();
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_daemon_lock(&home, Some(&started_at));
        })
        .await;
    }

    let _ = runtime.teardown_complete_tx.send_replace(true);
}

pub async fn start_daemon(config: DaemonConfig) -> Result<DaemonHandle, DaemonError> {
    start_daemon_with_options(config, DaemonLaunchOptions::default()).await
}

pub async fn start_daemon_with_options(
    config: DaemonConfig,
    options: DaemonLaunchOptions,
) -> Result<DaemonHandle, DaemonError> {
    start_daemon_with_integrations_and_options(config, options, DaemonIntegrations::default()).await
}

#[doc(hidden)]
pub async fn start_daemon_with_hello_timeout(
    config: DaemonConfig,
    hello_timeout: Duration,
) -> Result<DaemonHandle, DaemonError> {
    start_daemon_internal(
        config,
        DaemonLaunchOptions::default(),
        hello_timeout,
        None,
        None,
        StartupIntegrations::default(),
        std::env::home_dir(),
        ProviderInstallationService::default(),
    )
    .await
}

/// Starts the daemon with injected external integrations (tests use a fake
/// `gh`, a short git poll interval and a fake Claude usage backend).
#[doc(hidden)]
pub async fn start_daemon_with_integrations(
    config: DaemonConfig,
    integrations: DaemonIntegrations,
) -> Result<DaemonHandle, DaemonError> {
    start_daemon_with_integrations_and_options(config, DaemonLaunchOptions::default(), integrations)
        .await
}

pub async fn start_daemon_with_integrations_and_options(
    config: DaemonConfig,
    options: DaemonLaunchOptions,
    integrations: DaemonIntegrations,
) -> Result<DaemonHandle, DaemonError> {
    start_with_sender_and_options(
        config,
        options,
        integrations,
        DaemonIntegrations::default_push_sender(),
    )
    .await
}

/// Inject a push transport alongside the daemon's existing external integrations.
pub async fn start_daemon_with_push_sender(
    config: DaemonConfig,
    integrations: DaemonIntegrations,
    sender: Arc<dyn PushSender>,
) -> Result<DaemonHandle, DaemonError> {
    start_with_sender_and_options(config, DaemonLaunchOptions::default(), integrations, sender)
        .await
}

async fn start_with_sender_and_options(
    config: DaemonConfig,
    options: DaemonLaunchOptions,
    integrations: DaemonIntegrations,
    sender: Arc<dyn PushSender>,
) -> Result<DaemonHandle, DaemonError> {
    start_daemon_internal(
        config,
        options,
        HELLO_TIMEOUT,
        None,
        None,
        StartupIntegrations {
            integrations,
            sender,
        },
        std::env::home_dir(),
        ProviderInstallationService::default(),
    )
    .await
}

#[doc(hidden)]
pub async fn start_daemon_with_pid_lock_heartbeat_interval(
    config: DaemonConfig,
    pid_lock_heartbeat_interval: Duration,
) -> Result<DaemonHandle, DaemonError> {
    start_daemon_internal(
        config,
        DaemonLaunchOptions::default(),
        HELLO_TIMEOUT,
        Some(pid_lock_heartbeat_interval),
        None,
        StartupIntegrations::default(),
        std::env::home_dir(),
        ProviderInstallationService::default(),
    )
    .await
}

#[doc(hidden)]
pub async fn start_daemon_with_websocket_size_limit(
    config: DaemonConfig,
    max_websocket_bytes: usize,
) -> Result<DaemonHandle, DaemonError> {
    start_daemon_internal(
        config,
        DaemonLaunchOptions::default(),
        HELLO_TIMEOUT,
        None,
        Some(max_websocket_bytes),
        StartupIntegrations::default(),
        std::env::home_dir(),
        ProviderInstallationService::default(),
    )
    .await
}

impl DaemonConfig {
    /// Inject release metadata without contacting the Claude or Homebrew servers.
    #[doc(hidden)]
    pub async fn start_with_release_fetcher(
        self,
        fetcher: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static,
    ) -> Result<DaemonHandle, DaemonError> {
        start_daemon_internal(
            self,
            DaemonLaunchOptions::default(),
            HELLO_TIMEOUT,
            None,
            None,
            StartupIntegrations::default(),
            std::env::home_dir(),
            ProviderInstallationService::with_fetcher(fetcher),
        )
        .await
    }

    /// Inject the user home separately from PASEO_HOME for isolated skill installations.
    #[doc(hidden)]
    pub async fn start_with_skills_home(self, home: PathBuf) -> Result<DaemonHandle, DaemonError> {
        start_daemon_internal(
            self,
            DaemonLaunchOptions::default(),
            HELLO_TIMEOUT,
            None,
            None,
            StartupIntegrations::default(),
            Some(home),
            ProviderInstallationService::default(),
        )
        .await
    }
}

struct StartupIntegrations {
    integrations: DaemonIntegrations,
    sender: Arc<dyn PushSender>,
}

impl Default for StartupIntegrations {
    fn default() -> Self {
        Self {
            integrations: DaemonIntegrations::default(),
            sender: DaemonIntegrations::default_push_sender(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_daemon_internal(
    config: DaemonConfig,
    mut options: DaemonLaunchOptions,
    hello_timeout: Duration,
    pid_lock_heartbeat_interval: Option<Duration>,
    max_websocket_bytes: Option<usize>,
    StartupIntegrations {
        integrations,
        sender,
    }: StartupIntegrations,
    skills_home: Option<PathBuf>,
    provider_installation: ProviderInstallationService,
) -> Result<DaemonHandle, DaemonError> {
    let (main, extras) = listener::parse(&config.listen)?;
    let home = config.paseo_home.clone();

    if options.desktop_managed {
        options.request_policy_env = Default::default();
    }
    let password_env = options
        .password_env
        .take()
        .filter(|_| !options.desktop_managed);
    let acquisition_home = home.clone();
    let (mut acquisition, password) = tokio::task::spawn_blocking(move || {
        let acquisition = acquire_daemon_lock(&acquisition_home, options.desktop_managed)?;
        match PasswordStore::load(&acquisition_home, password_env) {
            Ok(store) => Ok((acquisition, Arc::new(store))),
            Err(message) => {
                cleanup_daemon_lock(&acquisition_home, Some(&acquisition.lock_started_at));
                Err(DaemonError::Internal { message })
            }
        }
    })
    .await
    .map_err(join_error)??;

    let main_tcp = match &main {
        listener::Target::Tcp(host, port) => Some((host.clone(), *port)),
        #[cfg(unix)]
        listener::Target::Unix(_) => None,
        #[cfg(windows)]
        listener::Target::Pipe(_) => None,
    };
    let listener = match Listener::bind(main).await {
        Ok(listener) => listener,
        Err(source) => {
            cleanup_daemon_lock_async(home, Some(acquisition.lock_started_at)).await;
            return Err(DaemonError::Bind {
                listen: config.listen,
                source,
            });
        }
    };
    let main_dual_stack = crate::services::network_tunnel::listeners::ipv6_wildcard_is_dual_stack();

    let (published, local_addr) = listener.address();
    let reachable = local_addr.filter(|addr| addr.ip().is_unspecified() || addr.ip().is_loopback());
    let mut agent_endpoint = None;
    if let Some(addr) = reachable {
        let _ = password.mcp_addr.set(addr);
    } else {
        let bound = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .and_then(|listener| Ok((listener.local_addr()?, listener)));
        match bound {
            Ok((addr, listener)) => {
                let _ = password.mcp_addr.set(addr);
                agent_endpoint = Some(listener);
            }
            Err(error) => tracing::warn!(%error, "Failed to bind the loopback agent endpoint"),
        }
    }
    let restart_listen = if local_addr.is_some() {
        published.clone()
    } else {
        config.listen.clone()
    };
    // Recover the two label files before advertising readiness or accepting clients.
    let gh_program = Arc::new(integrations.gh_program.clone());
    let mut info = build_server_info(&acquisition);
    info.password_configured = Some(password.configured());
    info.password_managed_by_env = Some(password.managed_by_env());
    let server_info = Arc::new(info);
    let launch = crate::services::LaunchState {
        main_tcp,
        main_dual_stack,
        password,
        local_credential: std::mem::take(&mut acquisition.local_credential),
        options,
        started_at: acquisition.lock_started_at.clone(),
        server_info: server_info.clone(),
    };
    let service_home = home.clone();
    let startup = tokio::task::spawn_blocking(move || {
        let services = DaemonServices::new(
            launch,
            published,
            service_home,
            integrations,
            sender,
            skills_home,
            provider_installation,
        )
        .map_err(|error| DaemonError::Internal {
            message: error.to_string(),
        })?;
        services
            .workspace
            .check_labels()
            .map_err(|error| DaemonError::Internal {
                message: error.to_string(),
            })?;
        Ok(Arc::new(services))
    })
    .await
    .map_err(join_error)
    .and_then(|result| result);
    let services = match startup {
        Ok(services) => services,
        Err(error) => {
            cleanup_daemon_lock_async(home, Some(acquisition.lock_started_at)).await;
            return Err(error);
        }
    };
    services
        .agent
        .configure_attention(acquisition.server_id.clone(), services.push.clone());
    services.plugin.attach_services(Arc::downgrade(&services));
    services.follow_terminal_activity();
    services.follow_authentication();
    #[cfg(unix)]
    services.workspace.terminals().adopt().await;
    // Claim every restored queue before advertising readiness. No provider is launched
    // until we know the pid lock update succeeded.
    let recovery = match services.agent.prepare_queue_recovery().await {
        Ok(recovery) => recovery,
        Err(message) => {
            cleanup_daemon_lock_async(home, Some(acquisition.lock_started_at)).await;
            return Err(DaemonError::Internal { message });
        }
    };
    if let Err(message) = services.schedule.recover().await {
        cleanup_daemon_lock_async(home, Some(acquisition.lock_started_at)).await;
        return Err(DaemonError::Internal { message });
    }
    // A required plugin must run before any client can connect.
    if let Err(message) = services.plugin.start_required_plugins().await {
        services.plugin.shutdown().await;
        cleanup_daemon_lock_async(home, Some(acquisition.lock_started_at)).await;
        return Err(DaemonError::Internal { message });
    }
    let update_home = home.clone();
    let update_listen = services.bound_listen().to_owned();
    let incoming = services
        .network
        .start(&config.listen, extras, &services)
        .await;
    let update_server_id = acquisition.server_id.clone();
    let update_result = tokio::task::spawn_blocking(move || {
        update_pid_lock(
            update_home,
            PidLockUpdate::Ready {
                listen: update_listen,
                server_id: update_server_id,
            },
            None,
        )
    })
    .await
    .map_err(join_error)
    .and_then(|result| result.map_err(map_pid_lock_error));

    if let Err(error) = update_result {
        services.network.shutdown().await;
        cleanup_daemon_lock_async(home, Some(acquisition.lock_started_at)).await;
        return Err(error);
    }

    recovery.start();
    services.restore_change_requests().await;
    services.mcp_server.start().await;
    services.workspace.start_reconciliation();
    services.connected_hosts.connect_saved().await;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (shutdown_request, _) = watch::channel(false);
    let (restart, _) = watch::channel(None);
    let (teardown_complete_tx, _teardown_complete_rx) = watch::channel(false);
    let connections = Arc::new(AsyncMutex::new(JoinSet::new()));
    let runtime = Arc::new(DaemonRuntime {
        request_tasks: Arc::new(AsyncMutex::new(JoinSet::new())),
        ownership_lost: AtomicBool::new(false),
        fatal: watch::channel(None).0,
        shutdown_tx,
        teardown_complete_tx,
        teardown_once: OnceCell::new(),
        tasks: AsyncMutex::new(DaemonTasks {
            scheduler: services.schedule.start(shutdown_rx.clone()),
            accept_tasks: JoinSet::new(),
            heartbeat: None,
        }),
        connections: Arc::clone(&connections),
        services: Arc::clone(&services),
        paseo_home: home.clone(),
        lock_started_at: acquisition.lock_started_at.clone(),
    });

    let plugin_startup_services = Arc::clone(&services);
    drop(tokio::spawn(async move {
        plugin_startup_services.start_configured_plugins().await;
    }));
    let watched = Arc::downgrade(&runtime);
    let watched_services = Arc::clone(&services);
    let mut stopping = shutdown_rx.clone();
    drop(tokio::spawn(async move {
        let message = tokio::select! {
            _ = stopping.wait_for(|stopping| *stopping) => return,
            message = watched_services.plugin.required_failure() => message,
        };
        eprintln!("{message}");
        if let Some(runtime) = watched.upgrade() {
            runtime.fatal.send_replace(Some(message));
            teardown_daemon(runtime).await;
        }
    }));

    let websocket_config =
        max_websocket_bytes.map_or_else(websocket_config, websocket_config_with_max_size);
    let mut tasks = runtime.tasks.lock().await;
    let signals = DaemonSignals {
        endpoint: None,
        request_tasks: runtime.request_tasks.clone(),
        gh_program,
        shutdown: shutdown_rx,
        restart,
        shutdown_request,
        outbound_queue_limit: Arc::new(AtomicUsize::new(MAX_OUTBOUND_QUEUE_BYTES)),
    };
    if let Some(listener) = agent_endpoint {
        tasks
            .accept_tasks
            .spawn(listener::serve_agent_endpoint(listener, services.clone()));
    }
    if let Some(settings) = services.daemon_config.relay() {
        let relay = relay::Relay {
            settings,
            services: services.clone(),
            signals: signals.clone(),
            hello_timeout,
            connections: connections.clone(),
            websocket_config,
        };
        let enabled = services.daemon_config.relay_enabled.clone();
        tasks.accept_tasks.spawn(relay.run(enabled));
    }
    let hub = hub::Hub {
        services: services.clone(),
        signals: signals.clone(),
        hello_timeout,
        connections: connections.clone(),
        websocket_config,
    };
    tasks.accept_tasks.spawn(hub.run());
    tasks.accept_tasks.spawn(accept_loop(
        listener,
        incoming,
        services.clone(),
        hello_timeout,
        signals.clone(),
        connections,
        websocket_config,
    ));

    let heartbeat_runtime = Arc::downgrade(&runtime);
    let runtime_handle = tokio::runtime::Handle::current();
    tasks.heartbeat = Some(start_pid_lock_heartbeat(
        &home,
        None,
        pid_lock_heartbeat_interval,
        Arc::new(NativePidLockSystem),
        move |error| {
            handle_pid_lock_heartbeat_error(error, &heartbeat_runtime, &runtime_handle);
        },
    ));
    drop(tasks);

    Ok(DaemonHandle {
        signals,
        server_info,
        local_addr,
        restart_listen,
        runtime,
    })
}

fn handle_pid_lock_heartbeat_error(
    error: &PidLockError,
    runtime: &Weak<DaemonRuntime>,
    runtime_handle: &tokio::runtime::Handle,
) {
    eprintln!("PID lock heartbeat failed: {error}");
    if !matches!(error, PidLockError::State { .. }) {
        return;
    }
    let Some(runtime) = runtime.upgrade() else {
        return;
    };
    if runtime.ownership_lost.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = runtime.shutdown_tx.send_replace(true);
    drop(runtime_handle.spawn(teardown_daemon(runtime)));
}

fn join_error(error: tokio::task::JoinError) -> DaemonError {
    DaemonError::Internal {
        message: format!("daemon blocking task failed: {error}"),
    }
}

fn map_pid_lock_error(error: PidLockError) -> DaemonError {
    match error {
        PidLockError::Io(source) => DaemonError::PidLockIo { source },
        state => {
            if state.existing_lock().is_some() {
                DaemonError::AlreadyRunning
            } else {
                DaemonError::PidLockState {
                    message: state.to_string(),
                }
            }
        }
    }
}

pub(crate) async fn bind_extra(extra: &ExtraListener) -> Option<Listener> {
    let (target, _) =
        listener::parse(&extra.address).expect("split_listen validated the extra TCP target");
    match Listener::bind(target).await {
        Ok(listener) => {
            let addr = listener.address().1.expect("extras are TCP");
            let dual_stack =
                crate::services::network_tunnel::listeners::ipv6_wildcard_is_dual_stack();
            extra
                .dual_stack
                .set(dual_stack)
                .expect("extra listener bound twice");
            extra.bound.set(addr).expect("extra listener bound twice");
            Some(listener)
        }
        Err(error) => {
            eprintln!(
                "Warning: failed to bind extra daemon listener {}: {error}, retrying in 2s",
                extra.address
            );
            None
        }
    }
}

struct StartupLock {
    local_credential: String,
    machine_kind: Option<&'static str>,
    lock_started_at: String,
    server_id: String,
    hostname: String,
    desktop_managed: bool,
}

// Override only the launch marker without mutating the process environment.
struct LaunchPidSystem(bool);
impl PidLockSystem for LaunchPidSystem {
    fn current_pid(&self) -> u64 {
        NativePidLockSystem.current_pid()
    }
    fn current_uid(&self) -> f64 {
        NativePidLockSystem.current_uid()
    }
    fn hostname(&self) -> String {
        NativePidLockSystem.hostname()
    }
    fn now_unix_ms(&self) -> i64 {
        NativePidLockSystem.now_unix_ms()
    }
    fn uptime_ms(&self) -> u64 {
        NativePidLockSystem.uptime_ms()
    }
    fn current_boot_id(&self) -> Option<String> {
        NativePidLockSystem.current_boot_id()
    }
    fn pid_running(&self, pid: u64) -> bool {
        NativePidLockSystem.pid_running(pid)
    }
    fn sleep(&self, duration: Duration) {
        NativePidLockSystem.sleep(duration)
    }
    fn desktop_managed(&self) -> bool {
        self.0 || NativePidLockSystem.desktop_managed()
    }
}

fn acquire_daemon_lock(home: &Path, managed: bool) -> Result<StartupLock, DaemonError> {
    ensure_private_directory(home).map_err(|source| DaemonError::PidLockIo { source })?;
    let system = LaunchPidSystem(managed);
    let hostname = system.hostname();
    let desktop_managed = system.desktop_managed();

    acquire_pid_lock_with(home, None, None, &system).map_err(map_pid_lock_error)?;
    let lock_result = (|| {
        let lock = get_pid_lock_info(home)
            .map_err(map_pid_lock_error)?
            .ok_or_else(|| DaemonError::PidLockState {
                message: "pid lock disappeared immediately after acquisition".to_owned(),
            })?;
        Ok::<_, DaemonError>(StartupLock {
            machine_kind: paseo_core::machine_kind::host_machine_kind(),
            local_credential: paseo_core::auth::write_local_credential(home)
                .map_err(|source| DaemonError::PidLockIo { source })?,
            lock_started_at: lock.started_at,
            server_id: get_or_create_server_id(home),
            hostname,
            desktop_managed,
        })
    })();

    match lock_result {
        Ok(startup) => Ok(startup),
        Err(error) => {
            release_pid_lock(home, None, None);
            Err(error)
        }
    }
}

fn cleanup_daemon_lock(home: &Path, started_at: Option<&str>) {
    if let Ok(Some(lock)) = get_pid_lock_info(home)
        && Some(lock.started_at.as_str()) == started_at
    {
        paseo_core::auth::remove_local_credential(home);
    }
    release_pid_lock(home, None, started_at);
}

async fn cleanup_daemon_lock_async(home: PathBuf, started_at: Option<String>) {
    let _ = tokio::task::spawn_blocking(move || {
        cleanup_daemon_lock(&home, started_at.as_deref());
    })
    .await;
}

/// The link that pairs a client with the daemon of `home` while that is stopped, from its saved
/// configuration. `None` while the relay is off.
pub fn offline_pairing_link(home: &Path) -> Result<Option<String>, String> {
    let config =
        paseo_core::read_persisted_config(home, true).map_err(|error| error.to_string())?;
    let relay = paseo_relay::Settings::resolve(&config, &paseo_relay::Overrides::default());
    if !relay.enabled {
        return Ok(None);
    }
    let server_id = get_or_create_server_id(home);
    let keys =
        paseo_relay::DaemonKeyPair::load_or_create(home).map_err(|error| error.to_string())?;
    let offer = relay.offer(&server_id, keys.public_key_b64())?;
    Ok(Some(offer.link(&relay.app_base_url)))
}

fn get_or_create_server_id(home: &Path) -> String {
    let env_override = std::env::var("PASEO_SERVER_ID").ok();
    get_or_create_server_id_with_env(home, env_override.as_deref())
}

fn get_or_create_server_id_with_env(home: &Path, env_override: Option<&str>) -> String {
    let path = home.join("server-id");
    let env_override = env_override
        .map(trim_javascript_whitespace)
        .filter(|value| !value.is_empty());
    if let Some(server_id) = env_override {
        if server_id_file_exists(&path) {
            ensure_private_file(&path);
        } else if let Err(error) =
            write_new_private_file_atomic(&path, format!("{server_id}\n").into_bytes())
        {
            eprintln!(
                "warning: failed to persist PASEO_SERVER_ID override at {}: {error}; continuing with an in-memory server id",
                path.display()
            );
        }
        return server_id.to_owned();
    }

    if server_id_file_exists(&path) {
        ensure_private_file(&path);
        if let Some(existing) = read_valid_server_id(&path) {
            return existing;
        }
        warn_unusable_server_id_file(&path);
        return generate_server_id();
    }

    let created = generate_server_id();
    persist_new_server_id(&path, &created)
}

fn read_valid_server_id(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let existing = trim_javascript_whitespace(&raw);
    if existing.is_empty() {
        None
    } else {
        Some(existing.to_owned())
    }
}

fn persist_new_server_id(path: &Path, created: &str) -> String {
    match write_new_private_file_atomic(path, format!("{created}\n").into_bytes()) {
        Ok(()) => created.to_owned(),
        Err(error) => server_id_after_persist_failure(path, created, error),
    }
}

fn server_id_after_persist_failure(path: &Path, created: &str, error: io::Error) -> String {
    if error.kind() == io::ErrorKind::AlreadyExists {
        ensure_private_file(path);
        if let Some(existing) = read_valid_server_id(path) {
            return existing;
        }
    }
    eprintln!(
        "warning: failed to persist server-id at {}: {error}; continuing with an in-memory server id",
        path.display()
    );
    created.to_owned()
}

fn server_id_file_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn warn_unusable_server_id_file(path: &Path) {
    eprintln!(
        "warning: existing server-id file at {} is unreadable, empty, or not valid UTF-8; using an in-memory server id without modifying it",
        path.display()
    );
}

fn trim_javascript_whitespace(value: &str) -> &str {
    value.trim_matches(|character| {
        matches!(
            character,
            '\u{0009}'..='\u{000d}'
                | '\u{0020}'
                | '\u{00a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

fn generate_server_id() -> String {
    let mut bytes = [0_u8; 9];
    let random = File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !random {
        static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let entropy = now
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(u64::from(std::process::id()).rotate_left(17))
            .wrapping_add(FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed));
        let entropy_bytes = entropy.to_be_bytes();
        bytes[..8].copy_from_slice(&entropy_bytes);
        bytes[8] = (entropy >> 32_u32) as u8;
    }
    format!("srv_{}", base64url_9_bytes(bytes))
}

fn base64url_9_bytes(bytes: [u8; 9]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut output = String::with_capacity(12);
    for chunk in bytes.as_chunks::<3>().0 {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        for shift in [18_u32, 12, 6, 0] {
            output.push(ALPHABET[((value >> shift) & 0x3f) as usize] as char);
        }
    }
    output
}

/// How to tell a client that its hello is refused.
struct HelloRejections {
    /// The client shows any reason (upstream `evolvableHelloRejection`).
    evolvable: bool,
    /// The client knows the frame, but only its first three reasons.
    framed: bool,
    /// How the client tried to authenticate.
    offered: &'static str,
}

impl HelloRejections {
    async fn deny(&self, outbound: &OutboundSender, services: &DaemonServices, denied: Denied) {
        match denied {
            Denied::Throttled => {
                let (code, reason) = admission::THROTTLED;
                send_close(outbound, code, reason).await;
            }
            // An internal failure says nothing about the credential.
            Denied::Failed => send_close(outbound, 1011, "Internal error").await,
            Denied::Refused { refusal, offered } => {
                self.send(outbound, services, Some(offered), *refusal).await;
            }
        }
    }

    /// Upstream `rejectHello`. `method` is how the connection authenticated or tried to.
    async fn send(
        &self,
        outbound: &OutboundSender,
        services: &DaemonServices,
        method: Option<&str>,
        refusal: Refusal,
    ) {
        let known = matches!(
            refusal.reason.as_str(),
            "password_required" | "incorrect_password" | "incompatible_protocol"
        );
        let mut accepts = services.password.access.accepts(&refusal.reason);
        let reason = if known || self.evolvable {
            refusal.reason
        } else if accepts.contains(&"password") {
            accepts = &["password"];
            "password_required".to_owned()
        } else {
            accepts = &[];
            "incompatible_protocol".to_owned()
        };
        let accepts = accepts
            .iter()
            .map(|method| NonEmptyString::new(*method).expect("static method"));
        if self.evolvable || self.framed {
            let rejection = WSOutboundMessage::HelloRejected {
                reason: NonEmptyString::new(reason.clone()).expect("a refusal has a reason"),
                accepts: Some(accepts.collect()),
                message: refusal.message.filter(|_| self.evolvable),
                action: refusal
                    .action
                    .filter(|_| self.evolvable)
                    .map(|action| *action),
            };
            if !send_outbound(outbound, &rejection).await {
                return;
            }
        }
        services
            .plugin
            .rejected(method.unwrap_or(self.offered), &reason);
        let (code, close) = match reason.as_str() {
            "incompatible_protocol" => (
                WS_CLOSE_INCOMPATIBLE_PROTOCOL,
                "Incompatible protocol version",
            ),
            "password_required" => (admission::AUTH_FAILED, "Password required"),
            "incorrect_password" => (admission::AUTH_FAILED, "Incorrect password"),
            "auth_required" => (admission::AUTH_FAILED, "Authentication required"),
            "invalid_credential" => (admission::AUTH_FAILED, "Invalid credential"),
            "invalid_invite" => (admission::AUTH_FAILED, "Invalid invite"),
            "invite_expired" => (admission::AUTH_FAILED, "Invite expired"),
            "account_revoked" => (admission::AUTH_FAILED, "Account revoked"),
            _ => (admission::AUTH_FAILED, "Connection refused"),
        };
        send_close(outbound, code, close).await;
    }
}

fn set_delivery_capabilities(
    ctx: &SessionContext,
    capabilities: Option<&paseo_protocol::HelloCapabilities>,
) {
    ctx.set_delivery_capabilities(DeliveryCapabilities {
        plugin_binary_payloads: capabilities
            .and_then(|caps| caps.extra.get("plugin_binary_payloads"))
            == Some(&Value::Bool(true)),
        background_agents: capabilities.and_then(|caps| caps.background_agents) == Some(true),
        workspace_waiting_status: capabilities
            .and_then(|caps| caps.extra.get("workspace_waiting_status"))
            == Some(&Value::Bool(true)),
        workspace_archive_warnings: capabilities.and_then(|caps| {
            caps.extra
                .get(paseo_protocol::WORKSPACE_ARCHIVE_WARNINGS_CAPABILITY)
        }) == Some(&Value::Bool(true)),
        projectless_workspaces: capabilities.and_then(|caps| {
            caps.extra
                .get(paseo_protocol::PROJECTLESS_WORKSPACES_CAPABILITY)
        }) == Some(&Value::Bool(true)),
        agent_active_turn_behaviors: capabilities
            .and_then(|caps| caps.extra.get("agent_active_turn_behaviors"))
            == Some(&Value::Bool(true)),
        selective_agent_timeline: capabilities.and_then(|caps| caps.selective_agent_timeline)
            == Some(true),
        compact_provider_snapshots: capabilities.and_then(|caps| caps.compact_provider_snapshots)
            == Some(true),
        provider_snapshot_references: capabilities
            .and_then(|caps| caps.provider_snapshot_references)
            == Some(true),
        custom_mode_icons: capabilities.and_then(|caps| caps.custom_mode_icons) == Some(true),
        project_updates: capabilities.and_then(|caps| caps.project_updates) == Some(true),
        explicit_event_subscriptions: capabilities
            .and_then(|caps| caps.explicit_event_subscriptions)
            == Some(true),
        timeline_rewind_operations: capabilities.and_then(|caps| caps.timeline_rewind_operations)
            == Some(true),
        timeline_notifications: capabilities.and_then(|caps| caps.timeline_notifications)
            == Some(true),
        plugin_timeline_items: capabilities.and_then(|caps| caps.plugin_timeline_items)
            == Some(true),
        timeline_provider_switches: capabilities.and_then(|caps| caps.timeline_provider_switches)
            == Some(true),
        reasoning_merge_enum: capabilities.and_then(|caps| caps.reasoning_merge_enum) == Some(true),
        terminal_chunked_replay: capabilities
            .and_then(|caps| caps.extra.get("terminal_chunked_replay"))
            == Some(&Value::Bool(true)),
    });
}

fn build_server_info(startup: &StartupLock) -> ServerInfoStatusPayload {
    ServerInfoStatusPayload {
        status: ServerInfoStatusLiteral,
        protocol_version: Some(WS_PROTOCOL_VERSION),
        server_id: TrimmedNonEmptyString::new(&startup.server_id)
            .expect("generated or persisted server ids are non-empty"),
        hostname: Some(startup.hostname.clone()),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        machine_kind: startup
            .machine_kind
            .map_or(OptionalNullable::Missing, |kind| {
                OptionalNullable::Value(kind.to_owned())
            }),
        source_id: Some("owner".to_owned()),
        permissions: Some(DaemonPermission::ALL.to_vec()),
        desktop_managed: Some(startup.desktop_managed),
        password_configured: Some(false),
        password_managed_by_env: Some(false),
        local_credential_auth: Some(true),
        capabilities: Some(paseo_protocol::ServerCapabilities {
            voice: None,
            pull_request_writes: Some(
                crate::services::git::GitRuntimeService::PR_WRITE_UNSUPPORTED_FORGES
                    .iter()
                    .map(|forge| ((*forge).to_owned(), false))
                    .collect(),
            ),
            extra: BTreeMap::new(),
        }),
        features: Some(paseo_protocol::ServerFeatures {
            binary_chunking_v1: Some(true),
            frame_codecs: Some(
                supported_frame_codecs()
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect(),
            ),
            daemon_password_management: Some(true),
            flags: BTreeMap::from([
                ("daemonAccounts".into(), Value::Bool(true)),
                ("providerShownModels".into(), Value::Bool(true)),
                ("providerRemoval".into(), Value::Bool(true)),
                ("fxProvider".into(), Value::Bool(true)),
                ("gooseProvider".into(), Value::Bool(true)),
                ("hermesProvider".into(), Value::Bool(true)),
                ("hopliteProvider".into(), Value::Bool(true)),
                ("connectedHosts".into(), Value::Bool(true)),
                ("hostMultiplexing".into(), Value::Bool(true)),
                ("relayConfig".into(), Value::Bool(true)),
                ("relayProtectedSecurity".into(), Value::Bool(true)),
                ("networkTunnel".into(), Value::Bool(true)),
                ("routedNetworkTunnel".into(), Value::Bool(true)),
                ("tunnelProviders".into(), Value::Bool(true)),
                ("mcpServer".into(), Value::Bool(true)),
                ("mcpServerOAuth".into(), Value::Bool(true)),
                ("workspaceScriptTunnels".into(), Value::Bool(true)),
                ("tailscale".into(), Value::Bool(true)),
                ("importSessionWorkspaceTarget".into(), Value::Bool(true)),
                ("importSessionSearch".into(), Value::Bool(true)),
                ("pushTokenRevocation".into(), Value::Bool(true)),
                ("pushNotificationPreferences".into(), Value::Bool(true)),
                ("pushNotificationHidePreviews".into(), Value::Bool(true)),
                ("githubCheckDetails".to_owned(), Value::Bool(true)),
                ("forgeCheckDetails".to_owned(), Value::Bool(true)),
                ("forgeSearch".to_owned(), Value::Bool(true)),
                ("daemonDiagnostics".to_owned(), Value::Bool(true)),
                ("agentDetach".to_owned(), Value::Bool(true)),
                ("providerSubagents".to_owned(), Value::Bool(true)),
                ("providerSubagentNesting".to_owned(), Value::Bool(true)),
                ("agentBackgroundWork".to_owned(), Value::Bool(true)),
                ("agentBackgroundWorkStop".to_owned(), Value::Bool(true)),
                ("projectedSubagentTimeline".to_owned(), Value::Bool(true)),
                ("agentTimelinePromptIndex".to_owned(), Value::Bool(true)),
                ("timelineFreshnessCheck".to_owned(), Value::Bool(true)),
                ("wholeTurnTimeline".to_owned(), Value::Bool(true)),
                (OWNED_SUBSCRIPTIONS_FEATURE.to_owned(), Value::Bool(true)),
                ("workspaceFileEditing".to_owned(), Value::Bool(true)),
                ("fileByteWrites".to_owned(), Value::Bool(true)),
                ("fsEntryOps".to_owned(), Value::Bool(true)),
                ("fsEntryDuplicate".to_owned(), Value::Bool(true)),
                ("workspaceSetupObservation".to_owned(), Value::Bool(true)),
                ("workspaceSetupRun".to_owned(), Value::Bool(true)),
                ("workspaceScriptManagement".to_owned(), Value::Bool(true)),
                // Workspace terminals (upstream websocket-server.ts terminal features).
                ("terminalCollection".to_owned(), Value::Bool(true)),
                ("workspaceTerminals".to_owned(), Value::Bool(true)),
                (
                    "terminalsSurviveRestart".to_owned(),
                    Value::Bool(crate::services::terminal::survive_restart()),
                ),
                ("terminal-restore-modes".to_owned(), Value::Bool(true)),
                ("terminal-input-mode-replay".to_owned(), Value::Bool(true)),
                ("terminal-size-ownership".to_owned(), Value::Bool(true)),
                ("terminal-palette-ownership".to_owned(), Value::Bool(true)),
                (
                    SELECTIVE_AGENT_TIMELINE_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                (
                    EXPLICIT_EVENT_SUBSCRIPTIONS_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                (USAGE_SOURCES_FEATURE.to_owned(), Value::Bool(true)),
                (USAGE_REPORT_UPDATES_FEATURE.to_owned(), Value::Bool(true)),
                (PROJECT_LIST_FEATURE.to_owned(), Value::Bool(true)),
                ("daemonStatusRpc".to_owned(), Value::Bool(true)),
                ("daemonConfigReload".to_owned(), Value::Bool(true)),
                ("plugins".to_owned(), Value::Bool(true)),
                ("pluginManagement".to_owned(), Value::Bool(true)),
                ("pluginGitManagement".to_owned(), Value::Bool(true)),
                ("pluginSourceInstallation".to_owned(), Value::Bool(true)),
                ("pluginSourceUpdates".to_owned(), Value::Bool(true)),
                ("pluginRequired".to_owned(), Value::Bool(true)),
                (
                    paseo_protocol::PLUGIN_REGISTRY_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                (
                    paseo_protocol::PLUGIN_REGISTRY_SCORECARDS_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                ("pluginNotifications".to_owned(), Value::Bool(true)),
                ("pluginSubscriptions".to_owned(), Value::Bool(true)),
                ("projectSuggestions".to_owned(), Value::Bool(true)),
                ("projectAdd".to_owned(), Value::Bool(true)),
                ("stableProjectIdentity".to_owned(), Value::Bool(true)),
                ("projectCreateDirectory".to_owned(), Value::Bool(true)),
                (
                    "workspaceGithubRepositorySearch".to_owned(),
                    Value::Bool(true),
                ),
                ("projectGithubClone".to_owned(), Value::Bool(true)),
                ("projectCustomIcon".to_owned(), Value::Bool(true)),
                ("projectRemove".to_owned(), Value::Bool(true)),
                (WORKSPACE_PINNING_FEATURE.to_owned(), Value::Bool(true)),
                ("workspaceBaseBranch".to_owned(), Value::Bool(true)),
                ("checkoutRefresh".to_owned(), Value::Bool(true)),
                ("checkoutCommitPaths".to_owned(), Value::Bool(true)),
                ("checkoutDiffAll".to_owned(), Value::Bool(true)),
                ("diffSubscription".to_owned(), Value::Bool(true)),
                ("checkoutDiscardChanges".to_owned(), Value::Bool(true)),
                ("backgroundWorkspaces".to_owned(), Value::Bool(true)),
                ("backgroundAgents".to_owned(), Value::Bool(true)),
                ("toolPolicyEvaluation".to_owned(), Value::Bool(true)),
                ("workspaceRequestReceipts".to_owned(), Value::Bool(true)),
                ("agentRequestReceipts".to_owned(), Value::Bool(true)),
                ("hubAgentRpc".to_owned(), Value::Bool(true)),
                ("hubRelationship".to_owned(), Value::Bool(true)),
                ("workspaceLabels".to_owned(), Value::Bool(true)),
                ("workspaceArchiveUndo".to_owned(), Value::Bool(true)),
                (
                    paseo_protocol::WORKSPACE_ARCHIVE_WARNINGS_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                (
                    paseo_protocol::PROJECTLESS_WORKSPACES_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                (
                    paseo_protocol::WORKSPACE_ARCHIVE_LIST_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                ("workspaceRecovery".to_owned(), Value::Bool(true)),
                ("connectedClients".to_owned(), Value::Bool(true)),
                ("workspaceMarkUnread".to_owned(), Value::Bool(true)),
                ("creationLifecycle".to_owned(), Value::Bool(true)),
                ("entityMetadata".to_owned(), Value::Bool(true)),
                ("directorySync".to_owned(), Value::Bool(true)),
                ("agentHistorySearch".to_owned(), Value::Bool(true)),
                ("archivedAgentsFilter".to_owned(), Value::Bool(true)),
                ("agentMessageProvenance".to_owned(), Value::Bool(true)),
                ("agentMessageBatching".to_owned(), Value::Bool(true)),
                ("providerUsageList".to_owned(), Value::Bool(true)),
                ("pluginAuthentication".to_owned(), Value::Bool(true)),
                ("agentActiveTurnBehaviors".to_owned(), Value::Bool(true)),
                (paseo_protocol::REWIND_FEATURE.to_owned(), Value::Bool(true)),
                (
                    paseo_protocol::PROVIDER_SWITCHING_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                (
                    paseo_protocol::TIMELINE_REWIND_OPERATIONS_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                ("nonAgentMessageQueue".to_owned(), Value::Bool(true)),
                (
                    paseo_protocol::AGENT_MESSAGE_QUEUE_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                ("agentForkContext".to_owned(), Value::Bool(true)),
                ("agentForkContextCursor".to_owned(), Value::Bool(true)),
                // Upstream's agent composer: the provider catalogue, per-agent config changes,
                // option controls and uploaded image attachments (websocket-server.ts features).
                ("providerInstallation".to_owned(), Value::Bool(true)),
                (PROVIDERS_SNAPSHOT_FEATURE.to_owned(), Value::Bool(true)),
                (AGENT_THINKING_UPDATE_FEATURE.to_owned(), Value::Bool(true)),
                (AGENT_CONFIG_APPLY_FEATURE.to_owned(), Value::Bool(true)),
                (
                    PROVIDER_OPTION_CONTROLS_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
                (
                    UPLOADED_IMAGE_ATTACHMENTS_FEATURE.to_owned(),
                    Value::Bool(true),
                ),
            ]),
            ..Default::default()
        }),
        extra: BTreeMap::new(),
    }
}

/// What anyone may do at most in this session.
fn permission_ceiling(
    base: &ServerInfoStatusPayload,
    session_permissions: Option<&[DaemonPermission]>,
) -> Vec<DaemonPermission> {
    let mut permissions = base.permissions.clone().unwrap_or_default();
    permissions.retain(|permission| {
        session_permissions.is_none_or(|ceiling| ceiling.contains(permission))
    });
    permissions
}

fn encode_server_info(
    base: &ServerInfoStatusPayload,
    effective_permissions: &[DaemonPermission],
    configured: bool,
    source: Option<String>,
    account: Option<(String, Value)>,
) -> String {
    let mut payload = base.clone();
    payload.extra.extend(account);
    payload.password_configured = Some(configured);
    payload.source_id = source;
    payload.permissions = Some(effective_permissions.to_vec());
    let message = WSOutboundMessage::Session {
        message: SessionOutboundMessage::Status {
            payload: Box::new(payload),
        },
    };
    encode_ws_outbound(&message).expect("server_info is always JSON serializable")
}

fn websocket_config() -> WebSocketConfig {
    websocket_config_with_max_size(MAX_WEBSOCKET_MESSAGE_BYTES)
}

fn websocket_config_with_max_size(max_websocket_bytes: usize) -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(max_websocket_bytes))
        .max_frame_size(Some(max_websocket_bytes))
}

pub(crate) mod admission;
use admission::{Challenge, Denied, Offer};

async fn accept_loop(
    listener: Listener,
    mut extras: mpsc::Receiver<crate::services::network_tunnel::listeners::Accepted>,
    services: Arc<DaemonServices>,
    hello_timeout: Duration,
    mut signals: DaemonSignals,
    connections: Arc<AsyncMutex<JoinSet<()>>>,
    websocket_config: WebSocketConfig,
) {
    loop {
        let (stream, removed) = tokio::select! {
            _ = signals.shutdown.changed() => break,
            Some((stream, removed)) = extras.recv() => (stream, Some(removed)),
            result = listener.accept() => match result {
                Ok(stream) => (stream, None),
                Err(_) => {
                    time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            },
        };
        let mut tasks = connections.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(run_connection(
            stream,
            removed,
            services.shared_server_info(),
            services.clone(),
            signals.clone(),
            hello_timeout,
            websocket_config,
        ));
    }
}

async fn run_connection(
    stream: listener::Incoming,
    removed: Option<watch::Receiver<()>>,
    server_info: Arc<ServerInfoStatusPayload>,
    services: Arc<DaemonServices>,
    signals: DaemonSignals,
    hello_timeout: Duration,
    websocket_config: WebSocketConfig,
) {
    let mut signals = signals;
    let peer = match &stream {
        listener::Incoming::Tcp(socket) => match socket.peer_addr() {
            Ok(addr) => {
                signals.endpoint = socket.local_addr().ok();
                Peer::Ip(addr.ip().to_canonical())
            }
            Err(_) => return,
        },
        #[cfg(unix)]
        listener::Incoming::Unix(_) => Peer::LocalIpc,
        #[cfg(windows)]
        listener::Incoming::Pipe(_) => Peer::LocalIpc,
    };
    let mut headers = BTreeMap::new();
    let Some(stream) = stream.websocket(&services).await else {
        return;
    };
    let mut bearer = None;
    let mut websocket = match accept_hdr_async_with_config(
        stream,
        |request: &HandshakeRequest, response: HandshakeResponse| {
            if request.uri().path() != "/ws" {
                return Err(tungstenite::http::Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Some("Not Found".to_owned()))
                    .expect("static handshake rejection response is valid"));
            }

            let policy = services.daemon_config.policy.borrow();
            let forbidden = |reason: &str| {
                tungstenite::http::Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body(Some(reason.to_owned()))
                    .expect("valid forbidden response")
            };
            let header = |name: &str| request.headers().get(name).map_or(Ok(""), |v| v.to_str());
            let host = header("host").map_err(|_| forbidden("Host not allowed"))?;
            if !host.is_empty() && !policy.allows_host(host) {
                return Err(forbidden("Host not allowed"));
            }
            let origin = header("origin").map_err(|_| forbidden("Origin not allowed"))?;
            if !origin.is_empty() && !policy.allows_origin(origin, host) {
                return Err(forbidden("Origin not allowed"));
            }
            let mut response = response;
            let (protocol, token) =
                admission::upgrade_credentials(request, services.password.configured());
            headers = admission::headers(request);
            bearer = token;
            if let Some(protocol) = protocol {
                response
                    .headers_mut()
                    .insert("Sec-WebSocket-Protocol", protocol);
            }
            Ok(response)
        },
        Some(websocket_config),
    )
    .await
    {
        Ok(websocket) => websocket,
        Err(_) => return,
    };

    let pre_admitted = if let (Some(token), Some(hash)) = (bearer, services.password.hash()) {
        let result = services.password.verify(token, &hash).await;
        if !matches!(result, Ok(true)) {
            let (code, reason) = match result {
                Err(_) => admission::THROTTLED,
                _ => (admission::AUTH_FAILED, "Incorrect password"),
            };
            let _ = websocket
                .close(Some(CloseFrame {
                    code: CloseCode::from(code),
                    reason: reason.into(),
                }))
                .await;
            return;
        }
        Some(hash)
    } else {
        None
    };
    let (writer, reader) = websocket.split();
    // Only runtime removal ends the reader. Daemon shutdown must send the 1001 close.
    let reader = Box::pin(reader.take_until(async move {
        match removed {
            Some(mut removal) => {
                let _ = removal.changed().await;
            }
            None => std::future::pending().await,
        }
    }));
    run_session(
        reader,
        writer,
        server_info,
        services,
        signals,
        hello_timeout,
        SessionAdmission {
            pre_admitted,
            peer,
            headers,
            ..Default::default()
        },
    )
    .await;
}

#[derive(Default)]
pub(crate) struct SessionAdmission {
    plugin_id: Option<PluginId>,
    pre_admitted: Option<String>,
    peer: Peer,
    headers: BTreeMap<String, String>,
    parent: Option<(u64, AuthMethod, Principal)>,
    via_session_id: Option<String>,
    /// The limits of the session it belongs to.
    limits: Limits,
    /// Whom the Hub acts for. The daemon knows it, as it called.
    hub: Option<String>,
}

impl SessionAdmission {
    pub(crate) fn inherited(ctx: &SessionContext) -> Self {
        Self {
            via_session_id: Some(ctx.hosts.session_id().to_owned()),
            parent: Some((ctx.connection_id(), ctx.auth_method(), ctx.principal())),
            limits: ctx
                .session_limits()
                .map(|limits| limits.borrow().clone())
                .unwrap_or_default(),
            ..Self::default()
        }
    }
}

pub(crate) async fn run_session(
    mut reader: impl Stream<Item = Result<Message, WsError>> + Unpin + Send,
    writer: impl Sink<Message> + Unpin + Send + 'static,
    server_info: Arc<ServerInfoStatusPayload>,
    services: Arc<DaemonServices>,
    signals: DaemonSignals,
    hello_timeout: Duration,
    mut admission: SessionAdmission,
) {
    let (evict, mut eviction) = tokio::sync::oneshot::channel();
    let mut eviction_open = true;
    let host_signals = signals.clone();
    let mut shutdown_rx = signals.shutdown;
    let (disconnect_tx, disconnect_rx) = watch::channel(false);
    let (outbound, outbound_receiver) = outbound_connection_channel(
        signals.outbound_queue_limit.load(Ordering::SeqCst),
        disconnect_rx.clone(),
    );
    let writer_task = tokio::spawn(outbound_writer(
        writer,
        outbound_receiver,
        signals.restart,
        signals.shutdown_request,
        disconnect_tx.clone(),
    ));
    let connection_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
    let mut ctx = SessionContext::new(connection_id, outbound.clone(), disconnect_rx.clone());
    ctx.plugin_id = admission.plugin_id.take();
    ctx.local_endpoint = signals.endpoint;
    ctx.peer = admission.peer;
    ctx.local_client = ctx.plugin_id.is_none()
        && admission.via_session_id.is_none()
        && admission::from_this_computer(admission.peer, &admission.headers);
    ctx.hosts.attach(host_signals);
    let mut disconnect_watch = disconnect_rx;
    let mut connection = ConnectionState {
        decoder: FrameDecoder::new(FrameTransportConfig::plain()),
        admission,
        evict: Some(evict),
        challenge: None,
        gh_program: signals.gh_program,
        receipt: 0,
        client: None,
        rights: None,
        request_tasks: signals.request_tasks,
        uploads: ConnectionUploads::new(services.paseo_home.clone()),
    };
    let hello_deadline = Instant::now() + hello_timeout;
    let mut first_message = true;

    loop {
        if *shutdown_rx.borrow() {
            send_close(&outbound, WS_CLOSE_SERVER_SHUTDOWN, "Server shutting down").await;
            break;
        }

        let stale_upload_due = connection.uploads.next_stale_deadline();
        let session_expiry = connection
            .rights
            .as_ref()
            .and_then(rights::Rights::deadline);
        tokio::select! {
            _ = shutdown_rx.changed() => {
                send_close(
                    &outbound,
                    WS_CLOSE_SERVER_SHUTDOWN,
                    "Server shutting down",
                )
                .await;
                break;
            }
            result = &mut eviction, if eviction_open => {
                if let Ok((code, reason)) = result {
                    send_close(&outbound, code, reason).await;
                    break;
                }
                eviction_open = false;
            }
            _ = disconnect_watch.changed() => {
                break;
            }
            account = rights::changed(&mut connection.rights) => {
                if let Some(rights) = &mut connection.rights
                    && !Box::pin(rights.apply(&ctx, &services, account)).await
                {
                    send_close(&outbound, WS_CLOSE_SERVER_SHUTDOWN, "Session permissions changed")
                        .await;
                    break;
                }
            }
            // A plugin limited how long the session may run.
            _ = time::sleep_until(session_expiry.unwrap_or(hello_deadline)),
                if session_expiry.is_some() =>
            {
                if let Some(client) = connection.client.take() {
                    client.evict();
                }
                send_close(&outbound, admission::AUTH_FAILED, "Session expired").await;
                break;
            }
            // An abandoned upload's partial file goes once it is stale, as upstream's
            // per-upload timer removes it, not only when another upload arrives.
            _ = time::sleep_until(stale_upload_due.unwrap_or(hello_deadline)),
                if stale_upload_due.is_some() =>
            {
                connection.uploads.prune_stale().await;
            }
            _ = time::sleep_until(hello_deadline), if connection.client.is_none() => {
                send_close(&outbound, WS_CLOSE_HELLO_TIMEOUT, "Hello timeout").await;
                break;
            }
            incoming = reader.next() => {
                let frame = match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                    Some(Ok(Message::Text(text))) => WireFrame::Text(text.to_string()),
                    Some(Ok(Message::Binary(bytes))) => WireFrame::Binary(bytes.to_vec()),
                    Some(Err(error)) => {
                        if is_message_too_long(&error) {
                            // Tungstenite reports capacity errors without closing the
                            // connection or synthesizing a close frame, so the writer
                            // can still send the upstream-compatible 1009 close here.
                            send_close(
                                &outbound,
                                WS_CLOSE_MESSAGE_TOO_LARGE,
                                "Message too large",
                            )
                            .await;
                        }
                        break;
                    }
                };
                // Tunnel connections authenticate with a single-use ticket and never
                // negotiate session codecs. Their data plane consumes raw binary frames.
                if std::mem::take(&mut first_message)
                    && let WireFrame::Text(text) = &frame
                    && let Ok(paseo_protocol::TunnelMessage::Hello { ticket }) = serde_json::from_str(text)
                {
                    services.network.run_tunnel(
                        &ticket,
                        crate::services::network_tunnel::TunnelAccess {
                            ceiling: server_info.permissions.as_deref(),
                            unprotected_permissions: services
                                .server_info()
                                .permissions
                                .as_deref()
                                .unwrap_or_default(),
                            password: Arc::clone(&services.password),
                            relay: ctx.peer == Peer::Relay,
                        },
                        &mut reader,
                        &outbound,
                        shutdown_rx,
                        disconnect_watch,
                    ).await;
                    break;
                }
                let keep_open = match connection.decoder.push(frame) {
                    Ok(None) => continue,
                    Ok(Some(LogicalMessage::Text(text))) => handle_text_message(
                        &text, &mut connection, server_info.as_ref(), &outbound, &services, &ctx,
                    ).await,
                    Ok(Some(LogicalMessage::Binary(bytes))) => {
                        connection.client.is_none()
                            || handle_binary_message(&bytes, &ctx, &mut connection.uploads).await
                    }
                    Err(_) => {
                        send_close(&outbound, 1002, "Invalid frame transport").await;
                        break;
                    }
                };
                if !keep_open {
                    break;
                }
            }
        }
    }

    drop(connection.client.take());
    services.password.unregister(connection_id);
    connection.uploads.cancel_all().await;
    finish_connection(ctx, outbound, disconnect_tx, writer_task).await;
}

/// File-transfer and terminal stream frames (upstream `handleBinaryFrame`): they need
/// `workspace.write`, like the requests they belong to, and are applied in arrival order.
/// Other binary frames are ignored. Returns `false` when the connection is gone.
async fn handle_binary_message(
    bytes: &[u8],
    ctx: &SessionContext,
    uploads: &mut ConnectionUploads,
) -> bool {
    if bytes.first() == Some(&0x30) {
        return ctx.hosts.binary(ctx, bytes).await;
    }
    if let Some(frame) = paseo_protocol::binary_frames::decode_terminal_stream_frame(bytes) {
        if ctx.has_any_permission(&[DaemonPermission::WorkspaceWrite]) {
            crate::services::terminal::handle_stream_frame(ctx, frame);
        }
        return true;
    }
    let Some(frame) = decode_file_transfer_frame(bytes) else {
        return true;
    };
    if !ctx.has_any_permission(&[DaemonPermission::WorkspaceWrite]) {
        return true;
    }
    match uploads.receive_frame(frame).await {
        Some(response) => {
            ctx.send_session(SessionOutboundMessage::FileUploadResponse {
                payload: Box::new(response),
            })
            .await
        }
        None => true,
    }
}

async fn send_physical_frame(writer: &mut (impl Sink<Message> + Unpin), message: Message) -> bool {
    let frame_bytes = message.len();
    // Writes are serial and await flush, so an individual physical frame only
    // needs to fit on its own here; the cumulative high-water is enforced when
    // frames are enqueued against the queue's uncompleted bytes.
    if !physical_socket_has_capacity(0, frame_bytes, MAX_PHYSICAL_SOCKET_BUFFERED_BYTES) {
        tracing::warn!(
            frame_bytes,
            max_buffered_bytes = MAX_PHYSICAL_SOCKET_BUFFERED_BYTES,
            "Closing physical WebSocket at outbound high-water mark"
        );
        return false;
    }
    writer.send(message).await.is_ok()
}

async fn write_message(
    writer: &mut (impl Sink<Message> + Unpin),
    encoder: &FrameEncoder,
    message: LogicalMessage,
) -> bool {
    let Ok(frames) = encoder.encode(message) else {
        return false;
    };
    for frame in frames {
        let message = match frame {
            WireFrame::Text(text) => Message::text(text),
            WireFrame::Binary(bytes) => Message::binary(bytes),
        };
        if !send_physical_frame(writer, message).await {
            return false;
        }
    }
    true
}

async fn outbound_writer(
    mut writer: impl Sink<Message> + Unpin,
    mut frames: OutboundConnectionReceiver,
    restart: watch::Sender<Option<RestartRequest>>,
    shutdown_request: watch::Sender<bool>,
    disconnect_tx: watch::Sender<bool>,
) {
    let mut encoder = FrameEncoder::new(FrameTransportConfig::plain());
    let mut abort = frames.abort_watch();
    loop {
        let frame = tokio::select! {
            biased;
            _ = abort.wait_for(|aborted| *aborted) => break,
            frame = frames.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
        };
        let bytes = frame.byte_len();
        let mut written = None;
        let keep_going = tokio::select! {
            biased;
            _ = abort.wait_for(|aborted| *aborted) => false,
            keep_going = write_outbound_frame(
                &mut writer,
                &mut encoder,
                frame,
                &restart,
                &shutdown_request,
                &mut written,
            ) => keep_going,
        };
        frames.release(bytes);
        if let Some(written) = written {
            let _ = written.send(());
        }
        if !keep_going {
            break;
        }
    }
    let _ = disconnect_tx.send_replace(true);
}

async fn write_outbound_frame(
    writer: &mut (impl Sink<Message> + Unpin),
    encoder: &mut FrameEncoder,
    frame: OutboundFrame,
    restart: &watch::Sender<Option<RestartRequest>>,
    shutdown_request: &watch::Sender<bool>,
    completion: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> bool {
    match frame {
        // One queue item makes the plain hello response and encoder switch atomic.
        OutboundFrame::ServerInfo(text, config) => {
            if !send_physical_frame(writer, Message::text(text)).await {
                return false;
            }
            *encoder = FrameEncoder::new(config);
        }
        OutboundFrame::Host { message, written } => {
            let sent = match message {
                Message::Text(text) => {
                    write_message(writer, encoder, LogicalMessage::Text(text.to_string())).await
                }
                Message::Binary(bytes) => {
                    write_message(writer, encoder, LogicalMessage::Binary(bytes.to_vec())).await
                }
                control => send_physical_frame(writer, control).await,
            };
            if !sent {
                return false;
            }
            let _ = written.send(());
        }
        OutboundFrame::Binary(bytes) => {
            if !write_message(writer, encoder, LogicalMessage::Binary(bytes)).await {
                return false;
            }
        }
        OutboundFrame::BinaryWritten { bytes, written } => {
            if !write_message(writer, encoder, LogicalMessage::Binary(bytes)).await {
                return false;
            }
            // Signalled by the writer loop after the frame's bytes are released.
            *completion = Some(written);
        }
        OutboundFrame::Text(text) => {
            if !write_message(writer, encoder, LogicalMessage::Text(text)).await {
                return false;
            }
        }
        OutboundFrame::ShutdownAck(text) => {
            if !write_message(writer, encoder, LogicalMessage::Text(text)).await {
                return false;
            }
            shutdown_request.send_replace(true);
        }
        OutboundFrame::RestartAck { text, reason } => {
            if !write_message(writer, encoder, LogicalMessage::Text(text)).await {
                return false;
            }
            // An owner can tear down every connection immediately upon notification.
            restart.send_replace(Some(RestartRequest { reason }));
        }
        OutboundFrame::Close { code, reason } => {
            let frame = CloseFrame {
                code: CloseCode::from(code),
                reason: reason.into(),
            };
            let _ = send_physical_frame(writer, Message::Close(Some(frame))).await;
            return false;
        }
    }
    true
}

async fn finish_connection(
    ctx: SessionContext,
    outbound: OutboundSender,
    disconnect_tx: watch::Sender<bool>,
    mut writer_task: JoinHandle<()>,
) {
    let close_queued = outbound.close_was_queued();
    let _ = disconnect_tx.send_replace(true);

    ctx.release_browser_hosts().await;
    drop(ctx);
    drop(outbound);

    let writer_completed = if close_queued {
        time::timeout(SHUTDOWN_SOCKET_CLOSE_GRACE, &mut writer_task)
            .await
            .is_ok()
    } else {
        false
    };
    if !writer_completed {
        writer_task.abort();
        let _ = writer_task.await;
    }
}

fn is_message_too_long(error: &WsError) -> bool {
    matches!(
        error,
        WsError::Capacity(CapacityError::MessageTooLong { .. })
    )
}

tokio::task_local! {
    // Project GitHub RPCs use the program injected at daemon startup.
    pub(crate) static GH_PROGRAM: Arc<PathBuf>;
}

/// The per-connection state the reader loop owns.
struct ConnectionState {
    decoder: FrameDecoder,
    admission: SessionAdmission,
    evict: Option<crate::services::password::Evict>,
    /// The hello waits for the device to prove its key.
    challenge: Option<Challenge>,
    request_tasks: Arc<AsyncMutex<JoinSet<()>>>,
    gh_program: Arc<PathBuf>,
    receipt: u64,
    client: Option<crate::services::clients::Attachment>,
    rights: Option<rights::Rights>,
    uploads: ConnectionUploads,
}

fn via<'a>(services: &'a DaemonServices, ctx: &SessionContext) -> Via<'a> {
    match ctx.peer {
        Peer::Relay | Peer::Hub => Via::Relay,
        Peer::LocalIpc | Peer::Ip(_) => Via::Session(&services.network, ctx.local_endpoint),
    }
}

/// Admits a connection or refuses it. `proof` answers the challenge this sends to a device.
async fn receive_hello(
    message: WSInboundMessage,
    proof: Option<Result<Device, Denied>>,
    connection: &mut ConnectionState,
    server_info: &ServerInfoStatusPayload,
    outbound: &OutboundSender,
    services: &Arc<DaemonServices>,
    ctx: &SessionContext,
) -> bool {
    let WSInboundMessage::Hello {
        ref client_id,
        client_type,
        protocol_version,
        ref capabilities,
        ref auth,
        ref device,
        ref invite,
        ..
    } = message
    else {
        return false;
    };
    let reject = HelloRejections {
        evolvable: capabilities
            .as_ref()
            .and_then(|caps| caps.evolvable_hello_rejection)
            .unwrap_or(false),
        framed: auth.is_some()
            || capabilities
                .as_ref()
                .and_then(|caps| caps.hello_rejection)
                .unwrap_or(false),
        offered: if invite.is_some() {
            "invite"
        } else if device.is_some() {
            "device_key"
        } else if matches!(auth, Some(HelloAuth::Password { .. })) {
            "password"
        } else if matches!(auth, Some(HelloAuth::Plugin { .. })) {
            "plugin"
        } else {
            "unprotected"
        },
    };
    if protocol_version < WS_PROTOCOL_VERSION {
        let refusal = Refusal {
            status: 401,
            reason: "incompatible_protocol".to_owned(),
            message: None,
            action: None,
        };
        reject.send(outbound, services, None, refusal).await;
        return false;
    }
    let client_id = client_id.as_str().trim();
    if client_id.is_empty() {
        send_close(outbound, WS_CLOSE_INVALID_HELLO, "Invalid hello").await;
        return false;
    }
    // The reserved namespace is available only on the corresponding
    // daemon-bound socket. A hello alone never grants plugin identity.
    if client_id.strip_prefix("plugin:") != ctx.plugin_id.as_ref().map(PluginId::as_str) {
        send_close(outbound, WS_CLOSE_INVALID_HELLO, "Invalid plugin clientId").await;
        return false;
    }
    // Before the device has to prove anything: the plugins may know the client already.
    let unknown = proof.is_none()
        && ctx.plugin_id.is_none()
        && connection.admission.hub.is_none()
        && connection.admission.parent.is_none()
        && connection.admission.pre_admitted.is_none();
    let asks_plugins = unknown
        && match auth {
            Some(HelloAuth::Plugin { .. }) => true,
            Some(HelloAuth::Password { .. }) => false,
            // This computer's own credential stays a way in, whatever the plugins say.
            Some(HelloAuth::LocalCredential { token }) => {
                invite.is_none() && !services.matches_local_credential(token)
            }
            None => invite.is_none(),
        };
    let mut authenticated = None;
    if asks_plugins {
        let client = (client_id, client_type);
        let via = via(services, ctx);
        let known = &connection.admission;
        match admission::authenticate(services, known, via, client, auth.as_ref()).await {
            Ok(known) => authenticated = known,
            Err(denied) => {
                reject.deny(outbound, services, denied).await;
                return false;
            }
        }
    }
    let device = match proof {
        Some(Ok(device)) => Some(device),
        Some(Err(denied)) => {
            reject.deny(outbound, services, denied).await;
            return false;
        }
        // Whoever was admitted already has nothing to prove.
        None if authenticated.is_some()
            || connection.admission.parent.is_some()
            || connection.admission.hub.is_some()
            || ctx.plugin_id.is_some()
            || matches!(auth, Some(HelloAuth::LocalCredential { .. })) =>
        {
            None
        }
        None => {
            let named = device.as_deref().filter(|_| {
                connection.admission.pre_admitted.is_none()
                    || matches!(auth, Some(HelloAuth::Password { .. }))
            });
            if let Some(named) = named {
                let able = capabilities
                    .as_ref()
                    .and_then(|caps| caps.extra.get(DEVICE_AUTH_CAPABILITY))
                    == Some(&Value::Bool(true));
                let named = named.clone();
                match Challenge::new(message, &named, client_type, able) {
                    Ok(challenge) => {
                        let frame = challenge.frame(services);
                        connection.challenge = Some(challenge);
                        return send_outbound(outbound, &frame).await;
                    }
                    Err(denied) => {
                        reject.deny(outbound, services, denied).await;
                        return false;
                    }
                }
            }
            None
        }
    };
    let WSInboundMessage::Hello {
        client_id,
        client_info,
        app_version,
        capabilities,
        auth,
        session_permissions,
        routed,
        producer,
        host_link,
        invite,
        ..
    } = message
    else {
        return false;
    };
    let client_id = client_id.as_str().trim();
    let evict = connection
        .evict
        .take()
        .expect("only the first hello registers");
    let id = ctx.connection_id();
    let key =
        |method, principal: &_| crate::services::clients::Key::new(method, client_id, principal);
    let mut known_limits = Limits::default();
    let (method, principal, current) =
        if let Some((parent, method, principal)) = connection.admission.parent.clone() {
            let key = key(method, &principal);
            let password = &services.password;
            let current = password.register_child(parent, id, key, method, evict);
            (method, principal, current)
        } else {
            let admitted = if ctx.plugin_id.is_some() {
                Ok(admission::Admitted {
                    method: AuthMethod::Plugin,
                    principal: Principal::owner(None),
                    hash: None,
                })
            } else if let Some(account_id) = connection.admission.hub.take() {
                Ok(admission::Admitted {
                    method: AuthMethod::Hub,
                    principal: Principal {
                        account_id,
                        device: None,
                    },
                    hash: None,
                })
            } else if let Some((admitted, limits)) = authenticated {
                known_limits = limits;
                Ok(admitted)
            } else {
                let offer = Offer {
                    pre_admitted: connection.admission.pre_admitted.take(),
                    auth,
                    invite,
                    relay: ctx.peer == Peer::Relay,
                };
                admission::resolve(services, offer, device).await
            };
            let admission::Admitted {
                method,
                principal,
                hash,
            } = match admitted {
                Ok(admitted) => admitted,
                Err(denied) => {
                    reject.deny(outbound, services, denied).await;
                    return false;
                }
            };
            let key = key(method, &principal);
            let password = &services.password;
            let relay = ctx.peer == Peer::Relay;
            let current = password.register(id, key, method, relay, hash.as_deref(), evict);
            (method, principal, current)
        };
    let account = match method {
        AuthMethod::Hub => services.hub.account(&principal.account_id),
        _ => services.password.access.account(&principal.account_id),
    };
    let Some(account) = account.filter(|_| current) else {
        // The password or the account changed in the meantime.
        let reason = match method {
            AuthMethod::Password | AuthMethod::HeaderBearer => "incorrect_password",
            AuthMethod::DeviceKey | AuthMethod::PluginAccount => "invalid_credential",
            _ if services.password.configured() => "password_required",
            _ => "auth_required",
        };
        let refusal = Refusal {
            status: 401,
            reason: reason.to_owned(),
            message: None,
            action: None,
        };
        reject
            .send(outbound, services, Some(method.name()), refusal)
            .await;
        return false;
    };
    let ceiling = permission_ceiling(server_info, session_permissions.as_deref());
    let grant = Grant::new(ceiling, account.permissions.clone());
    let permissions = grant.permissions();
    let resumed = services.clients.resumable(&key(method, &principal));
    let was_resumed = resumed.is_some();
    let (session_id, session_limits) = resumed.unzip();
    // The plugins themselves never wait for each other to connect. The local credential
    // stays a way in when a plugin locks everyone out.
    let admission = if matches!(method, AuthMethod::Plugin | AuthMethod::LocalCredential) {
        Admission::unlimited(permissions)
    } else {
        let device = principal.device.as_ref();
        let credential_id = device.and_then(|device| {
            let access = &services.password.access;
            access.credential(&principal.account_id, &device.public_key_b64)
        });
        let admitted = services.plugin.admit(
            via(services, ctx),
            Connecting {
                account: Caller::account(account.clone()).connected_from(ctx.peer),
                method,
                credential_id,
                session_id,
            },
            Admission::unlimited(permissions).resume(known_limits),
        );
        match admitted.await {
            Ok(admission) => admission.resume(session_limits.unwrap_or_default()),
            Err(refusal) => {
                reject
                    .send(outbound, services, Some(method.name()), refusal)
                    .await;
                return false;
            }
        }
    };
    let Admission {
        permissions: negotiated_permissions,
        limits,
    } = admission.resume(std::mem::take(&mut connection.admission.limits));
    let mut info = server_info.clone();
    if method != AuthMethod::Plugin {
        info.source_id = Some(principal.account_id.clone());
    }
    ctx.set_principal(principal, Arc::clone(&services.password.access));
    ctx.set_auth_method(method);
    ctx.set_client_id(client_id.to_owned());
    ctx.set_owned_subscriptions(
        capabilities
            .as_ref()
            .and_then(|caps| caps.extra.get(OWNED_SUBSCRIPTIONS_CAPABILITY))
            == Some(&Value::Bool(true)),
    );
    set_delivery_capabilities(ctx, capabilities.as_deref());
    ctx.set_grant(Arc::new(grant));
    let config = FrameTransportConfig {
        chunking: capabilities
            .as_ref()
            .and_then(|caps| caps.binary_chunking_v1)
            == Some(true),
        codec: select_frame_codec(
            server_info
                .features
                .as_ref()
                .and_then(|features| features.frame_codecs.as_deref())
                .unwrap_or_default(),
            capabilities
                .as_ref()
                .and_then(|caps| caps.frame_codecs.as_deref())
                .unwrap_or_default(),
        ),
        max_frame_bytes: DAEMON_OUTBOUND_FRAME_BYTES,
        ..FrameTransportConfig::plain()
    };
    let server_info = encode_server_info(
        server_info,
        &negotiated_permissions,
        services.password.configured(),
        ctx.hosts.hello(&info, routed, producer),
        ctx.current_account(),
    );
    let link = connection.admission.parent.is_none() && host_link == Some(true);
    let Some(attachment) = services.password.attach(
        ctx,
        crate::services::clients::Identity {
            client_id: client_id.to_owned(),
            via_session_id: connection.admission.via_session_id.take(),
            host_link: link,
            client_type,
            client_info,
            app_version,
            peer: ctx.peer,
            user_agent: connection.admission.headers.remove("user-agent"),
            permissions: negotiated_permissions,
            limits,
        },
    ) else {
        return false;
    };
    connection.client = Some(attachment);
    connection.rights = rights::Rights::of(ctx, link);
    ctx.guard_scope(services);
    services.plugin.admitted(ctx, was_resumed);
    // Queue server_info before a concurrent observer can send this
    // connection its initial checkout snapshot.
    let send_hello = outbound.send_server_info(server_info, config.clone());
    if !services
        .agent
        .register_agent_event_connection(ctx, send_hello)
        .await
    {
        return false;
    }
    if let Some(daemon_id) = services.hub.session_daemon_id(ctx) {
        services.agent.observe_executions(ctx, daemon_id).await;
    }
    connection.decoder = FrameDecoder::new(config);
    if !ctx.owned_subscriptions()
        && ctx.has_any_permission(&[DaemonPermission::WorkspaceWrite])
        && let Some(value) = capabilities
            .as_ref()
            .and_then(|caps| caps.browser_host.as_ref())
        && let Ok(host) =
            serde_json::from_value::<paseo_protocol::BrowserHostCapability>(value.clone())
    {
        services
            .browser
            .register(
                ctx,
                host.into_request(uuid::Uuid::new_v4().to_string()),
                false,
            )
            .await;
    }
    services.workspace.register_script_source(ctx);
    services.workspace.register_setup_source(
        ctx,
        capabilities
            .as_ref()
            .and_then(|caps| caps.extra.get("workspace_setup_observation"))
            == Some(&Value::Bool(true)),
        capabilities
            .as_ref()
            .and_then(|caps| caps.extra.get("workspace_setup_blocked"))
            == Some(&Value::Bool(true)),
    );
    services.agent.bind_provider_events(&services.events);
    let checkout = ctx.receives_implicit_checkout_updates();
    // Legacy sources also receive daemon_config_changed and plugin statuses without a subscription.
    if !ctx.owned_subscriptions()
        || ctx.receives_implicit_project_updates()
        || ctx.receives_implicit_provider_updates()
        || checkout
    {
        services.events.register(ctx);
    }
    if checkout {
        services.workspace.kick_observer();
    }
    true
}

async fn handle_text_message(
    text: &str,
    connection: &mut ConnectionState,
    server_info: &ServerInfoStatusPayload,
    outbound: &OutboundSender,
    services: &Arc<DaemonServices>,
    ctx: &SessionContext,
) -> bool {
    let inbound = read_ws_inbound(text).map(|read| {
        if !read.skipped.is_empty() {
            let value = serde_json::from_str::<Value>(text).ok();
            let kind = value
                .as_ref()
                .and_then(|v| v.pointer("/message/type").or_else(|| v.get("type")))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let skipped = read
                .skipped
                .iter()
                .map(|path| {
                    path.iter()
                        .map(|segment| match segment {
                            WirePathSegment::Key(key) => key.clone(),
                            WirePathSegment::Index(index) => index.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(".")
                })
                .collect::<Vec<_>>();
            tracing::warn!(
                msgType = kind,
                ?skipped,
                "Skipped message elements this daemon does not recognize"
            );
        }
        read.data
    });
    match inbound {
        Ok(hello @ WSInboundMessage::Hello { .. }) => {
            if connection.client.is_some() || connection.challenge.is_some() {
                send_close(outbound, WS_CLOSE_INVALID_HELLO, "Unexpected hello").await;
                return false;
            }
            let hello = receive_hello(
                hello,
                None,
                connection,
                server_info,
                outbound,
                services,
                ctx,
            );
            Box::pin(hello).await
        }
        Ok(WSInboundMessage::HelloProof { signature_b64, .. }) => {
            let Some(challenge) = connection.challenge.take() else {
                send_close(outbound, WS_CLOSE_INVALID_HELLO, "Unexpected hello.proof").await;
                return false;
            };
            let proof = challenge.answered(services, &signature_b64).then_some(());
            let proof = proof.map(|()| challenge.device).ok_or_else(|| {
                Denied::refused(
                    "invalid_credential",
                    "Device signature verification failed",
                    "device_key",
                )
            });
            let hello = receive_hello(
                challenge.hello,
                Some(proof),
                connection,
                server_info,
                outbound,
                services,
                ctx,
            );
            Box::pin(hello).await
        }
        Ok(WSInboundMessage::Ping) => {
            if connection.client.is_none() {
                send_close(
                    outbound,
                    WS_CLOSE_INVALID_HELLO,
                    "Session message before hello",
                )
                .await;
                return false;
            }
            send_outbound(outbound, &WSOutboundMessage::Pong).await
        }
        Ok(WSInboundMessage::RecordingState { .. }) => {
            if connection.client.is_none() {
                send_close(
                    outbound,
                    WS_CLOSE_INVALID_HELLO,
                    "Session message before hello",
                )
                .await;
                return false;
            }
            true
        }
        Ok(WSInboundMessage::Session { message }) => {
            if connection.client.is_none() {
                send_close(
                    outbound,
                    WS_CLOSE_INVALID_HELLO,
                    "Session message before hello",
                )
                .await;
                return false;
            }
            // An upload is registered before the next frame is read: its binary frames follow
            // the request immediately and must find it (upstream begins it synchronously).
            if let SessionInboundMessage::FileUpload(request) = &message
                && ctx.allows_inbound(&message)
            {
                if let Err(reason) = crate::router::check_scope(ctx, &message).await {
                    crate::router::send_scope_denied(services, ctx, &message, reason).await;
                    return true;
                }
                connection.uploads.begin(request).await;
                return true;
            }
            connection.receipt += 1;
            let request_ctx = ctx.for_request(connection.receipt);
            // Claim the daemon-owned operation synchronously, so a following undo
            // always queues behind the archive, even on a multithreaded runtime.
            if matches!(
                message,
                SessionInboundMessage::ArchiveWorkspace { .. }
                    | SessionInboundMessage::WorkspaceArchiveUndo { .. }
                    // Presence and push registration must follow socket order.
                    | SessionInboundMessage::ClientHeartbeat(_)
                    | SessionInboundMessage::RegisterPushToken { .. }
                    | SessionInboundMessage::PushUnregister { .. }
                    // Terminal input and stream releases keep socket order with each
                    // other and with binary terminal frames.
                    | SessionInboundMessage::TerminalInput(_)
                    | SessionInboundMessage::UnsubscribeTerminal(_)
                    | SessionInboundMessage::UnsubscribeTerminals(_)
                    // Preserve ordering with binary frames and scope cancellation.
                    | SessionInboundMessage::HostsRouteOpen(_)
                    | SessionInboundMessage::HostsLinkOpen(_)
                    | SessionInboundMessage::HostsRouteFrame(_)
                    | SessionInboundMessage::HostsRouteClose(_)
            ) {
                crate::router::dispatch(Arc::clone(services), request_ctx, message).await;
                return true;
            }
            // Socket teardown retires replies, but admitted mutations belong to the daemon.
            let mut requests = connection.request_tasks.lock().await;
            while requests.try_join_next().is_some() {}
            requests.spawn(GH_PROGRAM.scope(
                Arc::clone(&connection.gh_program),
                crate::router::dispatch(Arc::clone(services), request_ctx, message),
            ));
            true
        }
        Err(error) => {
            if connection.client.is_none() {
                send_close(outbound, WS_CLOSE_INVALID_HELLO, "Invalid hello").await;
                false
            } else {
                send_invalid_message_error(ctx, text, &error.message).await
            }
        }
    }
}

async fn send_invalid_message_error(ctx: &SessionContext, text: &str, decode_error: &str) -> bool {
    let (request_id, request_type, session_wrapped) = extract_session_request_info(text);
    // The typed append codec rejects an invalid item tag or version before dispatch.
    if session_wrapped
        && let (Some(id), Some("agent.timeline.append.request")) =
            (request_id.as_deref(), request_type.as_deref())
    {
        ctx.send_handler_error(id, "agent.timeline.append.request", decode_error)
            .await;
        return true;
    }
    let outbound = &ctx.outbound();
    let unknown_schema = session_wrapped && request_id.is_some();
    let error = if unknown_schema {
        format!(
            "Unknown request, try upgrading the daemon (currently v{})",
            env!("CARGO_PKG_VERSION")
        )
    } else {
        format!("Invalid message: {decode_error}")
    };
    let code = if unknown_schema {
        "unknown_schema"
    } else {
        "invalid_message"
    };
    if let Some(request_id) = request_id {
        let response = WSOutboundMessage::Session {
            message: SessionOutboundMessage::RpcError {
                payload: Box::new(RpcErrorPayload {
                    request_id,
                    request_type,
                    error,
                    code: Some(code.to_owned()),
                }),
            },
        };
        return send_outbound(outbound, &response).await;
    }

    let response = serde_json::json!({
        "type": "session",
        "message": {
            "type": "status",
            "payload": {
                "status": "error",
                "message": error,
            },
        },
    });
    outbound.send_text(response.to_string()).await
}

fn extract_session_request_info(text: &str) -> (Option<String>, Option<String>, bool) {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(text) else {
        return (None, None, false);
    };
    if root.get("type").and_then(|value| value.as_str()) == Some("session")
        && let Some(message) = root.get("message").and_then(|value| value.as_object())
    {
        let request_id = if message.get("type").and_then(Value::as_str)
            == Some("browser.automation.execute.response")
        {
            message
                .get("payload")
                .and_then(|payload| payload.get("requestId"))
        } else {
            message.get("requestId")
        }
        .and_then(|value| value.as_str())
        .map(|value| value.to_owned());
        let request_type = message
            .get("type")
            .and_then(|value| value.as_str())
            .map(|value| value.to_owned());
        return (request_id, request_type, true);
    }
    let request_id = root
        .get("requestId")
        .and_then(|value| value.as_str())
        .map(|value| value.to_owned());
    let request_type = root
        .get("type")
        .and_then(|value| value.as_str())
        .map(|value| value.to_owned());
    (request_id, request_type, false)
}

async fn send_outbound(outbound: &OutboundSender, message: &WSOutboundMessage) -> bool {
    let text = encode_ws_outbound(message).expect("protocol outbound values serialize");
    outbound.send_text(text).await
}

async fn send_close(outbound: &OutboundSender, code: u16, reason: &'static str) {
    let _ = outbound.send_close(code, reason).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::{iso8601_utc_from_unix_ms, outbound_channel};
    use std::fs;

    mod pr_write_capabilities {
        use super::*;

        #[test]
        fn server_advertises_tea_writes() {
            let info = build_server_info(&StartupLock {
                local_credential: String::new(),
                machine_kind: None,
                lock_started_at: String::new(),
                server_id: "test".into(),
                hostname: "localhost".into(),
                desktop_managed: false,
            });
            let writes = info.capabilities.unwrap().pull_request_writes.unwrap();
            for forge in ["gitea", "forgejo"] {
                assert_ne!(writes.get(forge), Some(&false));
            }
        }
    }

    #[test]
    fn server_advertises_nested_provider_subagents() {
        let info = build_server_info(&StartupLock {
            local_credential: String::new(),
            machine_kind: None,
            lock_started_at: String::new(),
            server_id: "test".into(),
            hostname: "localhost".into(),
            desktop_managed: false,
        });
        let features = info.features.unwrap();
        assert_eq!(features["providerSubagents"], true);
        assert_eq!(features["providerSubagentNesting"], true);
    }

    #[test]
    fn agent_send_negotiates_provenance_and_active_turn_behaviors() {
        let info = build_server_info(&StartupLock {
            local_credential: String::new(),
            machine_kind: None,
            lock_started_at: String::new(),
            server_id: "test".into(),
            hostname: "localhost".into(),
            desktop_managed: false,
        });
        let features = info.features.unwrap();
        assert_eq!(features["agentMessageProvenance"], Value::Bool(true));
        assert_eq!(features["agentActiveTurnBehaviors"], Value::Bool(true));
        assert_eq!(features["nonAgentMessageQueue"], Value::Bool(true));
        assert_eq!(features["agentMessageQueue"], Value::Bool(true));
        assert_eq!(features["agentMessageBatching"], Value::Bool(true));

        for (hello, expected) in [
            ("null", false),
            ("{}", false),
            (r#"{"agent_active_turn_behaviors":false}"#, false),
            (r#"{"agent_active_turn_behaviors":true}"#, true),
        ] {
            let (_, disconnect) = watch::channel(false);
            let (outbound, _) = outbound_channel(1, disconnect.clone());
            let ctx = SessionContext::new(1, outbound, disconnect);
            let handler = ctx.clone();
            let capabilities: Option<_> = serde_json::from_str(hello).unwrap();
            set_delivery_capabilities(&ctx, capabilities.as_ref());
            assert_eq!(handler.supports_agent_active_turn_behaviors(), expected);
        }
    }

    fn listen_error(listen: &str) -> DaemonError {
        listener::parse(listen).expect_err("listen target must be rejected")
    }

    fn assert_unsupported(listen: &str, needle: &str) {
        match listen_error(listen) {
            DaemonError::UnsupportedListen {
                listen: reported,
                reason,
            } => {
                assert_eq!(reported, listen);
                assert!(
                    reason.contains(needle),
                    "reason for `{listen}` should mention `{needle}`: {reason}"
                );
            }
            other => panic!("expected unsupported listen for `{listen}`, got {other:?}"),
        }
    }

    fn assert_invalid(listen: &str, needle: &str) {
        match listen_error(listen) {
            DaemonError::InvalidListen {
                listen: reported,
                reason,
            } => {
                assert_eq!(reported, listen);
                assert!(
                    reason.contains(needle),
                    "reason for `{listen}` should mention `{needle}`: {reason}"
                );
            }
            other => panic!("expected invalid listen for `{listen}`, got {other:?}"),
        }
    }

    #[test]
    fn tcp_listen_targets_are_accepted_and_extras_deduplicated() {
        for target in [
            "127.0.0.1:6767",
            "[::1]:0",
            "localhost:7000",
            "0",
            "0.0.0.0:0",
            "example:0",
        ] {
            assert!(listener::parse(target).is_ok(), "{target}");
        }
        let (_, extras) = listener::parse("0, example:1234, example:1234").unwrap();
        assert_eq!(extras, ["example:1234"]);
        #[cfg(not(windows))]
        assert_unsupported("pipe://paseo", "Windows named pipe listen targets");
        #[cfg(windows)]
        assert!(listener::parse(r"pipe://\\.\pipe\paseo").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn unix_listen_targets_are_accepted() {
        for target in ["unix:///tmp/paseo.sock", "/tmp/paseo.sock", "~/paseo.sock"] {
            assert!(listener::parse(target).is_ok(), "{target}");
        }
    }

    #[test]
    fn malformed_listen_values_are_invalid_not_unsupported() {
        assert_invalid("", "Invalid listen string");
        assert_invalid("not-a-listener", "Invalid listen string");
        assert_invalid("127.0.0.1:", "Invalid port in listen string");
        assert_invalid("127.0.0.1:6767,nope", "Invalid listen string: nope");
        assert_invalid(
            "127.0.0.1:6767,example:0",
            "Invalid extra TCP listen address",
        );
        assert_invalid("127.0.0.1:70000", "invalid TCP port 70000");
        assert_invalid("127.0.0.1:-1", "invalid TCP port -1");
        assert!(
            listen_error("127.0.0.1:")
                .to_string()
                .starts_with("invalid daemon listen target `127.0.0.1:`")
        );
        #[cfg(not(windows))]
        assert!(
            listen_error("pipe://paseo")
                .to_string()
                .starts_with("unsupported daemon listen target `pipe://paseo`")
        );
    }

    #[test]
    fn iso8601_conversion_formats_epoch_and_leap_day() {
        assert_eq!(iso8601_utc_from_unix_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso8601_utc_from_unix_ms(951_782_400_000),
            "2000-02-29T00:00:00.000Z"
        );
    }

    #[test]
    fn production_websocket_config_uses_100_mib_message_and_frame_limits() {
        let config = websocket_config();
        assert_eq!(MAX_WEBSOCKET_MESSAGE_BYTES, 100 * 1024 * 1024);
        assert_eq!(config.max_message_size, Some(MAX_WEBSOCKET_MESSAGE_BYTES));
        assert_eq!(config.max_frame_size, Some(MAX_WEBSOCKET_MESSAGE_BYTES));
    }

    #[test]
    fn javascript_trim_removes_unicode_whitespace_and_bom() {
        assert_eq!(
            trim_javascript_whitespace("\u{feff}\u{3000}srv_test\u{2028}\u{feff}"),
            "srv_test"
        );
        assert_eq!(trim_javascript_whitespace("\u{feff}\u{2007}\u{feff}"), "");
    }

    #[cfg(unix)]
    #[test]
    fn mode_zero_existing_server_id_is_repaired_preserved_and_returned() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        fs::write(&path, "srv_existing\n").expect("seed server-id");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))
            .expect("make server-id unreadable");

        let server_id = get_or_create_server_id_with_env(home.path(), None);

        assert_eq!(server_id, "srv_existing");
        assert_eq!(
            fs::read_to_string(&path).expect("preserved server-id"),
            "srv_existing\n"
        );
        assert_eq!(
            fs::metadata(&path)
                .expect("server-id metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn empty_existing_server_id_is_not_overwritten() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        fs::write(&path, "").expect("seed empty server-id");

        let server_id = get_or_create_server_id_with_env(home.path(), None);

        assert!(server_id.starts_with("srv_"));
        assert!(fs::read(&path).expect("preserved server-id").is_empty());
    }

    #[test]
    fn invalid_utf8_existing_server_id_is_not_overwritten() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        fs::write(&path, [0xff_u8, 0xfe, 0xfd]).expect("seed invalid server-id");

        let server_id = get_or_create_server_id_with_env(home.path(), None);

        assert!(server_id.starts_with("srv_"));
        assert_eq!(
            fs::read(&path).expect("preserved server-id").as_slice(),
            &[0xff_u8, 0xfe, 0xfd][..]
        );
    }

    #[test]
    fn private_creation_refuses_to_replace_an_existing_server_id_file() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        fs::write(&path, "srv_existing\n").expect("seed server-id");

        let error = write_new_private_file_atomic(&path, "srv_replacement\n")
            .expect_err("creation must not replace an existing server-id");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&path).expect("preserved server-id"),
            "srv_existing\n"
        );
    }

    #[test]
    fn already_exists_persist_failure_rereads_a_valid_concurrent_server_id() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        fs::write(&path, "srv_concurrent\n").expect("seed concurrent server-id");

        let server_id = server_id_after_persist_failure(
            &path,
            "srv_created",
            io::Error::new(io::ErrorKind::AlreadyExists, "server-id already exists"),
        );

        assert_eq!(server_id, "srv_concurrent");
    }

    #[test]
    fn bom_prefixed_server_id_is_normalized_without_rewriting_the_file() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        let contents = "\u{feff}\u{00a0}srv_bom\n\u{feff}";
        fs::write(&path, contents).expect("seed BOM server-id");

        let server_id = get_or_create_server_id_with_env(home.path(), None);

        assert_eq!(server_id, "srv_bom");
        assert_eq!(
            fs::read_to_string(&path).expect("preserved server-id"),
            contents
        );
    }

    #[test]
    fn bom_only_server_id_is_not_returned_or_overwritten() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        let contents = "\u{feff}\n";
        fs::write(&path, contents).expect("seed BOM-only server-id");

        let server_id = get_or_create_server_id_with_env(home.path(), None);

        assert!(server_id.starts_with("srv_"));
        assert_eq!(
            fs::read_to_string(&path).expect("preserved server-id"),
            contents
        );
    }

    #[test]
    fn env_override_is_javascript_trimmed_and_persisted_when_the_file_is_absent() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");

        let server_id = get_or_create_server_id_with_env(
            home.path(),
            Some("\u{feff}\u{3000}srv_env\u{2028}\u{feff}"),
        );

        assert_eq!(server_id, "srv_env");
        assert_eq!(
            fs::read_to_string(home.path().join("server-id")).expect("persisted server-id"),
            "srv_env\n"
        );
    }

    #[test]
    fn bom_only_env_override_is_ignored() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        fs::write(&path, "srv_file\n").expect("seed server-id");

        let server_id = get_or_create_server_id_with_env(home.path(), Some("\u{feff}\n"));

        assert_eq!(server_id, "srv_file");
    }

    #[cfg(unix)]
    #[test]
    fn env_override_with_an_existing_file_only_repairs_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");
        fs::write(&path, "srv_file\n").expect("seed server-id");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .expect("loosen server-id permissions");

        let server_id = get_or_create_server_id_with_env(home.path(), Some("srv_env"));

        assert_eq!(server_id, "srv_env");
        assert_eq!(
            fs::read_to_string(&path).expect("preserved server-id"),
            "srv_file\n"
        );
        assert_eq!(
            fs::metadata(&path)
                .expect("server-id metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn absent_server_id_is_created_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let path = home.path().join("server-id");

        let server_id = get_or_create_server_id_with_env(home.path(), None);

        assert!(server_id.starts_with("srv_"));
        assert_eq!(
            fs::read_to_string(&path).expect("persisted server-id"),
            format!("{server_id}\n")
        );
        assert_eq!(
            fs::metadata(&path)
                .expect("server-id metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn physical_socket_high_water_allows_limit_and_rejects_next_byte() {
        let limit = 64;
        assert!(physical_socket_has_capacity(0, limit, limit));
        assert!(physical_socket_has_capacity(limit, 0, limit));
        assert!(physical_socket_has_capacity(limit - 1, 1, limit));
        assert!(!physical_socket_has_capacity(limit, 1, limit));
        assert!(!physical_socket_has_capacity(1, limit, limit));
        assert!(!physical_socket_has_capacity(0, limit + 1, limit));
        assert!(!physical_socket_has_capacity(usize::MAX, 1, limit));
        assert_eq!(MAX_PHYSICAL_SOCKET_BUFFERED_BYTES, 64 * 1024 * 1024);
    }

    #[tokio::test]
    async fn outbound_writer_keeps_frame_bytes_charged_until_write_completes() {
        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, receiver) = crate::router::outbound_connection_channel(10, disconnect_rx);
        let write_started = Arc::new(tokio::sync::Notify::new());
        let write_gate = Arc::new(tokio::sync::Notify::new());
        let sink = Box::pin({
            let write_started = Arc::clone(&write_started);
            let write_gate = Arc::clone(&write_gate);
            futures_util::sink::unfold((), move |(), message: Message| {
                let write_started = Arc::clone(&write_started);
                let write_gate = Arc::clone(&write_gate);
                Box::pin(async move {
                    let _ = message;
                    write_started.notify_one();
                    write_gate.notified().await;
                    Ok::<_, io::Error>(())
                })
            })
        });
        let (restart, _) = watch::channel(None);
        let (shutdown_request, _) = watch::channel(false);
        let task = tokio::spawn(outbound_writer(
            sink,
            receiver,
            restart,
            shutdown_request,
            disconnect_tx,
        ));

        assert!(outbound.send_text("0123456789".into()).await);
        write_started.notified().await;
        assert_eq!(outbound.queued_bytes(), 10);
        // The in-flight frame still owns the whole budget, so one more frame
        // overflows and fails the connection instead of waiting for the socket.
        assert!(!outbound.send_text("x".into()).await);
        assert!(!outbound.send_text("x".into()).await);
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("failed connection writer exits")
            .expect("writer task completed");
    }

    #[tokio::test]
    async fn outbound_writer_closes_at_physical_high_water_across_queued_frames() {
        // Scaled-down copy of the 64 MiB physical high-water: every frame fits
        // on its own, but the backlog behind a stalled write does not.
        const PHYSICAL_LIMIT_BYTES: usize = 15;
        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, receiver) = crate::router::outbound_connection_channel_with_physical_limit(
            1024,
            PHYSICAL_LIMIT_BYTES,
            disconnect_rx.clone(),
        );
        let write_started = Arc::new(tokio::sync::Notify::new());
        let write_gate = Arc::new(tokio::sync::Notify::new());
        let sink = Box::pin({
            let write_started = Arc::clone(&write_started);
            let write_gate = Arc::clone(&write_gate);
            futures_util::sink::unfold((), move |(), message: Message| {
                let write_started = Arc::clone(&write_started);
                let write_gate = Arc::clone(&write_gate);
                Box::pin(async move {
                    let _ = message;
                    write_started.notify_one();
                    write_gate.notified().await;
                    Ok::<_, io::Error>(())
                })
            })
        });
        let (restart, _) = watch::channel(None);
        let (shutdown_request, _) = watch::channel(false);
        let task = tokio::spawn(outbound_writer(
            sink,
            receiver,
            restart,
            shutdown_request,
            disconnect_tx,
        ));

        assert!(outbound.send_text("0123456789".into()).await);
        write_started.notified().await;
        // The writer is stuck on the first frame and still owns its bytes.
        assert!(outbound.send_text("01234".into()).await);
        assert_eq!(outbound.queued_bytes(), 15);
        // 15 + 1 exceeds the high-water even though each frame is under it.
        assert!(!outbound.send_text("x".into()).await);
        assert!(!outbound.send_text("x".into()).await);
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("high-water failure aborts the stalled write")
            .expect("writer task completed");
        assert!(*disconnect_rx.borrow());
    }

    #[tokio::test]
    async fn outbound_writer_releases_frame_bytes_after_write_completes() {
        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, receiver) = crate::router::outbound_connection_channel(10, disconnect_rx);
        let write_started = Arc::new(tokio::sync::Notify::new());
        let write_gate = Arc::new(tokio::sync::Notify::new());
        let (written_tx, mut written_rx) = mpsc::unbounded_channel::<Message>();
        let sink = Box::pin({
            let write_started = Arc::clone(&write_started);
            let write_gate = Arc::clone(&write_gate);
            let written_tx = written_tx.clone();
            futures_util::sink::unfold((), move |(), message: Message| {
                let write_started = Arc::clone(&write_started);
                let write_gate = Arc::clone(&write_gate);
                let written_tx = written_tx.clone();
                Box::pin(async move {
                    write_started.notify_one();
                    write_gate.notified().await;
                    let _ = written_tx.send(message);
                    Ok::<_, io::Error>(())
                })
            })
        });
        let (restart, _) = watch::channel(None);
        let (shutdown_request, _) = watch::channel(false);
        let task = tokio::spawn(outbound_writer(
            sink,
            receiver,
            restart,
            shutdown_request,
            disconnect_tx,
        ));

        assert!(outbound.send_text("0123456789".into()).await);
        write_started.notified().await;
        assert_eq!(outbound.queued_bytes(), 10);
        write_gate.notify_one();
        let first = time::timeout(Duration::from_secs(1), written_rx.recv())
            .await
            .expect("first write completes")
            .expect("written message");
        assert!(matches!(first, Message::Text(_)));
        for _ in 0..200 {
            if outbound.queued_bytes() == 0 {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(outbound.queued_bytes(), 0);

        // The budget is available again once the writer finished the frame.
        assert!(outbound.send_text("abcdefghij".into()).await);
        write_started.notified().await;
        write_gate.notify_one();
        let second = time::timeout(Duration::from_secs(1), written_rx.recv())
            .await
            .expect("second write completes")
            .expect("written message");
        assert!(matches!(second, Message::Text(_)));

        drop(outbound);
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("writer exits after the channel closes")
            .expect("writer task completed");
    }

    #[tokio::test]
    async fn send_binary_and_wait_resolves_after_the_frame_is_written_and_released() {
        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, receiver) = crate::router::outbound_connection_channel(1024, disconnect_rx);
        let write_started = Arc::new(tokio::sync::Notify::new());
        let write_gate = Arc::new(tokio::sync::Notify::new());
        let sink = Box::pin({
            let write_started = Arc::clone(&write_started);
            let write_gate = Arc::clone(&write_gate);
            futures_util::sink::unfold((), move |(), message: Message| {
                let write_started = Arc::clone(&write_started);
                let write_gate = Arc::clone(&write_gate);
                Box::pin(async move {
                    let _ = message;
                    write_started.notify_one();
                    write_gate.notified().await;
                    Ok::<_, io::Error>(())
                })
            })
        });
        let (restart, _) = watch::channel(None);
        let (shutdown_request, _) = watch::channel(false);
        let task = tokio::spawn(outbound_writer(
            sink,
            receiver,
            restart,
            shutdown_request,
            disconnect_tx,
        ));

        let sender = tokio::spawn({
            let outbound = outbound.clone();
            async move { outbound.send_binary_and_wait(vec![1, 2, 3, 4]).await }
        });
        write_started.notified().await;
        assert!(!sender.is_finished(), "must wait for the socket write");
        assert_eq!(outbound.queued_bytes(), 4);
        write_gate.notify_one();
        let sent = time::timeout(Duration::from_secs(1), sender)
            .await
            .expect("send completes after the write")
            .expect("sender task completed");
        assert!(sent);
        assert_eq!(
            outbound.queued_bytes(),
            0,
            "bytes are released before waking"
        );

        drop(outbound);
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("writer exits after the channel closes")
            .expect("writer task completed");
    }

    #[tokio::test]
    async fn send_binary_and_wait_returns_false_when_the_connection_fails_mid_write() {
        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        let (outbound, receiver) = crate::router::outbound_connection_channel(10, disconnect_rx);
        let write_started = Arc::new(tokio::sync::Notify::new());
        let write_gate = Arc::new(tokio::sync::Notify::new());
        let sink = Box::pin({
            let write_started = Arc::clone(&write_started);
            let write_gate = Arc::clone(&write_gate);
            futures_util::sink::unfold((), move |(), message: Message| {
                let write_started = Arc::clone(&write_started);
                let write_gate = Arc::clone(&write_gate);
                Box::pin(async move {
                    let _ = message;
                    write_started.notify_one();
                    write_gate.notified().await;
                    Ok::<_, io::Error>(())
                })
            })
        });
        let (restart, _) = watch::channel(None);
        let (shutdown_request, _) = watch::channel(false);
        let task = tokio::spawn(outbound_writer(
            sink,
            receiver,
            restart,
            shutdown_request,
            disconnect_tx,
        ));

        let sender = tokio::spawn({
            let outbound = outbound.clone();
            async move { outbound.send_binary_and_wait(vec![0; 10]).await }
        });
        write_started.notified().await;
        assert!(!sender.is_finished(), "must wait for the socket write");
        // Over the limit while the in-flight frame still owns the budget:
        // the connection fails and the waiting sender unblocks with false.
        assert!(!outbound.send_text("x".into()).await);
        let sent = time::timeout(Duration::from_secs(1), sender)
            .await
            .expect("connection failure unblocks the waiter")
            .expect("sender task completed");
        assert!(!sent);
        time::timeout(Duration::from_secs(1), task)
            .await
            .expect("failed writer exits")
            .expect("writer task completed");
    }
}
