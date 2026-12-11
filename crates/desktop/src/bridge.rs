//! Desktop daemon bridge running all network and daemon lifecycle work off the UI thread.
//!
//! The bridge owns one OS thread with a small tokio runtime. The UI sends commands through a
//! standard-library channel and receives UI-ready snapshots through another; every emitted event
//! invokes the Rune waker supplied by `AppSpec::setup`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use paseo_client::{
    ClientIdentity, DaemonClient, daemon_not_running, new_request_id, normalize_host_target,
    read_running_lock, resolve_home,
};
use paseo_core::{
    TIMELINE_SCHEMA, TimelineFetchDirection, TimelineFetchOptions, TimelineScope,
    create_sqlite_timeline_backend, open_paseo_database, read_persisted_config,
};
use paseo_daemon::{DaemonConfig, DaemonError, DaemonHandle, start_daemon};
use paseo_plugin_ui::{HostCallError, HostCompletion, PluginAgent};
use paseo_protocol::workspace::WorkspaceDescriptor;
use paseo_protocol::{
    AgentActiveTurnBehavior, AgentPermissionResponse, AgentSnapshot, AgentStreamEvent,
    AgentTimelineItem, AgentUpdatePayload, FetchAgentsRequestPayload,
    FetchWorkspacesRequestPayload, PluginCatalogCachedClientBundle, PluginCatalogEntry,
    PluginCatalogGetRequestPayload, PluginIdRequestPayload, PluginListItem as DaemonPluginListItem,
    PluginListRequestPayload, PluginLogStream as DaemonPluginLogStream,
    PluginLogsGetRequestPayload, PluginRpcInvokeRequestPayload, PluginSourceIdentity,
    PluginStatus as DaemonPluginStatus, ProjectPlacement, SendAgentMessageRequestPayload,
    SessionInboundMessage, SessionOutboundMessage, SubscribeRequest, ToolCallDetail,
    ToolCallStatus, WorkspaceUpdateKind,
};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::time;

use crate::plugin_panel::{PluginPanelCommand, PluginPanelSupervisor};
use crate::state::{
    AgentSession, AgentStatus, ConnectionStatus, MAX_PLUGIN_LOG_ENTRIES, PermissionRequest,
    PluginActionKind, PluginActionOutcome, PluginInstallation, PluginLogEntry, PluginLogStream,
    PluginRuntimeSnapshot, PluginStatus, TimelineEntry, TimelineKind, Workspace,
};

const DEFAULT_LISTEN: &str = "127.0.0.1:6767";
const UI_COMMAND_POLL: Duration = Duration::from_millis(20);
const WORKSPACE_SUBSCRIPTION_ID: &str = "desktop-workspaces";
const AGENT_SUBSCRIPTION_ID: &str = "desktop-agents";
const MAX_PENDING_TIMELINE_ITEMS: usize = 100;
const MAX_REMEMBERED_STREAM_POSITIONS: usize = 1_000;
const MAX_PERMISSION_DETAIL_CHARS: usize = 1_000;
const INITIAL_PLUGIN_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_PLUGIN_SYNC_RETRY_INITIAL: Duration = Duration::from_millis(100);
const INITIAL_PLUGIN_SYNC_RETRY_MAX: Duration = Duration::from_secs(1);

/// Cross-thread wake callback with the same shape as Rune's native `Waker`.
pub type BridgeWaker = Arc<dyn Fn() + Send + Sync>;

/// Commands sent by the UI thread to the daemon bridge.
#[derive(Clone, PartialEq, Eq)]
pub enum BridgeCommand {
    /// Make the selected agent current on the daemon connection and refresh its snapshot.
    SelectAgent { agent_id: String },
    /// Send a user prompt to an existing agent. The prompt is never logged by the bridge.
    SendPrompt { agent_id: String, text: String },
    /// Cancel the agent's active turn.
    InterruptAgent { agent_id: String },
    /// Answer one pending agent permission request without ever auto-allowing it.
    RespondPermission {
        agent_id: String,
        permission_id: String,
        approved: bool,
    },
    /// Enable one installed plugin after an explicit user action.
    EnablePlugin { plugin_id: String },
    /// Disable one installed plugin after an explicit user action.
    DisablePlugin { plugin_id: String },
    /// Reload one installed plugin after an explicit user action.
    ReloadPlugin { plugin_id: String },
    /// Read the bounded recent log tail for a selected plugin.
    FetchPluginLogs { plugin_id: String },
    /// Update the workspace identity supplied to plugin workspace-panel rendering.
    PluginWorkspaceInput {
        workspace_id: String,
        workspace_name: String,
    },
    /// Dispatch one press against an exact previously rendered plugin tree revision.
    DispatchPluginUiEvent {
        plugin_id: String,
        panel_id: String,
        revision: u64,
        handler_id: u64,
    },
    /// Stop reconnecting, close daemon connections, and shut down an owned in-process daemon.
    Shutdown,
}

impl std::fmt::Debug for BridgeCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SelectAgent { agent_id } => formatter
                .debug_struct("SelectAgent")
                .field("agent_id", agent_id)
                .finish(),
            Self::SendPrompt { agent_id, .. } => formatter
                .debug_struct("SendPrompt")
                .field("agent_id", agent_id)
                .field("text", &"<redacted>")
                .finish_non_exhaustive(),
            Self::InterruptAgent { agent_id } => formatter
                .debug_struct("InterruptAgent")
                .field("agent_id", agent_id)
                .finish(),
            Self::RespondPermission {
                agent_id,
                permission_id,
                approved,
            } => formatter
                .debug_struct("RespondPermission")
                .field("agent_id", agent_id)
                .field("permission_id", permission_id)
                .field("approved", approved)
                .finish(),
            Self::EnablePlugin { plugin_id } => formatter
                .debug_struct("EnablePlugin")
                .field("plugin_id", plugin_id)
                .finish(),
            Self::DisablePlugin { plugin_id } => formatter
                .debug_struct("DisablePlugin")
                .field("plugin_id", plugin_id)
                .finish(),
            Self::ReloadPlugin { plugin_id } => formatter
                .debug_struct("ReloadPlugin")
                .field("plugin_id", plugin_id)
                .finish(),
            Self::FetchPluginLogs { plugin_id } => formatter
                .debug_struct("FetchPluginLogs")
                .field("plugin_id", plugin_id)
                .finish(),
            Self::PluginWorkspaceInput { workspace_id, .. } => formatter
                .debug_struct("PluginWorkspaceInput")
                .field("workspace_id", workspace_id)
                .finish_non_exhaustive(),
            Self::DispatchPluginUiEvent {
                plugin_id,
                panel_id,
                revision,
                handler_id,
            } => formatter
                .debug_struct("DispatchPluginUiEvent")
                .field("plugin_id", plugin_id)
                .field("panel_id", panel_id)
                .field("revision", revision)
                .field("handler_id", handler_id)
                .finish(),
            Self::Shutdown => formatter.write_str("Shutdown"),
        }
    }
}

/// UI-ready events emitted by the bridge.
#[derive(Clone, Debug, PartialEq)]
pub enum BridgeEvent {
    ConnectionChanged(ConnectionStatus),
    /// Full workspace/agent directory projection. Consumers replace, rather than patch, their
    /// navigation model so bootstrap and upsert ordering cannot diverge.
    Directory {
        workspaces: Vec<Workspace>,
    },
    /// Historical rows read from the daemon's local SQLite timeline for a selected agent.
    AgentTimelineHistory {
        agent_id: String,
        entries: Vec<TimelineEntry>,
    },
    /// One live agent timeline item received after the directory subscription is active.
    AgentTimeline {
        agent_id: String,
        entry: TimelineEntry,
    },
    /// A live permission request was added to an agent.
    AgentPermissionRequested {
        agent_id: String,
        request: PermissionRequest,
    },
    /// A live permission request was resolved or is no longer pending.
    AgentPermissionResolved {
        agent_id: String,
        permission_id: String,
    },
    /// Full installed-plugin projection for the settings list. Consumers replace their list.
    PluginList {
        plugins: Vec<PluginInstallation>,
    },
    /// Terminal result for one explicitly requested plugin mutation.
    PluginActionFinished {
        plugin_id: String,
        action: PluginActionKind,
        outcome: PluginActionOutcome,
    },
    /// Bounded recent logs for one plugin.
    PluginLogsLoaded {
        plugin_id: String,
        entries: Vec<PluginLogEntry>,
    },
    /// A plugin log read failed; code is the daemon RPC error code when one was supplied.
    PluginLogsFailed {
        plugin_id: String,
        code: Option<String>,
        message: String,
    },
    /// Owned UI-safe projection for all live plugin client runtimes and workspace panels.
    PluginPanelsUpdated {
        plugins: Vec<PluginRuntimeSnapshot>,
    },
    Error {
        title: String,
        message: String,
    },
}

/// Desktop bridge configuration. Tests pass an explicit temporary home; production uses
/// `PASEO_HOME` with the CLI's raw path semantics.
#[derive(Clone, Debug)]
pub struct BridgeOptions {
    pub home: PathBuf,
    pub auto_start_daemon: bool,
    pub connect_timeout: Duration,
    pub reconnect_initial: Duration,
    pub reconnect_max: Duration,
    pub daemon_shutdown_timeout: Duration,
}

impl BridgeOptions {
    pub fn for_home(home: impl Into<PathBuf>, auto_start_daemon: bool) -> Self {
        Self {
            home: home.into(),
            auto_start_daemon,
            ..Self::default()
        }
    }
}

impl Default for BridgeOptions {
    fn default() -> Self {
        let raw_home = std::env::var("PASEO_HOME").ok();
        Self {
            home: resolve_home(raw_home.as_deref()),
            auto_start_daemon: true,
            connect_timeout: Duration::from_secs(5),
            reconnect_initial: Duration::from_millis(250),
            reconnect_max: Duration::from_secs(5),
            daemon_shutdown_timeout: Duration::from_secs(2),
        }
    }
}

/// Channels returned by [`spawn`]. This is also the test constructor used by integration tests:
/// tests drive `commands` and assert events from `events` without constructing a Rune runtime.
pub struct BridgeHandle {
    pub commands: Sender<BridgeCommand>,
    pub events: Receiver<BridgeEvent>,
    pub done: Receiver<()>,
}

impl BridgeHandle {
    /// Ask the bridge to stop and wait for its thread to finish daemon cleanup.
    pub fn shutdown(&self, timeout: Duration) -> bool {
        let _ = self.commands.send(BridgeCommand::Shutdown);
        self.done.recv_timeout(timeout).is_ok()
    }
}

/// Start the dedicated bridge thread. The returned command sender is stored in desktop `State`;
/// `events` is drained by `AppSpec::poll` on the UI thread.
pub fn spawn(options: BridgeOptions, waker: BridgeWaker) -> io::Result<BridgeHandle> {
    let (commands, command_receiver) = std::sync::mpsc::channel();
    let (events, event_receiver) = std::sync::mpsc::channel();
    let (done, done_receiver) = std::sync::mpsc::channel();

    thread::Builder::new()
        .name("paseo-desktop-bridge".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("paseo-desktop-bridge-tokio")
                .build();
            match runtime {
                Ok(runtime) => {
                    let runtime_shutdown_timeout = options.daemon_shutdown_timeout;
                    runtime.block_on(run_bridge(options, waker, command_receiver, events));
                    runtime.shutdown_timeout(runtime_shutdown_timeout);
                }
                Err(error) => {
                    let _ = events.send(BridgeEvent::ConnectionChanged(
                        ConnectionStatus::Disconnected {
                            reason: format!("daemon startup failed: bridge runtime: {error}"),
                        },
                    ));
                    waker();
                }
            }
            let _ = done.send(());
        })?;

    Ok(BridgeHandle {
        commands,
        events: event_receiver,
        done: done_receiver,
    })
}

fn desktop_identity() -> ClientIdentity {
    ClientIdentity::new(
        paseo_protocol::ClientType::Browser,
        "desktop",
        env!("CARGO_PKG_VERSION"),
        "desktop-client-id",
    )
}

struct BridgeAgentRecord {
    snapshot: AgentSnapshot,
    project: Option<ProjectPlacement>,
}

struct DirectoryState {
    workspaces: BTreeMap<String, WorkspaceDescriptor>,
    agents: BTreeMap<String, BridgeAgentRecord>,
    workspaces_loaded: bool,
    agents_loaded: bool,
    pending_timeline: BTreeMap<String, Vec<TimelineEntry>>,
    seen_stream_positions: HashMap<String, BTreeSet<(String, u64)>>,
    next_local_timeline_seq: u64,
}

impl DirectoryState {
    fn new() -> Self {
        Self {
            workspaces: BTreeMap::new(),
            agents: BTreeMap::new(),
            workspaces_loaded: false,
            agents_loaded: false,
            pending_timeline: BTreeMap::new(),
            seen_stream_positions: HashMap::new(),
            next_local_timeline_seq: 1,
        }
    }

    fn ready(&self) -> bool {
        self.workspaces_loaded && self.agents_loaded
    }
}

struct HistoricalTimelineRow {
    provider: String,
    item: AgentTimelineItem,
    timestamp: String,
    epoch: String,
    seq: u64,
}

struct ControlFetch {
    agent_id: String,
    snapshot: Box<AgentSnapshot>,
    project: Option<ProjectPlacement>,
    history: Vec<HistoricalTimelineRow>,
    history_error: Option<String>,
}

/// One plugin RPC request carried from the plugin host callback to the daemon control task.
/// `input` is never logged or included in diagnostics by the bridge.
pub(crate) struct PluginRpcControlRequest {
    pub(crate) plugin_id: String,
    pub(crate) operation_id: u64,
    pub(crate) method: String,
    pub(crate) input: Value,
    pub(crate) completion: HostCompletion<Result<Value, HostCallError>>,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) cancellations: Arc<Mutex<BTreeMap<u64, Arc<AtomicBool>>>>,
}

enum ControlEvent {
    PluginCatalogLoaded {
        plugins: Vec<PluginCatalogEntry>,
    },
    PluginCatalogFailed {
        code: Option<String>,
        message: String,
    },
    Fetched(Box<ControlFetch>),
    Failed {
        agent_id: String,
        kind: ControlFailureKind,
        message: String,
    },
    PluginsListed {
        plugins: Vec<DaemonPluginListItem>,
    },
    PluginListFailed {
        code: Option<String>,
        message: String,
    },
    PluginActionFinished {
        plugin_id: String,
        action: PluginActionKind,
        outcome: PluginActionOutcome,
    },
    PluginLogsLoaded {
        plugin_id: String,
        entries: Vec<PluginLogEntry>,
    },
    PluginLogsFailed {
        plugin_id: String,
        code: Option<String>,
        message: String,
    },
}

/// Why an agent operation on the control connection failed. Protocol failures
/// (malformed or undecodable daemon replies) stay distinct from a daemon that
/// rejected or could not complete the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlFailureKind {
    Operation,
    Protocol,
}

impl ControlEvent {
    fn agent_failed(agent_id: String, message: impl Into<String>) -> Self {
        Self::Failed {
            agent_id,
            kind: ControlFailureKind::Operation,
            message: message.into(),
        }
    }

    /// An agent request that failed in the daemon client; protocol errors keep
    /// their classification instead of collapsing into a generic failure.
    fn agent_client_failed(agent_id: String, error: paseo_client::ClientError) -> Self {
        match error {
            paseo_client::ClientError::Protocol { message } => Self::Failed {
                agent_id,
                kind: ControlFailureKind::Protocol,
                message,
            },
            other => Self::agent_failed(agent_id, other.to_string()),
        }
    }
}

/// UI error for a failed agent operation on the control connection.
fn agent_failure_event(agent_id: &str, kind: ControlFailureKind, message: &str) -> BridgeEvent {
    match kind {
        ControlFailureKind::Operation => BridgeEvent::Error {
            title: "Agent operation failed".to_owned(),
            message: format!("Agent {agent_id}: {message}"),
        },
        ControlFailureKind::Protocol => BridgeEvent::Error {
            title: "Daemon protocol error".to_owned(),
            message: format!("daemon protocol error: {message} (agent {agent_id})"),
        },
    }
}

pub(crate) enum ControlCommand {
    FetchPluginCatalog {
        cached_client_bundles: Vec<PluginCatalogCachedClientBundle>,
    },
    InvokePluginRpc(PluginRpcControlRequest),
    FetchAgent {
        agent_id: String,
    },
    SendPrompt {
        agent_id: String,
        text: String,
    },
    InterruptAgent {
        agent_id: String,
    },
    RespondPermission {
        agent_id: String,
        permission_id: String,
        approved: bool,
    },
    ListPlugins,
    EnablePlugin {
        plugin_id: String,
    },
    DisablePlugin {
        plugin_id: String,
    },
    ReloadPlugin {
        plugin_id: String,
    },
    FetchPluginLogs {
        plugin_id: String,
    },
}

struct InitialPluginSync {
    deadline: time::Instant,
    retry_delay: Duration,
}

impl InitialPluginSync {
    fn new() -> Self {
        Self {
            deadline: time::Instant::now() + INITIAL_PLUGIN_SYNC_TIMEOUT,
            retry_delay: INITIAL_PLUGIN_SYNC_RETRY_INITIAL,
        }
    }

    fn next_retry_delay(&mut self) -> Option<Duration> {
        let remaining = self
            .deadline
            .saturating_duration_since(time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let delay = self.retry_delay.min(remaining);
        self.retry_delay = (self.retry_delay * 2).min(INITIAL_PLUGIN_SYNC_RETRY_MAX);
        Some(delay)
    }
}

enum LoopExit {
    Shutdown,
    Disconnected(String),
}

enum ConnectFailureKind {
    Unreachable,
    Startup,
    Protocol,
}

struct ConnectFailure {
    kind: ConnectFailureKind,
    message: String,
}

impl ConnectFailure {
    fn unreachable(message: impl Into<String>) -> Self {
        Self {
            kind: ConnectFailureKind::Unreachable,
            message: message.into(),
        }
    }

    fn startup(message: impl Into<String>) -> Self {
        Self {
            kind: ConnectFailureKind::Startup,
            message: message.into(),
        }
    }

    /// A daemon client failure; protocol errors (malformed or undecodable daemon
    /// frames) stay distinct from an unreachable daemon.
    fn client(error: paseo_client::ClientError) -> Self {
        match error {
            paseo_client::ClientError::Protocol { message } => Self {
                kind: ConnectFailureKind::Protocol,
                message,
            },
            other => Self::unreachable(other.to_string()),
        }
    }

    fn disconnected_reason(&self) -> String {
        match self.kind {
            ConnectFailureKind::Unreachable => format!("daemon unreachable: {}", self.message),
            ConnectFailureKind::Startup => format!("daemon startup failed: {}", self.message),
            ConnectFailureKind::Protocol => format!("daemon protocol error: {}", self.message),
        }
    }
}

/// Disconnect reason after the event connection fails mid-session.
fn connection_lost_reason(error: paseo_client::ClientError) -> String {
    match error {
        paseo_client::ClientError::Protocol { message } => {
            format!("daemon protocol error: {message}")
        }
        other => format!("daemon unreachable: connection lost: {other}"),
    }
}

async fn run_bridge(
    options: BridgeOptions,
    waker: BridgeWaker,
    commands: Receiver<BridgeCommand>,
    events: Sender<BridgeEvent>,
) {
    let mut backoff = options.reconnect_initial;
    let mut owned_daemon: Option<DaemonHandle> = None;
    let mut desired_agent: Option<String> = None;

    loop {
        if drain_disconnected_commands(&commands, &mut desired_agent) {
            break;
        }

        let established = establish_session(&options, &mut owned_daemon, &events, &waker).await;
        let session = match established {
            Ok(session) => session,
            Err(failure) => {
                let disconnected = emit(
                    &events,
                    &waker,
                    BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected {
                        reason: failure.disconnected_reason(),
                    }),
                );
                if !disconnected {
                    break;
                }
                if wait_backoff(backoff, &commands, &mut desired_agent).await {
                    break;
                }
                backoff = (backoff * 2).min(options.reconnect_max);
                continue;
            }
        };

        backoff = options.reconnect_initial;
        let endpoint = session.endpoint.clone();
        if !emit(
            &events,
            &waker,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }),
        ) {
            break;
        }

        match run_connected(*session, &commands, &events, &waker, &mut desired_agent).await {
            LoopExit::Shutdown => break,
            LoopExit::Disconnected(reason) => {
                if !emit(
                    &events,
                    &waker,
                    BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected { reason }),
                ) {
                    break;
                }
            }
        }

        if wait_backoff(backoff, &commands, &mut desired_agent).await {
            break;
        }
        backoff = (backoff * 2).min(options.reconnect_max);
    }

    if let Some(handle) = owned_daemon.take() {
        let _ = time::timeout(options.daemon_shutdown_timeout, handle.shutdown()).await;
    }
}

struct ConnectedSession {
    endpoint: String,
    home: PathBuf,
    events_client: DaemonClient,
    control_client: DaemonClient,
    directory: DirectoryState,
}

pub(crate) fn emit(events: &Sender<BridgeEvent>, waker: &BridgeWaker, event: BridgeEvent) -> bool {
    if events.send(event).is_err() {
        return false;
    }
    waker();
    true
}

fn drain_disconnected_commands(
    commands: &Receiver<BridgeCommand>,
    desired_agent: &mut Option<String>,
) -> bool {
    loop {
        match commands.try_recv() {
            Ok(BridgeCommand::SelectAgent { agent_id }) => {
                *desired_agent = Some(agent_id);
            }
            Ok(BridgeCommand::SendPrompt { .. })
            | Ok(BridgeCommand::InterruptAgent { .. })
            | Ok(BridgeCommand::RespondPermission { .. })
            | Ok(BridgeCommand::EnablePlugin { .. })
            | Ok(BridgeCommand::DisablePlugin { .. })
            | Ok(BridgeCommand::ReloadPlugin { .. })
            | Ok(BridgeCommand::FetchPluginLogs { .. })
            | Ok(BridgeCommand::PluginWorkspaceInput { .. })
            | Ok(BridgeCommand::DispatchPluginUiEvent { .. }) => {}
            Ok(BridgeCommand::Shutdown) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return true;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
        }
    }
}

async fn wait_backoff(
    duration: Duration,
    commands: &Receiver<BridgeCommand>,
    desired_agent: &mut Option<String>,
) -> bool {
    let deadline = time::sleep(duration);
    tokio::pin!(deadline);
    let mut command_tick = time::interval(UI_COMMAND_POLL);
    loop {
        tokio::select! {
            _ = &mut deadline => return false,
            _ = command_tick.tick() => {
                if drain_disconnected_commands(commands, desired_agent) {
                    return true;
                }
            }
        }
    }
}

async fn published_listen(home: PathBuf) -> Result<Option<String>, String> {
    let result = tokio::task::spawn_blocking(move || match read_running_lock(&home) {
        Ok(info) => match info.listen {
            Some(listen) => normalize_host_target(&listen)
                .map(Some)
                .map_err(|error| error.message),
            None => Ok(None),
        },
        Err(error) if error.code == "DAEMON_NOT_RUNNING" => Ok(None),
        Err(error) => Err(error.message),
    })
    .await;
    match result {
        Ok(result) => result,
        Err(error) => Err(format!("daemon liveness task failed: {error}")),
    }
}

async fn wait_for_published_listen(
    home: PathBuf,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let deadline = time::Instant::now() + timeout;
    loop {
        if let Some(listen) = published_listen(home.clone()).await? {
            return Ok(Some(listen));
        }
        let remaining = deadline.saturating_duration_since(time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        time::sleep(remaining.min(Duration::from_millis(50))).await;
    }
}

fn configured_listen(home: &std::path::Path) -> Result<String, String> {
    let config = read_persisted_config(home, true)
        .map_err(|error| format!("failed to read config.json in {}: {error}", home.display()))?;
    Ok(config
        .daemon
        .and_then(|daemon| daemon.listen)
        .unwrap_or_else(|| DEFAULT_LISTEN.to_owned()))
}

async fn resolve_endpoint(
    options: &BridgeOptions,
    owned_daemon: &mut Option<DaemonHandle>,
) -> Result<String, ConnectFailure> {
    if let Some(handle) = owned_daemon.as_ref() {
        return Ok(handle.local_addr().to_string());
    }

    let home = options.home.clone();
    match published_listen(home.clone()).await {
        Ok(Some(listen)) => return Ok(listen),
        Ok(None) => {}
        Err(message) => return Err(ConnectFailure::unreachable(message)),
    }

    if !options.auto_start_daemon {
        return Err(ConnectFailure::unreachable(
            daemon_not_running(&options.home).to_string(),
        ));
    }

    let listen = configured_listen(&options.home).map_err(ConnectFailure::startup)?;
    match start_daemon(DaemonConfig {
        paseo_home: options.home.clone(),
        listen: listen.clone(),
    })
    .await
    {
        Ok(handle) => {
            let endpoint = handle.local_addr().to_string();
            *owned_daemon = Some(handle);
            Ok(endpoint)
        }
        Err(DaemonError::AlreadyRunning) => {
            match wait_for_published_listen(home, options.connect_timeout).await {
                Ok(Some(listen)) => Ok(listen),
                Ok(None) => Err(ConnectFailure::unreachable(
                    "daemon startup raced, and the winning daemon is not ready yet",
                )),
                Err(message) => Err(ConnectFailure::unreachable(message)),
            }
        }
        Err(error) => Err(ConnectFailure::startup(error.to_string())),
    }
}

async fn establish_session(
    options: &BridgeOptions,
    owned_daemon: &mut Option<DaemonHandle>,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> Result<Box<ConnectedSession>, ConnectFailure> {
    let endpoint = resolve_endpoint(options, owned_daemon).await?;
    let _ = emit(
        events,
        waker,
        BridgeEvent::ConnectionChanged(ConnectionStatus::Connecting {
            endpoint: endpoint.clone(),
        }),
    );

    let identity = desktop_identity();
    let events_connection =
        DaemonClient::connect(&endpoint, &options.home, options.connect_timeout, &identity);
    let control_connection =
        DaemonClient::connect(&endpoint, &options.home, options.connect_timeout, &identity);
    let (events_connection, control_connection) =
        tokio::join!(events_connection, control_connection);
    let mut events_client = events_connection.map_err(ConnectFailure::client)?;
    let control_client = control_connection.map_err(ConnectFailure::client)?;

    send_subscriptions(&mut events_client)
        .await
        .map_err(ConnectFailure::client)?;

    Ok(Box::new(ConnectedSession {
        endpoint,
        home: options.home.clone(),
        events_client,
        control_client,
        directory: DirectoryState::new(),
    }))
}

async fn send_subscriptions(client: &mut DaemonClient) -> Result<(), paseo_client::ClientError> {
    client
        .send(SessionInboundMessage::FetchWorkspaces(Box::new(
            FetchWorkspacesRequestPayload {
                include_background: None,
                request_id: new_request_id(),
                filter: None,
                sort: None,
                page: None,
                subscribe: Some(SubscribeRequest {
                    subscription_id: Some(format!(
                        "{WORKSPACE_SUBSCRIPTION_ID}-{}",
                        new_request_id()
                    )),
                }),
                sync: None,
            },
        )))
        .await?;
    client
        .send(SessionInboundMessage::FetchAgents(Box::new(
            FetchAgentsRequestPayload {
                request_id: new_request_id(),
                scope: None,
                include_background: None,
                filter: None,
                sort: None,
                page: None,
                subscribe: Some(SubscribeRequest {
                    subscription_id: Some(format!("{AGENT_SUBSCRIPTION_ID}-{}", new_request_id())),
                }),
                sync: None,
            },
        )))
        .await?;
    Ok(())
}

async fn run_connected(
    session: ConnectedSession,
    commands: &Receiver<BridgeCommand>,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    desired_agent: &mut Option<String>,
) -> LoopExit {
    let ConnectedSession {
        endpoint: _,
        home,
        mut events_client,
        control_client,
        mut directory,
    } = session;
    let (control_commands, control_command_receiver) = tokio_mpsc::channel(16);
    let (control_events, mut control_event_receiver) = tokio_mpsc::channel(16);
    let control_task = tokio::spawn(control_loop(
        control_client,
        home,
        control_command_receiver,
        control_events,
    ));
    let mut initial_plugin_sync = Some(InitialPluginSync::new());
    if control_commands
        .try_send(ControlCommand::ListPlugins)
        .is_err()
    {
        let _ = emit(
            events,
            waker,
            BridgeEvent::Error {
                title: "Plugin list unavailable".to_owned(),
                message: "The daemon command queue is full".to_owned(),
            },
        );
    }

    let mut plugin_panels =
        match PluginPanelSupervisor::spawn(control_commands.clone(), events.clone(), waker.clone())
        {
            Ok(supervisor) => Some(supervisor),
            Err(error) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::Error {
                        title: "Plugin panels unavailable".to_owned(),
                        message: format!("Could not start the plugin panel worker: {error}"),
                    },
                );
                None
            }
        };

    let mut requested_agent: Option<String> = None;

    let mut command_tick = time::interval(UI_COMMAND_POLL);
    command_tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut control_events_open = true;
    let exit = 'connected: loop {
        tokio::select! {
            message = events_client.next_session_message() => {
                match message {
                    Ok(message) => {
                        if !process_session_message(&mut directory, message, events, waker) {
                            break 'connected LoopExit::Shutdown;
                        }
                        if directory.ready()
                            && let Some(agent_id) = desired_agent.clone()
                        {
                            request_agent_fetch(&control_commands, &mut requested_agent, agent_id);
                        }
                        if directory.ready()
                            && let Some(supervisor) = &plugin_panels
                        {
                            supervisor.send(PluginPanelCommand::AgentsChanged(plugin_agents(
                                &directory,
                            )));
                        }
                    }
                    Err(error) => {
                        break 'connected LoopExit::Disconnected(connection_lost_reason(error));
                    }
                }
            }
            control_event = async {
                if control_events_open {
                    control_event_receiver.recv().await
                } else {
                    std::future::pending::<Option<ControlEvent>>().await
                }
            } => {
                match control_event {
                    Some(ControlEvent::Fetched(fetch)) => {
                        let ControlFetch {
                            agent_id,
                            snapshot,
                            project,
                            history,
                            history_error,
                        } = *fetch;
                        let history: Vec<TimelineEntry> = history
                            .into_iter()
                            .map(|row| historical_timeline_entry(&mut directory, &agent_id, row))
                            .collect();
                        upsert_agent(&mut directory, *snapshot, project);
                        if !emit_directory(&directory, events, waker) {
                            break 'connected LoopExit::Shutdown;
                        }
                        if !history.is_empty()
                            && !emit(
                                events,
                                waker,
                                BridgeEvent::AgentTimelineHistory {
                                    agent_id: agent_id.clone(),
                                    entries: history,
                                },
                            )
                        {
                            break 'connected LoopExit::Shutdown;
                        }
                        if let Some(message) = history_error {
                            let _ = emit(
                                events,
                                waker,
                                BridgeEvent::Error {
                                    title: "Timeline history unavailable".to_owned(),
                                    message,
                                },
                            );
                        }
                        flush_pending_timeline(&mut directory, &agent_id, events, waker);
                    }
                    Some(ControlEvent::Failed {
                        agent_id,
                        kind,
                        message,
                    }) => {
                        if requested_agent.as_deref() == Some(agent_id.as_str()) {
                            requested_agent = None;
                        }
                        let _ = emit(
                            events,
                            waker,
                            agent_failure_event(&agent_id, kind, &message),
                        );
                    }
                    Some(ControlEvent::PluginsListed { plugins }) => {
                        let retry_delay = if plugins
                            .iter()
                            .any(enabled_plugin_may_be_starting)
                        {
                            initial_plugin_sync
                                .as_mut()
                                .and_then(InitialPluginSync::next_retry_delay)
                        } else {
                            None
                        };
                        if let Some(delay) = retry_delay {
                            schedule_initial_plugin_list_retry(&control_commands, delay);
                        } else {
                            initial_plugin_sync = None;
                            let plugins = plugins
                                .into_iter()
                                .map(plugin_installation)
                                .collect::<Vec<_>>();
                            if let Some(supervisor) = &plugin_panels {
                                supervisor.send(PluginPanelCommand::PluginsReplaced(
                                    plugins.clone(),
                                ));
                            }
                            if !emit(events, waker, BridgeEvent::PluginList { plugins }) {
                                break 'connected LoopExit::Shutdown;
                            }
                        }
                    }
                    Some(ControlEvent::PluginCatalogLoaded { plugins }) => {
                        if let Some(supervisor) = &plugin_panels {
                            supervisor.send(PluginPanelCommand::CatalogLoaded(plugins));
                        }
                    }
                    Some(ControlEvent::PluginCatalogFailed { code, message }) => {
                        if let Some(supervisor) = &plugin_panels {
                            supervisor.send(PluginPanelCommand::CatalogFailed { code, message });
                        }
                    }
                    Some(ControlEvent::PluginListFailed { code, message }) => {
                        initial_plugin_sync = None;
                        if !emit(
                            events,
                            waker,
                            BridgeEvent::Error {
                                title: "Plugin list unavailable".to_owned(),
                                message: daemon_error_message(code, message),
                            },
                        ) {
                            break 'connected LoopExit::Shutdown;
                        }
                    }
                    Some(ControlEvent::PluginActionFinished {
                        plugin_id,
                        action,
                        outcome,
                    }) => {
                        if let Some(supervisor) = &plugin_panels {
                            supervisor.send(PluginPanelCommand::PluginActionFinished {
                                plugin_id: plugin_id.clone(),
                                action,
                                outcome: outcome.clone(),
                            });
                        }
                        if !emit(
                            events,
                            waker,
                            BridgeEvent::PluginActionFinished {
                                plugin_id,
                                action,
                                outcome,
                            },
                        ) {
                            break 'connected LoopExit::Shutdown;
                        }
                    }
                    Some(ControlEvent::PluginLogsLoaded { plugin_id, entries }) => {
                        if !emit(
                            events,
                            waker,
                            BridgeEvent::PluginLogsLoaded { plugin_id, entries },
                        ) {
                            break 'connected LoopExit::Shutdown;
                        }
                    }
                    Some(ControlEvent::PluginLogsFailed {
                        plugin_id,
                        code,
                        message,
                    }) => {
                        if !emit(
                            events,
                            waker,
                            BridgeEvent::PluginLogsFailed {
                                plugin_id,
                                code,
                                message,
                            },
                        ) {
                            break 'connected LoopExit::Shutdown;
                        }
                    }
                    None => {
                        control_events_open = false;
                    }
                }
            }
            _ = command_tick.tick() => {
                loop {
                    match commands.try_recv() {
                        Ok(BridgeCommand::SelectAgent { agent_id }) => {
                            *desired_agent = Some(agent_id.clone());
                            if directory.ready() {
                                request_agent_fetch(
                                    &control_commands,
                                    &mut requested_agent,
                                    agent_id,
                                );
                            }
                        }
                        Ok(BridgeCommand::SendPrompt { agent_id, text }) => {
                            if control_commands
                                .try_send(ControlCommand::SendPrompt { agent_id, text })
                                .is_err()
                            {
                                let _ = emit(
                                    events,
                                    waker,
                                    BridgeEvent::Error {
                                        title: "Prompt not sent".to_owned(),
                                        message: "The daemon command queue is full".to_owned(),
                                    },
                                );
                            }
                        }
                        Ok(BridgeCommand::InterruptAgent { agent_id }) => {
                            if control_commands
                                .try_send(ControlCommand::InterruptAgent { agent_id })
                                .is_err()
                            {
                                let _ = emit(
                                    events,
                                    waker,
                                    BridgeEvent::Error {
                                        title: "Interrupt not sent".to_owned(),
                                        message: "The daemon command queue is full".to_owned(),
                                    },
                                );
                            }
                        }
                        Ok(BridgeCommand::RespondPermission {
                            agent_id,
                            permission_id,
                            approved,
                        }) => {
                            if control_commands
                                .try_send(ControlCommand::RespondPermission {
                                    agent_id,
                                    permission_id,
                                    approved,
                                })
                                .is_err()
                            {
                                let _ = emit(
                                    events,
                                    waker,
                                    BridgeEvent::Error {
                                        title: "Permission response not sent".to_owned(),
                                        message: "The daemon command queue is full".to_owned(),
                                    },
                                );
                            }
                        }
                        Ok(BridgeCommand::EnablePlugin { plugin_id }) => {
                            queue_plugin_control_command(
                                &control_commands,
                                ControlCommand::EnablePlugin { plugin_id },
                                "Plugin enable not sent",
                                events,
                                waker,
                            );
                        }
                        Ok(BridgeCommand::DisablePlugin { plugin_id }) => {
                            queue_plugin_control_command(
                                &control_commands,
                                ControlCommand::DisablePlugin { plugin_id },
                                "Plugin disable not sent",
                                events,
                                waker,
                            );
                        }
                        Ok(BridgeCommand::ReloadPlugin { plugin_id }) => {
                            queue_plugin_control_command(
                                &control_commands,
                                ControlCommand::ReloadPlugin { plugin_id },
                                "Plugin reload not sent",
                                events,
                                waker,
                            );
                        }
                        Ok(BridgeCommand::FetchPluginLogs { plugin_id }) => {
                            queue_plugin_control_command(
                                &control_commands,
                                ControlCommand::FetchPluginLogs { plugin_id },
                                "Plugin logs request not sent",
                                events,
                                waker,
                            );
                        }
                        Ok(BridgeCommand::PluginWorkspaceInput {
                            workspace_id,
                            workspace_name,
                        }) => {
                            if let Some(supervisor) = &plugin_panels {
                                supervisor.send(PluginPanelCommand::WorkspaceChanged {
                                    workspace_id,
                                    workspace_name,
                                });
                            }
                        }
                        Ok(BridgeCommand::DispatchPluginUiEvent {
                            plugin_id,
                            panel_id,
                            revision,
                            handler_id,
                        }) => {
                            if let Some(supervisor) = &plugin_panels {
                                supervisor.send(PluginPanelCommand::DispatchUiEvent {
                                    plugin_id,
                                    panel_id,
                                    revision,
                                    handler_id,
                                });
                            }
                        }
                        Ok(BridgeCommand::Shutdown) => break 'connected LoopExit::Shutdown,
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            break 'connected LoopExit::Shutdown;
                        }
                    }
                }
            }
        }
    };

    if let Some(mut supervisor) = plugin_panels.take() {
        supervisor.shutdown(Duration::from_secs(1));
    }
    control_task.abort();
    exit
}

fn queue_plugin_control_command(
    control_commands: &tokio_mpsc::Sender<ControlCommand>,
    command: ControlCommand,
    title: &str,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    let failure_event = match &command {
        ControlCommand::EnablePlugin { plugin_id } => BridgeEvent::PluginActionFinished {
            plugin_id: plugin_id.clone(),
            action: PluginActionKind::Enable,
            outcome: PluginActionOutcome::Failed {
                code: None,
                message: "The daemon command queue is full".to_owned(),
            },
        },
        ControlCommand::DisablePlugin { plugin_id } => BridgeEvent::PluginActionFinished {
            plugin_id: plugin_id.clone(),
            action: PluginActionKind::Disable,
            outcome: PluginActionOutcome::Failed {
                code: None,
                message: "The daemon command queue is full".to_owned(),
            },
        },
        ControlCommand::ReloadPlugin { plugin_id } => BridgeEvent::PluginActionFinished {
            plugin_id: plugin_id.clone(),
            action: PluginActionKind::Reload,
            outcome: PluginActionOutcome::Failed {
                code: None,
                message: "The daemon command queue is full".to_owned(),
            },
        },
        ControlCommand::FetchPluginLogs { plugin_id } => BridgeEvent::PluginLogsFailed {
            plugin_id: plugin_id.clone(),
            code: None,
            message: "The daemon command queue is full".to_owned(),
        },
        _ => BridgeEvent::Error {
            title: title.to_owned(),
            message: "The daemon command queue is full".to_owned(),
        },
    };
    if control_commands.try_send(command).is_err() {
        let _ = emit(events, waker, failure_event);
    }
}

fn enabled_plugin_may_be_starting(plugin: &DaemonPluginListItem) -> bool {
    plugin.enabled && plugin.status == DaemonPluginStatus::Failed && plugin.error.is_none()
}

fn schedule_initial_plugin_list_retry(
    control_commands: &tokio_mpsc::Sender<ControlCommand>,
    delay: Duration,
) {
    let control_commands = control_commands.clone();
    drop(tokio::spawn(async move {
        time::sleep(delay).await;
        let _ = control_commands.send(ControlCommand::ListPlugins).await;
    }));
}

fn request_agent_fetch(
    control_commands: &tokio_mpsc::Sender<ControlCommand>,
    requested_agent: &mut Option<String>,
    agent_id: String,
) {
    if requested_agent.as_deref() == Some(agent_id.as_str()) {
        return;
    }
    if control_commands
        .try_send(ControlCommand::FetchAgent {
            agent_id: agent_id.clone(),
        })
        .is_ok()
    {
        *requested_agent = Some(agent_id);
    }
}

async fn control_loop(
    mut client: DaemonClient,
    home: PathBuf,
    mut commands: tokio_mpsc::Receiver<ControlCommand>,
    events: tokio_mpsc::Sender<ControlEvent>,
) {
    while let Some(command) = commands.recv().await {
        let produced: Vec<ControlEvent> = match command {
            ControlCommand::FetchPluginCatalog {
                cached_client_bundles,
            } => fetch_plugin_catalog_control_event(&mut client, cached_client_bundles)
                .await
                .into_iter()
                .collect(),
            ControlCommand::InvokePluginRpc(request) => {
                invoke_plugin_rpc_control(&mut client, request).await;
                Vec::new()
            }
            ControlCommand::FetchAgent { agent_id } => {
                fetch_agent_control_event(&mut client, &home, agent_id)
                    .await
                    .into_iter()
                    .collect()
            }
            ControlCommand::SendPrompt { agent_id, text } => {
                send_prompt_control_event(&mut client, agent_id, text)
                    .await
                    .into_iter()
                    .collect()
            }
            ControlCommand::InterruptAgent { agent_id } => {
                interrupt_agent_control_event(&mut client, agent_id)
                    .await
                    .into_iter()
                    .collect()
            }
            ControlCommand::RespondPermission {
                agent_id,
                permission_id,
                approved,
            } => respond_permission_control_event(&mut client, agent_id, permission_id, approved)
                .await
                .into_iter()
                .collect(),
            ControlCommand::ListPlugins => list_plugins_control_events(&mut client).await,
            ControlCommand::EnablePlugin { plugin_id } => {
                plugin_mutation_control_events(&mut client, plugin_id, PluginActionKind::Enable)
                    .await
            }
            ControlCommand::DisablePlugin { plugin_id } => {
                plugin_mutation_control_events(&mut client, plugin_id, PluginActionKind::Disable)
                    .await
            }
            ControlCommand::ReloadPlugin { plugin_id } => {
                plugin_mutation_control_events(&mut client, plugin_id, PluginActionKind::Reload)
                    .await
            }
            ControlCommand::FetchPluginLogs { plugin_id } => {
                fetch_plugin_logs_control_event(&mut client, plugin_id)
                    .await
                    .into_iter()
                    .collect()
            }
        };
        for event in produced {
            if events.send(event).await.is_err() {
                return;
            }
        }
    }
}

/// Code and message for a control-connection request failure. Protocol errors
/// (malformed daemon replies) carry the same `daemon protocol error` label as
/// handshake and event-stream failures.
fn client_error_parts(error: paseo_client::ClientError) -> (Option<String>, String) {
    match error {
        paseo_client::ClientError::Rpc { code, message } => (code, message),
        paseo_client::ClientError::Protocol { message } => {
            (None, format!("daemon protocol error: {message}"))
        }
        other => (None, other.to_string()),
    }
}

fn daemon_error_message(code: Option<String>, message: String) -> String {
    match code.filter(|code| !code.is_empty()) {
        Some(code) => format!("{code}: {message}"),
        None => message,
    }
}

fn validated_plugin_id(
    plugin_id: &str,
) -> Result<paseo_protocol::PluginId, (Option<String>, String)> {
    paseo_protocol::PluginId::new(plugin_id).map_err(|error| {
        (
            Some("invalid_plugin_id".to_owned()),
            format!("Invalid plugin id {plugin_id}: {error}"),
        )
    })
}

async fn fetch_plugin_catalog_control_event(
    client: &mut DaemonClient,
    cached_client_bundles: Vec<PluginCatalogCachedClientBundle>,
) -> Option<ControlEvent> {
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::PluginCatalogGet(Box::new(PluginCatalogGetRequestPayload {
                request_id: request_id.clone(),
                cached_client_bundles: (!cached_client_bundles.is_empty())
                    .then_some(cached_client_bundles),
            })),
            &request_id,
        )
        .await;
    Some(match response {
        Ok(SessionOutboundMessage::PluginCatalogGetResponse { payload }) => {
            let payload = *payload;
            ControlEvent::PluginCatalogLoaded {
                plugins: payload.plugins,
            }
        }
        Ok(_other) => ControlEvent::PluginCatalogFailed {
            code: None,
            message: "unexpected daemon response to plugin catalog".to_owned(),
        },
        Err(error) => {
            let (code, message) = client_error_parts(error);
            ControlEvent::PluginCatalogFailed { code, message }
        }
    })
}

async fn invoke_plugin_rpc_control(client: &mut DaemonClient, request: PluginRpcControlRequest) {
    let PluginRpcControlRequest {
        plugin_id,
        operation_id,
        method,
        input,
        completion,
        cancelled,
        cancellations,
    } = request;

    let result = async {
        let plugin_id =
            validated_plugin_id(&plugin_id).map_err(|(_, message)| HostCallError::new(message))?;
        let method =
            paseo_protocol::validated::NonEmptyString::new(method).map_err(HostCallError::new)?;
        let input = if input.is_null() {
            paseo_protocol::OptionalNullable::Null
        } else {
            paseo_protocol::OptionalNullable::Value(input)
        };
        let request_id = new_request_id();
        let response = client
            .request(
                SessionInboundMessage::PluginRpcInvoke(Box::new(PluginRpcInvokeRequestPayload {
                    request_id: request_id.clone(),
                    plugin_id,
                    method,
                    input,
                })),
                &request_id,
            )
            .await;
        match response {
            Ok(SessionOutboundMessage::PluginRpcInvokeResponse { payload }) => {
                let payload = *payload;
                Ok(payload.output.into_option().unwrap_or(Value::Null))
            }
            Ok(_other) => Err(HostCallError::new(
                "unexpected daemon response to plugin RPC invocation",
            )),
            Err(error) => {
                let (_, message) = client_error_parts(error);
                Err(HostCallError::new(message))
            }
        }
    }
    .await;

    {
        let mut cancellations = cancellations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cancellations.remove(&operation_id);
    }
    let result = if cancelled.load(Ordering::SeqCst) {
        Err(HostCallError::new("plugin RPC was cancelled"))
    } else {
        result
    };
    completion.complete(result);
}

async fn list_plugins_control_events(client: &mut DaemonClient) -> Vec<ControlEvent> {
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::PluginList(Box::new(PluginListRequestPayload {
                request_id: request_id.clone(),
            })),
            &request_id,
        )
        .await;
    let event = match response {
        Ok(SessionOutboundMessage::PluginListResponse { payload }) => {
            let payload = *payload;
            ControlEvent::PluginsListed {
                plugins: payload.plugins,
            }
        }
        Ok(_other) => ControlEvent::PluginListFailed {
            code: None,
            message: "unexpected daemon response to plugin list".to_owned(),
        },
        Err(error) => {
            let (code, message) = client_error_parts(error);
            ControlEvent::PluginListFailed { code, message }
        }
    };
    vec![event]
}

async fn plugin_mutation_control_events(
    client: &mut DaemonClient,
    plugin_id: String,
    action: PluginActionKind,
) -> Vec<ControlEvent> {
    let wire_plugin_id = match validated_plugin_id(&plugin_id) {
        Ok(plugin_id) => plugin_id,
        Err((code, message)) => {
            return vec![ControlEvent::PluginActionFinished {
                plugin_id,
                action,
                outcome: PluginActionOutcome::Failed { code, message },
            }];
        }
    };
    let request_id = new_request_id();
    let payload = || {
        Box::new(PluginIdRequestPayload {
            request_id: request_id.clone(),
            plugin_id: wire_plugin_id.clone(),
        })
    };
    let message = match action {
        PluginActionKind::Enable => SessionInboundMessage::PluginEnable(payload()),
        PluginActionKind::Disable => SessionInboundMessage::PluginDisable(payload()),
        PluginActionKind::Reload => SessionInboundMessage::PluginReload(payload()),
    };
    let response = client.request(message, &request_id).await;
    let outcome = match response {
        Ok(message) => {
            let expected_response = match action {
                PluginActionKind::Enable => {
                    matches!(
                        &message,
                        SessionOutboundMessage::PluginEnableResponse { .. }
                    )
                }
                PluginActionKind::Disable => {
                    matches!(
                        &message,
                        SessionOutboundMessage::PluginDisableResponse { .. }
                    )
                }
                PluginActionKind::Reload => {
                    matches!(
                        &message,
                        SessionOutboundMessage::PluginReloadResponse { .. }
                    )
                }
            };
            if expected_response {
                PluginActionOutcome::Succeeded
            } else {
                PluginActionOutcome::Failed {
                    code: None,
                    message: "unexpected daemon response to plugin mutation".to_owned(),
                }
            }
        }
        Err(error) => {
            let (code, message) = client_error_parts(error);
            PluginActionOutcome::Failed { code, message }
        }
    };
    let mut events = vec![ControlEvent::PluginActionFinished {
        plugin_id,
        action,
        outcome,
    }];
    // Even a daemon rejection can follow a partial config/runtime transition, so every completed
    // mutation request is followed by an authoritative list refresh.
    events.extend(list_plugins_control_events(client).await);
    events
}

async fn fetch_plugin_logs_control_event(
    client: &mut DaemonClient,
    plugin_id: String,
) -> Option<ControlEvent> {
    let wire_plugin_id = match validated_plugin_id(&plugin_id) {
        Ok(plugin_id) => plugin_id,
        Err((code, message)) => {
            return Some(ControlEvent::PluginLogsFailed {
                plugin_id,
                code,
                message,
            });
        }
    };
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::PluginLogsGet(Box::new(PluginLogsGetRequestPayload {
                request_id: request_id.clone(),
                plugin_id: wire_plugin_id,
            })),
            &request_id,
        )
        .await;
    Some(match response {
        Ok(SessionOutboundMessage::PluginLogsGetResponse { payload }) => {
            let payload = *payload;
            let mut entries = payload
                .entries
                .into_iter()
                .map(plugin_log_entry)
                .collect::<Vec<_>>();
            if entries.len() > MAX_PLUGIN_LOG_ENTRIES {
                let overflow = entries.len() - MAX_PLUGIN_LOG_ENTRIES;
                entries = entries.split_off(overflow);
            }
            ControlEvent::PluginLogsLoaded { plugin_id, entries }
        }
        Ok(_other) => ControlEvent::PluginLogsFailed {
            plugin_id,
            code: None,
            message: "unexpected daemon response to plugin logs".to_owned(),
        },
        Err(error) => {
            let (code, message) = client_error_parts(error);
            ControlEvent::PluginLogsFailed {
                plugin_id,
                code,
                message,
            }
        }
    })
}

fn plugin_log_entry(entry: paseo_protocol::PluginLogEntry) -> PluginLogEntry {
    PluginLogEntry {
        sequence: entry.sequence,
        timestamp: entry.timestamp.into_string(),
        stream: match entry.stream {
            DaemonPluginLogStream::Stdout => PluginLogStream::Stdout,
            DaemonPluginLogStream::Stderr => PluginLogStream::Stderr,
        },
        message: entry.message,
    }
}

fn plugin_installation(item: DaemonPluginListItem) -> PluginInstallation {
    let DaemonPluginListItem {
        id,
        name,
        path,
        enabled,
        status,
        npm,
        installation,
        r#ref,
        commit,
        error,
        ..
    } = item;
    let id = id.into_string();
    let version = npm
        .as_ref()
        .map(|npm| npm.version.clone())
        .or_else(|| {
            installation
                .as_ref()
                .and_then(|installation| installation.current_revision.as_deref())
                .map(short_revision)
        })
        .or_else(|| commit.as_deref().map(short_revision))
        .or(r#ref)
        .unwrap_or_default();
    let source = installation
        .as_ref()
        .map(plugin_source_label)
        .unwrap_or_else(|| path.clone());
    let title = name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| id.clone());
    PluginInstallation {
        title,
        version,
        source,
        enabled,
        status: match status {
            DaemonPluginStatus::Running => PluginStatus::Running,
            DaemonPluginStatus::Disabled => PluginStatus::Disabled,
            DaemonPluginStatus::Failed => PluginStatus::Failed,
        },
        directory: path,
        error,
        id,
    }
}

fn plugin_source_label(installation: &paseo_protocol::PluginInstallation) -> String {
    match &installation.identity {
        PluginSourceIdentity::Directory { path } => format!("directory · {path}"),
        PluginSourceIdentity::Git {
            remote,
            plugin_path,
            ..
        } => format!("git · {remote} · {plugin_path}"),
        PluginSourceIdentity::Npm {
            package_name,
            plugin_path,
            ..
        } => format!("npm · {package_name} · {plugin_path}"),
    }
}

fn short_revision(revision: &str) -> String {
    if revision.len() >= 40
        && revision.len() <= 64
        && revision
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        revision.chars().take(7).collect()
    } else {
        revision.to_owned()
    }
}

async fn fetch_agent_control_event(
    client: &mut DaemonClient,
    home: &Path,
    agent_id: String,
) -> Option<ControlEvent> {
    let request_id = new_request_id();
    let response_future = client.request(
        SessionInboundMessage::FetchAgent {
            request_id: request_id.clone(),
            agent_id: agent_id.clone(),
        },
        &request_id,
    );
    let history_future = fetch_agent_history(home.to_path_buf(), agent_id.clone());
    let (response, history_result) = tokio::join!(response_future, history_future);
    let (history, history_error) = match history_result {
        Ok(rows) => (rows, None),
        Err(error) => (
            Vec::new(),
            Some(format!(
                "Could not read timeline history for agent {agent_id}: {error}"
            )),
        ),
    };
    Some(match response {
        Ok(SessionOutboundMessage::FetchAgentResponse { payload }) => {
            let payload = *payload;
            let project = payload.project.into_option();
            let error = payload.error.into_option();
            match payload.agent.into_option() {
                Some(snapshot) => ControlEvent::Fetched(Box::new(ControlFetch {
                    agent_id: agent_id.clone(),
                    snapshot,
                    project,
                    history,
                    history_error,
                })),
                None => ControlEvent::agent_failed(
                    agent_id.clone(),
                    error.unwrap_or_else(|| "agent not found".to_owned()),
                ),
            }
        }
        Ok(_other) => ControlEvent::agent_failed(agent_id.clone(), "unexpected daemon response"),
        Err(error) => ControlEvent::agent_client_failed(agent_id.clone(), error),
    })
}

async fn send_prompt_control_event(
    client: &mut DaemonClient,
    agent_id: String,
    text: String,
) -> Option<ControlEvent> {
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::SendAgentMessage(Box::new(SendAgentMessageRequestPayload {
                request_id: request_id.clone(),
                agent_id: agent_id.clone(),
                text,
                source_agent_id: None,
                source_agent_server_id: None,
                session_mode: None,
                message_id: None,
                active_turn_behavior: Some(AgentActiveTurnBehavior::Steer),
                images: None,
                attachments: None,
            })),
            &request_id,
        )
        .await;
    send_prompt_response_event(agent_id, response)
}

/// Control event for a composer send reply; `None` when the prompt was accepted.
fn send_prompt_response_event(
    agent_id: String,
    response: Result<SessionOutboundMessage, paseo_client::ClientError>,
) -> Option<ControlEvent> {
    match response {
        Ok(SessionOutboundMessage::SendAgentMessageResponse { payload }) => {
            let payload = *payload;
            let error = payload.error.into_option();
            if payload.accepted && error.is_none() {
                None
            } else {
                Some(ControlEvent::agent_failed(
                    agent_id,
                    format!(
                        "daemon did not accept the prompt: {}",
                        error.unwrap_or_else(|| "request rejected".to_owned())
                    ),
                ))
            }
        }
        Ok(_other) => Some(ControlEvent::agent_failed(
            agent_id,
            "unexpected daemon response to prompt",
        )),
        Err(error) => Some(ControlEvent::agent_client_failed(agent_id, error)),
    }
}

async fn interrupt_agent_control_event(
    client: &mut DaemonClient,
    agent_id: String,
) -> Option<ControlEvent> {
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::CancelAgent {
                request_id: Some(request_id.clone()),
                agent_id: agent_id.clone(),
            },
            &request_id,
        )
        .await;
    match response {
        Ok(SessionOutboundMessage::CancelAgentResponse { payload }) => {
            let payload = *payload;
            let error = payload.error.into_option();
            if error.is_none() {
                None
            } else {
                Some(ControlEvent::agent_failed(
                    agent_id,
                    format!(
                        "daemon did not accept the interrupt: {}",
                        error.unwrap_or_else(|| "request rejected".to_owned())
                    ),
                ))
            }
        }
        Ok(_other) => Some(ControlEvent::agent_failed(
            agent_id,
            "unexpected daemon response to interrupt",
        )),
        Err(error) => Some(ControlEvent::agent_client_failed(agent_id, error)),
    }
}

async fn respond_permission_control_event(
    client: &mut DaemonClient,
    agent_id: String,
    permission_id: String,
    approved: bool,
) -> Option<ControlEvent> {
    let response = if approved {
        AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        }
    } else {
        AgentPermissionResponse::Deny {
            selected_action_id: None,
            message: None,
            interrupt: None,
        }
    };
    let result = client
        .send(SessionInboundMessage::AgentPermissionResponse {
            agent_id: agent_id.clone(),
            request_id: permission_id,
            response,
        })
        .await;
    result.err().map(|error| {
        ControlEvent::agent_failed(
            agent_id,
            format!("permission response was not sent: {error}"),
        )
    })
}

async fn fetch_agent_history(
    home: PathBuf,
    agent_id: String,
) -> Result<Vec<HistoricalTimelineRow>, String> {
    match tokio::task::spawn_blocking(move || read_agent_history(home, agent_id)).await {
        Ok(result) => result,
        Err(error) => Err(format!("timeline history task failed: {error}")),
    }
}

fn read_agent_history(
    home: PathBuf,
    agent_id: String,
) -> Result<Vec<HistoricalTimelineRow>, String> {
    let database = open_paseo_database(&home, &[TIMELINE_SCHEMA])
        .map_err(|error| format!("failed to open {}: {error}", home.display()))?;
    let backend = create_sqlite_timeline_backend(&database);
    let scope = TimelineScope::root(agent_id.clone());
    if backend
        .head(&scope)
        .map_err(|error| format!("failed to inspect timeline for agent {agent_id}: {error}"))?
        .is_none()
    {
        return Ok(Vec::new());
    }
    let page = backend
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                cursor: None,
                limit: Some(200),
                whole_turns: false,
            },
        )
        .map_err(|error| format!("failed to fetch timeline for agent {agent_id}: {error}"))?;
    Ok(page
        .rows
        .iter()
        .filter_map(|row| {
            let item = serde_json::from_value::<AgentTimelineItem>(row.row.item.clone()).ok()?;
            let seq = u64::try_from(row.row.seq).ok()?;
            Some(HistoricalTimelineRow {
                provider: row
                    .row
                    .provider
                    .clone()
                    .unwrap_or_else(|| "agent".to_owned()),
                item,
                timestamp: row.row.timestamp.clone(),
                epoch: page.epoch.clone(),
                seq,
            })
        })
        .collect())
}

fn historical_timeline_entry(
    directory: &mut DirectoryState,
    agent_id: &str,
    row: HistoricalTimelineRow,
) -> TimelineEntry {
    directory
        .seen_stream_positions
        .entry(agent_id.to_owned())
        .or_default()
        .insert((row.epoch.clone(), row.seq));
    timeline_entry(
        directory,
        agent_id,
        &row.provider,
        &row.item,
        &row.timestamp,
        Some(&row.epoch),
        Some(row.seq),
    )
}

fn upsert_agent(
    directory: &mut DirectoryState,
    snapshot: AgentSnapshot,
    project: Option<ProjectPlacement>,
) {
    directory
        .agents
        .insert(snapshot.id.clone(), BridgeAgentRecord { snapshot, project });
}

fn plugin_agents(directory: &DirectoryState) -> Vec<PluginAgent> {
    directory
        .agents
        .values()
        .map(|record| PluginAgent {
            id: record.snapshot.id.clone(),
            workspace_id: agent_workspace_id(record, &directory.workspaces),
        })
        .collect()
}

fn process_session_message(
    directory: &mut DirectoryState,
    message: SessionOutboundMessage,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    match message {
        SessionOutboundMessage::FetchWorkspacesResponse { payload } => {
            let payload = *payload;
            directory.workspaces = payload
                .entries
                .into_iter()
                .map(|workspace| (workspace.id.clone(), workspace))
                .collect();
            directory.workspaces_loaded = true;
            !directory.ready() || emit_directory(directory, events, waker)
        }
        SessionOutboundMessage::WorkspaceUpdate { payload } => {
            match *payload {
                WorkspaceUpdateKind::Upsert { workspace, .. } => {
                    directory
                        .workspaces
                        .insert(workspace.id.clone(), *workspace);
                }
                WorkspaceUpdateKind::Remove { id, .. } => {
                    directory.workspaces.remove(&id);
                }
            }
            !directory.ready() || emit_directory(directory, events, waker)
        }
        SessionOutboundMessage::FetchAgentsResponse { payload } => {
            let payload = *payload;
            directory.agents = payload
                .entries
                .into_iter()
                .map(|entry| {
                    let agent = entry.agent;
                    (
                        agent.id.clone(),
                        BridgeAgentRecord {
                            snapshot: agent,
                            project: Some(entry.project),
                        },
                    )
                })
                .collect();
            directory.agents_loaded = true;
            if !directory.ready() {
                return true;
            }
            if !emit_directory(directory, events, waker) {
                return false;
            }
            flush_all_pending_timeline(directory, events, waker);
            true
        }
        SessionOutboundMessage::AgentUpdate { payload } => {
            match *payload {
                AgentUpdatePayload::Upsert { agent, project, .. } => {
                    let agent_id = agent.id.clone();
                    upsert_agent(directory, *agent, project.into_option());
                    if !directory.ready() {
                        return true;
                    }
                    if !emit_directory(directory, events, waker) {
                        return false;
                    }
                    flush_pending_timeline(directory, &agent_id, events, waker);
                }
                AgentUpdatePayload::Remove { agent_id, .. } => {
                    directory.agents.remove(&agent_id);
                    directory.pending_timeline.remove(&agent_id);
                    directory.seen_stream_positions.remove(&agent_id);
                    return !directory.ready() || emit_directory(directory, events, waker);
                }
            }
            true
        }
        SessionOutboundMessage::AgentStatus { payload } => {
            let payload = *payload;
            if directory.agents.contains_key(&payload.agent_id) {
                let project = directory
                    .agents
                    .get(&payload.agent_id)
                    .and_then(|record| record.project.clone());
                upsert_agent(directory, *payload.info, project);
                return !directory.ready() || emit_directory(directory, events, waker);
            }
            true
        }
        SessionOutboundMessage::AgentPermissionRequest { payload } => {
            let payload = *payload;
            if !directory.ready() {
                return true;
            }
            let agent_id = payload.agent_id;
            if let Some(record) = directory.agents.get(&agent_id)
                && let Some(workspace_id) = agent_workspace_id(record, &directory.workspaces)
            {
                let request = permission_request_parts(&agent_id, &workspace_id, &payload.request);
                return emit(
                    events,
                    waker,
                    BridgeEvent::AgentPermissionRequested { agent_id, request },
                );
            }
            true
        }
        SessionOutboundMessage::AgentPermissionResolved { payload } => {
            let payload = *payload;
            if !directory.ready() {
                return true;
            }
            emit(
                events,
                waker,
                BridgeEvent::AgentPermissionResolved {
                    agent_id: payload.agent_id,
                    permission_id: payload.request_id,
                },
            )
        }
        SessionOutboundMessage::AgentStream { payload } => {
            let payload = *payload;
            match payload.event {
                AgentStreamEvent::Timeline { provider, item, .. } => {
                    if !remember_stream_position(
                        directory,
                        &payload.agent_id,
                        payload.epoch.as_deref(),
                        payload.seq,
                    ) {
                        return true;
                    }
                    let entry = timeline_entry(
                        directory,
                        &payload.agent_id,
                        &provider,
                        item.as_ref(),
                        &payload.timestamp,
                        payload.epoch.as_deref(),
                        payload.seq,
                    );
                    if directory.ready() && directory.agents.contains_key(&payload.agent_id) {
                        return emit(
                            events,
                            waker,
                            BridgeEvent::AgentTimeline {
                                agent_id: payload.agent_id,
                                entry,
                            },
                        );
                    }
                    let pending = directory
                        .pending_timeline
                        .entry(payload.agent_id)
                        .or_default();
                    if pending.len() < MAX_PENDING_TIMELINE_ITEMS {
                        pending.push(entry);
                    }
                }
                AgentStreamEvent::PermissionRequested { request, .. } => {
                    if directory.ready()
                        && let Some(record) = directory.agents.get(&payload.agent_id)
                        && let Some(workspace_id) =
                            agent_workspace_id(record, &directory.workspaces)
                    {
                        let request = permission_request_parts(
                            &payload.agent_id,
                            &workspace_id,
                            request.as_ref(),
                        );
                        return emit(
                            events,
                            waker,
                            BridgeEvent::AgentPermissionRequested {
                                agent_id: payload.agent_id,
                                request,
                            },
                        );
                    }
                }
                AgentStreamEvent::PermissionResolved { request_id, .. } => {
                    if !directory.ready() {
                        return true;
                    }
                    return emit(
                        events,
                        waker,
                        BridgeEvent::AgentPermissionResolved {
                            agent_id: payload.agent_id,
                            permission_id: request_id,
                        },
                    );
                }
                _ => {}
            }
            true
        }
        _ => true,
    }
}

fn remember_stream_position(
    directory: &mut DirectoryState,
    agent_id: &str,
    epoch: Option<&str>,
    seq: Option<u64>,
) -> bool {
    let (Some(epoch), Some(seq)) = (epoch, seq) else {
        return true;
    };
    let position = (epoch.to_owned(), seq);
    let positions = directory
        .seen_stream_positions
        .entry(agent_id.to_owned())
        .or_default();
    if !positions.insert(position) {
        return false;
    }
    if positions.len() > MAX_REMEMBERED_STREAM_POSITIONS
        && let Some(oldest) = positions.iter().next().cloned()
    {
        positions.remove(&oldest);
    }
    true
}

fn flush_all_pending_timeline(
    directory: &mut DirectoryState,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    let agent_ids: Vec<String> = directory.agents.keys().cloned().collect();
    for agent_id in agent_ids {
        flush_pending_timeline(directory, &agent_id, events, waker);
    }
}

fn flush_pending_timeline(
    directory: &mut DirectoryState,
    agent_id: &str,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    let Some(pending) = directory.pending_timeline.remove(agent_id) else {
        return;
    };
    for entry in pending {
        if !emit(
            events,
            waker,
            BridgeEvent::AgentTimeline {
                agent_id: agent_id.to_owned(),
                entry,
            },
        ) {
            return;
        }
    }
}

fn emit_directory(
    directory: &DirectoryState,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    emit(
        events,
        waker,
        BridgeEvent::Directory {
            workspaces: directory_snapshot(directory),
        },
    )
}

fn directory_snapshot(directory: &DirectoryState) -> Vec<Workspace> {
    let mut grouped: BTreeMap<String, Vec<AgentSession>> = BTreeMap::new();
    for record in directory.agents.values() {
        let Some(workspace_id) = agent_workspace_id(record, &directory.workspaces) else {
            continue;
        };
        let mut session = agent_session(&record.snapshot);
        for permission in &mut session.pending_permissions {
            permission.workspace_id = workspace_id.clone();
        }
        grouped.entry(workspace_id).or_default().push(session);
    }

    directory
        .workspaces
        .values()
        .map(|workspace| {
            let mut agents = grouped.remove(&workspace.id).unwrap_or_default();
            agents.sort_by(|left, right| {
                left.title
                    .cmp(&right.title)
                    .then_with(|| left.id.cmp(&right.id))
            });
            Workspace {
                id: workspace.id.clone(),
                name: workspace.name.clone(),
                path: workspace.workspace_directory.clone(),
                agents,
            }
        })
        .collect()
}

fn agent_workspace_id(
    record: &BridgeAgentRecord,
    workspaces: &BTreeMap<String, WorkspaceDescriptor>,
) -> Option<String> {
    if let Some(workspace_id) = record.snapshot.workspace_id.clone()
        && workspaces.contains_key(&workspace_id)
    {
        return Some(workspace_id);
    }
    if let Some(project) = record.project.as_ref()
        && let Some(workspace) = workspaces
            .values()
            .find(|workspace| workspace.workspace_directory == project.checkout.cwd)
    {
        return Some(workspace.id.clone());
    }
    workspaces
        .values()
        .find(|workspace| workspace.workspace_directory == record.snapshot.cwd)
        .map(|workspace| workspace.id.clone())
}

fn agent_session(snapshot: &AgentSnapshot) -> AgentSession {
    AgentSession {
        id: snapshot.id.clone(),
        title: snapshot
            .title
            .as_option()
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("Agent {}", short_id(&snapshot.id))),
        provider: provider_label(&snapshot.provider),
        status: agent_status(snapshot),
        timeline: Vec::new(),
        pending_permissions: snapshot
            .pending_permissions
            .iter()
            .map(|request| permission_request(snapshot, request))
            .collect(),
    }
}

fn permission_request(
    snapshot: &AgentSnapshot,
    request: &paseo_protocol::AgentPermissionRequest,
) -> PermissionRequest {
    permission_request_parts(
        &snapshot.id,
        snapshot.workspace_id.as_deref().unwrap_or_default(),
        request,
    )
}

pub fn permission_request_parts(
    agent_id: &str,
    workspace_id: &str,
    request: &paseo_protocol::AgentPermissionRequest,
) -> PermissionRequest {
    let summary = request
        .title
        .clone()
        .or_else(|| request.description.clone())
        .unwrap_or_else(|| format!("Allow {}?", request.name));
    let detail = permission_action_detail(request)
        .or_else(|| {
            request
                .description
                .clone()
                .or_else(|| request.title.clone())
        })
        .map(|detail| bounded_permission_detail(&detail))
        .unwrap_or_else(|| {
            "Review this action before approving it; no permission is granted automatically."
                .to_owned()
        });
    PermissionRequest {
        id: request.id.clone(),
        workspace_id: workspace_id.to_owned(),
        agent_id: agent_id.to_owned(),
        tool_name: request.name.clone(),
        summary,
        detail,
    }
}

fn permission_action_detail(request: &paseo_protocol::AgentPermissionRequest) -> Option<String> {
    request
        .detail
        .as_ref()
        .and_then(permission_tool_detail_text)
        .or_else(|| {
            request
                .input
                .as_ref()
                .and_then(|input| permission_input_detail(&request.name, input))
        })
}

fn permission_tool_detail_text(detail: &ToolCallDetail) -> Option<String> {
    match detail {
        ToolCallDetail::Shell { command, .. } => non_empty_permission_text(command),
        ToolCallDetail::Read { file_path, .. }
        | ToolCallDetail::Edit { file_path, .. }
        | ToolCallDetail::Write { file_path, .. } => non_empty_permission_text(file_path),
        ToolCallDetail::Search(search) => non_empty_permission_text(&search.query),
        ToolCallDetail::Fetch(fetch) => non_empty_permission_text(&fetch.url),
        ToolCallDetail::SubAgent {
            description,
            sub_agent_type,
            ..
        } => description
            .as_deref()
            .and_then(non_empty_permission_text)
            .or_else(|| {
                sub_agent_type
                    .as_deref()
                    .and_then(non_empty_permission_text)
            }),
        ToolCallDetail::PlainText { text, label, .. } => text
            .as_deref()
            .and_then(non_empty_permission_text)
            .or_else(|| label.as_deref().and_then(non_empty_permission_text)),
        ToolCallDetail::Plan { text } => non_empty_permission_text(text),
        ToolCallDetail::Unknown { input, .. } => compact_permission_json_value(input),
        ToolCallDetail::WorktreeSetup {
            commands,
            worktree_path,
            branch_name,
            ..
        } => commands
            .iter()
            .find_map(|command| non_empty_permission_text(&command.command))
            .or_else(|| non_empty_permission_text(worktree_path))
            .or_else(|| non_empty_permission_text(branch_name)),
    }
}

fn permission_input_detail(tool_name: &str, input: &BTreeMap<String, Value>) -> Option<String> {
    let tool_name = tool_name.to_ascii_lowercase();
    let relevant = if matches!(tool_name.as_str(), "bash" | "powershell" | "shell") {
        input.get("command").and_then(Value::as_str)
    } else if matches!(
        tool_name.as_str(),
        "edit" | "multiedit" | "write" | "read" | "notebookedit"
    ) {
        input
            .get("file_path")
            .or_else(|| input.get("notebook_path"))
            .or_else(|| input.get("path"))
            .and_then(Value::as_str)
    } else {
        None
    };
    relevant
        .and_then(non_empty_permission_text)
        .or_else(|| compact_permission_input(input))
}

fn compact_permission_input(input: &BTreeMap<String, Value>) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    serde_json::to_string(input).ok()
}

fn compact_permission_json_value(value: &Value) -> Option<String> {
    if value.is_null() || value.as_object().is_some_and(|object| object.is_empty()) {
        return None;
    }
    serde_json::to_string(value).ok()
}

fn non_empty_permission_text(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn bounded_permission_detail(detail: &str) -> String {
    let detail = detail.trim();
    if detail.chars().count() <= MAX_PERMISSION_DETAIL_CHARS {
        return detail.to_owned();
    }
    let mut bounded = detail
        .chars()
        .take(MAX_PERMISSION_DETAIL_CHARS - 1)
        .collect::<String>();
    bounded.push('…');
    bounded
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn provider_label(provider: &str) -> String {
    match provider {
        "claude" => "Claude Code".to_owned(),
        other => other.to_owned(),
    }
}

fn agent_status(snapshot: &AgentSnapshot) -> AgentStatus {
    if !snapshot.pending_permissions.is_empty() {
        return AgentStatus::WaitingForPermission;
    }
    if snapshot.active_turn.as_value().is_some()
        || matches!(
            snapshot.status,
            paseo_protocol::AgentStatus::Running | paseo_protocol::AgentStatus::Initializing
        )
    {
        return AgentStatus::Streaming;
    }
    if matches!(snapshot.status, paseo_protocol::AgentStatus::Error) {
        return AgentStatus::Error;
    }
    AgentStatus::Idle
}

fn timeline_entry(
    directory: &mut DirectoryState,
    agent_id: &str,
    provider: &str,
    item: &AgentTimelineItem,
    timestamp: &str,
    epoch: Option<&str>,
    seq: Option<u64>,
) -> TimelineEntry {
    let id = match (epoch, seq) {
        (Some(epoch), Some(seq)) => format!("{agent_id}-{epoch}-{seq}"),
        _ => {
            let local = directory.next_local_timeline_seq;
            directory.next_local_timeline_seq += 1;
            format!("{agent_id}-live-{local}")
        }
    };
    let provider = provider_label(provider);
    let (kind, title, body, streaming) = match item {
        AgentTimelineItem::UserMessage { text, .. } => {
            (TimelineKind::User, "You".to_owned(), text.clone(), false)
        }
        AgentTimelineItem::AssistantMessage { text, .. } => {
            (TimelineKind::Assistant, provider, text.clone(), false)
        }
        AgentTimelineItem::Reasoning { text } => (
            TimelineKind::Assistant,
            format!("{provider} reasoning"),
            text.clone(),
            false,
        ),
        AgentTimelineItem::ToolCall { name, status, .. } => {
            let status_label = match status {
                ToolCallStatus::Running => "running",
                ToolCallStatus::Completed => "completed",
                ToolCallStatus::Failed => "failed",
                ToolCallStatus::Canceled => "canceled",
            };
            (
                TimelineKind::Tool,
                name.clone(),
                format!("Tool call {status_label}"),
                matches!(*status, ToolCallStatus::Running),
            )
        }
        AgentTimelineItem::Todo { items } => (
            TimelineKind::System,
            "Todo".to_owned(),
            format!("{} todo item(s)", items.len()),
            false,
        ),
        AgentTimelineItem::Error { message } => (
            TimelineKind::System,
            "Agent error".to_owned(),
            message.clone(),
            false,
        ),
        AgentTimelineItem::Notification { message, .. } => (
            TimelineKind::System,
            "Notification".to_owned(),
            message.clone(),
            false,
        ),
        AgentTimelineItem::Compaction { .. } => (
            TimelineKind::System,
            "Compaction".to_owned(),
            "Context compaction".to_owned(),
            false,
        ),
        AgentTimelineItem::Plugin { id, kind, .. } => (
            TimelineKind::Tool,
            format!("Plugin {kind}"),
            format!("Plugin timeline item {id}"),
            false,
        ),
        AgentTimelineItem::ProviderSwitch {
            from_provider,
            to_provider,
            ..
        } => (
            TimelineKind::System,
            "Provider switch".to_owned(),
            format!("{from_provider} switched to {to_provider}"),
            false,
        ),
    };
    TimelineEntry {
        id,
        kind,
        title,
        body,
        time: display_time(timestamp),
        streaming,
    }
}

fn display_time(timestamp: &str) -> String {
    timestamp
        .get(11..19)
        .filter(|time| !time.is_empty())
        .unwrap_or(timestamp)
        .to_owned()
}

#[cfg(test)]
mod protocol_error_tests {
    use super::*;

    fn protocol_error() -> paseo_client::ClientError {
        paseo_client::ClientError::Protocol {
            message: "daemon sent a malformed frame (invalid JSON)".to_owned(),
        }
    }

    #[test]
    fn protocol_errors_are_not_reported_as_an_unreachable_daemon() {
        assert_eq!(
            connection_lost_reason(protocol_error()),
            "daemon protocol error: daemon sent a malformed frame (invalid JSON)"
        );
        assert_eq!(
            ConnectFailure::client(protocol_error()).disconnected_reason(),
            "daemon protocol error: daemon sent a malformed frame (invalid JSON)"
        );
    }

    fn prompt_failure_event(
        response: Result<SessionOutboundMessage, paseo_client::ClientError>,
    ) -> BridgeEvent {
        let Some(ControlEvent::Failed {
            agent_id,
            kind,
            message,
        }) = send_prompt_response_event("agent-1".to_owned(), response)
        else {
            panic!("a failed composer send should produce an agent failure event");
        };
        agent_failure_event(&agent_id, kind, &message)
    }

    #[test]
    fn malformed_control_replies_to_a_prompt_are_reported_as_protocol_errors() {
        assert_eq!(
            prompt_failure_event(Err(protocol_error())),
            BridgeEvent::Error {
                title: "Daemon protocol error".to_owned(),
                message: "daemon protocol error: daemon sent a malformed frame (invalid JSON) \
                          (agent agent-1)"
                    .to_owned(),
            }
        );
    }

    #[test]
    fn rejected_prompts_stay_distinct_from_protocol_errors() {
        let rejected = SessionOutboundMessage::SendAgentMessageResponse {
            payload: Box::new(paseo_protocol::SendAgentMessageResponsePayload {
                request_id: "request-1".to_owned(),
                agent_id: "agent-1".to_owned(),
                accepted: false,
                delivery_status: None,
                message_id: None,
                active_turn_behavior: None,
                guidance: None,
                error: paseo_protocol::RequiredNullable::value("agent is busy".to_owned()),
            }),
        };
        assert_eq!(
            prompt_failure_event(Ok(rejected)),
            BridgeEvent::Error {
                title: "Agent operation failed".to_owned(),
                message: "Agent agent-1: daemon did not accept the prompt: agent is busy"
                    .to_owned(),
            }
        );
        let timeout = paseo_client::ClientError::Timeout {
            message: "daemon request request-1 timed out".to_owned(),
        };
        assert_eq!(
            prompt_failure_event(Err(timeout)),
            BridgeEvent::Error {
                title: "Agent operation failed".to_owned(),
                message: "Agent agent-1: daemon request request-1 timed out".to_owned(),
            }
        );
    }

    #[test]
    fn plugin_control_protocol_errors_keep_the_protocol_label() {
        assert_eq!(
            client_error_parts(protocol_error()),
            (
                None,
                "daemon protocol error: daemon sent a malformed frame (invalid JSON)".to_owned()
            )
        );
    }

    #[test]
    fn transport_failures_still_report_an_unreachable_daemon() {
        let closed = || paseo_client::ClientError::Closed {
            message: "daemon closed the connection".to_owned(),
        };
        assert_eq!(
            connection_lost_reason(closed()),
            "daemon unreachable: connection lost: daemon closed the connection"
        );
        assert_eq!(
            ConnectFailure::client(closed()).disconnected_reason(),
            "daemon unreachable: daemon closed the connection"
        );
    }
}
