//! Desktop daemon bridge running all network and daemon lifecycle work off the UI thread.
//!
//! The bridge owns one OS thread with a small tokio runtime. The UI sends commands through a
//! standard-library channel and receives UI-ready snapshots through another; every emitted event
//! invokes the Rune waker supplied by `AppSpec::setup`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::composer::search::{Items, Search};
use crate::daemon_host::{self, DaemonLauncher, DaemonStartError, DaemonStartRequest, OwnedDaemon};
use paseo_client::{
    ClientIdentity, DaemonClient, Entered, RejectionAction, daemon_not_running, new_request_id,
    normalize_host_target, read_running_lock, resolve_home,
};
use paseo_core::{
    TIMELINE_SCHEMA, TimelineFetchDirection, TimelineFetchOptions, TimelineScope,
    create_sqlite_timeline_backend, open_paseo_database, read_persisted_config,
};
use paseo_plugin_ui::{
    HostCallError, HostCompletion, RpcEventSink, RpcInvocation, RpcOutput, RpcSubscriptionEvent,
};
use paseo_protocol::workspace::{WorkspaceDescriptor, WorkspaceProjectDescriptor};
use paseo_protocol::{
    AgentAttachment, AgentMetric, AgentPermissionResponse, AgentRewindMode, AgentSnapshot,
    AgentStreamEvent, AgentTimelineCursor, AgentTimelineDirection, AgentTimelineItem,
    AgentTimelineListPromptsResponsePayload, AgentTimelineRetirement, AgentTimelineRewindPayload,
    AgentTimelineSearchResponsePayload, AgentUpdatePayload, FetchAgentTimelineResponsePayload,
    PluginCatalogCachedClientBundle, PluginCatalogEntry, PluginCatalogGetRequestPayload,
    PluginIdRequestPayload, PluginListItem as DaemonPluginListItem, PluginListRequestPayload,
    PluginLogStream as DaemonPluginLogStream, PluginLogsGetRequestPayload,
    PluginRpcInvokeRequestPayload, PluginSetRequiredRequestPayload, PluginSourceIdentity,
    PluginStatus as DaemonPluginStatus, ProjectPlacement, ProjectUpdatePayload, ProviderOptions,
    SessionEventSubscription, SessionInboundMessage, SessionOutboundMessage, SubscribeRequest,
    TextAttachment, TimelineFreshness, ToolCallDetail, ToolCallStatus, WorkspaceUpdateKind,
};
use paseo_protocol::{
    AgentSlashCommand, DirectorySuggestionEntry, DirectorySuggestionsRequest, ListCommandsRequest,
};
use paseo_protocol::{CompactionStatus, CompactionTrigger, NotificationLevel};
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinSet;
use tokio::time;

use crate::agent_usage::AgentRef;
use crate::bridge_composer;
use crate::bridge_sidebar::{CheckoutFacts, SidebarRequests, descriptor_facts, project_infos};
use crate::composer::{
    ComposerImage, ConfigChange, DraftControlsQuery, ForkSetup, ListedControls, NewAgentRequest,
    OutgoingMessage, ProviderCatalog, ProviderNotice, SendBehavior, ToggleControl, UploadedFile,
};
use crate::i18n::{Lang, LangHandle, tr, trf};
use crate::plugin_panel::{PluginCommandRef, PluginPanelCommand, PluginPanelSupervisor};
use crate::schedules::{Reply as ScheduleReply, Request as ScheduleRequest};
use crate::sidebar_model::{ProjectInfo, StatusBucket, UsageReportView};
use crate::state::{
    AgentSession, AgentStatus, ConnectionStatus, GitAction, GitRequest, HistoryEntry,
    MAX_PLUGIN_LOG_ENTRIES, PendingPermission, PluginActionKind, PluginActionOutcome,
    PluginInstallation, PluginLogEntry, PluginLogStream, PluginRuntimeSnapshot, PluginStatus,
    TimelineEntry, TimelineKind, TimelinePosition, Workspace,
};
use crate::timeline::{
    self, MessageImage, NoticeLevel, TimelineMarker, ToolCallView, ToolKind, ToolStatus,
    UnknownDetail, UnknownValue,
};
use crate::timeline_cache::{self, SavedTimeline};
use paseo_protocol::usage::UsageReportEntry;

mod host_devices;
mod host_profiles;
pub(crate) type HostControlsResult = Result<
    (
        Vec<paseo_protocol::AgentOptionControl>,
        paseo_protocol::ProviderOptions,
    ),
    String,
>;
mod authentication;
mod browser_host;
mod directory_pages;
pub(crate) mod host_plugins;
mod host_projects;
mod host_remote_data;
mod host_settings;
mod mcp_server;
mod plugin_entities;
mod plugin_files;
mod plugin_hosts;
mod plugin_session;
mod plugin_timelines;
mod remote_agent_live;
mod remote_heartbeat;
mod schedule_host;
#[cfg(test)]
mod tls_endpoints;
pub(crate) use host_settings::{RestartEvidence, restart_complete};
use host_settings::{
    host_client, host_dedicated_client, manager_client, remote_settings, restart_host,
    server_info_view, update_host,
};
pub(crate) use plugin_files::PluginFileCommand;
pub(crate) use plugin_session::PluginSessionCommand;
pub(crate) use plugin_timelines::PluginTimelineCommand;
mod queue;

#[cfg(test)]
pub(crate) fn queue_reply_for_test(
    message: &paseo_protocol::SessionOutboundMessage,
) -> Option<BridgeEvent> {
    queue::QueueRequests::default().reply(message, &mut Vec::new())
}
mod add_project;
pub use add_project::{AddProjectAction, AddProjectResult, supports_project_add};
mod navigation;
mod passwords;
mod project_sync;
mod saved_directory;
mod setup;
pub use setup::{SetupCommand, SetupUpdate};
mod terminals;
pub use terminals::{TerminalCommand, TerminalEvent};
mod tracks;
pub use tracks::{TrackCommand, TrackEvent};
mod recovery;
mod workspace_actions;
mod workspace_labels;
pub use workspace_actions::{CatalogEvent, LabelOperation, WorkspaceAction, WorkspaceActionEvent};
use workspace_labels::LabelReplica;
pub(crate) use workspace_labels::LabelSubscription;

const UI_COMMAND_POLL: Duration = Duration::from_millis(20);
const MAX_PENDING_TIMELINE_ITEMS: usize = 100;
const MAX_REMEMBERED_STREAM_POSITIONS: usize = 1_000;
const MAX_PERMISSION_DETAIL_CHARS: usize = 1_000;
const INITIAL_PLUGIN_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_PLUGIN_SYNC_RETRY_INITIAL: Duration = Duration::from_millis(100);
const INITIAL_PLUGIN_SYNC_RETRY_MAX: Duration = Duration::from_secs(1);
const DIRECTORY_RETRY_INITIAL: Duration = Duration::from_millis(100);
const DIRECTORY_RETRY_MAX: Duration = Duration::from_secs(5);
/// Reconnect backoff of the auxiliary host subscriptions (a non-displayed host's workspace
/// directory and the manager's events connection while routed).
const AUXILIARY_RECONNECT_INITIAL: Duration = Duration::from_millis(500);
const AUXILIARY_RECONNECT_MAX: Duration = Duration::from_secs(5);
/// Rows a catch-up reads at once.
const TIMELINE_HISTORY_LIMIT: u64 = 200;
/// Rows read for a selected agent's timeline, and for each page before them (upstream
/// `TIMELINE_FETCH_PAGE_SIZE`). They are not extended to whole turns: one turn can be tens of
/// thousands of rows.
const TIMELINE_PAGE_LIMIT: u64 = 40;
/// Forward pages a catch-up reads before it gives up on the shown rows: as many rows as the
/// desktop keeps of a timeline (`TIMELINE_HISTORY_LIMIT` each, 1,000 in all).
const TIMELINE_CATCH_UP_MAX_PAGES: usize = 5;
/// Session events the desktop renders, owned through
/// `session.events.set_subscription.request` (a subset of upstream's
/// `session-context.tsx` set). A modern daemon delivers them only through it.
const DESKTOP_SESSION_EVENTS: [SessionEventSubscription; 12] = [
    // Upstream's directory sync observes `project.update` (renames, adds and removals of
    // projects, including those without workspaces).
    SessionEventSubscription::ProjectUpdate,
    SessionEventSubscription::CheckoutStatusUpdate,
    SessionEventSubscription::AgentPermissionRequest,
    SessionEventSubscription::AgentPermissionResolved,
    SessionEventSubscription::AgentAttentionRequired,
    SessionEventSubscription::TerminalAttentionRequired,
    SessionEventSubscription::StatusUsageReportChanged,
    SessionEventSubscription::StatusPluginCatalogChanged,
    SessionEventSubscription::StatusPluginSettingsChanged,
    SessionEventSubscription::StatusDaemonConfigChanged,
    SessionEventSubscription::ActivityLog,
    SessionEventSubscription::ProvidersSnapshotUpdate,
];
/// How often the footer's usage is read again (upstream `USAGE_POLL_INTERVAL_MS`).
const USAGE_POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How soon a failed usage read is retried.
const USAGE_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Cross-thread wake callback with the same shape as Rune's native `Waker`.
pub type BridgeWaker = Arc<dyn Fn() + Send + Sync>;

/// A one-shot reply destination. Cloned commands keep the same channel identity.
#[derive(Clone, Debug)]
pub struct ProjectReply<T>(Arc<Sender<T>>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoveProjectError {
    /// The host changed nothing, because these workspaces have something to lose.
    Blocked(Vec<paseo_protocol::ProjectRemoveBlockedWorkspace>),
    Failed(String),
}

impl From<String> for RemoveProjectError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl RemoveProjectError {
    /// Reads the host's answer to a removal.
    pub(crate) fn response(
        response: &paseo_protocol::ProjectRemoveResponsePayload,
        project_id: &str,
        failed: &str,
    ) -> Result<(), Self> {
        if let Some(blocked) = response.blocked.as_ref().filter(|b| !b.is_empty()) {
            Err(Self::Blocked(blocked.clone()))
        } else if let Some(error) = response.error.as_option() {
            Err(Self::Failed(error.clone()))
        } else if !response.accepted || response.project_id != project_id {
            Err(Self::Failed(failed.to_owned()))
        } else {
            Ok(())
        }
    }
}

impl<T> PartialEq for ProjectReply<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for ProjectReply<T> {}

impl<T> ProjectReply<T> {
    pub fn channel() -> (Self, Receiver<T>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        (Self(Arc::new(sender)), receiver)
    }

    pub(crate) fn send(self, result: T) {
        let _ = self.0.send(result);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ProjectHeaders {
    pub(crate) host: String,
    pub(crate) remove: bool,
    pub(crate) icons: bool,
    pub(crate) revisions: BTreeMap<String, (Option<String>, bool)>,
}

impl ProjectHeaders {
    /// A known project's icon revision and whether it has a custom icon.
    pub fn icon_state(&self, project_id: &str) -> Option<(Option<&str>, bool)> {
        self.revisions
            .get(project_id)
            .map(|(revision, custom)| (revision.as_deref(), *custom))
    }
}

pub type HostIconResult = Result<(Option<String>, bool), String>;

#[derive(Clone, PartialEq, Eq)]
pub enum ProjectAction {
    Rename(Option<String>),
    SetIcon(paseo_protocol::ProjectIconSource),
    GetIcon,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginInstallSource {
    Registry(String),
    Directory(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct HistoryQuery {
    pub request_id: String,
    pub search: Option<String>,
    pub cursor: Option<String>,
    pub archived_only: bool,
    pub workspace_id: Option<String>,
    /// Rows per page, instead of the default for the kind of query.
    pub limit: Option<u32>,
}

impl HistoryQuery {
    pub(crate) fn new(search: &str, cursor: Option<String>, workspace_id: Option<String>) -> Self {
        let search = search.trim();
        Self {
            request_id: paseo_client::new_request_id(),
            search: (!search.is_empty()).then(|| search.to_owned()),
            cursor,
            archived_only: workspace_id.is_some(),
            workspace_id,
            limit: None,
        }
    }
}

/// Each edit owns a fresh reply slot. Late replies cannot overwrite a newer query.
pub type BranchReply<T> = Arc<std::sync::OnceLock<Result<T, String>>>;

#[derive(Clone, PartialEq)]
pub enum BranchQuery {
    DefaultBase {
        cwd: String,
        reply: BranchReply<Option<String>>,
    },
    PullRequests {
        cwd: String,
        query: String,
        reply: BranchReply<Vec<paseo_protocol::ForgeSearchItem>>,
    },
    ExactRefs {
        cwd: String,
        query: String,
        reply: BranchReply<Vec<String>>,
    },
    Suggestions {
        cwd: String,
        query: String,
        reply: BranchReply<Vec<String>>,
    },
    Validate {
        cwd: String,
        name: String,
        reply: BranchReply<()>,
    },
}

impl BranchQuery {
    pub(crate) fn reject(self, message: &str) {
        match self {
            Self::PullRequests { reply, .. } => {
                let _ = reply.set(Err(message.into()));
            }
            Self::DefaultBase { reply, .. } => {
                let _ = reply.set(Err(message.into()));
            }
            Self::ExactRefs { reply, .. } | Self::Suggestions { reply, .. } => {
                let _ = reply.set(Err(message.into()));
            }
            Self::Validate { reply, .. } => {
                let _ = reply.set(Err(message.into()));
            }
        }
    }
}

pub(crate) const FILE_SEARCH_PREFIX: &str = "desktop-file-search-";

// The session only needs the latest palette query. A single reply slot
// bounds storage and keeps older responses from completing newer searches.
struct FileSearch {
    request_id: String,
    reply: ProjectReply<Result<Vec<String>, String>>,
    deadline: time::Instant,
}

impl FileSearch {
    fn response(
        &self,
        message: &Result<SessionOutboundMessage, paseo_client::ClientError>,
    ) -> Option<Result<Vec<String>, String>> {
        match message {
            Ok(SessionOutboundMessage::DirectorySuggestionsResponse { payload })
                if payload.request_id == self.request_id =>
            {
                if let Some(error) = &payload.error.0 {
                    return Some(Err(error.clone()));
                }
                Some(Ok(payload
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == paseo_protocol::DirectorySuggestionKind::File)
                    .map(|entry| entry.path.clone())
                    .collect()))
            }
            Err(
                paseo_client::ClientError::Rpc {
                    request_id,
                    message,
                    ..
                }
                | paseo_client::ClientError::InvalidResponse {
                    request_id,
                    message,
                    ..
                },
            ) if *request_id == self.request_id => Some(Err(message.clone())),
            _ => None,
        }
    }
}

// Upstream's liveness timeout and collectDiagnostics' default session RPC timeout.
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(60);

/// One probe per socket. Retry replaces both pending requests, so a late pong
/// or report can never satisfy the new run. Only the report uses the UI id.
struct DiagnosticsProbe {
    lang: LangHandle,
    server_id: String,
    request_id: String,
    ping_id: String,
    started: time::Instant,
    ping_pending: bool,
    report_pending: bool,
}

impl DiagnosticsProbe {
    fn start(
        server_id: String,
        request_id: String,
        supported: bool,
        lang: LangHandle,
    ) -> (Self, Vec<SessionInboundMessage>) {
        let ping_id = format!("{request_id}-ping");
        let mut messages = vec![SessionInboundMessage::Ping {
            request_id: ping_id.clone(),
            client_sent_at: None,
        }];
        if supported {
            messages.push(SessionInboundMessage::Diagnostics {
                request_id: request_id.clone(),
            });
        }
        (
            Self {
                lang,
                server_id,
                request_id,
                ping_id,
                started: time::Instant::now(),
                ping_pending: true,
                report_pending: supported,
            },
            messages,
        )
    }

    fn latency(&mut self, result: Result<Duration, String>) -> BridgeEvent {
        self.ping_pending = false;
        BridgeEvent::DiagnosticsLatency {
            server_id: self.server_id.clone(),
            request_id: self.request_id.clone(),
            result,
        }
    }

    fn report(&mut self, result: Result<String, String>) -> BridgeEvent {
        self.report_pending = false;
        BridgeEvent::DiagnosticsReport {
            server_id: self.server_id.clone(),
            request_id: self.request_id.clone(),
            result,
        }
    }

    fn expire(&mut self, elapsed: Duration) -> Option<BridgeEvent> {
        if self.ping_pending && elapsed >= PING_TIMEOUT {
            return Some(self.latency(Err(tr(self.lang.get(), "タイムアウトしました").into())));
        }
        if self.report_pending && elapsed >= DIAGNOSTICS_TIMEOUT {
            return Some(self.report(Err(tr(self.lang.get(), "タイムアウトしました").into())));
        }
        None
    }

    fn response(
        &mut self,
        message: &Result<SessionOutboundMessage, paseo_client::ClientError>,
    ) -> Option<BridgeEvent> {
        let elapsed = self.started.elapsed();
        match message {
            Ok(SessionOutboundMessage::Pong { payload })
                if self.ping_pending && payload.request_id == self.ping_id =>
            {
                Some(self.latency(if elapsed < PING_TIMEOUT {
                    Ok(elapsed)
                } else {
                    Err(tr(self.lang.get(), "タイムアウトしました").into())
                }))
            }
            Ok(SessionOutboundMessage::DiagnosticsResponse { payload })
                if self.report_pending && payload.request_id == self.request_id =>
            {
                Some(self.report(if elapsed < DIAGNOSTICS_TIMEOUT {
                    Ok(payload.diagnostic.clone())
                } else {
                    Err(tr(self.lang.get(), "タイムアウトしました").into())
                }))
            }
            Err(
                paseo_client::ClientError::Rpc {
                    request_id,
                    message,
                    ..
                }
                | paseo_client::ClientError::InvalidResponse {
                    request_id,
                    message,
                    ..
                },
            ) => {
                if self.ping_pending && *request_id == self.ping_id {
                    Some(self.latency(Err(message.clone())))
                } else if self.report_pending && *request_id == self.request_id {
                    Some(self.report(Err(message.clone())))
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// Probes a host on its own connection. A routed session's events socket answers only for the
/// displayed host, so the manager keeps its own diagnostics connection.
async fn probe_diagnostics_host(
    connector: ComposerConnector,
    server_id: String,
    request_id: String,
    supported: bool,
) -> Vec<BridgeEvent> {
    let lang = &connector.lang;
    let mut client = match host_client(&connector, &server_id).await {
        Ok(client) => client,
        Err(message) => return failed_diagnostics(server_id, request_id, supported, message),
    };
    let diagnostics_supported = client
        .server_info()
        .features
        .as_ref()
        .and_then(|features| features.get("daemonDiagnostics"))
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let ping_id = format!("{request_id}-ping");
    let started = time::Instant::now();
    let ping = SessionInboundMessage::Ping {
        request_id: ping_id.clone(),
        client_sent_at: None,
    };
    let latency = match client
        .request_with_timeout(ping, &ping_id, PING_TIMEOUT)
        .await
    {
        Ok(SessionOutboundMessage::Pong { .. }) if started.elapsed() < PING_TIMEOUT => {
            Ok(started.elapsed())
        }
        Ok(_) => Err(tr(lang.get(), "タイムアウトしました").to_owned()),
        Err(error) => Err(diagnostics_error(lang, error)),
    };
    let mut events = vec![BridgeEvent::DiagnosticsLatency {
        server_id: server_id.clone(),
        request_id: request_id.clone(),
        result: latency,
    }];
    if !supported {
        return events;
    }
    if !diagnostics_supported {
        events.push(BridgeEvent::DiagnosticsReport {
            server_id,
            request_id,
            result: Err(tr(lang.get(), "このホストではサポートされていません").to_owned()),
        });
        return events;
    }
    let started = time::Instant::now();
    let report = match client
        .request_with_timeout(
            SessionInboundMessage::Diagnostics {
                request_id: request_id.clone(),
            },
            &request_id,
            DIAGNOSTICS_TIMEOUT,
        )
        .await
    {
        Ok(SessionOutboundMessage::DiagnosticsResponse { payload })
            if started.elapsed() < DIAGNOSTICS_TIMEOUT =>
        {
            Ok(payload.diagnostic.clone())
        }
        Ok(_) => Err(tr(lang.get(), "タイムアウトしました").to_owned()),
        Err(error) => Err(diagnostics_error(lang, error)),
    };
    events.push(BridgeEvent::DiagnosticsReport {
        server_id,
        request_id,
        result: report,
    });
    client.completed();
    events
}

fn diagnostics_error(lang: &LangHandle, error: paseo_client::ClientError) -> String {
    match error {
        paseo_client::ClientError::Timeout { .. } => {
            tr(lang.get(), "タイムアウトしました").to_owned()
        }
        other => client_error_parts(lang.get(), other).1,
    }
}

fn failed_diagnostics(
    server_id: String,
    request_id: String,
    supported: bool,
    message: String,
) -> Vec<BridgeEvent> {
    let mut events = vec![BridgeEvent::DiagnosticsLatency {
        server_id: server_id.clone(),
        request_id: request_id.clone(),
        result: Err(message.clone()),
    }];
    if supported {
        events.push(BridgeEvent::DiagnosticsReport {
            server_id,
            request_id,
            result: Err(message),
        });
    }
    events
}

/// One timeline owner for the visible set. Only the focused agent owns a message queue.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ViewedAgents {
    pub focused: Option<String>,
    pub visible: BTreeSet<String>,
}

impl ViewedAgents {
    fn from_command(command: BridgeCommand) -> Self {
        match command {
            BridgeCommand::ViewAgents(agents) => agents,
            BridgeCommand::SelectAgent { agent_id } => Self {
                focused: Some(agent_id.clone()),
                visible: BTreeSet::from([agent_id]),
            },
            BridgeCommand::DeselectAgent => Self::default(),
            _ => unreachable!("expected a timeline selection"),
        }
    }
}

/// Unlike a user attachment, a Markdown image may be relative to the agent's cwd.
#[derive(Clone, PartialEq)]
pub struct MarkdownImageRequest {
    pub(crate) server_id: String,
    pub(crate) cwd: String,
    pub(crate) path: String,
    pub(crate) reply: ProjectReply<Option<Vec<u8>>>,
}

/// What the pull request tab asks a forge for.
#[derive(Clone, Debug, PartialEq)]
pub enum PullRequestRead {
    /// Its reviews and comments.
    Timeline {
        number: u64,
        owner: String,
        name: String,
    },
    /// The output and failed logs of one check.
    Check {
        number: Option<u64>,
        owner: String,
        name: String,
        check_run_id: Option<u64>,
        workflow_run_id: Option<u64>,
    },
    /// The jobs of a GitLab pipeline, answered like a check.
    Pipeline {
        number: u64,
        id: u64,
        /// How long to wait before asking.
        after: Duration,
    },
}

/// Commands sent by the UI thread to the daemon bridge.
#[derive(Clone, PartialEq)]
pub enum BridgeCommand {
    SetBrowserHost(bool),
    BrowserAutomationResponse(paseo_protocol::BrowserAutomationExecuteResponsePayload),
    WatchFiles(ProjectReply<FileBridgeEvent>),
    File(FileRequest),
    Schedule(String, ScheduleRequest),
    ExplorerChanges {
        workspace: String,
        cwd: String,
        mode: paseo_protocol::CheckoutDiffMode,
        /// The base branch, on a host that takes one. Otherwise the host picks it.
        base_ref: Option<String>,
        ignore_whitespace: bool,
        generation: u64,
    },
    /// Puts the changed file, and the path it was renamed from, back to the last commit.
    ExplorerDiscard {
        workspace: String,
        cwd: String,
        path: String,
        old_path: Option<String>,
        generation: u64,
    },
    ExplorerChangesUnsubscribe {
        workspace: String,
    },
    ExplorerPullRequest {
        workspace: String,
        cwd: String,
        read: PullRequestRead,
        generation: u64,
    },
    ExplorerList {
        workspace: String,
        cwd: String,
        path: String,
        generation: u64,
    },
    ExplorerSearch {
        workspace: String,
        cwd: String,
        query: String,
        generation: u64,
    },
    ExplorerCreate {
        workspace: String,
        cwd: String,
        path: String,
        generation: u64,
        name: String,
        kind: paseo_protocol::FileExplorerEntryKind,
    },
    ExplorerRename {
        workspace: String,
        cwd: String,
        path: String,
        generation: u64,
        name: String,
    },
    ExplorerDownload {
        workspace: String,
        cwd: String,
        path: String,
        generation: u64,
        destination: PathBuf,
    },
    ExplorerDuplicate {
        workspace: String,
        cwd: String,
        path: String,
        generation: u64,
    },
    ExplorerDelete {
        workspace: String,
        cwd: String,
        path: String,
        generation: u64,
    },

    Heartbeat(paseo_protocol::ClientHeartbeatPayload),
    /// Keep a dedicated heartbeat connection to the peer that owns the displayed remote agent.
    RemoteHeartbeat {
        server_id: String,
        payload: Option<paseo_protocol::ClientHeartbeatPayload>,
    },
    ClearAgentAttention(String),
    /// Clear unread attention on the host that owns the displayed remote agent.
    ClearRemoteAgentAttention {
        server_id: String,
        agent_id: String,
    },
    SyncQueue {
        /// Set when the queue belongs to the displayed remote agent's host.
        server_id: Option<String>,
        agent_id: String,
    },
    WithdrawQueued {
        /// Set when the queue belongs to the displayed remote agent's host.
        server_id: Option<String>,
        agent_id: String,
        message_id: String,
        edit: bool,
    },
    PromoteQueued {
        /// Set when the queue belongs to the displayed remote agent's host.
        server_id: Option<String>,
        agent_id: String,
        message_id: String,
        behavior: paseo_protocol::ActiveTurnBehavior,
    },
    Branch(BranchQuery),
    FetchArchivedTimeline {
        agent_id: String,
        before: Option<AgentTimelineCursor>,
        reply: ProjectReply<Result<ArchivedTimelinePage, String>>,
    },
    ListArchivedWorkspaces {
        query: Option<String>,
        include_background: Option<bool>,
        reply: ProjectReply<Result<Vec<paseo_protocol::ArchivedWorkspacePayload>, String>>,
    },
    RecoverWorkspace {
        workspace_id: String,
        reply: ProjectReply<Result<(), String>>,
    },
    Setup(SetupCommand),
    WatchSetup(ProjectReply<SetupUpdate>),
    CollectDiagnostics {
        server_id: String,
        request_id: String,
        supported: bool,
    },
    Track(TrackCommand),
    Terminal(TerminalCommand),
    ArchiveAgents(Vec<String>),
    RenameAgent {
        agent_id: String,
        name: String,
    },
    RestartDaemon {
        kill_terminals: bool,
        server_id: String,
    },
    /// Asks the restarted host whether every terminal ended.
    ConfirmRestart {
        server_id: String,
    },
    UpdateDaemon {
        server_id: String,
    },
    AddConnectedHost {
        server_id: String,
        connection: String,
        label: Option<String>,
    },
    UpdateConnectedHost {
        server_id: String,
        registration_id: String,
        enabled: Option<bool>,
        label: Option<String>,
    },
    RemoveConnectedHost {
        server_id: String,
        registration_id: String,
    },
    HostProjectRename {
        server_id: String,
        project_id: String,
        custom_name: Option<String>,
    },
    /// What removing a project would lose, asked before the confirmation.
    HostProjectInspect {
        server_id: String,
        project_id: String,
    },
    HostProjectRemove {
        server_id: String,
        project_id: String,
        /// Remove the project even if the host warns about its workspaces.
        force: bool,
    },
    HostProjectConfigRead {
        server_id: String,
        repo_root: String,
    },
    HostProjectConfigWrite {
        server_id: String,
        repo_root: String,
        config: serde_json::Value,
        expected_revision: Option<paseo_protocol::ProjectConfigRevision>,
    },
    HostPluginInstallSource {
        server_id: String,
        source: String,
    },
    HostPluginRemove {
        server_id: String,
        plugin_id: String,
    },
    HostPluginUpdatePreview {
        server_id: String,
    },
    HostPluginUpdateApply {
        server_id: String,
        proposals: Vec<serde_json::Value>,
    },
    /// Switch the displayed session to a connected host (empty or the manager id returns
    /// to the manager).
    SelectHost {
        server_id: String,
        request_id: u64,
    },
    FetchHostRemoteData {
        server_id: String,
    },
    /// Fetch the sidebar directory (workspaces and projects) of a host that is not displayed.
    FetchHostWorkspaceDirectory {
        server_id: String,
    },
    FetchRemoteSettings {
        server_id: String,
    },
    SetHostDaemonConfig {
        server_id: String,
        patch: serde_json::Value,
    },
    ChangeHostAccess {
        server_id: String,
        change: crate::state::AccessChange,
    },
    InviteToHost {
        server_id: String,
        request: Box<paseo_protocol::AccessInvitationCreateRequest>,
    },
    /// Signs in to the manager with what the user typed after it refused the connection.
    SignIn(Entered),
    SetHostDaemonPassword {
        server_id: String,
        password: Option<String>,
        current_password: Option<String>,
    },
    /// Reads the devices of a host, and reports their changes until the next read.
    FetchHostDevices {
        server_id: String,
    },
    LeaveHostDevices,
    /// Follows the MCP Servers of exactly these hosts, besides the shown one.
    WatchMcpServers(Vec<String>),
    McpServer {
        server_id: String,
        request_id: String,
        ask: crate::state::McpServerAsk,
    },
    Authentication(crate::state::AuthCommand),
    SaveHostProfile {
        server_id: String,
        label: Option<String>,
        avatar: Option<paseo_protocol::AccessAvatarSource>,
    },
    FetchAccountAvatar {
        server_id: String,
        account_id: String,
        revision: String,
    },
    SetHostTailscale {
        server_id: String,
        enabled: bool,
        confirmed: Option<bool>,
    },
    SetRemotePluginsEnabled {
        server_id: String,
        enabled: bool,
    },
    FetchHostProviders {
        generation: u64,
        server_id: String,
    },
    FetchHostProviderControls {
        server_id: String,
        request_id: String,
        draft_config: paseo_protocol::ProviderDraftConfig,
    },
    RefreshHostProvider {
        server_id: String,
        provider: String,
    },
    PatchHostProviders {
        server_id: String,
        patch: paseo_protocol::MutableDaemonConfigPatch,
    },
    /// Make the selected agent current on the daemon connection and refresh its snapshot.
    SelectAgent {
        agent_id: String,
    },
    ViewAgents(ViewedAgents),
    FetchOlderTimeline {
        agent_id: String,
        cursor: AgentTimelineCursor,
        request_id: u64,
    },
    FetchTimelineWindow {
        agent_id: String,
        cursor: AgentTimelineCursor,
        request_id: u64,
    },
    SearchTimeline {
        agent_id: String,
        query: String,
        cursor: Option<u64>,
        request_id: u64,
    },
    ListTimelinePrompts {
        agent_id: String,
        request_id: u64,
    },
    RetryTimeline {
        agent_id: String,
    },
    /// Keep the end of a timeline of `server_id` for the next start of the app.
    SaveTimeline {
        server_id: String,
        timeline: Box<SavedTimeline>,
    },
    /// No agent is selected any more; its timeline subscription is dropped.
    DeselectAgent,
    /// Send a text-only prompt to an existing agent under a fresh message id. A shorthand for
    /// tests and tools: the composer sends [`BridgeCommand::SendMessage`], whose outcome it waits
    /// for. The prompt is never logged by the bridge.
    SendPrompt {
        agent_id: String,
        text: String,
    },
    /// Cancel the agent's active turn.
    InterruptAgent {
        agent_id: String,
    },
    /// Answer one pending agent permission request without ever auto-allowing it.
    RespondPermission {
        agent_id: String,
        permission_id: String,
        response: AgentPermissionResponse,
    },
    RefreshPlugins,
    InstallPlugin {
        source: PluginInstallSource,
        enable_first: bool,
    },
    RemovePlugin {
        plugin_id: String,
    },
    SetPluginsEnabled {
        enabled: bool,
    },
    SetPluginApprovals {
        server_id: String,
        allowed: BTreeSet<String>,
        bypass: bool,
    },
    /// Runs the client plugins of these hosts, and stops those of all others but the manager.
    RunHostPlugins(crate::state::HostPluginsWanted),
    /// Enable one installed plugin after an explicit user action.
    EnablePlugin {
        plugin_id: String,
    },
    /// Disable one installed plugin after an explicit user action.
    DisablePlugin {
        plugin_id: String,
    },
    /// Reload one installed plugin after an explicit user action.
    ReloadPlugin {
        plugin_id: String,
    },
    /// Mark one installed plugin as required, or no longer required.
    SetPluginRequired {
        plugin_id: String,
        required: bool,
    },
    /// Read the bounded recent log tail for a selected plugin.
    FetchPluginLogs {
        plugin_id: String,
    },
    /// Fetch one plugin registry listing detail (readme, scorecard, history).
    FetchPluginRegistryDetail {
        id: String,
    },
    /// Ask the local daemon whether installed plugin sources have updates.
    PreviewPluginUpdates,
    /// Apply update proposals on the local daemon.
    ApplyPluginUpdates {
        proposals: Vec<serde_json::Value>,
    },
    PluginTimelineRows(crate::state::PluginRows),
    /// Asks the plugins what they draw in place of these rows.
    TransformTimeline(Box<crate::timeline_transform::TransformRequest>),
    PluginCompact(bool),
    PluginNavigation {
        sidebar_visible: bool,
        current_screen: Option<crate::state::PluginScreenRoute>,
        /// `AppSettings::hidden_sidebar_items`.
        hidden_items: crate::preferences::HiddenSidebarItems,
        sidebar_view: crate::plugin_sidebar_view::SidebarViewMount,
    },
    /// Update the workspace identity supplied to plugin workspace-panel rendering.
    PluginWorkspaceInput {
        theme: crate::theme::PluginTheme,
        host_label: String,
        workspace_id: String,
        workspace_name: String,
        open_panels: crate::state::OpenPluginPanels,
    },
    /// Dispatch one event against an exact previously rendered plugin tree revision.
    DispatchPluginUiEvent {
        plugin_id: String,
        panel_id: String,
        revision: u64,
        handler_id: u64,
        payload: Option<serde_json::Value>,
    },
    SelectPluginCommand {
        plugin_id: String,
        item_id: String,
        target: paseo_plugin_ui::CommandTarget,
    },
    /// Runs a plugin's `/name args`.
    RunPluginSlashCommand {
        plugin_id: String,
        name: String,
        args: String,
        target: paseo_plugin_ui::CommandTarget,
    },
    /// Runs what a plugin does when one of its notifications is opened. A
    /// [`BridgeEvent::PluginNotificationOpened`] answers.
    OpenPluginNotification {
        plugin_id: String,
        opened: paseo_plugin_ui::PluginNotificationOpened,
    },
    /// Runs a plugin's action: by the handlers of the mounted `surfaces`, innermost first, or its
    /// own `run`.
    RunPluginAction {
        /// Names the run in [`BridgeEvent::PluginActionDeclined`].
        run_id: u64,
        plugin_id: String,
        action: String,
        surfaces: Vec<u64>,
        target: paseo_plugin_ui::CommandTarget,
    },
    /// Press one plugin composer pill (the contribution's `key`), or the menu item at `path`.
    PressPluginComposerPill {
        plugin_id: String,
        pill_key: String,
        path: Vec<String>,
    },
    /// What became of the page of a plugin's `HtmlFrame`.
    PluginHtmlFrame {
        plugin_id: String,
        frame: String,
        event: paseo_plugin_ui::HtmlFrameEvent,
    },
    /// The composer plugins draw pills above.
    PluginComposer(crate::plugin_composer::ComposerMount),
    /// The plugin panel's tab was closed in the Explorer.
    PluginPanelTabClosed {
        plugin_id: String,
        tab: paseo_plugin_ui::PluginPanelTab,
    },
    /// The user dismissed the popover of this plugin's sidebar item.
    ClosePluginSidebarPopover(String),
    /// The file tabs plugins' file panels show.
    PluginFilePanels(crate::file_panels::FilePanelMounts),
    ListImportSessions {
        generation: u64,
        options: paseo_protocol::FetchRecentProviderSessionsOptions,
    },
    ImportSession {
        generation: u64,
        options: paseo_protocol::ImportAgentOptions,
    },
    /// A row action on the events connection, correlated independently of other requests.
    WorkspaceAction(WorkspaceAction),
    WatchProjectHeaders(ProjectReply<ProjectHeaders>),
    AddProject {
        action: AddProjectAction,
        reply: ProjectReply<Result<AddProjectResult, String>>,
    },
    HostProjectIcon {
        server_id: String,
        project_id: String,
        action: ProjectAction,
        reply: ProjectReply<HostIconResult>,
    },
    ProjectAction {
        project_id: String,
        action: ProjectAction,
        reply: ProjectReply<Result<Option<String>, String>>,
    },
    RemoveProject {
        project_id: String,
        /// Remove the project even if the host warns about its workspaces.
        force: bool,
        reply: ProjectReply<Result<(), RemoveProjectError>>,
    },
    /// Pin or unpin a workspace (`workspace.pin.set.request`).
    SetWorkspacePinned {
        workspace_id: String,
        pinned: bool,
    },
    /// Create a directory workspace in a project (`workspace.create.request`).
    CreateWorkspace {
        project_id: Option<String>,
        path: String,
    },
    FetchPeer {
        server_id: String,
        agent_id: String,
    },
    /// Read an agent's metadata and one timeline page from another host.
    FetchRemoteAgent {
        server_id: String,
        agent_id: String,
        request_id: u64,
        before: Option<AgentTimelineCursor>,
    },
    /// Keep a live timeline and session-event subscription open for a displayed remote agent.
    WatchRemoteAgent {
        server_id: String,
        agent_id: String,
    },
    /// Stop the live subscription for a remote agent that is no longer displayed.
    UnwatchRemoteAgent {
        server_id: String,
        agent_id: String,
    },
    /// Send a message to the displayed agent on another host.
    SendRemoteMessage {
        server_id: String,
        agent_id: String,
        text: String,
        request_id: u64,
        message_id: String,
        images: Vec<ComposerImage>,
        attachments: Vec<AgentAttachment>,
        switch: Option<Box<paseo_protocol::QueuedProviderSwitch>>,
        behavior: SendBehavior,
    },
    /// Cancel the displayed remote agent's active turn on its host.
    InterruptRemoteAgent {
        server_id: String,
        agent_id: String,
    },
    /// Read the provider catalogue from the displayed remote agent's host.
    FetchRemoteProviders {
        server_id: String,
        generation: u64,
        if_none_match: Option<String>,
        cwd: Option<String>,
    },
    /// List the remote agent's toggle controls for its current model.
    FetchRemoteAgentControls {
        server_id: String,
        agent_id: String,
        query: DraftControlsQuery,
        /// The agent's current option values, so the host resolves the controls with them
        /// instead of the provider's defaults (#582).
        options: ProviderOptions,
    },
    /// Upload a composer attachment to the remote agent's host.
    UploadRemoteFile {
        server_id: String,
        attachment_id: u64,
        path: PathBuf,
        file_name: String,
        mime_type: String,
    },
    /// List slash commands for the remote agent's host.
    ListRemoteCommands {
        server_id: String,
        request: ListCommandsRequest,
    },
    /// Ask the remote agent's host for @file completions.
    RemoteDirectorySuggestions {
        server_id: String,
        request: DirectorySuggestionsRequest,
    },
    /// Ask the remote agent's host whether a reply-link path is a directory.
    RemoteExplorerList {
        server_id: String,
        workspace: String,
        cwd: String,
        path: String,
        generation: u64,
    },
    /// Change a control of the remote agent through its host.
    SetRemoteAgentConfig {
        server_id: String,
        agent_id: String,
        provider: String,
        seq: u64,
        change: ConfigChange,
    },
    /// Answer one pending permission request on another host.
    RespondRemotePermission {
        server_id: String,
        agent_id: String,
        permission_id: String,
        response: AgentPermissionResponse,
    },
    /// Rewind the displayed agent on another host to a user prompt.
    RewindRemoteAgent {
        server_id: String,
        agent_id: String,
        message_id: String,
        mode: AgentRewindMode,
        request_id: u64,
    },
    /// Read the agent history, archived agents included.
    FetchHistory,
    SearchFiles {
        request_id: String,
        cwd: String,
        query: String,
        reply: ProjectReply<Result<Vec<String>, String>>,
    },
    /// A correlated page or workspace archive read.
    FetchHistoryPage(HistoryQuery),
    RefreshHistoryAgent {
        request_id: String,
        agent_id: String,
    },
    /// Read the usage reports now.
    RefreshUsage {
        force: bool,
    },
    /// Read the usage of the account an agent runs under, on the agent's own host.
    RefreshAgentUsage {
        agent: AgentRef,
        request_id: u64,
        force: bool,
    },
    /// Run a git action on a workspace's checkout.
    GitAction {
        workspace_id: String,
        cwd: String,
        request: GitRequest,
    },
    /// Send a composer message (text, images and uploaded files) to an existing agent.
    SendMessage(Box<OutgoingMessage>),
    /// Create an agent from a draft composer (`agent.create.request`).
    CreateAgent(Box<NewAgentRequest>),
    /// Create a seeded draft, optionally in a new workspace.
    CreateForkAgent(Box<NewAgentRequest>, Box<ForkSetup>),
    Rewind {
        agent_id: String,
        message_id: String,
        mode: AgentRewindMode,
    },
    /// Capture the conversation up to a completed reply, or up to now during a turn.
    ForkContext {
        request_id: String,
        agent_id: String,
        boundary_cursor: Option<AgentTimelineCursor>,
        boundary_message_id: Option<String>,
    },
    /// Change one control of an agent (`set_agent_model/mode/thinking_request` or
    /// `agent.config.apply.request`); `seq` names the change in the answer.
    SetAgentConfig {
        agent_id: String,
        provider: String,
        seq: u64,
        change: ConfigChange,
    },
    FetchMarkdownImage(MarkdownImageRequest),
    FetchMessageImage {
        server_id: Option<String>,
        path: String,
    },
    /// Upload a file for a composer attachment (`file.upload.request` and binary frames).
    UploadFile {
        attachment_id: u64,
        path: PathBuf,
        file_name: String,
        mime_type: String,
    },
    DirectorySuggestions(DirectorySuggestionsRequest),
    SearchAttachments(Search),
    ListCommands(ListCommandsRequest),
    /// Read the provider catalogue (`get_providers_snapshot_request`).
    FetchProviders {
        generation: u64,
        if_none_match: Option<String>,
        cwd: Option<String>,
    },
    /// List a draft's toggle controls (`provider.controls.list.request`).
    FetchDraftControls(DraftControlsQuery),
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
            Self::ViewAgents(agents) => formatter.debug_tuple("ViewAgents").field(agents).finish(),
            Self::FetchOlderTimeline {
                agent_id,
                cursor,
                request_id,
            } => formatter
                .debug_struct("FetchOlderTimeline")
                .field("agent_id", agent_id)
                .field("cursor", cursor)
                .field("request_id", request_id)
                .finish(),
            Self::FetchTimelineWindow { .. } => formatter.write_str("FetchTimelineWindow"),
            Self::SearchTimeline { .. } => formatter.write_str("SearchTimeline"),
            Self::ListTimelinePrompts { .. } => formatter.write_str("ListTimelinePrompts"),
            Self::SaveTimeline { .. } => formatter.write_str("SaveTimeline"),
            Self::RetryTimeline { agent_id } => formatter
                .debug_tuple("RetryTimeline")
                .field(agent_id)
                .finish(),
            Self::DeselectAgent => formatter.write_str("DeselectAgent"),
            Self::SyncQueue { .. } => formatter.write_str("SyncQueue"),
            Self::WithdrawQueued { .. } => formatter.write_str("WithdrawQueued"),
            Self::PromoteQueued { .. } => formatter.write_str("PromoteQueued"),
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
                ..
            } => formatter
                .debug_struct("RespondPermission")
                .field("agent_id", agent_id)
                .field("permission_id", permission_id)
                .finish_non_exhaustive(),
            Self::RefreshPlugins => formatter.write_str("RefreshPlugins"),
            Self::InstallPlugin { .. } => formatter.write_str("InstallPlugin"),
            Self::RemovePlugin { plugin_id } => formatter
                .debug_tuple("RemovePlugin")
                .field(plugin_id)
                .finish(),
            Self::SetPluginsEnabled { enabled } => formatter
                .debug_tuple("SetPluginsEnabled")
                .field(enabled)
                .finish(),
            Self::SetPluginApprovals { .. } => formatter.write_str("SetPluginApprovals"),
            Self::RunHostPlugins(_) => formatter.write_str("RunHostPlugins"),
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
            Self::SetPluginRequired {
                plugin_id,
                required,
            } => formatter
                .debug_struct("SetPluginRequired")
                .field("plugin_id", plugin_id)
                .field("required", required)
                .finish(),
            Self::FetchPluginLogs { plugin_id } => formatter
                .debug_struct("FetchPluginLogs")
                .field("plugin_id", plugin_id)
                .finish(),
            Self::FetchPluginRegistryDetail { id } => formatter
                .debug_struct("FetchPluginRegistryDetail")
                .field("id", id)
                .finish(),
            Self::PreviewPluginUpdates => formatter.write_str("PreviewPluginUpdates"),
            Self::ApplyPluginUpdates { proposals } => formatter
                .debug_struct("ApplyPluginUpdates")
                .field("proposals", &proposals.len())
                .finish(),
            Self::PluginCompact(_) => formatter.write_str("PluginCompact"),
            Self::PluginNavigation { .. } => formatter.write_str("PluginNavigation"),
            Self::PluginTimelineRows(rows) => formatter
                .debug_tuple("PluginTimelineRows")
                .field(&rows.len())
                .finish(),
            Self::TransformTimeline(_) => formatter.write_str("TransformTimeline"),
            Self::PluginWorkspaceInput { workspace_id, .. } => formatter
                .debug_struct("PluginWorkspaceInput")
                .field("workspace_id", workspace_id)
                .finish_non_exhaustive(),
            Self::DispatchPluginUiEvent {
                plugin_id,
                panel_id,
                revision,
                handler_id,
                ..
            } => formatter
                .debug_struct("DispatchPluginUiEvent")
                .field("plugin_id", plugin_id)
                .field("panel_id", panel_id)
                .field("revision", revision)
                .field("handler_id", handler_id)
                .finish(),
            Self::SelectPluginCommand {
                plugin_id, item_id, ..
            } => formatter
                .debug_struct("SelectPluginCommand")
                .field("plugin_id", plugin_id)
                .field("item_id", item_id)
                .finish(),
            Self::RunPluginSlashCommand {
                plugin_id, name, ..
            } => formatter
                .debug_struct("RunPluginSlashCommand")
                .field("plugin_id", plugin_id)
                .field("name", name)
                .finish(),
            Self::OpenPluginNotification { plugin_id, .. } => formatter
                .debug_struct("OpenPluginNotification")
                .field("plugin_id", plugin_id)
                .finish(),
            Self::RunPluginAction {
                plugin_id, action, ..
            } => formatter
                .debug_struct("RunPluginAction")
                .field("plugin_id", plugin_id)
                .field("action", action)
                .finish(),
            Self::PluginFilePanels(mounts) => formatter
                .debug_tuple("PluginFilePanels")
                .field(mounts)
                .finish(),
            Self::PluginPanelTabClosed { plugin_id, tab } => formatter
                .debug_struct("PluginPanelTabClosed")
                .field("plugin_id", plugin_id)
                .field("tab", tab)
                .finish(),
            Self::ClosePluginSidebarPopover(plugin_id) => formatter
                .debug_tuple("ClosePluginSidebarPopover")
                .field(plugin_id)
                .finish(),
            Self::PluginHtmlFrame { plugin_id, .. } => formatter
                .debug_struct("PluginHtmlFrame")
                .field("plugin_id", plugin_id)
                .finish_non_exhaustive(),
            Self::PluginComposer(mount) => formatter
                .debug_tuple("PluginComposer")
                .field(mount)
                .finish(),
            Self::PressPluginComposerPill {
                plugin_id,
                pill_key,
                path,
            } => formatter
                .debug_struct("PressPluginComposerPill")
                .field("plugin_id", plugin_id)
                .field("pill_key", pill_key)
                .field("path", path)
                .finish(),
            Self::Setup(_) => formatter.write_str("Setup"),
            Self::WatchSetup(_) => formatter.write_str("WatchSetup"),
            Self::Track(_) => formatter.write_str("Track"),
            // Terminal input is what the user types: keep it out of logs.
            Self::Terminal(_) => formatter.write_str("Terminal"),
            Self::ArchiveAgents(_) => formatter.write_str("ArchiveAgents"),
            Self::RenameAgent { .. } => formatter.write_str("RenameAgent"),
            Self::WatchProjectHeaders(_) => formatter.write_str("WatchProjectHeaders"),
            Self::AddProject { .. } => formatter.write_str("AddProject(..)"),
            Self::HostProjectIcon { .. } => formatter.write_str("HostProjectIcon(..)"),
            Self::ProjectAction { .. } => formatter.write_str("ProjectAction(..)"),
            Self::RemoveProject { .. } => formatter.write_str("RemoveProject(..)"),
            BridgeCommand::Schedule(..) => formatter.write_str("Schedule(..)"),
            Self::SetBrowserHost(enabled) => formatter
                .debug_tuple("SetBrowserHost")
                .field(enabled)
                .finish(),
            Self::BrowserAutomationResponse(_) => formatter.write_str("BrowserAutomationResponse"),
            Self::WatchFiles(_) => formatter.write_str("WatchFiles"),
            Self::File(_) => formatter.write_str("File(..)"),
            BridgeCommand::ExplorerList { .. }
            | BridgeCommand::ExplorerChanges { .. }
            | BridgeCommand::ExplorerChangesUnsubscribe { .. }
            | BridgeCommand::ExplorerSearch { .. }
            | BridgeCommand::ExplorerCreate { .. }
            | BridgeCommand::ExplorerRename { .. }
            | BridgeCommand::ExplorerDownload { .. }
            | BridgeCommand::ExplorerDuplicate { .. }
            | BridgeCommand::ExplorerDiscard { .. }
            | BridgeCommand::ExplorerPullRequest { .. }
            | BridgeCommand::ExplorerDelete { .. } => formatter.write_str("Explorer(..)"),
            Self::Branch(_) => formatter.write_str("Branch(..)"),
            Self::FetchArchivedTimeline { .. } => formatter.write_str("FetchArchivedTimeline"),
            Self::ListArchivedWorkspaces { .. } => formatter.write_str("ListArchivedWorkspaces"),
            Self::RecoverWorkspace { .. } => formatter.write_str("RecoverWorkspace"),
            Self::ListImportSessions { generation, .. } => formatter
                .debug_struct("ListImportSessions")
                .field("generation", generation)
                .finish_non_exhaustive(),
            Self::ImportSession { generation, .. } => formatter
                .debug_struct("ImportSession")
                .field("generation", generation)
                .finish_non_exhaustive(),
            Self::WorkspaceAction(_) => formatter.write_str("WorkspaceAction(..)"),
            Self::SetWorkspacePinned {
                workspace_id,
                pinned,
            } => formatter
                .debug_struct("SetWorkspacePinned")
                .field("workspace_id", workspace_id)
                .field("pinned", pinned)
                .finish(),
            Self::CreateWorkspace { project_id, .. } => formatter
                .debug_struct("CreateWorkspace")
                .field("project_id", project_id)
                .finish_non_exhaustive(),
            Self::RestartDaemon { server_id, .. } => formatter
                .debug_struct("RestartDaemon")
                .field("server_id", server_id)
                .finish(),
            Self::ConfirmRestart { .. } => formatter.write_str("ConfirmRestart"),
            Self::UpdateDaemon { .. } => formatter.write_str("UpdateDaemon"),
            Self::SetHostDaemonConfig { .. } => formatter.write_str("SetHostDaemonConfig"),
            Self::SetHostDaemonPassword { .. } => formatter.write_str("SetHostDaemonPassword"),
            Self::ChangeHostAccess { .. } => formatter.write_str("ChangeHostAccess"),
            Self::InviteToHost { .. } => formatter.write_str("InviteToHost"),
            Self::SignIn(_) => formatter.write_str("SignIn"),
            Self::FetchHostDevices { .. } => formatter.write_str("FetchHostDevices"),
            Self::LeaveHostDevices => formatter.write_str("LeaveHostDevices"),
            Self::WatchMcpServers(_) => formatter.write_str("WatchMcpServers"),
            Self::McpServer { .. } => formatter.write_str("McpServer"),
            Self::Authentication(_) => formatter.write_str("Authentication"),
            Self::SaveHostProfile { .. } => formatter.write_str("SaveHostProfile"),
            Self::FetchAccountAvatar { .. } => formatter.write_str("FetchAccountAvatar"),
            Self::SetHostTailscale { .. } => formatter.write_str("SetHostTailscale"),
            Self::HostProjectRename { .. } => formatter.write_str("HostProjectRename"),
            Self::HostProjectInspect { .. } => formatter.write_str("HostProjectInspect"),
            Self::HostProjectRemove { .. } => formatter.write_str("HostProjectRemove"),
            Self::HostProjectConfigRead { .. } => formatter.write_str("HostProjectConfigRead"),
            Self::HostProjectConfigWrite { .. } => formatter.write_str("HostProjectConfigWrite"),
            Self::HostPluginInstallSource { .. } => formatter.write_str("HostPluginInstallSource"),
            Self::HostPluginRemove { .. } => formatter.write_str("HostPluginRemove"),
            Self::HostPluginUpdatePreview { .. } => formatter.write_str("HostPluginUpdatePreview"),
            Self::HostPluginUpdateApply { .. } => formatter.write_str("HostPluginUpdateApply"),
            Self::FetchHostRemoteData { .. } => formatter.write_str("FetchHostRemoteData"),
            Self::FetchHostWorkspaceDirectory { .. } => {
                formatter.write_str("FetchHostWorkspaceDirectory")
            }
            Self::FetchRemoteSettings { .. } => formatter.write_str("FetchRemoteSettings"),
            Self::SetRemotePluginsEnabled { .. } => formatter.write_str("SetRemotePluginsEnabled"),
            Self::FetchHostProviders { .. } => formatter.write_str("FetchHostProviders"),
            Self::FetchHostProviderControls { .. } => {
                formatter.write_str("FetchHostProviderControls")
            }
            Self::RefreshHostProvider { .. } => formatter.write_str("RefreshHostProvider"),
            Self::AddConnectedHost { .. } => formatter.write_str("AddConnectedHost"),
            Self::UpdateConnectedHost { .. } => formatter.write_str("UpdateConnectedHost"),
            Self::RemoveConnectedHost { .. } => formatter.write_str("RemoveConnectedHost"),
            Self::PatchHostProviders { .. } => formatter.write_str("PatchHostProviders"),
            Self::FetchPeer { .. } => formatter.write_str("FetchPeer"),
            Self::FetchRemoteAgent { .. } => formatter.write_str("FetchRemoteAgent"),
            Self::WatchRemoteAgent {
                server_id,
                agent_id,
            } => formatter
                .debug_struct("WatchRemoteAgent")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .finish(),
            Self::UnwatchRemoteAgent { .. } => formatter.write_str("UnwatchRemoteAgent"),
            Self::SendRemoteMessage {
                server_id,
                agent_id,
                request_id,
                message_id,
                images,
                attachments,
                ..
            } => formatter
                .debug_struct("SendRemoteMessage")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .field("request_id", request_id)
                .field("message_id", message_id)
                .field("images", &images.len())
                .field("attachments", &attachments.len())
                .finish_non_exhaustive(),
            Self::InterruptRemoteAgent {
                server_id,
                agent_id,
            } => formatter
                .debug_struct("InterruptRemoteAgent")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .finish(),
            Self::FetchRemoteProviders {
                server_id,
                generation,
                ..
            } => formatter
                .debug_struct("FetchRemoteProviders")
                .field("server_id", server_id)
                .field("generation", generation)
                .finish_non_exhaustive(),
            Self::FetchRemoteAgentControls {
                server_id,
                agent_id,
                ..
            } => formatter
                .debug_struct("FetchRemoteAgentControls")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .finish_non_exhaustive(),
            Self::UploadRemoteFile {
                server_id,
                attachment_id,
                ..
            } => formatter
                .debug_struct("UploadRemoteFile")
                .field("server_id", server_id)
                .field("attachment_id", attachment_id)
                .finish_non_exhaustive(),
            Self::ListRemoteCommands { server_id, .. } => formatter
                .debug_struct("ListRemoteCommands")
                .field("server_id", server_id)
                .finish_non_exhaustive(),
            Self::RemoteDirectorySuggestions { server_id, .. } => formatter
                .debug_struct("RemoteDirectorySuggestions")
                .field("server_id", server_id)
                .finish_non_exhaustive(),
            Self::RemoteExplorerList { server_id, .. } => formatter
                .debug_struct("RemoteExplorerList")
                .field("server_id", server_id)
                .finish_non_exhaustive(),
            Self::SetRemoteAgentConfig {
                server_id,
                agent_id,
                seq,
                change,
                ..
            } => formatter
                .debug_struct("SetRemoteAgentConfig")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .field("seq", seq)
                .field("change", change)
                .finish_non_exhaustive(),
            Self::RespondRemotePermission {
                server_id,
                agent_id,
                permission_id,
                ..
            } => formatter
                .debug_struct("RespondRemotePermission")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .field("permission_id", permission_id)
                .finish_non_exhaustive(),
            Self::RewindRemoteAgent {
                server_id,
                agent_id,
                message_id,
                mode,
                request_id,
            } => formatter
                .debug_struct("RewindRemoteAgent")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .field("message_id", message_id)
                .field("mode", mode)
                .field("request_id", request_id)
                .finish(),
            Self::RefreshHistoryAgent { .. } => formatter.write_str("RefreshHistoryAgent"),
            Self::CollectDiagnostics { .. } => formatter.write_str("CollectDiagnostics(..)"),
            Self::SearchFiles { .. } => formatter.write_str("SearchFiles(..)"),
            Self::FetchHistory | Self::FetchHistoryPage(_) => formatter.write_str("FetchHistory"),
            Self::RefreshUsage { force } => formatter
                .debug_struct("RefreshUsage")
                .field("force", force)
                .finish(),
            Self::RefreshAgentUsage {
                agent,
                request_id,
                force,
            } => formatter
                .debug_struct("RefreshAgentUsage")
                .field("agent", agent)
                .field("request_id", request_id)
                .field("force", force)
                .finish(),
            Self::GitAction {
                workspace_id,
                request,
                ..
            } => formatter
                .debug_struct("GitAction")
                .field("workspace_id", workspace_id)
                .field("action", &request.action())
                .finish_non_exhaustive(),
            Self::SendMessage(message) => {
                formatter.debug_tuple("SendMessage").field(message).finish()
            }
            Self::CreateAgent(request) => {
                formatter.debug_tuple("CreateAgent").field(request).finish()
            }
            Self::CreateForkAgent(request, _) => formatter
                .debug_tuple("CreateForkAgent")
                .field(request)
                .finish(),
            Self::Heartbeat(payload) => formatter.debug_tuple("Heartbeat").field(payload).finish(),
            Self::RemoteHeartbeat { server_id, payload } => formatter
                .debug_struct("RemoteHeartbeat")
                .field("server_id", server_id)
                .field("payload", payload)
                .finish(),
            Self::ClearAgentAttention(id) => formatter
                .debug_tuple("ClearAgentAttention")
                .field(id)
                .finish(),
            Self::ClearRemoteAgentAttention {
                server_id,
                agent_id,
            } => formatter
                .debug_struct("ClearRemoteAgentAttention")
                .field("server_id", server_id)
                .field("agent_id", agent_id)
                .finish(),
            Self::Rewind { agent_id, mode, .. } => formatter
                .debug_struct("Rewind")
                .field("agent_id", agent_id)
                .field("mode", mode)
                .finish_non_exhaustive(),
            Self::ForkContext {
                request_id,
                agent_id,
                ..
            } => formatter
                .debug_struct("ForkContext")
                .field("request_id", request_id)
                .field("agent_id", agent_id)
                .finish_non_exhaustive(),
            Self::SetAgentConfig {
                agent_id,
                seq,
                change,
                ..
            } => formatter
                .debug_struct("SetAgentConfig")
                .field("agent_id", agent_id)
                .field("seq", seq)
                .field("change", change)
                .finish_non_exhaustive(),
            Self::FetchMarkdownImage(_) => formatter.write_str("FetchMarkdownImage"),
            Self::FetchMessageImage { .. } => formatter.write_str("FetchMessageImage"),
            Self::UploadFile {
                attachment_id,
                mime_type,
                ..
            } => formatter
                .debug_struct("UploadFile")
                .field("attachment_id", attachment_id)
                .field("mime_type", mime_type)
                .finish_non_exhaustive(),
            Self::DirectorySuggestions(_) => formatter.write_str("DirectorySuggestions"),
            Self::SearchAttachments(_) => formatter.write_str("SearchAttachments"),
            Self::ListCommands(_) => formatter.write_str("ListCommands"),
            Self::FetchProviders { .. } => formatter.write_str("FetchProviders"),
            Self::FetchDraftControls(query) => formatter
                .debug_tuple("FetchDraftControls")
                .field(&query.draft_id)
                .finish(),
            Self::SelectHost { .. } => formatter.write_str("SelectHost"),
            Self::Shutdown => formatter.write_str("Shutdown"),
        }
    }
}

/// Read snapshots are distinct from mutation acknowledgments so a background
/// refresh cannot complete an unrelated pending install or toggle.
#[derive(Clone, Debug, PartialEq)]
pub enum PluginGalleryUpdate {
    Config(Option<bool>),
    Registry(Option<Vec<crate::state::PluginRegistryEntry>>),
    /// Every category of the registry, in its order.
    Categories(Vec<String>),
    Descriptions(BTreeMap<String, String>),
    Clients(BTreeSet<String>),
    RuntimeDetails(String, crate::plugin_panel::PendingRuntimeDetails),
    Enabled(bool),
    Installed,
    Removed(String),
    Failed(String),
    LoadFailed(String),
}

/// A detached jump page. Neither cursor changes the live subscription's resume point.
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineWindow {
    pub retirements: Vec<AgentTimelineRetirement>,
    pub active_segment_start_seq: Option<u64>,
    pub entries: Vec<TimelineEntry>,
    pub start_cursor: AgentTimelineCursor,
    pub end_cursor: AgentTimelineCursor,
    pub has_older: bool,
}

/// An id belongs to one opening of one tab on one connection. The control
/// socket owns both the subscription and the ordered reads and writes.
#[derive(Clone, PartialEq)]
pub struct FileRequest {
    pub subscription_id: String,
    pub generation: u64,
    pub operation: FileOperation,
}

#[derive(Clone, PartialEq)]
pub enum FileOperation {
    Read {
        cwd: String,
        path: String,
        subscribe: bool,
    },
    Write {
        cwd: String,
        path: String,
        content: String,
        expected_modified_at: String,
        expected_revision: Option<String>,
    },
    Close,
}

/// Bytes of a daemon-classified image file, shown read-only by the file tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageFile {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub size: u64,
    pub modified_at: String,
    pub revision: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FileReply {
    Content(paseo_protocol::FileExplorerFile),
    Image(ImageFile),
    ReadOnly(&'static str),
    Written(paseo_protocol::FileWriteResult),
}

pub(crate) const MAX_EDITABLE_BYTES: u64 = 1024 * 1024;
// v0.20.3 desktop uses the web plain-text source budget.
pub(crate) const MAX_DISPLAY_BYTES: u64 = 50 * 1024 * 1024;
const TOO_LARGE: &str = "このファイルは大きすぎて表示できません";
pub(crate) const BINARY: &str = "バイナリプレビューが利用できません";

/// The file stream is scoped to one connection, just like WatchSetup.
#[derive(Clone, Debug, PartialEq)]
pub enum FileBridgeEvent {
    Reply {
        subscription_id: String,
        generation: u64,
        result: Result<FileReply, String>,
    },
    Update(Box<paseo_protocol::FsFileUpdatePayload>),
}

impl FileRequest {
    fn reply(self, result: Result<FileReply, String>) -> FileBridgeEvent {
        FileBridgeEvent::Reply {
            subscription_id: self.subscription_id,
            generation: self.generation,
            result,
        }
    }

    async fn execute(
        &mut self,
        client: &mut DaemonClient,
        subscriptions: &mut HashMap<String, String>,
        lang: &LangHandle,
    ) -> Result<FileReply, String> {
        use paseo_protocol::{FileVersion, FileVersionKind};
        match &mut self.operation {
            FileOperation::Read {
                cwd,
                path,
                subscribe,
            } => {
                if *subscribe {
                    let requested =
                        (!client.owned_subscriptions()).then(|| self.subscription_id.clone());
                    let response = client
                        .fs_file_subscribe(cwd, path, requested)
                        .await
                        .map_err(|e| e.to_string())?;
                    subscriptions.insert(self.subscription_id.clone(), response.subscription_id);
                    match response.initial {
                        FileVersion::Ready { size, kind, .. } => {
                            // A daemon-classified image is read as bytes and previewed by the tab.
                            if matches!(kind, Some(FileVersionKind::Binary)) {
                                return Ok(FileReply::ReadOnly(tr(lang.get(), BINARY)));
                            }
                            if size > MAX_DISPLAY_BYTES {
                                return Ok(FileReply::ReadOnly(tr(lang.get(), TOO_LARGE)));
                            }
                        }
                        FileVersion::Missing { .. } => {
                            return Err(
                                tr(lang.get(), "ファイルはディスク上から削除されました").into()
                            );
                        }
                        FileVersion::Error { error, .. } => return Err(error),
                    }
                }
                let file = match client
                    .read_file_bytes(cwd, path, Some(MAX_DISPLAY_BYTES))
                    .await
                {
                    Ok(file) => file,
                    Err(error) => {
                        return match error.to_string().as_str() {
                            "File is too large to display"
                            | "file size mismatch"
                            | "missing file content" => {
                                Ok(FileReply::ReadOnly(tr(lang.get(), TOO_LARGE)))
                            }
                            "missing file" => {
                                Err(tr(lang.get(), "ファイルの読み込みに失敗しました").into())
                            }
                            _ => Err(error.to_string()),
                        };
                    }
                };
                if file.mime.starts_with("image/") {
                    return Ok(FileReply::Image(ImageFile {
                        bytes: file.bytes,
                        mime_type: file.mime,
                        size: file.size,
                        modified_at: file.modified_at,
                        revision: file.revision,
                    }));
                }
                if file.encoding != paseo_protocol::FileTransferEncoding::Utf8 {
                    return Ok(FileReply::ReadOnly(tr(lang.get(), BINARY)));
                }
                let Ok(text) = String::from_utf8(file.bytes) else {
                    return Ok(FileReply::ReadOnly(tr(lang.get(), BINARY)));
                };
                Ok(file_content(
                    lang.get(),
                    paseo_protocol::FileExplorerFile {
                        path: path.clone(),
                        kind: "text".into(),
                        encoding: "utf-8".into(),
                        content: Some(text),
                        mime_type: Some(file.mime),
                        size: file.size,
                        modified_at: file.modified_at,
                        revision: file.revision,
                    },
                ))
            }
            FileOperation::Write {
                cwd,
                path,
                content,
                expected_modified_at,
                expected_revision,
            } => client
                .fs_file_write(
                    cwd,
                    path,
                    std::mem::take(content),
                    None,
                    expected_modified_at,
                    expected_revision.take(),
                )
                .await
                .map(|response| FileReply::Written(response.result))
                .map_err(|e| e.to_string()),
            FileOperation::Close => unreachable!("close has no content reply"),
        }
    }
}

fn file_content(lang: Lang, file: paseo_protocol::FileExplorerFile) -> FileReply {
    if file.kind != "text" || file.encoding != "utf-8" {
        FileReply::ReadOnly(tr(lang, BINARY))
    } else if file.size > MAX_DISPLAY_BYTES
        || file
            .content
            .as_ref()
            .is_none_or(|text| text.len() as u64 != file.size)
    {
        FileReply::ReadOnly(tr(lang, TOO_LARGE))
    } else {
        FileReply::Content(file)
    }
}

#[test]
fn file_tab_never_edits_binary_oversized_or_partial_content() {
    let mut file = paseo_protocol::FileExplorerFile {
        path: "note".into(),
        kind: "text".into(),
        encoding: "utf-8".into(),
        content: Some("日".into()),
        mime_type: None,
        size: 3,
        modified_at: "now".into(),
        revision: None,
    };
    assert!(matches!(
        file_content(Lang::Ja, file.clone()),
        FileReply::Content(_)
    ));
    file.size = 4;
    assert_eq!(
        file_content(Lang::Ja, file.clone()),
        FileReply::ReadOnly(TOO_LARGE)
    );
    file.size = MAX_EDITABLE_BYTES + 1;
    file.content = Some("x".repeat(file.size as usize));
    assert!(matches!(
        file_content(Lang::Ja, file.clone()),
        FileReply::Content(_)
    ));
    file.size = MAX_DISPLAY_BYTES + 1;
    assert_eq!(
        file_content(Lang::Ja, file.clone()),
        FileReply::ReadOnly(TOO_LARGE)
    );
    file.kind = "binary".into();
    file.content = None;
    assert_eq!(file_content(Lang::Ja, file), FileReply::ReadOnly(BINARY));
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExplorerReply {
    Changes {
        files: Vec<paseo_protocol::ParsedDiffFile>,
        diff_too_large: bool,
        subscribed: bool,
    },
    CheckoutUpdated,
    Downloaded,
    Listed(Vec<paseo_protocol::FileExplorerEntry>),
    Matches(Vec<DirectorySuggestionEntry>),
    Created(String),
    Renamed(String),
    Duplicated(String),
    Deleted,
    /// The path the discarded file had been renamed from.
    Discarded(Option<String>),
    /// None when the daemon does not know timelines.
    Timeline(Option<Box<paseo_protocol::PullRequestTimelineResponse>>),
    Check(Box<paseo_protocol::CheckDetails>),
}
fn explorer_event(command: BridgeCommand, result: Result<ExplorerReply, String>) -> BridgeEvent {
    match command {
        BridgeCommand::ExplorerChanges {
            workspace,
            generation,
            ..
        }
        | BridgeCommand::ExplorerPullRequest {
            workspace,
            generation,
            ..
        } => BridgeEvent::Explorer {
            workspace,
            path: crate::explorer::ROOT.into(),
            generation,
            result,
        },
        BridgeCommand::ExplorerList {
            workspace,
            path,
            generation,
            ..
        }
        | BridgeCommand::ExplorerSearch {
            workspace,
            query: path,
            generation,
            ..
        }
        | BridgeCommand::ExplorerCreate {
            workspace,
            path,
            generation,
            ..
        }
        | BridgeCommand::ExplorerRename {
            workspace,
            path,
            generation,
            ..
        }
        | BridgeCommand::ExplorerDownload {
            workspace,
            path,
            generation,
            ..
        }
        | BridgeCommand::ExplorerDuplicate {
            workspace,
            path,
            generation,
            ..
        }
        | BridgeCommand::ExplorerDiscard {
            workspace,
            path,
            generation,
            ..
        }
        | BridgeCommand::ExplorerDelete {
            workspace,
            path,
            generation,
            ..
        } => BridgeEvent::Explorer {
            workspace,
            path,
            generation,
            result,
        },
        _ => unreachable!("expected explorer command"),
    }
}

pub(crate) const EXPLORER_DOWNLOAD_LIMIT: u64 = 64 * 1024 * 1024;

fn download_transport(endpoint: &str) -> Option<paseo_client::DaemonTransport> {
    let ws = endpoint
        .strip_prefix("http://")
        .map(|s| format!("ws://{s}"));
    let target = paseo_client::parse_daemon_endpoint(ws.as_deref().unwrap_or(endpoint)).ok()?;
    match target.transport {
        paseo_client::DaemonTransport::Tcp { .. } => Some(target.transport),
        #[cfg(unix)]
        paseo_client::DaemonTransport::Unix { .. } => Some(target.transport),
        #[cfg(windows)]
        paseo_client::DaemonTransport::Pipe { .. } => Some(target.transport),
        _ => None,
    }
}

/// The listen address the bridge actually hands to `DaemonClient::connect`, including any
/// query credentials (`password`, `daemonPort`, `ssl`). The display form strips the query,
/// so connection-side consumers must take this value instead of the display endpoint, and
/// it must never be printed.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectListen(String);

impl ConnectListen {
    pub fn new(listen: impl Into<String>) -> Self {
        Self(listen.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ConnectListen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConnectListen(<redacted>)")
    }
}

pub(crate) fn local_workspace_endpoint(endpoint: &str) -> bool {
    use paseo_client::DaemonTransport;
    match download_transport(endpoint) {
        Some(DaemonTransport::Unix { .. } | DaemonTransport::Pipe { .. }) => true,
        Some(DaemonTransport::Tcp { authority, .. }) => {
            // Only trust literal loopback addresses and the exact localhost name.
            authority == "localhost"
                || authority == "[::1]"
                || authority
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
                || authority
                    .parse::<std::net::SocketAddr>()
                    .is_ok_and(|addr| addr.ip().is_loopback())
                || authority.starts_with("localhost:")
        }
        _ => false,
    }
}

const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

async fn http_download(
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    authority: &str,
    token: &str,
    destination: &Path,
    size: Option<u64>,
    lang: &LangHandle,
) -> io::Result<()> {
    use tokio::io::{AsyncWriteExt, BufReader, BufWriter};
    // Both daemons issue URL-safe tokens. Reject unexpected request delimiters.
    if !token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    {
        return Err(io::Error::other(tr(
            lang.get(),
            "ファイルのダウンロードトークンが無効です",
        )));
    }
    let request = format!(
        "GET /api/files/download?token={token} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    );
    time::timeout(DOWNLOAD_IDLE_TIMEOUT, stream.write_all(request.as_bytes())).await??;

    // Keep the original destination intact even on cancellation or a short body.
    struct PartialDownload(PathBuf);
    impl Drop for PartialDownload {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let path = destination.with_file_name(format!(".{}.part", new_request_id()));
    let mut options = tokio::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(&path).await?;
    let partial = PartialDownload(path);
    let mut writer = BufWriter::with_capacity(128 * 1024, file);
    let received = read_download_response(BufReader::new(stream), &mut writer, lang).await?;
    if size.is_some_and(|expected| expected != received) {
        return Err(io::Error::other(tr(
            lang.get(),
            "ファイルの転送が完了していないか、ファイルが変更されました",
        )));
    }
    writer.flush().await?;
    #[cfg(unix)]
    {
        let permissions = match tokio::fs::metadata(destination).await {
            Ok(existing) => existing.permissions(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Let the filesystem apply the process umask to an empty sibling.
                let probe = partial.0.with_extension("mode");
                let empty = options.mode(0o644).open(&probe).await?;
                let _cleanup = PartialDownload(probe);
                empty.metadata().await?.permissions()
            }
            Err(e) => return Err(e),
        };
        writer.get_ref().set_permissions(permissions).await?;
    }
    drop(writer);
    tokio::fs::rename(&partial.0, destination).await
}

async fn read_download_response(
    mut reader: impl tokio::io::AsyncBufRead + Unpin,
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    lang: &LangHandle,
) -> io::Result<u64> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    async fn line(
        reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
        lang: &LangHandle,
    ) -> io::Result<String> {
        let mut value = String::new();
        time::timeout(
            DOWNLOAD_IDLE_TIMEOUT,
            reader.take(16 * 1024).read_line(&mut value),
        )
        .await??;
        if !value.ends_with("\r\n") {
            return Err(io::Error::other(tr(
                lang.get(),
                "ダウンロード時のHTTP応答が不正です",
            )));
        }
        value.truncate(value.len() - 2);
        Ok(value)
    }

    let status = line(&mut reader, lang).await?;
    let mut fields = status.split_ascii_whitespace();
    if !matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err(io::Error::other(tr(
            lang.get(),
            "ダウンロード時のHTTPステータスが不正です",
        )));
    }
    let code = fields.next().unwrap_or_default();
    if code != "200" {
        return Err(io::Error::other(trf(
            lang.get(),
            "ファイルのダウンロードに失敗しました (HTTP {0})",
            &[code],
        )));
    }
    let mut length = None;
    let mut chunked = false;
    loop {
        let header = line(&mut reader, lang).await?;
        if header.is_empty() {
            break;
        }
        let (name, value) = header
            .split_once(':')
            .ok_or_else(|| io::Error::other(tr(lang.get(), "ヘッダーが不正です")))?;
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.trim().parse::<u64>().map_err(io::Error::other)?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.trim().eq_ignore_ascii_case("chunked");
        }
    }
    let mut received = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let size = if chunked {
            let header = line(&mut reader, lang).await?;
            let size = header.split(';').next().unwrap_or_default().trim();
            u64::from_str_radix(size, 16).map_err(io::Error::other)?
        } else {
            length.ok_or_else(|| {
                io::Error::other(tr(
                    lang.get(),
                    "ダウンロードするデータの長さが指定されていません",
                ))
            })?
        };
        if size == 0 {
            if chunked {
                while !line(&mut reader, lang).await?.is_empty() {}
            }
            return Ok(received);
        }
        let mut body = (&mut reader).take(size);
        while body.limit() != 0 {
            let n = time::timeout(DOWNLOAD_IDLE_TIMEOUT, body.read(&mut buffer)).await??;
            if n == 0 {
                return Err(io::Error::other(tr(
                    lang.get(),
                    "ダウンロードが完了していません",
                )));
            }
            writer.write_all(&buffer[..n]).await?;
            received += n as u64;
        }
        if !chunked {
            return Ok(received);
        }
        if !line(&mut reader, lang).await?.is_empty() {
            return Err(io::Error::other(tr(
                lang.get(),
                "ダウンロードしたデータのチャンクが不正です",
            )));
        }
    }
}

#[tokio::test]
async fn download_errors_follow_the_current_language() {
    let lang = LangHandle::new(Lang::En);
    let worker = lang.clone();
    let response = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
    for (language, expected) in [
        (Lang::En, "File download failed (HTTP 403)"),
        (Lang::Ja, "ファイルのダウンロードに失敗しました (HTTP 403)"),
    ] {
        lang.set(language);
        let error = read_download_response(&response[..], &mut Vec::new(), &worker)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}

#[tokio::test]
async fn explorer_download_decodes_chunks_and_rejects_failed_or_incomplete_responses() {
    let lang = LangHandle::new(Lang::Ja);
    let response =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n\xff\0\r\n1\r\nA\r\n0\r\n\r\n";
    let mut bytes = Vec::new();
    assert_eq!(
        read_download_response(&response[..], &mut bytes, &lang)
            .await
            .unwrap(),
        3
    );
    assert_eq!(bytes, b"\xff\0A");
    for bad in [
        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nab".as_slice(),
    ] {
        assert!(
            read_download_response(bad, &mut bytes, &lang)
                .await
                .is_err()
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn explorer_download_over_unix_preserves_destination_on_short_body() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("saved");
    std::fs::write(&destination, b"original").unwrap();
    let (client, server) = tokio::net::UnixStream::pair().unwrap();
    let serve = async {
        let mut reader = BufReader::new(server);
        let mut request = String::new();
        reader.read_line(&mut request).await.unwrap();
        assert_eq!(request, "GET /api/files/download?token=test HTTP/1.1\r\n");
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nab")
            .await
            .unwrap();
    };
    let lang = LangHandle::new(Lang::Ja);
    let download = http_download(client, "localhost", "test", &destination, Some(3), &lang);
    let ((), result) = tokio::join!(serve, download);
    assert!(result.is_err());
    assert_eq!(std::fs::read(destination).unwrap(), b"original");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

async fn explorer_download_token(
    client: &mut DaemonClient,
    cwd: &str,
    path: &str,
    lang: &LangHandle,
) -> Result<(String, Option<u64>), String> {
    let metadata = client
        .file_download_token(cwd, path)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(error) = metadata.error.0 {
        return Err(error);
    }
    let token = metadata
        .token
        .0
        .ok_or_else(|| tr(lang.get(), "ファイルのダウンロードトークンがありません"))?;
    Ok((token, metadata.size.0))
}

async fn download_explorer_file(
    transport: paseo_client::DaemonTransport,
    token: String,
    size: Option<u64>,
    destination: &Path,
    lang: &LangHandle,
) -> Result<ExplorerReply, String> {
    download_with_config(
        transport,
        token,
        size,
        destination,
        lang,
        paseo_core::tls::client_config,
    )
    .await
}

fn download_address(authority: &str, tls: bool) -> (&str, String) {
    if !authority.ends_with(']')
        && let Some((host, _)) = authority.rsplit_once(':')
    {
        (host, authority.to_owned())
    } else {
        let port = if tls { 443 } else { 80 };
        (authority, format!("{authority}:{port}"))
    }
}

async fn download_with_config(
    transport: paseo_client::DaemonTransport,
    token: String,
    size: Option<u64>,
    destination: &Path,
    lang: &LangHandle,
    config: impl FnOnce() -> io::Result<Arc<rustls::ClientConfig>>,
) -> Result<ExplorerReply, String> {
    use paseo_client::DaemonTransport;
    match transport {
        DaemonTransport::Tcp { authority, tls, .. } => {
            let (host, address) = download_address(&authority, tls);
            let connect = tokio::net::TcpStream::connect(address);
            let stream = time::timeout(DOWNLOAD_IDLE_TIMEOUT, connect)
                .await
                .map_err(|_| tr(lang.get(), "ファイルのダウンロードがタイムアウトしました"))?
                .map_err(|e| e.to_string())?;
            if tls {
                let name = paseo_core::tls::server_name(host).map_err(|e| e.to_string())?;
                let connector =
                    tokio_rustls::TlsConnector::from(config().map_err(|e| e.to_string())?);
                let stream = time::timeout(DOWNLOAD_IDLE_TIMEOUT, connector.connect(name, stream))
                    .await
                    .map_err(|_| tr(lang.get(), "ファイルのダウンロードがタイムアウトしました"))?
                    .map_err(|e| format!("TLS handshake with {authority} failed: {e}"))?;
                http_download(stream, &authority, &token, destination, size, lang).await
            } else {
                http_download(stream, &authority, &token, destination, size, lang).await
            }
        }
        #[cfg(unix)]
        DaemonTransport::Unix { socket_path } => {
            let connect = tokio::net::UnixStream::connect(socket_path);
            let stream = time::timeout(DOWNLOAD_IDLE_TIMEOUT, connect)
                .await
                .map_err(|_| tr(lang.get(), "ファイルのダウンロードがタイムアウトしました"))?
                .map_err(|e| e.to_string())?;
            http_download(stream, "localhost", &token, destination, size, lang).await
        }
        DaemonTransport::Pipe { path } => {
            let connect = paseo_client::connect_pipe(&path);
            let stream = time::timeout(DOWNLOAD_IDLE_TIMEOUT, connect)
                .await
                .map_err(|_| tr(lang.get(), "ファイルのダウンロードがタイムアウトしました"))?
                .map_err(|e| e.to_string())?;
            http_download(stream, "localhost", &token, destination, size, lang).await
        }
        _ => {
            return Err(tr(
                lang.get(),
                "この接続方式ではHTTPダウンロードを利用できません",
            )
            .into());
        }
    }
    .map_err(|e| e.to_string())?;
    Ok(ExplorerReply::Downloaded)
}

async fn download_over_session(
    client: &mut DaemonClient,
    cwd: &str,
    path: &str,
    lang: &LangHandle,
) -> Result<Vec<u8>, String> {
    client
        .read_file_bytes(cwd, path, Some(EXPLORER_DOWNLOAD_LIMIT))
        .await
        .map(|file| file.bytes)
        .map_err(|error| match error.to_string().as_str() {
            "missing file" => tr(lang.get(), "対象のファイルが見つかりません").into(),
            "missing file content" | "daemon did not provide inline file bytes" => {
                tr(lang.get(), "デーモンからファイルの内容が返されませんでした").into()
            }
            "file size mismatch" | "file exceeds declared size" => tr(
                lang.get(),
                "ファイルの転送が完了していないか、ファイルが大きすぎます",
            )
            .into(),
            _ => error.to_string(),
        })
}

fn changes_snapshot(
    subscribed: bool,
    files: Vec<paseo_protocol::ParsedDiffFile>,
    diff_too_large: Option<bool>,
    error: Option<paseo_protocol::CheckoutError>,
) -> Result<ExplorerReply, String> {
    if let Some(error) = error {
        return Err(match error.code {
            paseo_protocol::CheckoutErrorCode::NotGitRepo => "Git リポジトリではありません".into(),
            _ => error.message,
        });
    }
    Ok(ExplorerReply::Changes {
        files,
        diff_too_large: diff_too_large.unwrap_or_default(),
        subscribed,
    })
}

struct DiffSubscription {
    wire_id: String,
    generation: u64,
}

// The workspace and generation identify a Changes surface locally. Wire ids
// are scoped to a single control socket, including across reconnects.
#[derive(Default)]
struct DiffSubscriptions(HashMap<String, DiffSubscription>);

impl DiffSubscriptions {
    async fn unsubscribe(&mut self, client: &mut DaemonClient, workspace: &str) {
        if let Some(old) = self.0.remove(workspace) {
            let _ = client.unsubscribe_checkout_diff(&old.wire_id).await;
        }
    }

    async fn subscribe(
        &mut self,
        client: &mut DaemonClient,
        workspace: &str,
        cwd: &str,
        mut compare: paseo_protocol::CheckoutDiffCompare,
        generation: u64,
    ) -> Result<ExplorerReply, String> {
        self.unsubscribe(client, workspace).await;
        if !client.supports_diff_subscription() {
            compare.base_ref = None;
        }
        let requested = (!client.owned_subscriptions()).then(new_request_id);
        let streamed = client.streams_checkout_diff(&compare);
        let subscribed = client
            .subscribe_checkout_diff(cwd, compare.clone(), requested)
            .await;
        if streamed {
            let payload = subscribed.map_err(|err| err.to_string())?;
            // A failed revision keeps its subscription, which recovers with the checkout.
            if !payload.subscription_id.is_empty() {
                self.0.insert(
                    workspace.to_owned(),
                    DiffSubscription {
                        wire_id: payload.subscription_id,
                        generation,
                    },
                );
            }
            return changes_snapshot(true, payload.files, payload.diff_too_large, payload.error.0);
        }
        if let Ok(payload) = subscribed {
            if payload.error.0.is_none() {
                self.0.insert(
                    workspace.to_owned(),
                    DiffSubscription {
                        wire_id: payload.subscription_id,
                        generation,
                    },
                );
                return changes_snapshot(true, payload.files, payload.diff_too_large, None);
            }
            // A failed initial snapshot can still leave a watcher installed.
            let _ = client
                .unsubscribe_checkout_diff(&payload.subscription_id)
                .await;
        }

        // Older daemons may only support a one-shot diff, against the checkout's own base.
        compare.base_ref = None;
        let id = new_request_id();
        let request = paseo_client::checkout_diff_get_request(&id, cwd, compare);
        let SessionOutboundMessage::CheckoutDiffGetResponse { payload } = client
            .request(request, &id)
            .await
            .map_err(|err| err.to_string())?
        else {
            return Err("差分を取得できませんでした".into());
        };
        changes_snapshot(
            false,
            payload.files,
            payload.diff_too_large,
            payload.error.0,
        )
    }

    fn update(
        &self,
        payload: paseo_protocol::CheckoutDiffSubscriptionPayload,
    ) -> Option<BridgeEvent> {
        let (workspace, subscription) = self
            .0
            .iter()
            .find(|(_, sub)| sub.wire_id == payload.subscription_id)?;
        Some(BridgeEvent::Explorer {
            workspace: workspace.clone(),
            path: crate::explorer::ROOT.into(),
            generation: subscription.generation,
            result: changes_snapshot(true, payload.files, payload.diff_too_large, payload.error.0),
        })
    }
}

pub(crate) async fn execute_explorer(
    client: &mut DaemonClient,
    command: &BridgeCommand,
    lang: &LangHandle,
) -> Result<ExplorerReply, String> {
    use ExplorerReply::*;
    let failure = |err: paseo_client::ClientError| err.to_string();
    let check = |success: bool, error: Option<String>| {
        if success {
            Ok(())
        } else {
            Err(error.unwrap_or_else(|| tr(lang.get(), "ファイル操作に失敗しました").into()))
        }
    };
    match command {
        BridgeCommand::ExplorerList { cwd, path, .. } => {
            let r = client
                .list_directory(cwd, Some(path))
                .await
                .map_err(failure)?;
            if let Some(error) = r.error {
                return Err(error);
            }
            r.directory
                .map(|d| Listed(d.entries))
                .ok_or_else(|| tr(lang.get(), "ディレクトリが見つかりません").into())
        }
        BridgeCommand::ExplorerSearch { cwd, query, .. } => {
            let response = client
                .directory_suggestions(DirectorySuggestionsRequest {
                    request_id: new_request_id(),
                    cwd: Some(cwd.clone()),
                    query: query.clone(),
                    include_files: Some(true),
                    include_directories: Some(true),
                    limit: Some(100),
                    match_mode: None,
                })
                .await
                .map_err(failure)?;
            if let Some(error) = response.error.0 {
                return Err(error);
            }
            Ok(Matches(response.entries))
        }
        BridgeCommand::ExplorerCreate {
            cwd,
            path,
            name,
            kind,
            ..
        } => {
            let r = client
                .fs_entry_create(cwd, path, name, kind.clone())
                .await
                .map_err(failure)?;
            check(r.success, r.error.0)?;
            r.path.0.map(Created).ok_or_else(|| {
                tr(lang.get(), "ファイルまたはディレクトリのパスがありません").into()
            })
        }
        BridgeCommand::ExplorerRename {
            cwd, path, name, ..
        } => {
            let r = client
                .fs_entry_rename(cwd, path, name)
                .await
                .map_err(failure)?;
            check(r.success, r.error.0)?;
            r.renamed_path.0.map(Renamed).ok_or_else(|| {
                tr(lang.get(), "ファイルまたはディレクトリのパスがありません").into()
            })
        }
        BridgeCommand::ExplorerDownload {
            cwd,
            path,
            destination,
            ..
        } => {
            let (_, size) = explorer_download_token(client, cwd, path, lang).await?;
            if size.is_some_and(|size| size > EXPLORER_DOWNLOAD_LIMIT) {
                return Err(tr(
                    lang.get(),
                    "ファイルがダウンロード上限の64 MBを超えています",
                )
                .into());
            }
            let bytes = download_over_session(client, cwd, path, lang).await?;
            if size.is_some_and(|size| size != bytes.len() as u64) {
                return Err(tr(
                    lang.get(),
                    "ファイルの転送が完了していないか、ファイルが変更されました",
                )
                .into());
            }
            tokio::fs::write(destination, bytes)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Downloaded)
        }
        BridgeCommand::ExplorerDuplicate { cwd, path, .. } => {
            let r = client
                .fs_entry_duplicate(cwd, path)
                .await
                .map_err(failure)?;
            check(r.success, r.error.0)?;
            r.duplicated_path.0.map(Duplicated).ok_or_else(|| {
                tr(lang.get(), "ファイルまたはディレクトリのパスがありません").into()
            })
        }
        BridgeCommand::ExplorerDelete { cwd, path, .. } => {
            let r = client.fs_entry_delete(cwd, path).await.map_err(failure)?;
            check(r.success, r.error.0)?;
            Ok(Deleted)
        }
        BridgeCommand::ExplorerPullRequest { cwd, read, .. } => match read {
            PullRequestRead::Timeline {
                number,
                owner,
                name,
            } => match client
                .pull_request_timeline(cwd, *number, owner, name)
                .await
            {
                Ok(timeline) => Ok(Timeline(Some(Box::new(timeline)))),
                Err(paseo_client::ClientError::Rpc { code, .. })
                    if code.as_deref() == Some("unknown_schema") =>
                {
                    Ok(Timeline(None))
                }
                Err(error) => Err(failure(error)),
            },
            PullRequestRead::Check {
                number,
                owner,
                name,
                check_run_id,
                workflow_run_id,
            } => {
                let request = paseo_protocol::CheckoutForgeGetCheckDetailsRequest {
                    cwd: cwd.clone(),
                    repo_owner: Some(owner.clone()),
                    repo_name: Some(name.clone()),
                    check_run_id: *check_run_id,
                    workflow_run_id: *workflow_run_id,
                    change_request_number: *number,
                    ..Default::default()
                };
                let response = client.check_details(request).await.map_err(failure)?;
                let error = response.error.0.map(|error| error.message);
                let details = response.details.ok_or_else(|| error.unwrap_or_default())?;
                Ok(Check(Box::new(details)))
            }
            PullRequestRead::Pipeline { number, id, .. } => {
                let request = paseo_protocol::CheckoutForgeGetCheckDetailsRequest {
                    cwd: cwd.clone(),
                    check_run_id: Some(*id),
                    change_request_number: Some(*number),
                    ..Default::default()
                };
                let response = client.check_details(request).await.map_err(failure)?;
                let error = response.error.0.map(|error| error.message);
                let details = response.details.ok_or_else(|| error.unwrap_or_default())?;
                Ok(Check(Box::new(details)))
            }
        },
        BridgeCommand::ExplorerDiscard {
            cwd,
            path,
            old_path,
            ..
        } => {
            let paths = std::iter::once(path).chain(old_path).cloned().collect();
            let r = client
                .checkout_discard_changes(cwd, paths)
                .await
                .map_err(failure)?;
            if r.success {
                return Ok(Discarded(old_path.clone()));
            }
            Err(r.error.0.map_or_else(
                || tr(lang.get(), "変更の破棄に失敗しました").into(),
                |error| error.message,
            ))
        }
        _ => unreachable!("expected explorer command"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AttentionClear {
    Live,
    Stored,
}

fn attention_clear_result(
    id: &str,
    response: paseo_protocol::ClearAgentAttentionResponsePayload,
) -> Result<AttentionClear, String> {
    if response.agents.is_empty()
        && matches!(response.agent_id, paseo_protocol::AgentIds::One(ref target) if target == id)
    {
        // Stored agents have no live snapshot. The directory supplies their new state.
        Ok(AttentionClear::Stored)
    } else if response
        .agents
        .iter()
        .any(|a| a.id == id && !a.requires_attention.unwrap_or(false))
    {
        Ok(AttentionClear::Live)
    } else {
        Err("未読状態を解除できませんでした".into())
    }
}

#[test]
fn attention_stored_reply_must_match_requested_agent() {
    let reply = paseo_protocol::ClearAgentAttentionResponsePayload {
        request_id: "request".into(),
        agent_id: paseo_protocol::AgentIds::One("stored".into()),
        agents: vec![],
    };
    assert!(attention_clear_result("other", reply.clone()).is_err());
    assert_eq!(
        attention_clear_result("stored", reply),
        Ok(AttentionClear::Stored)
    );
}

/// UI-ready events emitted by the bridge.
#[derive(Clone, Debug, PartialEq)]
pub enum BridgeEvent {
    BrowserAutomationRequest(Box<paseo_protocol::BrowserAutomationExecuteRequest>),
    Attention(Box<paseo_protocol::AgentAttentionRequiredPayload>),
    TerminalAttention(Box<paseo_protocol::TerminalAttentionRequiredPayload>),
    PluginNotification(Box<paseo_protocol::PluginNotificationPayload>),
    AttentionCleared {
        agent_id: String,
        result: Result<AttentionClear, String>,
    },
    Schedule(String, ScheduleRequest, Result<ScheduleReply, String>),
    Explorer {
        workspace: String,
        path: String,
        generation: u64,
        result: Result<ExplorerReply, String>,
    },
    ForgeSupported(bool),
    AttachmentResults(String, Result<Items, String>),
    QueueSupported(bool),
    QueueSnapshot {
        /// Set when the queue belongs to the displayed remote agent's host.
        server_id: Option<String>,
        agent_id: String,
        snapshot: paseo_protocol::AgentQueueSnapshot,
        cursor: paseo_protocol::SyncCursor,
    },
    QueueUpdate {
        /// Set when the queue belongs to the displayed remote agent's host.
        server_id: Option<String>,
        agent_id: String,
        update: paseo_protocol::AgentQueueUpdatePayload,
    },
    QueueWithdrawalFailed {
        /// Set when the queue belongs to the displayed remote agent's host.
        server_id: Option<String>,
        agent_id: String,
        message_id: String,
        error: Option<String>,
    },
    QueueEdit {
        /// Set when the queue belongs to the displayed remote agent's host.
        server_id: Option<String>,
        agent_id: String,
        item: Box<paseo_protocol::QueuedItem>,
    },
    /// Release only this agent's Stop button; the existing error event carries details.
    InterruptFailed {
        agent_id: String,
    },
    Track(TrackEvent),
    Terminal(TerminalEvent),
    AgentArchiveFinished {
        agent_id: String,
        error: Option<String>,
    },
    ImportFeatures {
        workspace_target: bool,
        search: bool,
    },
    ImportSessionsListed {
        generation: u64,
        result: Result<paseo_protocol::FetchRecentProviderSessionsResponsePayload, String>,
    },
    SessionImported {
        generation: u64,
        result: Result<Box<AgentSnapshot>, String>,
    },
    WorkspaceAction(WorkspaceActionEvent),
    ConnectionChanged(ConnectionStatus),
    /// Handshake identity, emitted before the first directory on every connection.
    ServerIdentity {
        supports_rewind: bool,
        agent_history_search: bool,
        archived_agents_filter: bool,
        server_id: String,
        endpoint: String,
        /// Actual listen string (with query credentials) used for `DaemonClient::connect`.
        connect_listen: ConnectListen,
        /// Whether this connection targets a daemon on this Mac (including LAN-bound daemons
        /// launched here). Remote management connections will set this to false.
        local_daemon: bool,
        home: PathBuf,
    },
    DaemonRestart {
        server_id: String,
        result: Result<(), String>,
    },
    RestartConfirmed {
        server_id: String,
        result: Result<(), String>,
    },
    DaemonUpdateProgress {
        server_id: String,
        phase: paseo_protocol::DaemonUpdatePhase,
    },
    DaemonUpdate {
        server_id: String,
        result: Result<String, String>,
    },
    /// The warnings of the project's workspaces, by name.
    HostProjectInspected {
        server_id: String,
        project_id: String,
        result: Result<Vec<(String, Vec<paseo_protocol::WorkspaceArchiveWarning>)>, String>,
    },
    HostProjectChanged {
        server_id: String,
        project_id: String,
        removed: bool,
        result: Result<(), RemoveProjectError>,
    },
    HostProjectConfig {
        server_id: String,
        repo_root: String,
        result: Result<
            (
                serde_json::Value,
                Option<paseo_protocol::ProjectConfigRevision>,
            ),
            String,
        >,
    },
    HostPluginUpdatePreview {
        server_id: String,
        result: Result<Vec<paseo_protocol::PluginUpdatePreview>, String>,
    },
    HostPluginUpdateApplied {
        server_id: String,
        result: Result<Vec<paseo_protocol::PluginUpdateApply>, String>,
    },
    HostPluginOperation {
        server_id: String,
        result: Result<(), String>,
    },
    HostRemoteData {
        server_id: String,
        data: Box<crate::state::host_remote_data::HostRemoteData>,
    },
    HostWorkspaceDirectory {
        server_id: String,
        result: Result<crate::state::HostWorkspaceDirectory, String>,
    },
    HostDaemonConfig {
        server_id: String,
        result: Result<Value, String>,
    },
    HostProviderControls {
        server_id: String,
        request_id: String,
        result: HostControlsResult,
    },
    HostPasswordStatus {
        server_id: String,
        configured: Option<bool>,
        managed_by_env: bool,
    },
    HostDaemonPassword {
        server_id: String,
        result: Result<(bool, u64), String>,
    },
    HostDevices {
        server_id: String,
        part: crate::state::DevicePart,
    },
    McpServer {
        server_id: String,
        part: crate::state::McpServerPart,
    },
    McpServerAnswer {
        server_id: String,
        request_id: String,
        result: Result<crate::state::McpServerAnswer, String>,
    },
    /// What happened in the account section `view` opened.
    Authentication {
        view: u64,
        server_id: String,
        event: crate::state::AuthEvent,
    },
    /// The accounts of a host that is shown, whenever they change.
    HostAccounts {
        server_id: String,
        accounts: Vec<paseo_protocol::AccessAccountEntry>,
    },
    /// The image of an account as base64, if it has one.
    AccountAvatar {
        server_id: String,
        account_id: String,
        revision: String,
        data: Option<String>,
    },
    ManagerConfigChanged {
        server_id: String,
        config: Value,
        /// When the read behind this config started. `None` for a change the daemon announced.
        read_at: Option<Instant>,
    },
    RemoteSettings {
        server_id: String,
        info: Option<crate::state::ServerInfoView>,
        config: Result<Value, String>,
    },
    HostProviders {
        generation: u64,
        server_id: String,
        entries: Result<Vec<crate::state::HostProviderView>, String>,
        config: Result<serde_json::Value, String>,
    },
    ConnectedHosts {
        server_id: String,
        result: Result<paseo_protocol::HostDirectory, String>,
    },
    ConnectedHostChange {
        server_id: String,
        result: Result<(), String>,
    },
    HostProviderChange {
        server_id: String,
        result: Result<Option<serde_json::Value>, String>,
        removed: bool,
    },
    ServerInfo(crate::state::ServerInfoView, crate::state::ServerInfoRole),
    ActivityLog {
        server_id: String,
        payload: Box<paseo_protocol::session::ActivityLogPayload>,
    },
    DiagnosticsLatency {
        server_id: String,
        request_id: String,
        result: Result<Duration, String>,
    },
    DiagnosticsReport {
        server_id: String,
        request_id: String,
        result: Result<String, String>,
    },
    /// Full workspace/agent directory projection. Consumers replace, rather than patch, their
    /// navigation model so bootstrap and upsert ordering cannot diverge.
    Directory {
        workspaces: Vec<Workspace>,
    },
    AgentTimelineRewind {
        agent_id: String,
        epoch: String,
        seq: u64,
        retire_from_seq: u64,
    },
    /// The daemon replaced a selected agent's timeline: drop its rows before the refetched
    /// history arrives. Rows of `keep_epoch` are still current and stay, except those at or
    /// below `keep_after` when it is set: they are cached rows a catch-up could not resume from,
    /// which the refetched contiguous tail replaces. On a same-epoch rollback no cached row
    /// is safe to keep. Live rows past the new end are replayed after the tail.
    AgentTimelineReset {
        agent_id: String,
        keep_epoch: Option<String>,
        keep_after: Option<u64>,
    },
    /// Historical rows of a selected agent's timeline, read with `fetch_agent_timeline_request`
    /// (or from the daemon's local SQLite timeline when the daemon does not answer it).
    AgentTimelineHistory {
        epoch: Option<String>,
        retirements: Vec<AgentTimelineRetirement>,
        active_segment_start_seq: Option<u64>,
        agent_id: String,
        entries: Vec<TimelineEntry>,
        start_cursor: Option<AgentTimelineCursor>,
        has_older: bool,
        older_request: Option<u64>,
    },
    TimelineWindowFinished {
        agent_id: String,
        request_id: u64,
        result: Result<TimelineWindow, String>,
    },
    TimelineSearchFinished {
        agent_id: String,
        request_id: u64,
        /// `Ok(None)` only for hosts that do not recognize the search RPC.
        result: Result<Option<AgentTimelineSearchResponsePayload>, String>,
    },
    TimelinePromptsFinished {
        agent_id: String,
        request_id: u64,
        result: Option<AgentTimelineListPromptsResponsePayload>,
    },
    /// The lists an earlier run of the app saved, shown until the host sends its own.
    SavedDirectory {
        server_id: String,
        /// Where the timelines of these agents are saved.
        timelines: PathBuf,
        workspaces: Vec<Workspace>,
        projects: Vec<ProjectInfo>,
    },
    /// The rows an earlier run of the app saved, shown until the host's are read.
    AgentTimelineSaved(Box<SavedTimeline>),
    AgentTimelineLoading {
        agent_id: String,
    },
    AgentTimelineCurrent {
        agent_id: String,
    },
    AgentTimelineFailed {
        agent_id: String,
        older_request: Option<u64>,
    },
    /// One live agent timeline item received after the directory subscription is active.
    AgentTimeline {
        agent_id: String,
        entry: TimelineEntry,
    },
    /// A permission, attention or turn boundary can settle a still-streaming thought.
    AgentThoughtFinished {
        agent_id: String,
    },
    /// Live completion metrics, which may arrive before the corresponding history page.
    AgentTurnMetrics {
        agent_id: String,
        turn_id: Option<String>,
        metrics: Vec<AgentMetric>,
    },
    RewindFinished {
        agent_id: String,
        result: Result<(), String>,
    },
    ForkContextFinished {
        request_id: String,
        result: Result<Box<TextAttachment>, String>,
    },
    ForkWorkspaceCreated {
        workspace_id: String,
        draft_id: String,
        created_workspace_id: String,
        agent_id: String,
    },
    /// A live permission request was added to an agent.
    AgentPermissionRequested {
        agent_id: String,
        request: PendingPermission,
    },
    /// A response could not be delivered or confirmed before the deadline.
    PermissionResponseFailed {
        agent_id: String,
        permission_id: String,
    },
    /// A live permission request was resolved or is no longer pending.
    AgentPermissionResolved {
        agent_id: String,
        permission_id: String,
    },
    PluginGallery(PluginGalleryUpdate),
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
    /// One plugin registry listing detail, keyed by registry listing ID.
    PluginRegistryDetail {
        id: String,
        result: Result<crate::state::PluginRegistryDetail, String>,
    },
    /// Local daemon plugin update previews.
    PluginUpdatePreview {
        result: Result<Vec<paseo_protocol::PluginUpdatePreview>, String>,
    },
    /// Local daemon plugin update results.
    PluginUpdateApplied {
        result: Result<Vec<paseo_protocol::PluginUpdateApply>, String>,
    },
    OpenPluginScreen(crate::state::PluginScreenRoute),
    /// A plugin asked to open one of its own settings screens (upstream `openSettings`).
    OpenPluginSettings {
        plugin_id: String,
        screen_id: String,
    },
    OpenPluginUrl(String),
    /// A message, as JSON, for the page of a plugin's `HtmlFrame`.
    PluginHtmlFramePost {
        plugin_id: String,
        frame: String,
        text: String,
    },
    /// Every handler of the action the user asked for passed it on, and it has no `run`.
    PluginActionDeclined(u64),
    /// A [`BridgeCommand::OpenPluginNotification`] is done; `handled` when a handler succeeded.
    PluginSidebarView(crate::plugin_sidebar_view::SidebarViewEvent),
    /// The host cannot list its plugins.
    PluginListUnavailable,
    PluginNotificationOpened {
        plugin_id: String,
        notification_id: String,
        handled: bool,
    },
    /// What plugins draw in place of the rows of a [`BridgeCommand::TransformTimeline`].
    TimelineTransformed(Box<crate::timeline_transform::TransformedRows>),
    PluginComposer(crate::plugin_composer::PluginComposerEvent),
    PluginToast {
        plugin_id: String,
        toast: paseo_plugin_ui::PluginToast,
    },
    /// A plugin changes a composer or the New workspace screen.
    PluginComposerCall(Box<crate::plugin_composers::PluginComposerCall>),
    /// A file panel changed how its tab is labelled.
    PluginFileTab(crate::file_panels::FileTabUpdate),
    OpenPluginPanel {
        plugin_id: String,
        panel_id: String,
        workspace_id: Option<String>,
        agent_id: Option<String>,
        agent_panel: bool,
        location: String,
    },
    OpenPluginAgent {
        agent_id: String,
        server_id: String,
        focus_host: bool,
    },
    OpenPluginWorkspace {
        workspace_id: String,
        server_id: String,
        focus_host: bool,
    },
    OpenPluginBrowser {
        plugin_id: String,
        url: String,
        workspace_id: String,
        server_id: String,
    },
    PluginPanelsUpdated {
        plugins: Vec<PluginRuntimeSnapshot>,
    },
    /// The client plugins of a host other than the manager.
    HostPlugins {
        server_id: String,
        update: crate::state::HostPluginUpdate,
    },
    Error {
        title: String,
        message: String,
    },
    /// The host does not let this client in, and there is a way around that.
    Refused(HostRefusal),
    /// The result of a `SelectHost` request; a failure asks the UI to revert its selection
    /// to `active_host`, the host the bridge is actually connected to (`None` is the manager).
    SelectHostFinished {
        request_id: u64,
        result: Result<(), String>,
        active_host: Option<String>,
    },
    /// Projects the daemon listed, including those without workspaces.
    Projects {
        projects: Vec<ProjectInfo>,
    },
    /// The daemon answered a pin change; `error` when it refused it.
    WorkspacePinFinished {
        workspace_id: String,
        error: Option<String>,
    },
    /// The daemon created a workspace (it is in the directory already).
    WorkspaceCreated {
        workspace_id: String,
    },
    WorkspaceCreateFailed {
        message: String,
    },
    PeerFetchFailed {
        server_id: String,
        agent_id: String,
    },
    PeerFetched {
        server_id: String,
        agent_id: String,
        row: Option<Box<HistoryEntry>>,
    },
    RemoteAgent {
        server_id: String,
        agent_id: String,
        request_id: u64,
        result: Result<RemoteAgentPage, String>,
    },
    RemoteMessageSent {
        server_id: String,
        agent_id: String,
        request_id: u64,
        result: Result<(), String>,
    },
    /// The host answered a permission response sent from the remote view.
    RemotePermissionResponded {
        server_id: String,
        agent_id: String,
        permission_id: String,
        result: Result<(), String>,
    },
    /// The host answered a rewind requested from the remote view.
    RemoteRewindFinished {
        server_id: String,
        agent_id: String,
        request_id: u64,
        result: Result<(), String>,
    },
    /// The host answered an interrupt requested from the remote view.
    RemoteInterruptFinished {
        server_id: String,
        agent_id: String,
        result: Result<(), String>,
    },
    /// A live timeline, permission or status change from the watched remote agent.
    RemoteAgentLive {
        server_id: String,
        agent_id: String,
        event: RemoteAgentLiveEvent,
    },
    /// The live subscription to the watched remote agent ended; the view falls back to polling.
    RemoteAgentLiveEnded {
        server_id: String,
        agent_id: String,
        error: String,
    },
    RemoteAttentionCleared {
        server_id: String,
        agent_id: String,
        result: Result<AttentionClear, String>,
    },
    /// The remote host listed the displayed agent's toggle controls for `model`.
    RemoteAgentControlsLoaded {
        server_id: String,
        agent_id: String,
        provider: String,
        model: Option<String>,
        toggles: Vec<ToggleControl>,
    },
    /// The remote host could not list the displayed agent's toggle controls.
    RemoteAgentControlsFailed {
        server_id: String,
        agent_id: String,
        provider: String,
        model: Option<String>,
    },
    /// The remote host answered a control change on the displayed agent.
    RemoteAgentConfigFinished {
        server_id: String,
        agent_id: String,
        seq: u64,
        error: Option<String>,
        notice: Option<ProviderNotice>,
    },
    /// The agent history, newest first.
    History {
        request_id: String,
        next: Option<String>,
        entries: Vec<HistoryEntry>,
    },
    HistoryRefreshed {
        request_id: String,
    },
    HistoryFailed {
        request_id: String,
        message: String,
    },
    /// Every usage report read on this connection so far.
    UsageReports {
        reports: Vec<UsageReportView>,
    },
    UsageFailed {
        message: String,
    },
    /// One report of an agent's usage read, as its host streams it.
    AgentUsageReport {
        agent: AgentRef,
        request_id: u64,
        report: Box<UsageReportEntry>,
    },
    /// An agent's usage read ended.
    AgentUsageFinished {
        agent: AgentRef,
        request_id: u64,
        error: Option<String>,
    },
    /// The displayed host updated a report some agent's usage read listed.
    AgentUsagePushed {
        report: Box<UsageReportEntry>,
    },
    /// The daemon answered a git action; `error` when it failed.
    GitActionFinished {
        workspace_id: String,
        action: GitAction,
        error: Option<String>,
    },
    DirectorySuggestions {
        request_id: String,
        entries: Vec<DirectorySuggestionEntry>,
    },
    /// Distinguish failed lookups from successful empty catalogues for session caching.
    ListCommands {
        request_id: String,
        commands: Option<Vec<AgentSlashCommand>>,
    },
    /// Enabled providers in snapshot order, plus any explicit Claude disable.
    ProvidersLoaded {
        server_id: String,
        icons: std::collections::HashMap<String, String>,
        generation: u64,
        hash: Option<String>,
        catalogs: Vec<ProviderCatalog>,
        claude_disabled: bool,
    },
    ProviderIconsHydrated {
        server_id: String,
        hash: String,
        icons: HashMap<String, String>,
    },
    ProvidersNotModified {
        generation: u64,
        hash: String,
    },
    ProvidersUpdated {
        server_id: String,
        payload: Box<paseo_protocol::ProvidersSnapshotUpdatePayload>,
    },
    /// The providers snapshot could not be read (or had no available providers).
    ProvidersFailed {
        generation: u64,
        message: String,
    },
    /// A draft's toggle controls for `model`.
    DraftControlsLoaded {
        provider: String,
        workspace_id: String,
        draft_id: String,
        model: Option<String>,
        options: ProviderOptions,
        controls: ListedControls,
    },
    /// A draft's toggle controls for `model` could not be read.
    DraftControlsFailed {
        provider: String,
        workspace_id: String,
        draft_id: String,
        model: Option<String>,
        options: ProviderOptions,
    },
    /// The host put a composer send meant for now into its queue instead. `MessageSendFinished`
    /// follows.
    MessageQueued {
        send_id: u64,
    },
    /// The daemon accepted composer send `send_id`, or it failed or was withdrawn.
    /// Only failures have a separate error event.
    MessageSendFinished {
        send_id: u64,
        accepted: bool,
    },
    /// The daemon answered control change `seq`; `error` when it refused it.
    AgentConfigFinished {
        agent_id: String,
        seq: u64,
        error: Option<String>,
        notice: Option<ProviderNotice>,
    },
    MessageImageLoaded {
        server_id: Option<String>,
        path: String,
        bytes: Vec<u8>,
    },
    MessageImageFailed {
        server_id: Option<String>,
        path: String,
    },
    /// An attachment's upload finished.
    FileUploadFinished {
        attachment_id: u64,
        result: Result<UploadedFile, String>,
    },
    /// A draft's agent was created.
    AgentCreated {
        workspace_id: String,
        draft_id: String,
        agent_id: String,
    },
    AgentCreateFailed {
        workspace_id: String,
        draft_id: String,
        message: String,
        /// The agent id the request named is taken although no agent has it (a creation that
        /// failed before registering it): a resend must ask for a new id.
        agent_id_spent: bool,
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
    /// Whether the bridge reads usage reports (`usage.list_reports`) from a host that offers
    /// them. Tests against a daemon they did not start turn this off, so the host never
    /// fetches the user's real Claude usage.
    pub usage_reports: bool,
    /// Starts the in-app daemon with the host's integrations.
    pub daemon_launcher: Arc<dyn DaemonLauncher>,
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
        let raw_home = crate::HOME_OVERRIDE
            .get()
            .cloned()
            .flatten()
            .or_else(|| std::env::var("PASEO_HOME").ok());
        Self {
            home: resolve_home(raw_home.as_deref()),
            auto_start_daemon: true,
            connect_timeout: Duration::from_secs(5),
            reconnect_initial: Duration::from_millis(250),
            reconnect_max: Duration::from_secs(5),
            daemon_shutdown_timeout: Duration::from_secs(2),
            usage_reports: true,
            daemon_launcher: daemon_host::default_launcher(),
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

/// Let integration tests drive Rune with controlled channels and the real event handler.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn composer_test_channels(
    state: &mut crate::state::State,
    commands: Sender<BridgeCommand>,
    events: Receiver<BridgeEvent>,
) -> fn(&mut crate::state::State, &mut rune::Tx) {
    state.enter_live_mode();
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(events);
    |state, tx| {
        crate::live::poll(state, 0.0, tx);
    }
}

/// Include navigation surfaces that are split out of the public runtime snapshots.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn plugin_test_diagnostics(state: &crate::state::State) -> String {
    format!(
        "page {:?}, projects_loaded {}, onboarding {:?}, surfaces {:?}",
        state.page, state.projects_loaded, state.onboarding, state.plugin_surfaces
    )
}

/// Start the dedicated bridge thread. The returned command sender is stored in desktop `State`;
/// `events` is drained by `AppSpec::poll` on the UI thread.
pub fn spawn(options: BridgeOptions, waker: BridgeWaker) -> io::Result<BridgeHandle> {
    spawn_for_window(
        options,
        waker,
        crate::live::WindowRole::Primary,
        LangHandle::default(),
    )
}

pub(crate) fn spawn_for_window(
    mut options: BridgeOptions,
    waker: BridgeWaker,
    role: crate::live::WindowRole,
    lang: LangHandle,
) -> io::Result<BridgeHandle> {
    if role == crate::live::WindowRole::Project {
        // Follow this home's published PID lock, including across restarts.
        // A project window must never own (and thus shut down) the daemon.
        options.auto_start_daemon = false;
    }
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
                    runtime.block_on(run_bridge(
                        options,
                        waker,
                        command_receiver,
                        events,
                        role,
                        lang,
                    ));
                    runtime.shutdown_timeout(runtime_shutdown_timeout);
                }
                Err(error) => {
                    let _ = events.send(BridgeEvent::ConnectionChanged(
                        ConnectionStatus::Disconnected {
                            reason: trf(
                                lang.get(),
                                "デーモンの起動に失敗しました（ブリッジランタイム）: {0}",
                                &[&error.to_string()],
                            ),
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

pub(crate) fn desktop_identity() -> ClientIdentity {
    let password = paseo_client::normalize_env_password(std::env::var("PASEO_PASSWORD").ok());
    identity_with_password(password)
}

fn identity_with_password(password: Option<String>) -> ClientIdentity {
    let mut identity = ClientIdentity::new(
        paseo_protocol::ClientType::Browser,
        "desktop",
        env!("CARGO_PKG_VERSION"),
        "desktop-client-id",
    );
    identity.password = password;
    identity.enroll_device = true;
    identity.timeline_rewind_operations = true;
    identity
}

struct BridgeAgentRecord {
    snapshot: AgentSnapshot,
    project: Option<ProjectPlacement>,
}

/// One directory subscription requested on the events connection, routed like
/// upstream `OwnedSubscriptions`: the response is matched by request id, and
/// updates by the subscription id the host returned in that response.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DirectorySubscription {
    request_id: String,
    /// The `legacy:<uuid>` listener id sent to a legacy daemon; modern daemons
    /// assign the id themselves and receive none.
    requested_id: Option<String>,
    /// The id updates carry, known once the response arrives.
    subscription_id: Option<String>,
    /// Where the page to ask for next starts.
    next_page: Option<paseo_protocol::NonEmptyString>,
    /// Whether `request_id` asks for a page after the first.
    continued: bool,
}

impl DirectorySubscription {
    fn requested(request_id: String, subscribe: &SubscribeRequest) -> Self {
        Self {
            request_id,
            requested_id: subscribe.subscription_id.clone(),
            subscription_id: None,
            next_page: None,
            continued: false,
        }
    }

    /// Asks for the page after the one that arrived, under a request id of its own. The
    /// subscription was made with the first page.
    fn request_page(&mut self) -> Option<(String, paseo_protocol::NonEmptyString)> {
        let cursor = self.next_page.take()?;
        self.request_id = new_request_id();
        self.continued = true;
        Some((self.request_id.clone(), cursor))
    }

    /// Accepts the response to this subscription's request and records the
    /// host-assigned subscription id. Responses to other requests are ignored.
    fn accept_response(&mut self, request_id: &str, subscription_id: Option<&String>) -> bool {
        if request_id != self.request_id {
            return false;
        }
        if !self.continued {
            self.subscription_id = subscription_id.or(self.requested_id.as_ref()).cloned();
        }
        true
    }

    /// Whether an update belongs to this subscription. Updates tagged with
    /// another (or a not yet acknowledged) subscription id are dropped, as the
    /// upstream client drops unrouted subscription frames; untagged updates
    /// come from legacy daemons that do not tag directory updates.
    fn routes(&self, update_subscription_id: Option<&String>) -> bool {
        match update_subscription_id {
            Some(id) => self.subscription_id.as_ref() == Some(id),
            None => true,
        }
    }
}

/// The two directory bootstrap subscriptions on the events connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectoryKind {
    Workspaces,
    Agents,
}

/// Bounded exponential backoff for one rejected directory bootstrap subscription. It lives
/// with the connection's directory state, so a disconnect or shutdown drops pending retries.
#[derive(Debug)]
struct DirectoryRetry {
    next_delay: Duration,
    due: Option<time::Instant>,
}

impl DirectoryRetry {
    fn new() -> Self {
        Self {
            next_delay: DIRECTORY_RETRY_INITIAL,
            due: None,
        }
    }

    /// Schedules the next attempt after the current delay and doubles the delay up to the cap.
    fn schedule(&mut self, now: time::Instant) -> Duration {
        let delay = self.next_delay;
        self.due = Some(now + delay);
        self.next_delay = (delay * 2).min(DIRECTORY_RETRY_MAX);
        delay
    }

    /// Whether an attempt is due at `now`; a due attempt is consumed.
    fn take_due(&mut self, now: time::Instant) -> bool {
        match self.due {
            Some(due) if due <= now => {
                self.due = None;
                true
            }
            _ => false,
        }
    }
}

/// Live rows received while a resume read is outstanding. A restored database can reuse
/// positions still in the dedup set, so keep these separately until the reply rules that out.
#[derive(Default)]
struct TimelineRead {
    resume_epoch: Option<String>,
    live: BTreeMap<u64, Arc<TimelineEntry>>,
}

impl TimelineRead {
    /// A restored timeline can reuse the ids of cached rows. Invalidate the old positions
    /// and queue only live rows received during this read, in sequence order, after its tail.
    fn rollback(self, directory: &mut DirectoryState, agent_id: &str, epoch: &str, end: u64) {
        directory.seen_stream_positions.remove(agent_id);
        directory
            .shown
            .catch_up
            .insert(agent_id.to_owned(), Some(end));
        directory.shown.note_history_seq(agent_id, epoch, end);
        for (seq, entry) in self.live {
            if seq > end {
                remember_stream_position(directory, agent_id, Some(epoch), Some(seq));
                directory.shown.note_live_seq(agent_id, epoch, seq);
                directory
                    .pending_timeline
                    .entry(agent_id.to_owned())
                    .or_default()
                    .push(Arc::unwrap_or_clone(entry));
            }
        }
    }
}

struct DirectoryState {
    lang: LangHandle,
    provider_icon_hash: Option<String>,
    prs: crate::bridge_sidebar::SidebarPrs,
    checkouts: BTreeMap<String, CheckoutFacts>,
    workspaces: BTreeMap<String, WorkspaceDescriptor>,
    agents: BTreeMap<String, BridgeAgentRecord>,
    workspace_subscription: DirectorySubscription,
    agent_subscription: DirectorySubscription,
    workspace_retry: DirectoryRetry,
    agent_retry: DirectoryRetry,
    workspaces_loaded: bool,
    agents_loaded: bool,
    schedule_agents_changed: bool,
    pending_timeline: BTreeMap<String, Vec<TimelineEntry>>,
    seen_stream_positions: HashMap<String, BTreeSet<(String, u64)>>,
    next_local_timeline_seq: u64,
    /// Agent reads (`FetchAgent`) sent on this connection whose reply has not been handled yet.
    reads_in_flight: HashMap<String, VecDeque<TimelineRead>>,
    /// Lent by the bridge for the connection's lifetime.
    shown: ShownTimelines,
    setup_reply: Option<ProjectReply<SetupUpdate>>,
    setup_runs: BTreeMap<String, (String, time::Instant)>,
    headers: Option<(ProjectReply<ProjectHeaders>, ProjectHeaders)>,
    /// Projects the host listed (`project.list`, `emptyProjects`, a removal's `emptyProject`).
    projects: project_sync::Replica,
    /// The host's `serverId`, which seeds upstream's project view keys.
    server_id: String,
    /// The `project.list.request` sent on this connection, when the host serves it.
    project_list_request: Option<String>,
    pending_projects: Vec<ProjectUpdatePayload>,
    project_baseline_needed: bool,
    /// The project list last handed to the UI.
    shown_projects: Option<Vec<ProjectInfo>>,
    /// Where the timelines last shown of this host are kept.
    saved_timelines: Option<PathBuf>,
    /// Set while these lists are the ones to show at the next start.
    saving: Option<saved_directory::Saving>,
    /// The workspace and draft of each first agent whose creation the host has not answered yet,
    /// with when it started.
    creating: BTreeMap<(String, String), String>,
}

impl DirectoryState {
    /// What a workspace shows when its host calls it done: upstream
    /// `deriveEffectiveWorkspaceStatus` has it running while its first agent is created.
    fn shown_status(&self, workspace_id: &str, status: StatusBucket) -> StatusBucket {
        if self.creating_since(workspace_id, status).is_some() {
            StatusBucket::Running
        } else {
            status
        }
    }

    fn creating_since(&self, workspace_id: &str, status: StatusBucket) -> Option<&String> {
        let creating = self.creating.iter();
        let starts = creating.filter(|((id, _), _)| id == workspace_id);
        let latest = starts.map(|(_, start)| start).max();
        latest.filter(|_| status == StatusBucket::Done)
    }

    /// Shows the saved rows of the agents in view that none were shown of yet. Their history is
    /// then read forward from where the rows end.
    fn restore_timelines(
        &mut self,
        viewed: &ViewedAgents,
        events: &Sender<BridgeEvent>,
        waker: &BridgeWaker,
    ) {
        let Some(folder) = self.saved_timelines.as_deref().filter(|_| self.ready()) else {
            return;
        };
        for id in &viewed.visible {
            if !self.agents.contains_key(id) || !self.shown.restored.insert(id.clone()) {
                continue;
            }
            if self.shown.epochs.contains_key(id) || self.shown.generation(id) != 0 {
                continue;
            }
            let Some(saved) = timeline_cache::load(folder, id) else {
                continue;
            };
            let epoch = saved.start_cursor.epoch.clone();
            self.shown.epochs.insert(id.clone(), epoch);
            self.shown.ends.insert(id.clone(), saved.end);
            self.shown.pin_catch_up(id, Some(saved.end));
            emit(
                events,
                waker,
                BridgeEvent::AgentTimelineSaved(Box::new(saved)),
            );
        }
    }

    fn remove_project(&mut self, id: &str) -> bool {
        self.projects.rows.remove(id);
        let before = self.workspaces.len();
        self.workspaces
            .retain(|_, workspace| workspace.project_id.or_empty() != id);
        self.workspaces.len() != before
    }

    fn new(
        workspace_subscription: DirectorySubscription,
        agent_subscription: DirectorySubscription,
    ) -> Self {
        Self {
            lang: LangHandle::default(),
            provider_icon_hash: None,
            prs: Default::default(),
            checkouts: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            agents: BTreeMap::new(),
            workspace_subscription,
            agent_subscription,
            workspace_retry: DirectoryRetry::new(),
            agent_retry: DirectoryRetry::new(),
            workspaces_loaded: false,
            agents_loaded: false,
            schedule_agents_changed: false,
            pending_timeline: BTreeMap::new(),
            seen_stream_positions: HashMap::new(),
            next_local_timeline_seq: 1,
            reads_in_flight: HashMap::new(),
            shown: ShownTimelines::default(),
            projects: Default::default(),
            setup_reply: None,
            setup_runs: BTreeMap::new(),
            headers: None,
            server_id: String::new(),
            project_list_request: None,
            pending_projects: Vec::new(),
            project_baseline_needed: false,
            shown_projects: None,
            saved_timelines: None,
            saving: None,
            creating: BTreeMap::new(),
        }
    }

    fn update_checkout(
        &mut self,
        status: &paseo_protocol::checkout::CheckoutStatusPayload,
    ) -> bool {
        let next = CheckoutFacts::from_status(status);
        let previous = self.checkouts.get(&status.cwd);
        if previous == next.as_ref() {
            return false;
        }
        let changed = self.workspaces.values().any(|workspace| {
            if workspace.workspace_directory != status.cwd {
                return false;
            }
            let base = descriptor_facts(workspace).git;
            previous.and_then(|c| c.forge_web.as_ref())
                != next.as_ref().and_then(|c| c.forge_web.as_ref())
                || projected_git(workspace, base.clone(), previous)
                    != projected_git(workspace, base, next.as_ref())
        });
        if let Some(facts) = next {
            self.checkouts.insert(status.cwd.clone(), facts);
        } else {
            self.checkouts.remove(&status.cwd);
        }
        changed
    }

    fn note_read_sent(&mut self, agent_id: &str, resume: Option<AgentTimelineCursor>) {
        self.shown
            .pin_catch_up(agent_id, resume.as_ref().map(|cursor| cursor.seq));
        self.reads_in_flight
            .entry(agent_id.to_owned())
            .or_default()
            .push_back(TimelineRead {
                resume_epoch: resume.map(|cursor| cursor.epoch),
                ..Default::default()
            });
    }

    /// The control loop answers reads in request order, including failures.
    fn note_read_done(&mut self, agent_id: &str) -> TimelineRead {
        let Some(reads) = self.reads_in_flight.get_mut(agent_id) else {
            return TimelineRead::default();
        };
        let read = reads.pop_front().unwrap_or_default();
        if reads.is_empty() {
            self.reads_in_flight.remove(agent_id);
        }
        read
    }

    fn remember_during_read(
        &mut self,
        agent_id: &str,
        epoch: &str,
        seq: u64,
        entry: &TimelineEntry,
    ) {
        let Some(reads) = self.reads_in_flight.get_mut(agent_id) else {
            return;
        };
        // Overlapping reselections share the row, but each read has its own start boundary.
        let mut shared = None;
        for read in reads {
            if read.resume_epoch.as_deref() == Some(epoch) {
                // Completion metrics reuse the final assistant position with an empty delta.
                if entry.kind == TimelineKind::Assistant
                    && entry.body.is_empty()
                    && !entry.turn_metrics.is_empty()
                    && let Some(chunk) = read.live.get_mut(&seq)
                {
                    Arc::make_mut(chunk)
                        .turn_metrics
                        .clone_from(&entry.turn_metrics);
                    continue;
                }
                let row = shared.get_or_insert_with(|| Arc::new(entry.clone()));
                read.live.insert(seq, Arc::clone(row));
                if read.live.len() > MAX_REMEMBERED_STREAM_POSITIONS {
                    read.live.pop_first();
                }
            }
        }
    }

    /// The bootstrap subscription a request id belongs to, if it is the current request of a
    /// subscription whose snapshot has not arrived yet.
    fn pending_subscription(&self, request_id: &str) -> Option<DirectoryKind> {
        if !self.workspaces_loaded && request_id == self.workspace_subscription.request_id {
            Some(DirectoryKind::Workspaces)
        } else if !self.agents_loaded && request_id == self.agent_subscription.request_id {
            Some(DirectoryKind::Agents)
        } else {
            None
        }
    }

    fn retry_mut(&mut self, kind: DirectoryKind) -> &mut DirectoryRetry {
        match kind {
            DirectoryKind::Workspaces => &mut self.workspace_retry,
            DirectoryKind::Agents => &mut self.agent_retry,
        }
    }

    /// Schedules a retry of a rejected bootstrap subscription with bounded backoff.
    fn schedule_retry(&mut self, kind: DirectoryKind, now: time::Instant) -> Duration {
        self.retry_mut(kind).schedule(now)
    }

    /// The earliest scheduled bootstrap retry.
    fn next_retry_due(&self) -> Option<time::Instant> {
        match (self.workspace_retry.due, self.agent_retry.due) {
            (Some(workspaces), Some(agents)) => Some(workspaces.min(agents)),
            (due, None) | (None, due) => due,
        }
    }

    /// Consumes and returns the bootstrap retries due at `now`.
    fn take_due_retries(&mut self, now: time::Instant) -> Vec<DirectoryKind> {
        [DirectoryKind::Workspaces, DirectoryKind::Agents]
            .into_iter()
            .filter(|kind| self.retry_mut(*kind).take_due(now))
            .collect()
    }

    /// Replaces a bootstrap subscription with its freshly sent retry request; responses and
    /// rejections for the previous request id no longer match it.
    fn replace_subscription(&mut self, kind: DirectoryKind, subscription: DirectorySubscription) {
        match kind {
            DirectoryKind::Workspaces => self.workspace_subscription = subscription,
            DirectoryKind::Agents => self.agent_subscription = subscription,
        }
    }

    /// The requests for the pages that follow the ones that arrived.
    fn next_pages(&mut self, include_background: Option<bool>) -> Vec<SessionInboundMessage> {
        let workspaces = self.workspace_subscription.request_page();
        let agents = self.agent_subscription.request_page();
        let workspaces = workspaces.map(|(id, cursor)| {
            directory_pages::workspaces_request(id, include_background, Some(cursor), None)
        });
        let agents = agents.map(|(id, cursor)| {
            directory_pages::agents_request(id, include_background, Some(cursor), None)
        });
        workspaces.into_iter().chain(agents).collect()
    }

    /// Error event for a request on the events connection that the daemon
    /// rejected; the connection itself stays up.
    fn rejection_event(
        &self,
        request_id: &str,
        request_type: Option<&str>,
        code: Option<String>,
        message: String,
    ) -> BridgeEvent {
        let lang = self.lang.get();
        let title = if request_id == self.workspace_subscription.request_id {
            "ワークスペース一覧を取得できません"
        } else if request_id == self.agent_subscription.request_id {
            "エージェント一覧を取得できません"
        } else {
            "デーモンがリクエストを拒否しました"
        };
        let message = daemon_error_message(code, message);
        BridgeEvent::Error {
            title: tr(lang, title).to_owned(),
            message: match request_type {
                Some(request_type) => trf(
                    lang,
                    "デーモンが{0}を拒否しました: {1}",
                    &[request_type, &message],
                ),
                None => trf(lang, "デーモンがリクエストを拒否しました: {0}", &[&message]),
            },
        }
    }

    fn ready(&self) -> bool {
        self.workspaces_loaded && self.agents_loaded
    }
}

/// Upstream's default session RPC timeout, also applied when no reply can be correlated.
const LIVE_SUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug)]
struct PendingSubscription {
    request_id: String,
    agent_ids: Vec<String>,
    deadline: time::Instant,
}

impl PendingSubscription {
    fn new(request_id: String, agent_ids: Vec<String>) -> Self {
        Self {
            request_id,
            agent_ids,
            deadline: time::Instant::now() + LIVE_SUBSCRIPTION_TIMEOUT,
        }
    }
}

/// One accepted subscription on the events connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveSubscription {
    request_id: String,
    /// The agents of a timeline subscription; empty for the events subscription.
    agent_ids: Vec<String>,
    /// The host-assigned id its frames carry; `None` on a legacy host, which strips it.
    subscription_id: Option<String>,
}

/// What the bridge does after a subscription-related frame on the events connection.
#[derive(Debug, Default, PartialEq, Eq)]
struct LiveActions {
    /// Host subscription ids to release with `subscription.release.request`.
    release: Vec<String>,
    /// An agent whose timeline the daemon replaced; its history is refetched.
    refetch: Option<String>,
    rewind: Option<AgentTimelineRewindPayload>,
}

/// The owned timeline and session-event subscriptions of the events connection, held the way
/// upstream's app holds them: one events subscription per connection, and one timeline
/// subscription for all visible agents, replaced make-before-break (the new
/// subscription is requested first; the previous one is released after the host accepted it).
///
/// A legacy host without `selectiveAgentTimeline` / `explicitEventSubscriptions` gets no such
/// request and keeps broadcasting. A host that rejects a request with `rpc_error` (a daemon that
/// predates these requests) is treated the same way: its implicit delivery is relied on.
#[derive(Debug, Default)]
struct LiveSubscriptions {
    /// Whether the host owns subscriptions, so every subscribe response must carry an id.
    owned: bool,
    timeline_enabled: bool,
    events_enabled: bool,
    timeline_current: Option<LiveSubscription>,
    timeline_pending: Option<PendingSubscription>,
    /// Bound to the pending subscription, never shared with a superseding request.
    checking: BTreeMap<String, (u64, AgentTimelineCursor)>,
    confirmed: HashMap<String, ConfirmedTimeline>,
    /// Generations already requested during each agent's continuous visibility.
    requested: HashMap<String, u64>,
    events_pending: Option<PendingSubscription>,
    events_current: Option<LiveSubscription>,
    plugin_pending: Option<String>,
    plugin_subscription: Option<String>,
    /// Request ids of `subscription.release.request`s awaiting their echo.
    releases: BTreeSet<String>,
}

#[derive(Debug)]
struct ConfirmedTimeline {
    generation: u64,
    cursor: AgentTimelineCursor,
    snapshot: Option<AgentSnapshot>,
}

impl LiveSubscriptions {
    fn expired(&self, now: time::Instant) -> bool {
        self.timeline_pending
            .iter()
            .chain(&self.events_pending)
            .any(|request| now >= request.deadline)
    }

    fn for_client(client: &DaemonClient) -> Self {
        Self {
            owned: client.owned_subscriptions(),
            timeline_enabled: client.takes_timeline_subscriptions(),
            events_enabled: client.takes_event_subscriptions(),
            ..Self::default()
        }
    }

    /// The timeline request to send so the subscription follows `desired`, or `None` when the
    /// current (or already requested) subscription covers it. Nothing is sent while no
    /// subscription exists and no agent is shown; deselecting shrinks it to `[]`, as upstream's
    /// viewed-timeline owner does.
    fn begin_timeline_request<'a>(
        &mut self,
        desired: impl IntoIterator<Item = &'a str>,
    ) -> Option<(String, Vec<String>)> {
        if !self.timeline_enabled {
            return None;
        }
        let agent_ids: Vec<String> = desired.into_iter().map(str::to_owned).collect();
        let target = self
            .timeline_pending
            .as_ref()
            .map(|pending| &pending.agent_ids)
            .or_else(|| {
                self.timeline_current
                    .as_ref()
                    .map(|current| &current.agent_ids)
            });
        match target {
            Some(target) if *target == agent_ids => return None,
            None if agent_ids.is_empty() => return None,
            _ => {}
        }
        let request_id = new_request_id();
        self.checking.clear();
        self.confirmed.clear();
        self.timeline_pending = Some(PendingSubscription::new(
            request_id.clone(),
            agent_ids.clone(),
        ));
        Some((request_id, agent_ids))
    }

    fn subscribe_timeline(
        &mut self,
        client: &DaemonClient,
        shown: &ShownTimelines,
        desired: &ViewedAgents,
    ) -> Option<SessionInboundMessage> {
        let (request, agents) =
            self.begin_timeline_request(desired.visible.iter().map(String::as_str))?;
        let mut cursors = BTreeMap::new();
        if client.supports_timeline_freshness_check() {
            for id in &agents {
                if let Some(cursor) = shown.resume_cursor(id) {
                    self.checking
                        .insert(id.clone(), (shown.generation(id), cursor.clone()));
                    cursors.insert(id.clone(), cursor);
                }
            }
        }
        let cursors = (!cursors.is_empty()).then_some(cursors);
        Some(client.timeline_subscription_request(&request, agents, cursors))
    }

    /// The events request to send once per connection, if the host takes it.
    fn events_request(&mut self, client: &DaemonClient) -> Option<SessionInboundMessage> {
        if !self.events_enabled || self.events_pending.is_some() || self.events_current.is_some() {
            return None;
        }
        let request_id = new_request_id();
        let mut events = DESKTOP_SESSION_EVENTS.to_vec();
        if setup::supports(client, "workspaceScriptManagement") {
            events.push(SessionEventSubscription::ScriptStatusUpdate);
        }
        if !setup::supports(client, "workspaceSetupObservation") {
            events.push(SessionEventSubscription::WorkspaceSetupProgress);
        }
        tracks::extend_subscriptions(client, &mut events);
        let message = client.events_subscription_request(&request_id, &events, Some(true))?;
        self.events_pending = Some(PendingSubscription::new(request_id, Vec::new()));
        Some(message)
    }

    fn plugin_notifications_request(
        &mut self,
        client: &DaemonClient,
    ) -> Option<SessionInboundMessage> {
        if !self.owned || !setup::supports(client, "pluginNotifications") {
            return None;
        }
        let request_id = new_request_id();
        let message = client.events_subscription_request(
            &request_id,
            &[SessionEventSubscription::PluginNotification],
            Some(true),
        )?;
        self.plugin_pending = Some(request_id);
        Some(message)
    }

    /// A `subscription.release.request` for a host id, tracked until its echo arrives.
    fn release_request(&mut self, subscription_id: &str) -> SessionInboundMessage {
        let request_id = new_request_id();
        let message = paseo_client::subscription_release_request(&request_id, subscription_id);
        self.releases.insert(request_id);
        message
    }

    /// Whether the agent's timeline frames are routed to this connection, so its history can be
    /// read without missing rows appended meanwhile.
    fn timeline_ready_for(&self, agent_id: &str) -> bool {
        if !self.timeline_enabled {
            return true;
        }
        self.timeline_pending.is_none()
            && self
                .timeline_current
                .as_ref()
                .is_some_and(|current| current.agent_ids.iter().any(|id| id == agent_id))
    }

    /// Whether a timeline frame belongs to this connection. Tagged frames must carry the id of
    /// the accepted timeline subscription (other ids are stale or foreign and dropped, as
    /// upstream's client drops unrouted frames); untagged frames come from a legacy host or
    /// from implicit delivery.
    fn routes_timeline(&self, subscription_id: Option<&String>) -> bool {
        match subscription_id {
            Some(id) => {
                self.timeline_current
                    .as_ref()
                    .and_then(|current| current.subscription_id.as_ref())
                    == Some(id)
            }
            None => true,
        }
    }

    fn observe_timeline_frame(&mut self, agent_id: &str, subscription_id: Option<&String>) -> bool {
        let routed = self.routes_timeline(subscription_id);
        // The daemon attaches before checking the head. A frame we cannot route yet
        // may postdate that check, so even a "current" reply must allow catch-up.
        if !routed
            && self
                .timeline_pending
                .as_ref()
                .is_some_and(|pending| pending.agent_ids.iter().any(|id| id == agent_id))
        {
            self.checking.remove(agent_id);
            self.requested.remove(agent_id);
        }
        routed
    }

    /// Whether a session event (permission request/resolution) belongs to this connection.
    fn routes_event(&self, subscription_id: Option<&String>) -> bool {
        match subscription_id {
            Some(id) => {
                self.events_current
                    .as_ref()
                    .and_then(|current| current.subscription_id.as_ref())
                    == Some(id)
            }
            None => true,
        }
    }

    fn accepted_id(&self, subscription_id: Option<&String>) -> Result<Option<String>, String> {
        match subscription_id.filter(|id| !id.is_empty()) {
            Some(id) => Ok(Some(id.clone())),
            None if self.owned => Err(paseo_client::OMITTED_SUBSCRIPTION_ID.to_owned()),
            None => Ok(None),
        }
    }

    /// Applies a frame to the subscriptions. An `Err` is a protocol failure upstream's client
    /// reconnects on (a subscribe response without its host id).
    fn observe(&mut self, message: &SessionOutboundMessage) -> Result<LiveActions, String> {
        let mut actions = LiveActions::default();
        match message {
            SessionOutboundMessage::AgentTimelineSetSubscriptionResponse { payload } => {
                let matches_pending = self
                    .timeline_pending
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == payload.request_id);
                if matches_pending {
                    let subscription_id = self.accepted_id(payload.subscription_id.as_ref())?;
                    if let Some(pending) = self.timeline_pending.take() {
                        for (id, (generation, cursor)) in std::mem::take(&mut self.checking) {
                            match payload.timelines.as_ref().and_then(|map| map.get(&id)) {
                                Some(TimelineFreshness::Behind) => {
                                    // Even a continuously visible pane can need a catch-up.
                                    self.requested.remove(&id);
                                    continue;
                                }
                                Some(TimelineFreshness::Current)
                                    if !self.requested.contains_key(&id) => {}
                                _ => continue,
                            }
                            self.confirmed.insert(
                                id.clone(),
                                ConfirmedTimeline {
                                    generation,
                                    cursor,
                                    snapshot: payload
                                        .agents
                                        .as_ref()
                                        .and_then(|agents| agents.get(&id))
                                        .cloned(),
                                },
                            );
                        }
                        let previous = self.timeline_current.replace(LiveSubscription {
                            request_id: pending.request_id,
                            agent_ids: pending.agent_ids,
                            subscription_id,
                        });
                        if self.owned
                            && let Some(previous_id) =
                                previous.and_then(|previous| previous.subscription_id)
                        {
                            actions.release.push(previous_id);
                        }
                    }
                } else if self.owned
                    && let Some(stale) = payload.subscription_id.as_ref().filter(|id| {
                        self.timeline_current
                            .as_ref()
                            .and_then(|current| current.subscription_id.as_ref())
                            != Some(*id)
                    })
                {
                    // The answer to a request superseded before it was accepted.
                    actions.release.push(stale.clone());
                }
            }
            SessionOutboundMessage::SessionEventsSetSubscriptionResponse { payload } => {
                if self.plugin_pending.as_ref() == Some(&payload.request_id) {
                    self.plugin_subscription =
                        self.accepted_id(payload.subscription_id.as_ref())?;
                    self.plugin_pending = None;
                } else if self
                    .events_pending
                    .as_ref()
                    .is_some_and(|p| p.request_id == payload.request_id)
                {
                    let subscription_id = self.accepted_id(payload.subscription_id.as_ref())?;
                    self.events_pending = None;
                    self.events_current = Some(LiveSubscription {
                        request_id: payload.request_id.clone(),
                        agent_ids: Vec::new(),
                        subscription_id,
                    });
                }
            }
            SessionOutboundMessage::SubscriptionReleaseResponse { payload } => {
                self.releases.remove(&payload.request_id);
            }
            SessionOutboundMessage::AgentStream { payload }
                if matches!(payload.event, AgentStreamEvent::Timeline { .. }) =>
            {
                self.observe_timeline_frame(&payload.agent_id, payload.subscription_id.as_ref());
            }
            SessionOutboundMessage::AgentTimelineReplacement { payload }
                if self.observe_timeline_frame(
                    &payload.agent_id,
                    payload.subscription_id.as_ref(),
                ) =>
            {
                actions.refetch = Some(payload.agent_id.clone());
            }
            SessionOutboundMessage::AgentTimelineRewind { payload }
                if self.observe_timeline_frame(
                    &payload.agent_id,
                    payload.subscription_id.as_ref(),
                ) =>
            {
                actions.rewind = Some(payload.as_ref().clone());
            }
            _ => {}
        }
        Ok(actions)
    }

    /// Handles the daemon's rejection of one request. Returns `None` when the request is not one
    /// of these subscriptions.
    fn reject(&mut self, request_id: &str) -> Option<LiveRejection> {
        if self.plugin_pending.as_deref() == Some(request_id) {
            self.plugin_pending = None;
            return Some(LiveRejection::Fallback);
        }
        if self
            .timeline_pending
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
        {
            // A daemon that predates timeline subscriptions streams implicitly.
            self.timeline_pending = None;
            self.timeline_enabled = false;
            return Some(LiveRejection::Fallback);
        }
        if self
            .events_pending
            .as_ref()
            .is_some_and(|p| p.request_id == request_id)
        {
            self.events_pending = None;
            self.events_enabled = false;
            return Some(LiveRejection::Fallback);
        }
        if self.releases.remove(request_id) {
            return Some(LiveRejection::ReleaseFailed);
        }
        None
    }

    /// Whether a request id belongs to one of these subscriptions or their releases.
    fn owns_request(&self, request_id: &str) -> bool {
        self.timeline_pending
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
            || self
                .events_pending
                .as_ref()
                .is_some_and(|p| p.request_id == request_id)
            || self.plugin_pending.as_deref() == Some(request_id)
            || self.releases.contains(request_id)
    }
}

/// The outcome of a rejected subscription request.
#[derive(Debug, PartialEq, Eq)]
enum LiveRejection {
    /// The daemon does not take this subscription; rely on its implicit delivery.
    Fallback,
    /// A release failed on a live connection; upstream's client reconnects.
    ReleaseFailed,
}

struct HistoricalTimelineRow {
    provider: String,
    item: AgentTimelineItem,
    timestamp: String,
    epoch: String,
    seq: u64,
    seq_end: u64,
    turn_metrics: Vec<AgentMetric>,
    /// Every stream seq this row covers (a projected row can merge several), so later live
    /// copies of them are not shown twice.
    covered: Vec<(u64, u64)>,
    /// The turn the row belongs to, when the daemon says.
    turn_id: Option<String>,
}

enum HistoryReplacement {
    /// The newest tail replaces a gap after the old cursor.
    Gap(u64),
    /// The host went backwards in the same epoch. Positions past this new end can be reused.
    Rollback(u64),
}

#[derive(Clone, Debug, Default)]
pub struct ArchivedTimelinePage {
    pub reset: bool,
    pub entries: Vec<TimelineEntry>,
    pub start_cursor: Option<AgentTimelineCursor>,
    pub has_older: bool,
}

/// One page of an agent on another host, with its metadata when the read included it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RemoteAgentPage {
    pub title: Option<String>,
    /// The workspace owning the agent on its host (upstream `context.workspaceId`).
    pub workspace_id: Option<String>,
    pub provider: Option<String>,
    pub status: Option<crate::state::AgentStatus>,
    pub cwd: Option<String>,
    /// The agent that started it, if any, when the read included the agent snapshot.
    pub parent_agent_id: Option<Option<String>>,
    /// The composer controls from the agent snapshot, when the read included it.
    pub config: Option<Box<crate::composer::AgentConfig>>,
    /// Set on the read that included the agent snapshot.
    pub requires_attention: Option<bool>,
    pub attention_reason: Option<String>,
    /// Pending permissions on the snapshot, when the read included it.
    pub pending_permissions: Option<Vec<PendingPermission>>,
    pub reset: bool,
    /// The wire epoch of the page; a page read in another epoch replaces the shown rows.
    pub epoch: Option<String>,
    /// Rewinds in `epoch`: rows anchored in `retire_from_seq..seq` are gone.
    pub retirements: Vec<AgentTimelineRetirement>,
    /// The oldest prompt of the active rewind segment, when the host reports it.
    pub active_segment_start_seq: Option<u64>,
    pub entries: Vec<TimelineEntry>,
    pub start_cursor: Option<AgentTimelineCursor>,
    pub has_older: bool,
    /// The host advertises the `rewind` feature (upstream `hostSupportsFeature`).
    pub supports_rewind: Option<bool>,
    /// The host delivers rewinds on the live timeline (`timelineRewindOperations`).
    pub rewind_applies_live: Option<bool>,
    /// The agent snapshot's rewind capabilities, when the read included it.
    pub supports_rewind_conversation: Option<bool>,
    pub supports_rewind_files: Option<bool>,
    pub supports_rewind_both: Option<bool>,
    /// The host daemon's advertised features (`server_info`), used to route its browser tabs.
    pub host_features: Option<BTreeSet<String>>,
}

/// A live update for the displayed remote agent, using the same UI-ready types as the local
/// timeline, permission and status events.
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteAgentLiveEvent {
    /// A tail or replacement page read on (re)subscribe.
    Page(RemoteAgentPage),
    /// One live timeline row.
    Entry(TimelineEntry),
    /// Rows in `retire_from_seq..seq` of `epoch` were rewound away.
    Rewind {
        epoch: String,
        seq: u64,
        retire_from_seq: u64,
    },
    /// A pending permission request from the host.
    PermissionRequested(PendingPermission),
    /// A permission was resolved on the host.
    PermissionResolved(String),
    /// The agent's lifecycle status changed.
    Status {
        status: crate::state::AgentStatus,
        turn_open: Option<bool>,
    },
    /// An attention notification for the watched agent.
    Attention {
        requires_attention: bool,
        attention_reason: Option<String>,
    },
}

/// The tail of an agent's timeline and the wire epoch it was read in. An empty page still
/// carries its epoch, so a timeline whose rows were all retired is noticed.
#[derive(Default)]
struct TimelineHistory {
    retirements: Vec<AgentTimelineRetirement>,
    active_segment_start_seq: Option<u64>,
    start_cursor: Option<AgentTimelineCursor>,
    has_older: bool,
    reset: bool,
    epoch: Option<String>,
    rows: Vec<HistoricalTimelineRow>,
    /// Set when a catch-up could not resume from the shown rows' cursor in this epoch.
    replacement: Option<HistoryReplacement>,
    /// The seq of the read's end cursor in `epoch`: every stream row of the epoch up to it is
    /// accounted for by the read, including rows the host left out of the page.
    end: Option<u64>,
}

impl TimelineHistory {
    /// The epoch of the read and the newest stream seq it covers: the end cursor or the last seq
    /// a row stands for (every `sourceSeqRanges` / `seqStart..seqEnd` range is at or below it).
    fn covered_through(&self) -> Option<(&str, u64)> {
        let epoch = self.epoch.as_deref()?;
        let rows_end = self
            .rows
            .iter()
            .filter(|row| row.epoch == epoch)
            .flat_map(|row| row.covered.iter().map(|&(start, end)| start.max(end)))
            .max();
        let retirement_end = self.retirements.iter().map(|cut| cut.seq).max();
        Some((epoch, rows_end.max(self.end).max(retirement_end)?))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OlderRequest {
    agent_id: String,
    generation: u64,
    cursor: AgentTimelineCursor,
    request_id: u64,
}

impl OlderRequest {
    fn still_current(&self, shown: &ShownTimelines) -> bool {
        shown.generation(&self.agent_id) == self.generation
            && shown.epochs.get(&self.agent_id) == Some(&self.cursor.epoch)
    }
}

struct ControlFetch {
    agent_id: String,
    /// The agent's [`ShownTimelines::generation`] when the fetch was requested.
    generation: u64,
    snapshot: Box<AgentSnapshot>,
    project: Option<ProjectPlacement>,
    history: TimelineHistory,
    history_error: Option<String>,
}

/// What the UI shows of each agent's timeline. The UI keeps its rows across reconnects, so this
/// lives as long as the bridge.
#[derive(Debug, Default)]
struct ShownTimelines {
    /// The wire epoch of the rows shown for an agent.
    epochs: HashMap<String, String>,
    /// Bumped whenever an agent's shown rows are dropped; history requested before is stale.
    generations: HashMap<String, u64>,
    /// The newest stream seq the shown rows of an agent's epoch cover, contiguously from a
    /// history read; a later read resumes after it. Absent until history of the epoch is shown.
    ends: HashMap<String, u64>,
    /// Resume point pinned until the last outstanding read succeeds, even across disconnects.
    /// A pinned `None` means a tail read is still owed, even if an older read has since landed.
    catch_up: HashMap<String, Option<u64>>,
    /// The workspace each agent was listed under in the directory last sent to the UI. The UI
    /// drops the timeline of an agent that leaves the list (or moves to another workspace), so
    /// the bridge forgets its shown rows too.
    listed: HashMap<String, String>,
    /// Agents whose saved rows were looked for.
    restored: BTreeSet<String>,
}

enum RewindAction {
    Apply,
    Ignore,
    Refetch,
}

impl ShownTimelines {
    /// A rewind occupies a stream position even though it adds no visible row.
    fn accept_rewind(&mut self, agent_id: &str, epoch: &str, seq: u64) -> RewindAction {
        self.note_live_epoch(agent_id, epoch);
        if self.epochs[agent_id] != epoch {
            return RewindAction::Ignore;
        }
        if let Some(&end) = self.ends.get(agent_id) {
            if seq <= end {
                return RewindAction::Ignore;
            }
            if seq > end + 1 {
                return RewindAction::Refetch;
            }
        }
        // Before the initial page, retire live overlays without claiming coverage
        // of older rows that the desktop has not read yet.
        self.note_live_seq(agent_id, epoch, seq);
        RewindAction::Apply
    }

    fn generation(&self, agent_id: &str) -> u64 {
        self.generations.get(agent_id).copied().unwrap_or(0)
    }

    /// The agent's shown rows were dropped (its timeline was replaced): forgets their epoch and
    /// returns the generation of the history read next. Replies to earlier reads are stale.
    fn replace(&mut self, agent_id: &str) -> u64 {
        self.epochs.remove(agent_id);
        self.ends.remove(agent_id);
        self.catch_up.remove(agent_id);
        let generation = self.generations.entry(agent_id.to_owned()).or_default();
        *generation += 1;
        *generation
    }

    /// Records the agents of the directory about to be sent to the UI. Returns the agents whose
    /// shown rows the UI drops with it: listed before, but now absent or under another
    /// workspace. Their shown rows are forgotten, so the next read fetches a fresh tail.
    fn relist(&mut self, workspaces: &[Workspace]) -> Vec<String> {
        let listed: HashMap<String, String> = workspaces
            .iter()
            .flat_map(|workspace| {
                workspace
                    .agents
                    .iter()
                    .map(|agent| (agent.id.clone(), workspace.id.clone()))
            })
            .collect();
        let dropped: Vec<String> = self
            .listed
            .iter()
            .filter(|(agent_id, workspace_id)| listed.get(*agent_id) != Some(*workspace_id))
            .map(|(agent_id, _)| agent_id.clone())
            .collect();
        for agent_id in &dropped {
            self.replace(agent_id);
        }
        self.listed = listed;
        dropped
    }

    /// Records the epoch of history about to be shown. Returns true when the rows shown so far
    /// belong to another epoch: the host rewound the timeline while this bridge did not follow
    /// it, so those rows are retired and must be dropped first.
    fn accept_history_epoch(&mut self, agent_id: &str, epoch: &str) -> bool {
        let changed = self
            .epochs
            .insert(agent_id.to_owned(), epoch.to_owned())
            .is_some_and(|previous| previous != epoch);
        if changed {
            self.ends.remove(agent_id);
            self.catch_up.remove(agent_id);
        }
        changed
    }

    /// The cursor a history read of the agent resumes after: the newest seq covered by the rows
    /// shown for its epoch, or the end snapshotted at the last disconnect while no read has
    /// caught up since. `None` reads the newest tail instead.
    fn resume_cursor(&self, agent_id: &str) -> Option<AgentTimelineCursor> {
        Some(AgentTimelineCursor {
            epoch: self.epochs.get(agent_id)?.clone(),
            seq: self
                .catch_up
                .get(agent_id)
                .copied()
                .unwrap_or_else(|| self.ends.get(agent_id).copied())?,
        })
    }

    /// The connection was (re)established: snapshots where the shown rows of each agent end, so
    /// the catch-up resumes there even after live rows of the new connection arrive first. An
    /// agent still waiting for its catch-up keeps the older snapshot.
    fn begin_catch_up(&mut self) {
        for (agent_id, end) in &self.ends {
            self.catch_up.entry(agent_id.clone()).or_insert(Some(*end));
        }
    }

    /// A history read resuming after `seq` was sent: until a read is shown, later reads resume
    /// there too, even after live rows advance the end or the connection drops meanwhile.
    fn pin_catch_up(&mut self, agent_id: &str, seq: Option<u64>) {
        self.catch_up.entry(agent_id.to_owned()).or_insert(seq);
    }

    /// A history read of the agent was shown: the rows missed while disconnected are bridged,
    /// and later reads resume after the shown rows again.
    fn finish_catch_up(&mut self, agent_id: &str) {
        self.catch_up.remove(agent_id);
    }

    /// The cached rows of the agent a catch-up could not resume from were dropped; the history
    /// read shown next sets the end again.
    fn restart_end(&mut self, agent_id: &str) {
        self.ends.insert(agent_id.to_owned(), 0);
    }

    /// Records the seqs covered by a history row shown in `epoch`.
    fn note_history_seq(&mut self, agent_id: &str, epoch: &str, seq: u64) {
        if self
            .epochs
            .get(agent_id)
            .is_some_and(|shown| shown == epoch)
        {
            let end = self.ends.entry(agent_id.to_owned()).or_default();
            *end = (*end).max(seq);
        }
    }

    /// Only the next contiguous live row can advance the resume point. History will bridge
    /// any gap, including when the next read is interrupted by another disconnect.
    fn note_live_seq(&mut self, agent_id: &str, epoch: &str, seq: u64) {
        if self
            .epochs
            .get(agent_id)
            .is_some_and(|shown| shown == epoch)
            && let Some(end) = self.ends.get_mut(agent_id)
            && seq == end.saturating_add(1)
        {
            *end = seq;
        }
    }

    /// Records the epoch of a live row when no history has been shown for the agent yet.
    fn note_live_epoch(&mut self, agent_id: &str, epoch: &str) {
        self.epochs
            .entry(agent_id.to_owned())
            .or_insert_with(|| epoch.to_owned());
    }
}

/// One plugin RPC request carried from the plugin host callback to the daemon control task.
/// `input` is never logged or included in diagnostics by the bridge.
pub(crate) struct PluginRpcControlRequest {
    pub(crate) plugin_id: String,
    pub(crate) operation_id: u64,
    pub(crate) method: String,
    pub(crate) input: Option<Value>,
    pub(crate) completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) cancellations: Arc<Mutex<BTreeMap<u64, Arc<AtomicBool>>>>,
}

enum ControlEvent {
    File(Box<FileBridgeEvent>),
    /// The composer connection was lost: the bridge reconnects, as for the events connection.
    ComposerClosed,
    ControlClosed,
    PluginCatalogLoaded {
        plugins: Vec<PluginCatalogEntry>,
    },
    PluginCatalogFailed {
        code: Option<String>,
        message: String,
    },
    RefetchTimeline(String),
    Fetched(Box<ControlFetch>),
    ArchivedTimeline(
        String,
        ProjectReply<Result<ArchivedTimelinePage, String>>,
        Result<TimelineHistory, String>,
    ),
    Older(OlderRequest, Result<TimelineHistory, String>),
    Window(OlderRequest, Result<TimelineHistory, String>),
    Failed {
        agent_id: String,
        kind: ControlFailureKind,
        message: String,
    },
    /// Ends a failed agent read without raising a global operation error.
    FetchFailed {
        agent_id: String,
        generation: u64,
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
    /// A composer outcome the UI takes as it is.
    Emit(Box<BridgeEvent>),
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
            paseo_client::ClientError::Protocol { message }
            | paseo_client::ClientError::InvalidResponse { message, .. } => Self::Failed {
                agent_id,
                kind: ControlFailureKind::Protocol,
                message,
            },
            other => Self::agent_failed(agent_id, other.to_string()),
        }
    }
}

/// UI error for a failed agent operation on the control connection.
fn agent_failure_event(
    lang: Lang,
    agent_id: &str,
    kind: ControlFailureKind,
    message: &str,
) -> BridgeEvent {
    match kind {
        ControlFailureKind::Operation => BridgeEvent::Error {
            title: tr(lang, "エージェントの操作に失敗しました").to_owned(),
            message: trf(lang, "エージェント {0}: {1}", &[agent_id, message]),
        },
        ControlFailureKind::Protocol => BridgeEvent::Error {
            title: tr(lang, "デーモンのプロトコルエラー").to_owned(),
            message: trf(
                lang,
                "デーモンのプロトコルエラー: {0}（エージェント {1}）",
                &[message, agent_id],
            ),
        },
    }
}

/// Reads of agent timelines, run by [`timeline_loop`].
enum TimelineCommand {
    Archived(
        String,
        Option<AgentTimelineCursor>,
        ProjectReply<Result<ArchivedTimelinePage, String>>,
    ),
    Older(OlderRequest),
    Window(OlderRequest),
    Search {
        agent_id: String,
        request_id: u64,
        query: String,
        cursor: Option<u64>,
    },
    Prompts {
        agent_id: String,
        request_id: u64,
    },
    Agent {
        agent_id: String,
        /// The agent's [`ShownTimelines::generation`] when the fetch was requested.
        generation: u64,
        /// Where the shown rows end ([`ShownTimelines::resume_cursor`]); history is read forward
        /// from it, or as the newest tail when it is `None`.
        resume: Option<AgentTimelineCursor>,
    },
}

pub(crate) enum ControlCommand {
    File(FileRequest),
    Schedule(String, ScheduleRequest),
    Explorer(Box<BridgeCommand>),
    ImportSession {
        generation: u64,
        options: paseo_protocol::ImportAgentOptions,
    },
    Branch(BranchQuery, BridgeWaker),
    ListArchivedWorkspaces(
        Option<String>,
        Option<bool>,
        ProjectReply<Result<Vec<paseo_protocol::ArchivedWorkspacePayload>, String>>,
        BridgeWaker,
    ),
    RecoverWorkspace(String, ProjectReply<Result<(), String>>, BridgeWaker),
    ArchiveAgents(Vec<String>),
    RenameAgent(String, String),
    FetchPluginCatalog {
        cached_client_bundles: Vec<PluginCatalogCachedClientBundle>,
    },
    InvokePluginRpc(PluginRpcControlRequest),
    SubscribePluginRpc {
        plugin_id: String,
        invocation: RpcInvocation,
        events: RpcEventSink,
        cancel: tokio::sync::oneshot::Receiver<()>,
    },
    FetchProviders {
        generation: u64,
        cached_hash: Option<String>,
        icon_hash: Option<String>,
        cwd: Option<String>,
    },
    FetchDraftControls(DraftControlsQuery),
    InterruptAgent {
        agent_id: String,
    },
    RespondPermission {
        agent_id: String,
        permission_id: String,
        response: AgentPermissionResponse,
    },
    ListPlugins,
    LoadPluginSettings,
    InstallPlugin {
        source: PluginInstallSource,
        enable_first: bool,
    },
    RemovePlugin {
        plugin_id: String,
    },
    SetPluginsEnabled {
        enabled: bool,
    },
    EnablePlugin {
        plugin_id: String,
    },
    DisablePlugin {
        plugin_id: String,
    },
    ReloadPlugin {
        plugin_id: String,
    },
    SetPluginRequired {
        plugin_id: String,
        required: bool,
    },
    FetchPluginLogs {
        plugin_id: String,
    },
    FetchPluginRegistryDetail {
        id: String,
    },
    PreviewPluginUpdates,
    ApplyPluginUpdates {
        proposals: Vec<serde_json::Value>,
    },
}

/// The composer's long requests, run on composer connections ([`composer_loop`]). Their queue
/// is unbounded: none may fail only because many were asked for at once (one upload per
/// attached file).
enum ComposerCommand {
    ClearAgentAttention(String),
    DirectorySuggestions(DirectorySuggestionsRequest),
    SearchAttachments(Search),
    ListCommands(ListCommandsRequest),
    FetchMarkdownImage(MarkdownImageRequest, BridgeWaker),
    FetchMessageImage {
        server_id: Option<String>,
        path: String,
    },
    SendMessage(Box<OutgoingMessage>),
    CreateAgent(Box<NewAgentRequest>, Option<Box<ForkSetup>>),
    Rewind {
        agent_id: String,
        message_id: String,
        mode: AgentRewindMode,
    },
    ForkContext {
        request_id: String,
        agent_id: String,
        boundary_cursor: Option<AgentTimelineCursor>,
        boundary_message_id: Option<String>,
    },
    SetAgentConfig {
        agent_id: String,
        provider: String,
        seq: u64,
        change: ConfigChange,
    },
    RemoteSendMessage {
        server_id: String,
        agent_id: String,
        text: String,
        request_id: u64,
        message_id: String,
        images: Vec<ComposerImage>,
        attachments: Vec<AgentAttachment>,
        switch: Option<Box<paseo_protocol::QueuedProviderSwitch>>,
        behavior: SendBehavior,
    },
    RemoteSetAgentConfig {
        server_id: String,
        agent_id: String,
        provider: String,
        seq: u64,
        change: ConfigChange,
    },
    RemoteInterrupt {
        server_id: String,
        agent_id: String,
    },
    UploadFile {
        attachment_id: u64,
        path: PathBuf,
        file_name: String,
        mime_type: String,
    },
}

/// What composer requests keep their order within: one agent's sends and control changes (a
/// change made before a send reaches the agent first), one draft's creation attempts, or the
/// file uploads. Requests of different lanes run at the same time, so a slow one (a creation
/// launching Claude, a send relaunching it, a control change Claude is slow to answer, a large
/// upload) holds up only its own lane.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ComposerLane {
    Fork,
    Agent(String),
    RemoteAgent {
        server_id: String,
        agent_id: String,
    },
    Draft {
        workspace_id: String,
        draft_id: String,
    },
    // Provider discovery may launch a process. File searches should not wait for it.
    DirectorySuggestions,
    AttachmentSearch,
    ListCommands,
    Images,
    Uploads,
}

impl ComposerCommand {
    fn lane(&self) -> ComposerLane {
        match self {
            Self::SendMessage(message) => ComposerLane::Agent(message.agent_id.clone()),
            Self::ClearAgentAttention(agent_id)
            | Self::Rewind { agent_id, .. }
            | Self::SetAgentConfig { agent_id, .. } => ComposerLane::Agent(agent_id.clone()),
            Self::ForkContext { .. } => ComposerLane::Fork,
            Self::CreateAgent(request, _) => ComposerLane::Draft {
                workspace_id: request.workspace_id.clone(),
                draft_id: request.draft_id.clone(),
            },
            Self::DirectorySuggestions(_) => ComposerLane::DirectorySuggestions,
            Self::SearchAttachments(_) => ComposerLane::AttachmentSearch,
            Self::ListCommands(_) => ComposerLane::ListCommands,
            Self::FetchMessageImage { .. } | Self::FetchMarkdownImage(..) => ComposerLane::Images,
            Self::RemoteSendMessage {
                server_id,
                agent_id,
                ..
            }
            | Self::RemoteSetAgentConfig {
                server_id,
                agent_id,
                ..
            }
            | Self::RemoteInterrupt {
                server_id,
                agent_id,
            } => ComposerLane::RemoteAgent {
                server_id: server_id.clone(),
                agent_id: agent_id.clone(),
            },
            Self::UploadFile { .. } => ComposerLane::Uploads,
        }
    }
}

/// How many composer requests run at once, each on a connection of its own.
const MAX_COMPOSER_CONNECTIONS: usize = 4;
/// How many composer connections stay open between requests.
const MAX_IDLE_COMPOSER_CONNECTIONS: usize = 1;

type ManagerIdentities = Mutex<HashMap<(PathBuf, String), ManagerIdentity>>;

/// Retain credentials for future windows and reconnects to the same manager.
static DESKTOP_MANAGERS: std::sync::LazyLock<ManagerIdentities> =
    std::sync::LazyLock::new(ManagerIdentities::default);

#[derive(Clone)]
struct ManagerIdentity(Arc<Mutex<ClientIdentity>>);

impl ManagerIdentity {
    fn for_window(
        store: &ManagerIdentities,
        home: &Path,
        endpoint: &str,
        initialize: impl FnOnce() -> ClientIdentity,
    ) -> Self {
        store
            .lock()
            .expect("desktop managers")
            .entry((home.to_owned(), endpoint.to_owned()))
            .or_insert_with(|| Self::new(initialize()))
            .clone()
    }

    fn new(identity: ClientIdentity) -> Self {
        Self(Arc::new(Mutex::new(identity)))
    }

    fn snapshot(&self) -> ClientIdentity {
        self.0.lock().expect("manager identity").clone()
    }
}

/// Opens the extra composer connections requests of different lanes run on.
#[derive(Clone)]
struct ComposerConnector {
    lang: LangHandle,
    manager_id: String,
    /// The connected host whose session is displayed (`None` shows the manager).
    host: Option<String>,
    /// The host whose plugins run over it (`None` for the manager's).
    plugin_host: Option<String>,
    identity: ManagerIdentity,
    endpoint: String,
    home: PathBuf,
    timeout: Duration,
    /// Live workspace subscriptions for the other hosts' sidebar directories.
    host_directories: host_remote_data::HostDirectories,
    /// Idle routed connections to other hosts, reused across requests (#587).
    host_clients: host_settings::HostClientPool,
}

impl ComposerConnector {
    async fn connect_composer(&self) -> Result<DaemonClient, paseo_client::ClientError> {
        let mut client = self.connect_displayed().await?;
        subscribe_command_activity(&mut client).await?;
        Ok(client)
    }

    /// A connection to the manager, for manager-only requests (connected hosts, host settings).
    async fn connect(&self) -> Result<DaemonClient, paseo_client::ClientError> {
        DaemonClient::connect(
            &self.endpoint,
            &self.home,
            self.timeout,
            &self.identity.snapshot(),
        )
        .await
    }

    /// A connection to the host whose plugins run over it.
    async fn connect_plugins(&self) -> Result<DaemonClient, paseo_client::ClientError> {
        self.connect_host(self.plugin_host.as_deref()).await
    }

    /// Whether the displayed host is reached without leaving this computer.
    fn local(&self) -> bool {
        self.reaches_locally(self.host.as_deref().unwrap_or_default())
    }

    fn reaches_locally(&self, server_id: &str) -> bool {
        (server_id.is_empty() || server_id == self.manager_id)
            && paseo_client::parse_daemon_endpoint(&self.endpoint)
                .is_ok_and(|endpoint| endpoint.local)
    }

    /// A connection to the host whose session is displayed.
    async fn connect_displayed(&self) -> Result<DaemonClient, paseo_client::ClientError> {
        self.connect_host(self.host.as_deref()).await
    }

    /// A connection to a specific connected host, or the manager when omitted / matching.
    async fn connect_host(
        &self,
        server_id: Option<&str>,
    ) -> Result<DaemonClient, paseo_client::ClientError> {
        match server_id {
            Some(host) if !host.is_empty() && host != self.manager_id => {
                DaemonClient::connect_routed(
                    &self.endpoint,
                    &self.home,
                    self.timeout,
                    &self.identity.snapshot(),
                    host,
                )
                .await
            }
            _ => self.connect().await,
        }
    }
}

/// The prepared images of sends and creations not yet accepted; it outlives a connection, so a
/// resend after a reconnect carries the same uploaded references.
type SharedPreparedSends = Arc<Mutex<bridge_composer::PreparedSends>>;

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
    Owned(OwnedDaemonRequest),
    SwitchHost,
}

enum ConnectFailureKind {
    Unreachable,
    Startup,
    /// The daemon this process ran stopped itself.
    Stopped,
    Protocol,
}

/// Why a host does not let this client in, and what the user can do about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRefusal {
    pub reason: String,
    pub message: String,
    pub action: Option<RejectionAction>,
    /// It takes a password.
    pub password: bool,
    /// It takes an invitation.
    pub invite: bool,
}

impl HostRefusal {
    /// `None` when there is nothing to do but to try again.
    fn read(error: &paseo_client::ClientError) -> Option<Self> {
        use paseo_client::ClientError;
        let refusal = |reason: &str, action: Option<RejectionAction>| Self {
            reason: reason.to_owned(),
            message: error.to_string(),
            action,
            password: false,
            invite: false,
        };
        match error {
            ClientError::PasswordRequired => Some(Self {
                password: true,
                ..refusal("password_required", None)
            }),
            ClientError::IncorrectPassword => Some(Self {
                password: true,
                ..refusal("incorrect_password", None)
            }),
            ClientError::Rejected {
                reason,
                action,
                accepts,
                ..
            } => {
                let takes = |kind| accepts.iter().any(|own| own == kind);
                let outdated = reason == "incompatible_protocol";
                let knows_us = matches!(
                    reason.as_str(),
                    "account_revoked" | "invalid_credential" | "invite_expired" | "invalid_invite"
                );
                let refusal = Self {
                    password: !outdated && takes("password"),
                    invite: !outdated && (knows_us || takes("invite") || takes("device_auth")),
                    ..refusal(reason, action.clone())
                };
                (refusal.password || refusal.invite || refusal.action.is_some()).then_some(refusal)
            }
            _ => None,
        }
    }
}

/// What the UI shows of the refusals that repeat while the bridge keeps trying.
#[derive(Default)]
struct Offers {
    shown: Option<Box<HostRefusal>>,
    /// The host refused what the user typed. That stays until the user tries again: without it
    /// the host only says that something is missing.
    answered: bool,
}

impl Offers {
    fn next(&mut self, refusal: Option<Box<HostRefusal>>, answered: bool) -> Option<HostRefusal> {
        let shows = answered || (!self.answered && self.shown != refusal);
        self.answered |= answered;
        self.shown.clone_from(&refusal);
        refusal.filter(|_| shows).map(|refusal| *refusal)
    }
}

struct ConnectFailure {
    kind: ConnectFailureKind,
    message: String,
    refusal: Option<Box<HostRefusal>>,
}

impl ConnectFailure {
    fn unreachable(message: impl Into<String>) -> Self {
        Self {
            kind: ConnectFailureKind::Unreachable,
            message: message.into(),
            refusal: None,
        }
    }

    fn startup(message: impl Into<String>) -> Self {
        Self {
            kind: ConnectFailureKind::Startup,
            message: message.into(),
            refusal: None,
        }
    }

    /// A daemon client failure; protocol errors (malformed or undecodable daemon
    /// frames) stay distinct from an unreachable daemon.
    fn client(error: paseo_client::ClientError) -> Self {
        let refusal = HostRefusal::read(&error).map(Box::new);
        match error {
            paseo_client::ClientError::Protocol { message }
            | paseo_client::ClientError::InvalidResponse { message, .. } => Self {
                kind: ConnectFailureKind::Protocol,
                message,
                refusal: None,
            },
            other => Self {
                refusal,
                ..Self::unreachable(other.to_string())
            },
        }
    }

    fn disconnected_reason(&self, lang: Lang) -> String {
        match self.kind {
            ConnectFailureKind::Unreachable => {
                trf(lang, "デーモンに接続できません: {0}", &[&self.message])
            }
            ConnectFailureKind::Startup => {
                trf(lang, "デーモンの起動に失敗しました: {0}", &[&self.message])
            }
            ConnectFailureKind::Stopped => {
                trf(lang, "デーモンが停止しました: {0}", &[&self.message])
            }
            ConnectFailureKind::Protocol => {
                trf(lang, "デーモンのプロトコルエラー: {0}", &[&self.message])
            }
        }
    }
}

/// Disconnect reason after the event connection fails mid-session.
fn connection_lost_reason(lang: Lang, error: paseo_client::ClientError) -> String {
    match error {
        paseo_client::ClientError::Protocol { message }
        | paseo_client::ClientError::InvalidResponse { message, .. } => {
            trf(lang, "デーモンのプロトコルエラー: {0}", &[&message])
        }
        paseo_client::ClientError::Rpc { message, .. } => trf(
            lang,
            "デーモンへのリクエストが拒否されました: {0}",
            &[&message],
        ),
        other => trf(
            lang,
            "デーモンに接続できません。接続が切れました: {0}",
            &[&other.to_string()],
        ),
    }
}

/// What the bridge does with an error read from the events connection.
#[derive(Debug, PartialEq)]
enum EventStreamError {
    /// The daemon rejected a timeline or events subscription request: it predates them, so its
    /// implicit delivery is relied on and nothing is reported.
    SubscriptionFallback,
    /// An undecodable frame answering no request of this connection; it is skipped.
    Ignored,
    /// The daemon rejected one request (`rpc_error`); the connection is intact
    /// and stays open, as the upstream client keeps it. A rejected directory
    /// bootstrap subscription names itself so the bridge can retry it.
    Rejected {
        event: Box<BridgeEvent>,
        subscription: Option<DirectoryKind>,
    },
    /// The connection itself failed; the bridge disconnects and reconnects.
    Lost(String),
}

/// An error answering one of the sidebar's requests becomes that request's failure event; any
/// other error is handed back.
fn sidebar_rejection(
    lang: Lang,
    sidebar: &mut SidebarRequests,
    error: paseo_client::ClientError,
) -> Result<BridgeEvent, paseo_client::ClientError> {
    let rejected = match &error {
        paseo_client::ClientError::Rpc {
            request_id,
            code,
            message,
            ..
        } => sidebar.reject(
            request_id,
            daemon_error_message(code.clone(), message.clone()),
        ),
        paseo_client::ClientError::InvalidResponse {
            request_id,
            message,
            ..
        } => sidebar.reject(
            request_id,
            trf(lang, "デーモンのプロトコルエラー: {0}", &[message]),
        ),
        _ => None,
    };
    rejected.ok_or(error)
}

fn event_stream_error(
    directory: &DirectoryState,
    live: &mut LiveSubscriptions,
    error: paseo_client::ClientError,
) -> EventStreamError {
    let lang = directory.lang.get();
    match error {
        paseo_client::ClientError::Rpc {
            request_id,
            request_type,
            code,
            message,
        } => match live.reject(&request_id) {
            Some(LiveRejection::Fallback) => EventStreamError::SubscriptionFallback,
            Some(LiveRejection::ReleaseFailed) => EventStreamError::Lost(trf(
                lang,
                "デーモンのプロトコルエラー: 購読の解除に失敗しました: {0}",
                &[&daemon_error_message(code, message)],
            )),
            None => EventStreamError::Rejected {
                subscription: directory.pending_subscription(&request_id),
                event: Box::new(directory.rejection_event(
                    &request_id,
                    request_type.as_deref(),
                    code,
                    message,
                )),
            },
        },
        // An undecodable answer to a subscription request: upstream's client reconnects.
        paseo_client::ClientError::InvalidResponse {
            request_id,
            message,
            ..
        } if live.owns_request(&request_id)
            || directory.pending_subscription(&request_id).is_some() =>
        {
            EventStreamError::Lost(trf(lang, "デーモンのプロトコルエラー: {0}", &[&message]))
        }
        // An undecodable answer to a request this connection never sent: upstream's client only
        // fails a pending request, so nothing happens.
        paseo_client::ClientError::InvalidResponse { .. } => EventStreamError::Ignored,
        other => EventStreamError::Lost(connection_lost_reason(lang, other)),
    }
}

struct PendingSelect {
    request_id: u64,
    /// The host to restore when the requested one cannot be reached.
    previous_host: Option<String>,
}

#[derive(Default)]
struct ReconnectState {
    browser_host: browser_host::BrowserHost,
    provider_icon_hashes: HashMap<String, String>,
    role: crate::live::WindowRole,
    daemon: DaemonLifecycle,
    host_id: String,
    /// What to sign in to the manager with next.
    entered: Option<Entered>,
    /// The host `SelectHost` selected; `None` shows the manager.
    active_host: Option<String>,
    /// The UI request whose selection is being connected, answered once it succeeds or fails.
    pending_select: Option<PendingSelect>,
    /// The managing daemon's id, learned from its own session handshake.
    manager_id: Option<String>,
    host_tasks: JoinSet<()>,
    /// Reports the devices of the host the settings page shows.
    device_watch: Option<tokio::task::AbortHandle>,
    mcp_watches: mcp_server::Watches,
    account: authentication::Account,
    shown_timelines: ShownTimelines,
    labels: BTreeMap<String, LabelReplica>,
    projects: BTreeMap<String, project_sync::Replica>,
    /// The last client heartbeat reported while connected. A routed session's manager
    /// connection sends it when it opens so the manager does not treat the client as idle.
    last_heartbeat: Option<paseo_protocol::ClientHeartbeatPayload>,
}

#[derive(Default)]
struct DaemonLifecycle {
    owned: Option<Box<dyn OwnedDaemon>>,
    restart_listen: Option<String>,
    suppress_start_until: Option<time::Instant>,
    /// Why the owned daemon stopped itself. Like upstream's supervisor, it is not started again.
    stopped: Option<String>,
}

/// What the owned daemon asks of this process.
enum OwnedDaemonRequest {
    Restart,
    Stopped(String),
}

impl DaemonLifecycle {
    async fn owned_request(&self) -> OwnedDaemonRequest {
        match &self.owned {
            Some(handle) => tokio::select! {
                biased;
                reason = handle.wait_fatal() => OwnedDaemonRequest::Stopped(reason),
                () = handle.wait_restart_request() => OwnedDaemonRequest::Restart,
            },
            None => std::future::pending().await,
        }
    }

    async fn handle(&mut self, request: OwnedDaemonRequest) {
        match request {
            OwnedDaemonRequest::Restart => self.prepare_restart().await,
            OwnedDaemonRequest::Stopped(reason) => {
                if let Some(handle) = self.owned.take() {
                    let _ = handle.shutdown().await;
                }
                self.stopped = Some(reason);
            }
        }
    }

    async fn prepare_restart(&mut self) {
        if let Some(handle) = self.owned.take() {
            self.restart_listen = Some(handle.restart_listen());
            let _ = handle.shutdown().await;
        }
    }
}

async fn run_bridge(
    options: BridgeOptions,
    waker: BridgeWaker,
    commands: Receiver<BridgeCommand>,
    events: Sender<BridgeEvent>,
    role: crate::live::WindowRole,
    lang: LangHandle,
) {
    let mut backoff = options.reconnect_initial;
    let mut offers = Offers::default();

    let mut viewed = ViewedAgents::default();
    let mut cache = ReconnectState {
        role,
        ..Default::default()
    };
    let prepared_sends = SharedPreparedSends::default();
    if let Some(saved) = saved_directory::load(&options.home, &lang) {
        emit(&events, &waker, saved);
    }

    loop {
        if drain_disconnected_commands(
            lang.get(),
            &commands,
            &mut viewed,
            &mut cache.browser_host,
            &mut cache.active_host,
            &mut cache.pending_select,
            &mut cache.entered,
            cache.manager_id.as_deref(),
            &events,
            &waker,
        ) {
            break;
        }
        let entered = cache.entered.take();
        if entered.is_some() {
            backoff = options.reconnect_initial;
            offers = Offers::default();
        }

        let mut identity = None;
        let established = establish_session(
            &lang,
            &options,
            &mut cache.daemon,
            cache.active_host.as_deref(),
            cache.manager_id.as_deref(),
            entered,
            &mut identity,
            &events,
            &waker,
        )
        .await;
        let session = match established {
            Ok(session) => session,
            Err(failure) => {
                let reason = failure.disconnected_reason(lang.get());
                // What the host refused is not worth sending again: it slows down after a few
                // wrong passwords, also for the right one.
                let answered = failure.refusal.is_some()
                    && identity.is_some_and(|identity: ManagerIdentity| {
                        let mut identity = identity.0.lock().expect("manager identity");
                        identity.entered.take().is_some()
                    });
                if let Some(refusal) = offers.next(failure.refusal.clone(), answered) {
                    let _ = emit(&events, &waker, BridgeEvent::Refused(refusal));
                }
                if let Some(pending) = cache.pending_select.take() {
                    // The requested host is unreachable: return to the host the UI restores.
                    cache.active_host = pending.previous_host;
                    let active_host = cache.active_host.clone();
                    let _ = emit(
                        &events,
                        &waker,
                        BridgeEvent::SelectHostFinished {
                            request_id: pending.request_id,
                            result: Err(reason.clone()),
                            active_host,
                        },
                    );
                    let _ = emit(
                        &events,
                        &waker,
                        BridgeEvent::Error {
                            title: tr(lang.get(), "ホストに接続できません").to_owned(),
                            message: reason,
                        },
                    );
                    continue;
                }
                if cache.active_host.take().is_some() {
                    // The selected host is unreachable: return to the manager and report it.
                    let _ = emit(
                        &events,
                        &waker,
                        BridgeEvent::Error {
                            title: tr(lang.get(), "ホストに接続できません").to_owned(),
                            message: reason,
                        },
                    );
                    continue;
                }
                let disconnected = emit(
                    &events,
                    &waker,
                    BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected {
                        reason: failure.disconnected_reason(lang.get()),
                    }),
                );
                if !disconnected {
                    break;
                }
                if wait_backoff(
                    &lang,
                    &mut cache,
                    backoff,
                    &commands,
                    &mut viewed,
                    &events,
                    &waker,
                )
                .await
                {
                    break;
                }
                backoff = (backoff * 2).min(options.reconnect_max);
                continue;
            }
        };

        backoff = options.reconnect_initial;
        offers = Offers::default();
        cache.active_host = session.host.clone();
        if let Some(pending) = cache.pending_select.take() {
            let active_host = cache.active_host.clone();
            let _ = emit(
                &events,
                &waker,
                BridgeEvent::SelectHostFinished {
                    request_id: pending.request_id,
                    result: Ok(()),
                    active_host,
                },
            );
        }
        if session.host.is_none() {
            cache.manager_id = Some(session.composer_connector.manager_id.clone());
        }
        let info = session.events_client.server_info();
        // Updates can outlive a socket. Never deliver their results to another host.
        if cache.host_id != info.server_id.as_str() {
            cache.host_tasks.shutdown().await;
            cache.host_id = info.server_id.as_str().to_owned();
        }
        let role = match &session.host {
            Some(host) => crate::state::ServerInfoRole::Routed(host.clone()),
            None => crate::state::ServerInfoRole::Manager,
        };
        let _ = emit(
            &events,
            &waker,
            BridgeEvent::ServerInfo(server_info_view(&session.events_client), role),
        );
        emit(
            &events,
            &waker,
            BridgeEvent::ForgeSupported(session.events_client.supports_forge_search()),
        );
        emit(
            &events,
            &waker,
            BridgeEvent::QueueSupported(session.events_client.supports_agent_message_queue()),
        );
        let endpoint = session.endpoint.clone();
        if !emit(
            &events,
            &waker,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }),
        ) {
            break;
        }

        let exit = run_connected(
            *session,
            &commands,
            &events,
            &waker,
            &mut viewed,
            &mut cache,
            &prepared_sends,
        )
        .await;
        emit(&events, &waker, BridgeEvent::ForgeSupported(false));
        emit(&events, &waker, BridgeEvent::QueueSupported(false));
        match exit {
            LoopExit::Shutdown => break,
            LoopExit::Owned(request) => {
                if matches!(request, OwnedDaemonRequest::Restart) {
                    emit(
                        &events,
                        &waker,
                        BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected {
                            reason: tr(lang.get(), "再起動中...").into(),
                        }),
                    );
                }
                cache.daemon.handle(request).await;
                continue;
            }
            LoopExit::SwitchHost => {
                // The old host's in-flight composer work is gone: fail it so its drafts return.
                if !emit(
                    &events,
                    &waker,
                    BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected {
                        reason: tr(lang.get(), "ホストを切り替えています").into(),
                    }),
                ) {
                    break;
                }
                backoff = options.reconnect_initial;
                continue;
            }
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

        if wait_backoff(
            &lang,
            &mut cache,
            backoff,
            &commands,
            &mut viewed,
            &events,
            &waker,
        )
        .await
        {
            break;
        }
        backoff = (backoff * 2).min(options.reconnect_max);
    }

    if let Some(handle) = cache.daemon.owned.take() {
        if crate::updates::flow::is_replaced() {
            handle.keep_terminals();
        }
        let _ = time::timeout(options.daemon_shutdown_timeout, handle.shutdown()).await;
    }
}

struct ConnectedSession {
    endpoint: String,
    connect_listen: ConnectListen,
    local_daemon: bool,
    /// The connected host whose session this is (`None` is the manager).
    host: Option<String>,
    home: PathBuf,
    usage_reports: bool,
    events_client: DaemonClient,
    control_client: DaemonClient,
    timeline_client: DaemonClient,
    /// The composer's long requests (uploads, sends, agent creation, control changes) run on
    /// connections of their own, so an interrupt or a permission answer on the control
    /// connection never waits behind them (upstream's app sends them concurrently on one
    /// socket); this is the first, and [`composer_loop`] opens more as its lanes need them.
    composer_client: DaemonClient,
    composer_connector: ComposerConnector,
    directory: DirectoryState,
}

pub(crate) fn emit(events: &Sender<BridgeEvent>, waker: &BridgeWaker, event: BridgeEvent) -> bool {
    if events.send(event).is_err() {
        return false;
    }
    waker();
    true
}

/// The outcome events a composer command dropped while disconnected owes the UI, so nothing
/// waits forever for an answer (an upload's spinner, a pending creation or config change, a
/// sent message's draft, a catalogue request).
fn dropped_composer_command_events(lang: Lang, command: BridgeCommand) -> Vec<BridgeEvent> {
    let disconnected = tr(lang, "デスクトップアプリがデーモンに接続されていません");
    match command {
        BridgeCommand::SendMessage(message) => failed_composer_command_events(
            lang,
            ComposerCommand::SendMessage(message),
            disconnected,
        ),
        BridgeCommand::ClearAgentAttention(agent_id) => vec![BridgeEvent::AttentionCleared {
            agent_id,
            result: Err(disconnected.into()),
        }],
        BridgeCommand::Rewind { agent_id, .. } => vec![BridgeEvent::RewindFinished {
            agent_id,
            result: Err(tr(lang, "ホストが接続されていません").to_owned()),
        }],
        BridgeCommand::ForkContext { request_id, .. } => vec![BridgeEvent::ForkContextFinished {
            request_id,
            result: Err(tr(lang, "ホストが接続されていません").to_owned()),
        }],
        BridgeCommand::CreateAgent(request) | BridgeCommand::CreateForkAgent(request, _) => {
            vec![BridgeEvent::AgentCreateFailed {
                workspace_id: request.workspace_id,
                draft_id: request.draft_id,
                message: disconnected.to_owned(),
                agent_id_spent: false,
            }]
        }
        BridgeCommand::SetAgentConfig { agent_id, seq, .. } => {
            vec![BridgeEvent::AgentConfigFinished {
                agent_id,
                seq,
                error: Some(disconnected.to_owned()),
                notice: None,
            }]
        }
        BridgeCommand::DirectorySuggestions(request) => failed_composer_command_events(
            lang,
            ComposerCommand::DirectorySuggestions(request),
            disconnected,
        ),
        BridgeCommand::SearchAttachments(r) => failed_composer_command_events(
            lang,
            ComposerCommand::SearchAttachments(r),
            disconnected,
        ),
        BridgeCommand::ListCommands(request) => failed_composer_command_events(
            lang,
            ComposerCommand::ListCommands(request),
            disconnected,
        ),
        BridgeCommand::FetchMessageImage { server_id, path } => {
            vec![BridgeEvent::MessageImageFailed { server_id, path }]
        }
        BridgeCommand::UploadFile { attachment_id, .. } => vec![BridgeEvent::FileUploadFinished {
            attachment_id,
            result: Err(disconnected.to_owned()),
        }],
        BridgeCommand::FetchProviders { generation, .. } => vec![BridgeEvent::ProvidersFailed {
            generation,
            message: disconnected.to_owned(),
        }],
        BridgeCommand::FetchDraftControls(query) => vec![BridgeEvent::DraftControlsFailed {
            provider: query.provider,
            workspace_id: query.workspace_id,
            draft_id: query.draft_id,
            model: query.model,
            options: query.options,
        }],
        BridgeCommand::FetchRemoteProviders { generation, .. } => {
            vec![BridgeEvent::ProvidersFailed {
                generation,
                message: disconnected.to_owned(),
            }]
        }
        BridgeCommand::FetchRemoteAgentControls {
            server_id,
            agent_id,
            query,
            ..
        } => vec![BridgeEvent::RemoteAgentControlsFailed {
            server_id,
            agent_id,
            provider: query.provider,
            model: query.model,
        }],
        BridgeCommand::UploadRemoteFile { attachment_id, .. } => {
            vec![BridgeEvent::FileUploadFinished {
                attachment_id,
                result: Err(disconnected.to_owned()),
            }]
        }
        BridgeCommand::ListRemoteCommands { request, .. } => vec![BridgeEvent::ListCommands {
            request_id: request.request_id,
            commands: None,
        }],
        BridgeCommand::RemoteDirectorySuggestions { request, .. } => {
            vec![BridgeEvent::DirectorySuggestions {
                request_id: request.request_id,
                entries: Vec::new(),
            }]
        }
        BridgeCommand::RemoteExplorerList {
            workspace,
            path,
            generation,
            ..
        } => vec![BridgeEvent::Explorer {
            workspace,
            path,
            generation,
            result: Err(disconnected.into()),
        }],
        BridgeCommand::SetRemoteAgentConfig {
            server_id,
            agent_id,
            seq,
            ..
        } => vec![BridgeEvent::RemoteAgentConfigFinished {
            server_id,
            agent_id,
            seq,
            error: Some(disconnected.to_owned()),
            notice: None,
        }],
        _ => Vec::new(),
    }
}

fn host_selection_target(server_id: &str, manager_id: Option<&str>) -> Option<String> {
    let server_id = server_id.trim();
    if server_id.is_empty() || manager_id == Some(server_id) {
        None
    } else {
        Some(server_id.to_owned())
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_disconnected_commands(
    lang: Lang,
    commands: &Receiver<BridgeCommand>,
    viewed: &mut ViewedAgents,
    browser_host: &mut browser_host::BrowserHost,
    active_host: &mut Option<String>,
    pending_select: &mut Option<PendingSelect>,
    entered: &mut Option<Entered>,
    manager_id: Option<&str>,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    loop {
        match commands.try_recv() {
            Ok(BridgeCommand::SetBrowserHost(enabled)) => browser_host.enabled = enabled,
            Ok(BridgeCommand::SignIn(with)) => *entered = Some(with),
            Ok(BridgeCommand::SelectHost {
                server_id,
                request_id,
            }) => {
                let target = host_selection_target(&server_id, manager_id);
                let previous_host = pending_select
                    .as_ref()
                    .map(|pending| pending.previous_host.clone())
                    .unwrap_or_else(|| active_host.clone());
                if *active_host != target {
                    // The next host has its own agents; never subscribe to the old one's.
                    *viewed = ViewedAgents::default();
                    *active_host = target.clone();
                }
                *pending_select = Some(PendingSelect {
                    request_id,
                    previous_host,
                });
            }
            Ok(
                BridgeCommand::BrowserAutomationResponse(_)
                | BridgeCommand::WatchFiles(_)
                | BridgeCommand::File(_)
                | BridgeCommand::SaveTimeline { .. }
                | BridgeCommand::ExplorerChangesUnsubscribe { .. },
            ) => {}
            Ok(BridgeCommand::Schedule(server_id, request)) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::Schedule(
                        server_id,
                        request,
                        Err(tr(lang, "デーモンとの接続が切れました").into()),
                    ),
                );
            }
            Ok(
                command @ (BridgeCommand::ExplorerList { .. }
                | BridgeCommand::ExplorerChanges { .. }
                | BridgeCommand::ExplorerSearch { .. }
                | BridgeCommand::ExplorerCreate { .. }
                | BridgeCommand::ExplorerRename { .. }
                | BridgeCommand::ExplorerDownload { .. }
                | BridgeCommand::ExplorerDuplicate { .. }
                | BridgeCommand::ExplorerDiscard { .. }
| BridgeCommand::ExplorerPullRequest { .. }
            | BridgeCommand::ExplorerDelete { .. }),
            ) => {
                let _ = emit(
                    events,
                    waker,
                    explorer_event(
                        command,
                        Err(tr(lang, "デーモンとの接続が切れました").into()),
                    ),
                );
            }
            Ok(
                command @ (BridgeCommand::SelectAgent { .. }
                | BridgeCommand::DeselectAgent
                | BridgeCommand::ViewAgents(_)),
            ) => {
                *viewed = ViewedAgents::from_command(command);
            }
            Ok(BridgeCommand::RetryTimeline { agent_id }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::AgentTimelineFailed {
                        agent_id,
                        older_request: None,
                    },
                );
            }
            Ok(BridgeCommand::FetchOlderTimeline {
                agent_id,
                request_id,
                ..
            }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::AgentTimelineFailed {
                        agent_id,
                        older_request: Some(request_id),
                    },
                );
            }
            Ok(BridgeCommand::SearchTimeline {
                agent_id,
                request_id,
                ..
            }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::TimelineSearchFinished {
                        agent_id,
                        request_id,
                        result: Err(tr(lang, "ホストとの接続が切断されました").into()),
                    },
                );
            }
            Ok(BridgeCommand::ListTimelinePrompts {
                agent_id,
                request_id,
            }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::TimelinePromptsFinished {
                        agent_id,
                        request_id,
                        result: None,
                    },
                );
            }
            Ok(BridgeCommand::FetchTimelineWindow {
                agent_id,
                request_id,
                ..
            }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::TimelineWindowFinished {
                        agent_id,
                        request_id,
                        result: Err(tr(lang, "ホストとの接続が切断されました").into()),
                    },
                );
            }
            Ok(
                command @ (BridgeCommand::SendMessage(_)
                | BridgeCommand::CreateAgent(_)
                | BridgeCommand::CreateForkAgent(..)
                | BridgeCommand::ClearAgentAttention(_)
                | BridgeCommand::Rewind { .. }
                | BridgeCommand::ForkContext { .. }
                | BridgeCommand::SetAgentConfig { .. }
                | BridgeCommand::DirectorySuggestions(_)
                | BridgeCommand::SearchAttachments(_)
                | BridgeCommand::ListCommands(_)
                | BridgeCommand::FetchMessageImage { .. }
                | BridgeCommand::UploadFile { .. }
                | BridgeCommand::FetchProviders { .. }
                | BridgeCommand::FetchDraftControls(_)
                | BridgeCommand::FetchRemoteProviders { .. }
                | BridgeCommand::FetchRemoteAgentControls { .. }
                | BridgeCommand::UploadRemoteFile { .. }
                | BridgeCommand::ListRemoteCommands { .. }
                | BridgeCommand::RemoteDirectorySuggestions { .. }
                | BridgeCommand::RemoteExplorerList { .. }
                | BridgeCommand::SetRemoteAgentConfig { .. }),
            ) => {
                for event in dropped_composer_command_events(lang, command) {
                    let _ = emit(events, waker, event);
                }
            }
            Ok(BridgeCommand::Terminal(command)) => {
                if let Some(event) = terminals::disconnected_event(lang, command) {
                    let _ = emit(events, waker, BridgeEvent::Terminal(event));
                }
            }
            Ok(BridgeCommand::Track(command)) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::Track(TrackEvent::Finished {
                        command,
                        error: Some(tr(lang, "ホストとの接続が切断されました").into()),
                    }),
                );
            }
            Ok(BridgeCommand::ArchiveAgents(ids)) => {
                for agent_id in ids {
                    let _ = emit(
                        events,
                        waker,
                        BridgeEvent::AgentArchiveFinished {
                            agent_id,
                            error: Some(tr(lang, "ホストが接続されていません").into()),
                        },
                    );
                }
            }
            Ok(BridgeCommand::RenameAgent { .. }) => {
                let _ = emit(
                    events,
                    waker,
                    tab_error(tr(lang, "ホストが接続されていません").into()),
                );
            }
            Ok(BridgeCommand::FetchRemoteAgent {
                server_id,
                agent_id,
                request_id,
                ..
            }) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::RemoteAgent {
                        server_id,
                        agent_id,
                        request_id,
                        result: Err(tr(lang, "デーモンに接続されていません").into()),
                    },
                );
            }
            Ok(BridgeCommand::SendRemoteMessage {
                server_id,
                agent_id,
                request_id,
                ..
            }) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::RemoteMessageSent {
                        server_id,
                        agent_id,
                        request_id,
                        result: Err(tr(lang, "デーモンに接続されていません").into()),
                    },
                );
            }
            Ok(BridgeCommand::InterruptRemoteAgent {
                server_id,
                agent_id,
            }) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::RemoteInterruptFinished {
                        server_id,
                        agent_id,
                        result: Err(tr(lang, "デーモンに接続されていません").into()),
                    },
                );
            }
            Ok(BridgeCommand::ClearRemoteAgentAttention {
                server_id,
                agent_id,
            }) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::RemoteAttentionCleared {
                        server_id,
                        agent_id,
                        result: Err(tr(lang, "デーモンに接続されていません").into()),
                    },
                );
            }
            Ok(BridgeCommand::RespondRemotePermission {
                server_id,
                agent_id,
                permission_id,
                ..
            }) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::RemotePermissionResponded {
                        server_id,
                        agent_id,
                        permission_id,
                        result: Err(tr(lang, "デーモンに接続されていません").into()),
                    },
                );
            }
            Ok(BridgeCommand::RewindRemoteAgent {
                server_id,
                agent_id,
                request_id,
                ..
            }) => {
                let _ = emit(
                    events,
                    waker,
                    BridgeEvent::RemoteRewindFinished {
                        server_id,
                        agent_id,
                        request_id,
                        result: Err(tr(lang, "デーモンに接続されていません").into()),
                    },
                );
            }
            Ok(
                command @ (BridgeCommand::RestartDaemon { .. }
                | BridgeCommand::ConfirmRestart { .. }
                | BridgeCommand::UpdateDaemon { .. }
                | BridgeCommand::HostProjectRename { .. }
                | BridgeCommand::HostProjectInspect { .. }
                | BridgeCommand::HostProjectRemove { .. }
                | BridgeCommand::HostProjectConfigRead { .. }
                | BridgeCommand::HostProjectConfigWrite { .. }
                | BridgeCommand::HostPluginInstallSource { .. }
                | BridgeCommand::HostPluginRemove { .. }
                | BridgeCommand::HostPluginUpdatePreview { .. }
                | BridgeCommand::HostPluginUpdateApply { .. }
                | BridgeCommand::SetHostDaemonConfig { .. }
                | BridgeCommand::FetchHostRemoteData { .. }
                | BridgeCommand::FetchHostWorkspaceDirectory { .. }
                | BridgeCommand::FetchRemoteSettings { .. }
                | BridgeCommand::SetHostDaemonPassword { .. }
                | BridgeCommand::ChangeHostAccess { .. }
                | BridgeCommand::InviteToHost { .. }
                | BridgeCommand::FetchHostDevices { .. }
                | BridgeCommand::SaveHostProfile { .. }
                | BridgeCommand::SetHostTailscale { .. }
                | BridgeCommand::McpServer { .. }
                | BridgeCommand::SetRemotePluginsEnabled { .. }
                | BridgeCommand::FetchHostProviders { .. }
                | BridgeCommand::FetchHostProviderControls { .. }
                | BridgeCommand::RefreshHostProvider { .. }
                | BridgeCommand::AddConnectedHost { .. }
                | BridgeCommand::UpdateConnectedHost { .. }
                | BridgeCommand::RemoveConnectedHost { .. }
                | BridgeCommand::PatchHostProviders { .. }),
            ) => {
                let message = tr(lang, "デーモンに接続されていません").to_owned();
                let event = match command {
                    BridgeCommand::RestartDaemon { server_id, .. } => BridgeEvent::DaemonRestart {
                        server_id,
                        result: Err(message),
                    },
                    BridgeCommand::ConfirmRestart { server_id } => BridgeEvent::RestartConfirmed {
                        server_id,
                        result: Err(message),
                    },
                    BridgeCommand::UpdateDaemon { server_id } => BridgeEvent::DaemonUpdate {
                        server_id,
                        result: Err(message),
                    },
                    BridgeCommand::SetHostDaemonConfig { server_id, .. } => {
                        BridgeEvent::HostDaemonConfig {
                            server_id,
                            result: Err(message),
                        }
                    }
                    BridgeCommand::FetchHostDevices { server_id } => {
                        host_devices::failed(events, waker, server_id, message)
                    }
                    BridgeCommand::ChangeHostAccess { server_id, .. } => BridgeEvent::HostDevices {
                        server_id,
                        part: crate::state::DevicePart::AccessChanged(Err(message)),
                    },
                    BridgeCommand::SaveHostProfile { server_id, .. } => {
                        host_devices::profile_failed(server_id, message)
                    }
                    BridgeCommand::InviteToHost { server_id, request } => {
                        BridgeEvent::HostDevices {
                            server_id,
                            part: crate::state::DevicePart::Invited {
                                request_id: request.request_id,
                                result: Err(message),
                            },
                        }
                    }
                    BridgeCommand::SetHostDaemonPassword { server_id, .. } => {
                        BridgeEvent::HostDaemonPassword {
                            server_id,
                            result: Err(message),
                        }
                    }
                    BridgeCommand::SetHostTailscale {
                        server_id, enabled, ..
                    } => BridgeEvent::HostDevices {
                        server_id,
                        part: crate::state::DevicePart::Changed(enabled, Err(message)),
                    },
                    BridgeCommand::McpServer {
                        server_id,
                        request_id,
                        ..
                    } => mcp_server::answer(server_id, request_id, Err(message)),
                    BridgeCommand::HostProjectInspect {
                        server_id,
                        project_id,
                    } => BridgeEvent::HostProjectInspected {
                        server_id,
                        project_id,
                        result: Err(message),
                    },
                    BridgeCommand::HostProjectRename {
                        server_id,
                        project_id,
                        ..
                    }
                    | BridgeCommand::HostProjectRemove {
                        server_id,
                        project_id,
                        ..
                    } => BridgeEvent::HostProjectChanged {
                        server_id,
                        project_id,
                        removed: false,
                        result: Err(message.into()),
                    },
                    BridgeCommand::HostProjectConfigRead {
                        server_id,
                        repo_root,
                    }
                    | BridgeCommand::HostProjectConfigWrite {
                        server_id,
                        repo_root,
                        ..
                    } => BridgeEvent::HostProjectConfig {
                        server_id,
                        repo_root,
                        result: Err(message),
                    },
                    BridgeCommand::HostPluginInstallSource { server_id, .. }
                    | BridgeCommand::HostPluginRemove { server_id, .. } => {
                        BridgeEvent::HostPluginOperation {
                            server_id,
                            result: Err(message),
                        }
                    }
                    BridgeCommand::HostPluginUpdatePreview { server_id } => {
                        BridgeEvent::HostPluginUpdatePreview {
                            server_id,
                            result: Err(message),
                        }
                    }
                    BridgeCommand::HostPluginUpdateApply { server_id, .. } => {
                        BridgeEvent::HostPluginUpdateApplied {
                            server_id,
                            result: Err(message),
                        }
                    }
                    BridgeCommand::FetchHostRemoteData { server_id } => {
                        BridgeEvent::HostRemoteData {
                            server_id,
                            data: Box::new(crate::state::host_remote_data::HostRemoteData::failed(
                                message,
                            )),
                        }
                    }
                    BridgeCommand::FetchHostWorkspaceDirectory { server_id } => {
                        BridgeEvent::HostWorkspaceDirectory {
                            server_id,
                            result: Err(message),
                        }
                    }
                    BridgeCommand::FetchRemoteSettings { server_id }
                    | BridgeCommand::SetRemotePluginsEnabled { server_id, .. } => {
                        BridgeEvent::RemoteSettings {
                            server_id,
                            info: None,
                            config: Err(message),
                        }
                    }
                    BridgeCommand::AddConnectedHost { server_id, .. }
                    | BridgeCommand::UpdateConnectedHost { server_id, .. }
                    | BridgeCommand::RemoveConnectedHost { server_id, .. } => {
                        BridgeEvent::ConnectedHostChange {
                            server_id,
                            result: Err(message),
                        }
                    }
                    BridgeCommand::FetchHostProviderControls {
                        server_id,
                        request_id,
                        ..
                    } => BridgeEvent::HostProviderControls {
                        server_id,
                        request_id,
                        result: Err(message),
                    },
                    BridgeCommand::FetchHostProviders {
                        server_id,
                        generation,
                    } => BridgeEvent::HostProviders {
                        generation,
                        server_id,
                        entries: Err(message.clone()),
                        config: Err(message),
                    },
                    BridgeCommand::RefreshHostProvider { server_id, .. }
                    | BridgeCommand::PatchHostProviders { server_id, .. } => {
                        BridgeEvent::HostProviderChange {
                            server_id,
                            result: Err(message),
                            removed: false,
                        }
                    }
                    _ => unreachable!(),
                };
                emit(events, waker, event);
            }
            Ok(BridgeCommand::FetchMarkdownImage(request)) => {
                request.reply.send(None);
                waker();
            }
            Ok(BridgeCommand::AddProject { reply, .. }) => {
                reply.send(Err(tr(lang, "ホストが接続されていません").into()));
                waker();
            }
            Ok(BridgeCommand::FetchArchivedTimeline { reply, .. }) => {
                reply.send(Err(tr(lang, "ホストが接続されていません").into()));
                waker();
            }
            Ok(BridgeCommand::ListArchivedWorkspaces { reply, .. }) => {
                reply.send(Err(tr(lang, "ホストが接続されていません").into()));
                waker();
            }
            Ok(BridgeCommand::RecoverWorkspace { reply, .. }) => {
                reply.send(Err(tr(lang, "ホストが接続されていません").into()));
                waker();
            }
            Ok(BridgeCommand::Branch(query)) => {
                query.reject(tr(lang, "ホストが接続されていません"));
                waker();
            }
            // ConnectionChanged already cancelled any in-flight probe in the UI.
            Ok(BridgeCommand::CollectDiagnostics { .. }) => {}
            Ok(BridgeCommand::SearchFiles { reply, .. }) => {
                reply.send(Err(tr(lang, "ホストが接続されていません").into()));
                waker();
            }
            Ok(BridgeCommand::ListImportSessions { generation, .. }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::ImportSessionsListed {
                        generation,
                        result: Err(tr(lang, "ホストが接続されていません").into()),
                    },
                );
            }
            Ok(BridgeCommand::ImportSession { generation, .. }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::SessionImported {
                        generation,
                        result: Err(tr(lang, "ホストが接続されていません").into()),
                    },
                );
            }
            Ok(BridgeCommand::WorkspaceAction(action)) => {
                let _ = emit(
                    events,
                    waker,
                    action.reject(tr(lang, "ホストが接続されていません").to_owned(), lang),
                );
            }
            Ok(
                BridgeCommand::HostProjectIcon { .. }
                | BridgeCommand::ProjectAction { .. }
                | BridgeCommand::Setup(_)
                | BridgeCommand::WatchSetup(_)
                | BridgeCommand::WatchProjectHeaders(_)
                | BridgeCommand::RemoveProject { .. },
            ) => {}
            Ok(
                BridgeCommand::InstallPlugin { .. }
                | BridgeCommand::RemovePlugin { .. }
                | BridgeCommand::SetPluginsEnabled { .. },
            ) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::PluginGallery(PluginGalleryUpdate::Failed(
                        tr(lang, "デスクトップアプリがデーモンに接続されていません").into(),
                    )),
                );
            }
            Ok(BridgeCommand::FetchPluginRegistryDetail { id }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::PluginRegistryDetail {
                        id,
                        result: Err(
                            tr(lang, "デスクトップアプリがデーモンに接続されていません").into()
                        ),
                    },
                );
            }
            Ok(BridgeCommand::PreviewPluginUpdates) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::PluginUpdatePreview {
                        result: Err(
                            tr(lang, "デスクトップアプリがデーモンに接続されていません").into()
                        ),
                    },
                );
            }
            Ok(BridgeCommand::ApplyPluginUpdates { .. }) => {
                emit(
                    events,
                    waker,
                    BridgeEvent::PluginUpdateApplied {
                        result: Err(
                            tr(lang, "デスクトップアプリがデーモンに接続されていません").into()
                        ),
                    },
                );
            }
            Ok(BridgeCommand::Heartbeat(_))
            | Ok(BridgeCommand::RemoteHeartbeat { .. })
            | Ok(BridgeCommand::WatchRemoteAgent { .. })
            | Ok(BridgeCommand::UnwatchRemoteAgent { .. })
            | Ok(BridgeCommand::RefreshPlugins | BridgeCommand::SetPluginApprovals { .. })
            | Ok(BridgeCommand::RunHostPlugins(_))
            | Ok(BridgeCommand::SyncQueue { .. })
            | Ok(BridgeCommand::WithdrawQueued { .. })
            | Ok(BridgeCommand::PromoteQueued { .. })
            | Ok(BridgeCommand::SendPrompt { .. })
            | Ok(BridgeCommand::InterruptAgent { .. })
            | Ok(BridgeCommand::RespondPermission { .. })
            | Ok(BridgeCommand::EnablePlugin { .. })
            | Ok(BridgeCommand::DisablePlugin { .. })
            | Ok(BridgeCommand::ReloadPlugin { .. })
            | Ok(BridgeCommand::SetPluginRequired { .. })
            | Ok(BridgeCommand::FetchPluginLogs { .. })
            | Ok(BridgeCommand::PluginCompact(_))
            | Ok(BridgeCommand::PluginNavigation { .. })
            | Ok(BridgeCommand::PluginTimelineRows(_))
            | Ok(BridgeCommand::TransformTimeline(_))
            | Ok(BridgeCommand::PluginWorkspaceInput { .. })
            | Ok(BridgeCommand::DispatchPluginUiEvent { .. })
            | Ok(BridgeCommand::SelectPluginCommand { .. })
            | Ok(BridgeCommand::RunPluginSlashCommand { .. })
            | Ok(BridgeCommand::OpenPluginNotification { .. })
            | Ok(BridgeCommand::RunPluginAction { .. })
            | Ok(BridgeCommand::PressPluginComposerPill { .. })
            | Ok(BridgeCommand::PluginHtmlFrame { .. })
            | Ok(BridgeCommand::PluginComposer(_))
            | Ok(BridgeCommand::ClosePluginSidebarPopover(_))
            | Ok(BridgeCommand::PluginPanelTabClosed { .. })
            | Ok(BridgeCommand::PluginFilePanels(_))
            | Ok(BridgeCommand::SetWorkspacePinned { .. })
            | Ok(BridgeCommand::CreateWorkspace { .. })
            | Ok(BridgeCommand::FetchPeer { .. })
            | Ok(BridgeCommand::FetchAccountAvatar { .. })
            | Ok(BridgeCommand::LeaveHostDevices)
            // Every connection starts with none.
            | Ok(BridgeCommand::WatchMcpServers(_) | BridgeCommand::Authentication(_))
            | Ok(BridgeCommand::FetchHistory)
            | Ok(BridgeCommand::FetchHistoryPage(_))
            | Ok(BridgeCommand::RefreshHistoryAgent { .. })
            | Ok(BridgeCommand::RefreshUsage { .. })
            // The UI drops its agent usage reads when the connection does.
            | Ok(BridgeCommand::RefreshAgentUsage { .. })
            | Ok(BridgeCommand::GitAction { .. }) => {}
            Ok(BridgeCommand::Shutdown) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return true;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
        }
    }
}

async fn wait_backoff(
    lang: &LangHandle,
    cache: &mut ReconnectState,
    duration: Duration,
    commands: &Receiver<BridgeCommand>,
    viewed: &mut ViewedAgents,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    let deadline = time::sleep(duration);
    tokio::pin!(deadline);
    let mut command_tick = time::interval(UI_COMMAND_POLL);
    loop {
        tokio::select! {
            request = cache.daemon.owned_request() => {
                cache.daemon.handle(request).await;
                return false;
            }
            _ = &mut deadline => return false,
            _ = command_tick.tick() => {
                let host = cache.active_host.clone();
                if drain_disconnected_commands(
                    lang.get(),
                    commands,
                    viewed,
                    &mut cache.browser_host,
                    &mut cache.active_host,
                    &mut cache.pending_select,
                    &mut cache.entered,
                    cache.manager_id.as_deref(),
                    events,
                    waker,
                ) {
                    return true;
                }
                if cache.active_host != host || cache.entered.is_some() {
                    return false;
                }
            }
        }
    }
}

async fn published_listen(lang: &LangHandle, home: PathBuf) -> Result<Option<String>, String> {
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
        Err(error) => Err(trf(
            lang.get(),
            "デーモンの稼働確認に失敗しました: {0}",
            &[&error.to_string()],
        )),
    }
}

async fn wait_for_published_listen(
    lang: &LangHandle,
    home: PathBuf,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let deadline = time::Instant::now() + timeout;
    loop {
        if let Some(listen) = published_listen(lang, home.clone()).await? {
            return Ok(Some(listen));
        }
        let remaining = deadline.saturating_duration_since(time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        time::sleep(remaining.min(Duration::from_millis(50))).await;
    }
}

fn configured_listen(lang: Lang, home: &std::path::Path) -> Result<String, String> {
    let config = read_persisted_config(home, true).map_err(|error| {
        trf(
            lang,
            "{0} の config.json を読み込めませんでした: {1}",
            &[&home.display().to_string(), &error.to_string()],
        )
    })?;
    Ok(paseo_core::config::resolve_managed_listen_address(&config))
}

/// Returns the actual listen address and whether it belongs to a daemon on this Mac.
async fn resolve_endpoint(
    lang: &LangHandle,
    options: &BridgeOptions,
    daemon: &mut DaemonLifecycle,
) -> Result<(String, bool), ConnectFailure> {
    if let Some(handle) = daemon.owned.as_ref() {
        // Launched by this desktop process, so it always runs on this Mac.
        return Ok((handle.listen_address(), true));
    }

    let home = options.home.clone();
    match published_listen(lang, home.clone()).await {
        // Published under this Mac's PASEO_HOME pid lock, so it is this Mac's daemon.
        Ok(Some(listen)) => {
            daemon.stopped = None;
            return Ok((listen, true));
        }
        Ok(None) => {}
        Err(message) => return Err(ConnectFailure::unreachable(message)),
    }

    if let Some(reason) = &daemon.stopped {
        return Err(ConnectFailure {
            kind: ConnectFailureKind::Stopped,
            message: reason.clone(),
            refusal: None,
        });
    }

    if !options.auto_start_daemon
        || daemon
            .suppress_start_until
            .is_some_and(|until| until > time::Instant::now())
    {
        return Err(ConnectFailure::unreachable(
            daemon_not_running(&options.home).to_string(),
        ));
    }

    let listen = match &daemon.restart_listen {
        Some(listen) => listen.clone(),
        None => configured_listen(lang.get(), &options.home).map_err(ConnectFailure::startup)?,
    };
    match options
        .daemon_launcher
        .start(DaemonStartRequest {
            paseo_home: options.home.clone(),
            listen: listen.clone(),
        })
        .await
    {
        Ok(handle) => {
            let endpoint = handle.listen_address();
            daemon.owned = Some(handle);
            daemon.restart_listen = None;
            // Started by this desktop process, so it runs on this Mac.
            Ok((endpoint, true))
        }
        Err(DaemonStartError::AlreadyRunning) => {
            match wait_for_published_listen(lang, home, options.connect_timeout).await {
                // Published under this Mac's PASEO_HOME pid lock, so it is this Mac's daemon.
                Ok(Some(listen)) => Ok((listen, true)),
                Ok(None) => Err(ConnectFailure::unreachable(tr(
                    lang.get(),
                    "別のプロセスがデーモンを起動中です。まだ接続できません",
                ))),
                Err(message) => Err(ConnectFailure::unreachable(message)),
            }
        }
        Err(DaemonStartError::Failed(message)) => Err(ConnectFailure::startup(message)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn establish_session(
    lang: &LangHandle,
    options: &BridgeOptions,
    daemon: &mut DaemonLifecycle,
    active_host: Option<&str>,
    manager_id: Option<&str>,
    entered: Option<Entered>,
    signs_in_as: &mut Option<ManagerIdentity>,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> Result<Box<ConnectedSession>, ConnectFailure> {
    let (endpoint, local_daemon) = resolve_endpoint(lang, options, daemon).await?;
    // Keep query credentials out of connection events and server identity.
    let display_endpoint = paseo_client::describe_target(&endpoint);
    let _ = emit(
        events,
        waker,
        BridgeEvent::ConnectionChanged(ConnectionStatus::Connecting {
            endpoint: display_endpoint.clone(),
        }),
    );

    let manager_identity =
        ManagerIdentity::for_window(&DESKTOP_MANAGERS, &options.home, &endpoint, || {
            let mut identity = desktop_identity();
            if identity.password.is_none() {
                identity.password = passwords::saved(&options.home, &endpoint);
            }
            identity
        });
    if entered.is_some() {
        manager_identity.0.lock().expect("manager identity").entered = entered;
    }
    *signs_in_as = Some(manager_identity.clone());
    let identity = manager_identity.snapshot();
    let mut resolved_manager_id = manager_id.map(str::to_owned);
    let mut host = None;
    if let Some(requested) = active_host.map(str::trim).filter(|host| !host.is_empty()) {
        if resolved_manager_id.is_none() {
            let probe =
                DaemonClient::connect(&endpoint, &options.home, options.connect_timeout, &identity)
                    .await
                    .map_err(ConnectFailure::client)?;
            resolved_manager_id = Some(probe.server_info().server_id.as_str().to_owned());
            drop(probe);
        }
        if resolved_manager_id.as_deref() != Some(requested) {
            host = Some(requested.to_owned());
        }
    }
    let (events_connection, control_connection, timeline_connection, composer_connection) =
        match &host {
            Some(host) => tokio::join!(
                DaemonClient::connect_routed(
                    &endpoint,
                    &options.home,
                    options.connect_timeout,
                    &identity,
                    host,
                ),
                DaemonClient::connect_routed(
                    &endpoint,
                    &options.home,
                    options.connect_timeout,
                    &identity,
                    host,
                ),
                DaemonClient::connect_routed(
                    &endpoint,
                    &options.home,
                    options.connect_timeout,
                    &identity,
                    host,
                ),
                DaemonClient::connect_routed(
                    &endpoint,
                    &options.home,
                    options.connect_timeout,
                    &identity,
                    host,
                ),
            ),
            None => tokio::join!(
                DaemonClient::connect(&endpoint, &options.home, options.connect_timeout, &identity),
                DaemonClient::connect(&endpoint, &options.home, options.connect_timeout, &identity),
                DaemonClient::connect(&endpoint, &options.home, options.connect_timeout, &identity),
                DaemonClient::connect(&endpoint, &options.home, options.connect_timeout, &identity),
            ),
        };
    let mut events_client = events_connection.map_err(ConnectFailure::client)?;
    let mut control_client = control_connection.map_err(ConnectFailure::client)?;
    let timeline_client = timeline_connection.map_err(ConnectFailure::client)?;
    let mut composer_client = composer_connection.map_err(ConnectFailure::client)?;
    tokio::try_join!(
        subscribe_command_activity(&mut control_client),
        subscribe_command_activity(&mut composer_client),
    )
    .map_err(ConnectFailure::client)?;

    let mut directory = send_subscriptions(&mut events_client)
        .await
        .map_err(ConnectFailure::client)?;

    let manager_id = match &host {
        Some(_) => {
            resolved_manager_id.expect("manager id resolved before opening a routed session")
        }
        None => {
            let info = events_client.server_info();
            passwords::signed_in(&options.home, &endpoint, &identity, info);
            info.server_id.as_str().to_owned()
        }
    };
    directory.lang = lang.clone();
    Ok(Box::new(ConnectedSession {
        composer_connector: ComposerConnector {
            lang: lang.clone(),
            identity: manager_identity,
            manager_id,
            host: host.clone(),
            plugin_host: None,
            endpoint: endpoint.clone(),
            home: options.home.clone(),
            timeout: options.connect_timeout,
            host_directories: host_remote_data::HostDirectories::new(events.clone(), waker.clone()),
            host_clients: host_settings::host_client_pool(),
        },
        connect_listen: ConnectListen::new(endpoint),
        local_daemon: local_daemon && host.is_none(),
        host,
        endpoint: display_endpoint,
        home: options.home.clone(),
        usage_reports: options.usage_reports,
        events_client,
        control_client,
        timeline_client,
        composer_client,
        directory,
    }))
}

/// Subscribes the events connection to the workspace and agent directories the
/// way the upstream client does: a modern daemon assigns both subscription ids,
/// which arrive in the fetch responses.
async fn send_subscriptions(
    client: &mut DaemonClient,
) -> Result<DirectoryState, paseo_client::ClientError> {
    let workspace_subscription = send_subscription(client, DirectoryKind::Workspaces).await?;
    let agent_subscription = send_subscription(client, DirectoryKind::Agents).await?;
    Ok(DirectoryState::new(
        workspace_subscription,
        agent_subscription,
    ))
}

/// Sends one directory bootstrap subscription under a fresh request id (and, against a legacy
/// daemon, a fresh local listener id); used for the first attempt and for every retry.
async fn send_subscription(
    client: &mut DaemonClient,
    kind: DirectoryKind,
) -> Result<DirectorySubscription, paseo_client::ClientError> {
    let subscribe = client.subscribe_request();
    let subscription = DirectorySubscription::requested(new_request_id(), &subscribe);
    let request_id = subscription.request_id.clone();
    let include_background = client.supports_background_workspaces().then_some(true);
    let request = match kind {
        DirectoryKind::Workspaces => directory_pages::workspaces_request,
        DirectoryKind::Agents => directory_pages::agents_request,
    };
    let message = request(request_id, include_background, None, Some(subscribe));
    client.send(message).await?;
    Ok(subscription)
}

/// Waits until the earliest scheduled directory bootstrap retry, or forever when none is.
async fn directory_retry_due(due: Option<time::Instant>) {
    match due {
        Some(due) => time::sleep_until(due).await,
        None => std::future::pending::<()>().await,
    }
}

fn provider_config(mut config: paseo_protocol::MutableDaemonConfig) -> serde_json::Value {
    config.extra.remove("providers").unwrap_or_default()
}

fn connected_host_error(lang: Lang, error: paseo_client::ClientError) -> String {
    let (code, message) = client_error_parts(lang, error);
    daemon_error_message(code, message)
}

async fn settings_command(connector: &ComposerConnector, command: BridgeCommand) -> BridgeEvent {
    match command {
        BridgeCommand::SetHostDaemonPassword {
            server_id,
            password,
            current_password,
        } => host_devices::set_password(connector, server_id, password, current_password).await,
        BridgeCommand::ChangeHostAccess { server_id, change } => {
            host_devices::change_access(connector, server_id, change).await
        }
        BridgeCommand::InviteToHost { server_id, request } => {
            host_devices::invite(connector, server_id, request).await
        }
        BridgeCommand::SaveHostProfile {
            server_id,
            label,
            avatar,
        } => host_devices::save_profile(connector, server_id, label, avatar).await,
        BridgeCommand::McpServer {
            server_id,
            request_id,
            ask,
        } => mcp_server::ask(connector, server_id, request_id, ask).await,
        BridgeCommand::SetHostTailscale {
            server_id,
            enabled,
            confirmed,
        } => host_devices::set_tailscale(connector, server_id, enabled, confirmed).await,
        BridgeCommand::SetHostDaemonConfig { server_id, patch } => {
            let result = async {
                let patch = serde_json::from_value(patch).map_err(|e| e.to_string())?;
                let mut client = host_client(connector, &server_id).await?;
                let config = client
                    .set_daemon_config(patch)
                    .await
                    .map_err(|e| connected_host_error(connector.lang.get(), e))?;
                client.completed();
                serde_json::to_value(config).map_err(|e| e.to_string())
            }
            .await;
            BridgeEvent::HostDaemonConfig { server_id, result }
        }
        BridgeCommand::HostProjectInspect {
            server_id,
            project_id,
        } => {
            let result = host_projects::inspect(connector, &server_id, &project_id).await;
            BridgeEvent::HostProjectInspected {
                server_id,
                project_id,
                result,
            }
        }
        command @ (BridgeCommand::HostProjectRename { .. }
        | BridgeCommand::HostProjectRemove { .. }
        | BridgeCommand::HostProjectConfigRead { .. }
        | BridgeCommand::HostProjectConfigWrite { .. }) => {
            host_projects::run(connector, command).await
        }
        BridgeCommand::HostPluginInstallSource { server_id, source } => {
            host_plugins::run(
                connector,
                server_id,
                host_plugins::Operation::Install(source),
            )
            .await
        }
        BridgeCommand::HostPluginRemove {
            server_id,
            plugin_id,
        } => {
            host_plugins::run(
                connector,
                server_id,
                host_plugins::Operation::Remove(plugin_id),
            )
            .await
        }
        BridgeCommand::HostPluginUpdatePreview { server_id } => {
            host_plugins::preview(connector, server_id).await
        }
        BridgeCommand::HostPluginUpdateApply {
            server_id,
            proposals,
        } => host_plugins::apply(connector, server_id, proposals).await,
        BridgeCommand::FetchHostRemoteData { server_id } => {
            host_remote_data::fetch(connector, server_id).await
        }
        BridgeCommand::FetchHostWorkspaceDirectory { server_id } => {
            host_remote_data::directory(connector, server_id).await
        }
        BridgeCommand::FetchRemoteSettings { server_id } => {
            remote_settings(connector, server_id, None).await
        }
        BridgeCommand::SetRemotePluginsEnabled { server_id, enabled } => {
            remote_settings(connector, server_id, Some(enabled)).await
        }
        BridgeCommand::AddConnectedHost {
            server_id,
            connection,
            label,
        } => {
            let input = paseo_protocol::HostsAddInput {
                connection,
                label,
                metadata: None,
                source_key: None,
            };
            let result = async {
                manager_client(connector, &server_id)
                    .await?
                    .hosts_add(input)
                    .await
                    .map(|_| ())
                    .map_err(|e| connected_host_error(connector.lang.get(), e))
            }
            .await;
            BridgeEvent::ConnectedHostChange { server_id, result }
        }
        BridgeCommand::UpdateConnectedHost {
            server_id,
            registration_id,
            enabled,
            label,
        } => {
            let patch = paseo_protocol::HostsUpdatePatch {
                enabled,
                label: label
                    .map(paseo_protocol::OptionalNullable::Value)
                    .unwrap_or_default(),
                ..Default::default()
            };
            let result = async {
                manager_client(connector, &server_id)
                    .await?
                    .hosts_update(&registration_id, patch)
                    .await
                    .map(|_| ())
                    .map_err(|e| connected_host_error(connector.lang.get(), e))
            }
            .await;
            BridgeEvent::ConnectedHostChange { server_id, result }
        }
        BridgeCommand::RemoveConnectedHost {
            server_id,
            registration_id,
        } => {
            let result = async {
                manager_client(connector, &server_id)
                    .await?
                    .hosts_remove(&registration_id)
                    .await
                    .map(|_| ())
                    .map_err(|e| connected_host_error(connector.lang.get(), e))
            }
            .await;
            BridgeEvent::ConnectedHostChange { server_id, result }
        }
        BridgeCommand::FetchHostProviderControls {
            server_id,
            request_id,
            draft_config,
        } => host_profiles::fetch(connector, server_id, request_id, draft_config).await,
        BridgeCommand::FetchHostProviders {
            server_id,
            generation,
        } => {
            let (entries, config) = match host_client(connector, &server_id).await {
                Ok(mut client) => {
                    let entries = host_providers(&connector.lang, &mut client).await;
                    let config = client
                        .get_daemon_config()
                        .await
                        .map(provider_config)
                        .map_err(|error| error.to_string());
                    client.completed();
                    (entries, config)
                }
                Err(error) => (Err(error.clone()), Err(error)),
            };
            BridgeEvent::HostProviders {
                generation,
                server_id,
                entries,
                config,
            }
        }
        BridgeCommand::PatchHostProviders { server_id, patch } => {
            let removed = patch.extra.contains_key("removeProviders");
            let result = async {
                let mut client = host_client(connector, &server_id).await?;
                let result = client
                    .set_daemon_config(patch)
                    .await
                    .map(|config| Some(provider_config(config)))
                    .map_err(|error| error.to_string());
                client.completed();
                result
            }
            .await;
            BridgeEvent::HostProviderChange {
                server_id,
                result,
                removed,
            }
        }
        BridgeCommand::RefreshHostProvider {
            server_id,
            provider,
        } => {
            let result = async {
                let id = new_request_id();
                let request = paseo_client::refresh_providers_snapshot_request(
                    &id,
                    None,
                    Some(vec![provider]),
                );
                match host_client(connector, &server_id)
                    .await?
                    .request(request, &id)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    SessionOutboundMessage::RefreshProvidersSnapshotResponse { payload }
                        if payload.acknowledged =>
                    {
                        Ok(None)
                    }
                    _ => Err(
                        tr(connector.lang.get(), "プロバイダーを更新できませんでした").to_owned(),
                    ),
                }
            }
            .await;
            BridgeEvent::HostProviderChange {
                server_id,
                result,
                removed: false,
            }
        }
        _ => unreachable!(),
    }
}

async fn host_providers(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Vec<crate::state::HostProviderView>, String> {
    bridge_composer::fetch_provider_entries(client, None, lang)
        .await
        .map(|entries| {
            entries
                .into_iter()
                .map(|entry| crate::state::HostProviderView {
                    label: entry.label.unwrap_or_else(|| entry.provider.clone()),
                    id: entry.provider,
                    status: entry.status.as_str().to_owned(),
                    enabled: entry.enabled,
                    error: entry.error,
                    model_count: entry.models.as_ref().map_or(0, Vec::len),
                    source: entry.source,
                    models: entry
                        .models
                        .unwrap_or_default()
                        .into_iter()
                        .map(|model| (model.id, model.label))
                        .collect(),
                    description: entry.description,
                    authentication: entry.authentication,
                })
                .collect()
        })
}

/// Manager-level events relayed from the manager's own connection while a routed host is shown.
enum ManagerEvent {
    PluginNotification(Box<paseo_protocol::PluginNotificationPayload>),
    Status(Box<paseo_protocol::OtherStatusPayload>),
}

/// The manager status events that change the plugin gallery and settings while routed.
const MANAGER_STATUS_EVENTS: [SessionEventSubscription; 3] = [
    SessionEventSubscription::StatusDaemonConfigChanged,
    SessionEventSubscription::StatusPluginCatalogChanged,
    SessionEventSubscription::StatusPluginSettingsChanged,
];

/// Whether a tagged frame belongs to the accepted subscription (`None` for legacy frames).
fn routes_manager_subscription(current: Option<&str>, received: Option<&str>) -> bool {
    match received {
        Some(id) => current == Some(id),
        None => true,
    }
}

/// The plugin panel command for a `plugin_settings_changed` status (upstream
/// catalog-sync-model invalidates that plugin's `pluginSettingsKey(settingsId)`).
fn plugin_settings_changed_command(
    payload: &paseo_protocol::OtherStatusPayload,
) -> Option<PluginPanelCommand> {
    if payload.status != "plugin_settings_changed" {
        return None;
    }
    Some(PluginPanelCommand::SettingsChanged {
        plugin_id: payload.str_field("pluginId")?.to_owned(),
        settings_id: payload.str_field("settingsId")?.to_owned(),
    })
}

/// The heartbeat this connection reports for the client. The displayed routed host's agent is
/// not the manager's, so it is never reported as focused on the manager.
fn manager_heartbeat(
    payload: &paseo_protocol::ClientHeartbeatPayload,
) -> paseo_protocol::ClientHeartbeatPayload {
    paseo_protocol::ClientHeartbeatPayload {
        focused_agent_id: None.into(),
        ..payload.clone()
    }
}

/// Why a manager events connection stopped.
enum ManagerSessionEnd {
    /// The session is ending (heartbeats closed or the subscription was rejected).
    Stop,
    /// The connection dropped and should be re-established with backoff.
    Reconnect,
}

/// Waits before reconnecting an auxiliary subscription, tracking the latest heartbeat and
/// stopping when the bridge drops the heartbeat sender (the session ended).
async fn wait_auxiliary_reconnect(
    backoff: &mut Duration,
    heartbeats: &mut tokio_mpsc::UnboundedReceiver<paseo_protocol::ClientHeartbeatPayload>,
    last_heartbeat: &mut Option<paseo_protocol::ClientHeartbeatPayload>,
) -> bool {
    let delay = *backoff;
    *backoff = (*backoff * 2).min(AUXILIARY_RECONNECT_MAX);
    let timer = time::sleep(delay);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            _ = &mut timer => return true,
            heartbeat = heartbeats.recv() => match heartbeat {
                Some(payload) => *last_heartbeat = Some(payload),
                None => return false,
            },
        }
    }
}

/// Keeps the manager's connected-host directory and manager-level events live in the UI while a
/// routed session is shown.
///
/// A routed session's events socket answers only for the displayed host, so the manager keeps
/// its own connection for the directory, status changes and plugin notifications, as upstream's
/// per-server clients do. Like upstream's client, a dropped connection reconnects with backoff
/// and resubscribes for as long as the routed session is shown.
#[allow(clippy::too_many_arguments)]
async fn run_manager_hosts_directory(
    connector: ComposerConnector,
    events: Sender<BridgeEvent>,
    waker: BridgeWaker,
    known_hosts: Arc<Mutex<Option<Vec<paseo_protocol::ConnectedHost>>>>,
    manager_events: tokio_mpsc::UnboundedSender<ManagerEvent>,
    mut heartbeats: tokio_mpsc::UnboundedReceiver<paseo_protocol::ClientHeartbeatPayload>,
    initial_heartbeat: Option<paseo_protocol::ClientHeartbeatPayload>,
) {
    let mut last_heartbeat = initial_heartbeat;
    let mut backoff = AUXILIARY_RECONNECT_INITIAL;
    let mut connected_before = false;
    loop {
        let Ok(mut client) = manager_client(&connector, &connector.manager_id).await else {
            if !wait_auxiliary_reconnect(&mut backoff, &mut heartbeats, &mut last_heartbeat).await {
                return;
            }
            continue;
        };
        backoff = AUXILIARY_RECONNECT_INITIAL;
        let end = run_manager_connection(
            &connector,
            &events,
            &waker,
            &known_hosts,
            &manager_events,
            &mut client,
            &mut heartbeats,
            &mut last_heartbeat,
            connected_before,
        )
        .await;
        connected_before = true;
        client.close().await;
        match end {
            ManagerSessionEnd::Stop => return,
            ManagerSessionEnd::Reconnect => {
                if !wait_auxiliary_reconnect(&mut backoff, &mut heartbeats, &mut last_heartbeat)
                    .await
                {
                    return;
                }
            }
        }
    }
}

/// Runs one manager connection until it drops or the session ends.
#[allow(clippy::too_many_arguments)]
async fn run_manager_connection(
    connector: &ComposerConnector,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    known_hosts: &Mutex<Option<Vec<paseo_protocol::ConnectedHost>>>,
    manager_events: &tokio_mpsc::UnboundedSender<ManagerEvent>,
    client: &mut DaemonClient,
    heartbeats: &mut tokio_mpsc::UnboundedReceiver<paseo_protocol::ClientHeartbeatPayload>,
    last_heartbeat: &mut Option<paseo_protocol::ClientHeartbeatPayload>,
    refetch_config: bool,
) -> ManagerSessionEnd {
    let request_id = new_request_id();
    if client
        .send(paseo_client::hosts_list_request(&request_id, true))
        .await
        .is_err()
    {
        return ManagerSessionEnd::Reconnect;
    }
    let owned = client.owned_subscriptions();
    let mut events_active = true;
    let mut events_pending = None::<String>;
    let mut events_subscription = None::<String>;
    if client.takes_event_subscriptions() {
        let events_request_id = new_request_id();
        if let Some(message) = client.events_subscription_request(
            &events_request_id,
            &MANAGER_STATUS_EVENTS,
            Some(true),
        ) {
            if client.send(message).await.is_err() {
                return ManagerSessionEnd::Reconnect;
            }
            events_active = false;
            events_pending = Some(events_request_id);
        }
    }
    let mut plugin_pending = None::<String>;
    let mut plugin_subscription = None::<String>;
    if owned
        && client
            .server_info()
            .features
            .as_ref()
            .and_then(|features| features.get("pluginNotifications"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        let plugin_request_id = new_request_id();
        if let Some(message) = client.events_subscription_request(
            &plugin_request_id,
            &[SessionEventSubscription::PluginNotification],
            Some(true),
        ) {
            if client.send(message).await.is_err() {
                return ManagerSessionEnd::Reconnect;
            }
            plugin_pending = Some(plugin_request_id);
        }
    }
    if let Some(payload) = last_heartbeat.as_ref()
        && client
            .send_client_heartbeat(manager_heartbeat(payload))
            .await
            .is_err()
    {
        return ManagerSessionEnd::Reconnect;
    }
    // After a reconnect, re-read the manager's config so changes made while the connection was
    // down still reach the routed UI. Send the request directly: `request()` would consume the
    // hosts and subscription replies this connection is waiting for.
    let mut config_pending = None::<String>;
    if refetch_config {
        let config_request_id = new_request_id();
        if client
            .send(SessionInboundMessage::GetDaemonConfig(Box::new(
                paseo_protocol::GetDaemonConfigRequestPayload {
                    request_id: config_request_id.clone(),
                },
            )))
            .await
            .is_err()
        {
            return ManagerSessionEnd::Reconnect;
        }
        config_pending = Some(config_request_id);
    }
    loop {
        tokio::select! {
            heartbeat = heartbeats.recv() => {
                let Some(payload) = heartbeat else {
                    return ManagerSessionEnd::Stop;
                };
                *last_heartbeat = Some(payload.clone());
                if client
                    .send_client_heartbeat(manager_heartbeat(&payload))
                    .await
                    .is_err()
                {
                    return ManagerSessionEnd::Reconnect;
                }
            }
            message = client.next_session_message() => match message {
                Ok(SessionOutboundMessage::HostsListResponse { payload })
                    if payload.request_id == request_id =>
                {
                    connector
                        .host_directories
                        .retain_hosts(&connector.manager_id, &payload.directory.hosts);
                    publish_connected_hosts(
                        &connector.manager_id,
                        payload.directory,
                        events,
                        waker,
                        known_hosts,
                    );
                }
                Ok(SessionOutboundMessage::HostsChanged { payload }) => {
                    connector
                        .host_directories
                        .retain_hosts(&connector.manager_id, &payload.directory.hosts);
                    publish_connected_hosts(
                        &connector.manager_id,
                        payload.directory,
                        events,
                        waker,
                        known_hosts,
                    );
                }
                Ok(SessionOutboundMessage::SessionEventsSetSubscriptionResponse { payload }) => {
                    let accepted = payload.subscription_id.filter(|id| !id.is_empty());
                    if events_pending.as_deref() == Some(&payload.request_id) {
                        if owned && accepted.is_none() {
                            return ManagerSessionEnd::Stop;
                        }
                        events_pending = None;
                        events_subscription = accepted;
                        events_active = true;
                    } else if plugin_pending.as_deref() == Some(&payload.request_id) {
                        if owned && accepted.is_none() {
                            return ManagerSessionEnd::Stop;
                        }
                        plugin_pending = None;
                        plugin_subscription = accepted;
                    }
                }
                Ok(SessionOutboundMessage::GetDaemonConfigResponse { payload })
                    if config_pending.as_deref() == Some(payload.request_id.as_str()) =>
                {
                    config_pending = None;
                    let _ = manager_events.send(ManagerEvent::Status(Box::new(
                        paseo_protocol::OtherStatusPayload {
                            status: "daemon_config_changed".to_owned(),
                            fields: BTreeMap::from([("config".to_owned(), payload.config)]),
                        },
                    )));
                }
                Ok(SessionOutboundMessage::OtherStatus { payload })
                    if events_active
                        && matches!(
                            payload.status.as_str(),
                            "plugin_catalog_changed" | "plugin_settings_changed" | "daemon_config_changed"
                        )
                        && routes_manager_subscription(
                            events_subscription.as_deref(),
                            payload.str_field("subscriptionId"),
                        ) =>
                {
                    let _ = manager_events.send(ManagerEvent::Status(payload));
                }
                Ok(SessionOutboundMessage::PluginNotification { payload }) => {
                    if plugin_subscription.is_some()
                        && routes_manager_subscription(
                            plugin_subscription.as_deref(),
                            payload.subscription_id.as_deref(),
                        )
                    {
                        let _ = manager_events.send(ManagerEvent::PluginNotification(payload));
                    }
                }
                Ok(_) => {}
                Err(paseo_client::ClientError::Rpc {
                    request_id: id,
                    ..
                }) if config_pending.as_deref() == Some(id.as_str()) => {
                    // A daemon that rejects the config read still keeps its subscriptions.
                    config_pending = None;
                }
                Err(paseo_client::ClientError::Rpc {
                    request_id: id,
                    code,
                    message,
                    ..
                }) if id == request_id => {
                    let _ = emit(
                        events,
                        waker,
                        BridgeEvent::ConnectedHosts {
                            server_id: connector.manager_id.clone(),
                            result: Err(daemon_error_message(code, message)),
                        },
                    );
                    return ManagerSessionEnd::Stop;
                }
                Err(_) => return ManagerSessionEnd::Reconnect,
            },
        }
    }
}

fn publish_connected_hosts(
    manager_id: &str,
    directory: paseo_protocol::HostDirectory,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    known_hosts: &Mutex<Option<Vec<paseo_protocol::ConnectedHost>>>,
) {
    *known_hosts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(directory.hosts.clone());
    let _ = emit(
        events,
        waker,
        BridgeEvent::ConnectedHosts {
            server_id: manager_id.to_owned(),
            result: Ok(directory),
        },
    );
}

async fn run_connected(
    session: ConnectedSession,
    commands: &Receiver<BridgeCommand>,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    viewed: &mut ViewedAgents,
    cache: &mut ReconnectState,
    prepared_sends: &SharedPreparedSends,
) -> LoopExit {
    let ConnectedSession {
        endpoint,
        connect_listen,
        local_daemon,
        host,
        home,
        usage_reports,
        mut events_client,
        control_client,
        timeline_client,
        composer_client,
        composer_connector,
        mut directory,
    } = session;
    let routed = host.is_some();
    let shown_timelines = &mut cache.shown_timelines;
    directory.shown = std::mem::take(shown_timelines);
    // Nothing of this connection was read yet: the shown rows still end where the last one did.
    directory.shown.begin_catch_up();
    let (control_commands, control_command_receiver) = tokio_mpsc::channel(16);
    let (timeline_commands, timeline_command_receiver) = tokio_mpsc::channel(16);
    let (control_events, mut control_event_receiver) = tokio_mpsc::channel(16);
    let (composer_commands, composer_command_receiver) = tokio_mpsc::unbounded_channel();
    let local = !routed && local_workspace_endpoint(&composer_connector.endpoint);
    let checkout_connector = composer_connector.clone();
    let lang = &checkout_connector.lang;
    let mut import_listings = JoinSet::new();
    let mut schedule_tasks = JoinSet::new();
    let mut checkout_tasks = JoinSet::new();
    let composer_task = tokio::spawn(composer_loop(
        composer_client,
        composer_connector,
        composer_command_receiver,
        control_events.clone(),
        prepared_sends.clone(),
    ));
    let timeline_task = tokio::spawn(timeline_loop(
        timeline_client,
        lang.clone(),
        home.clone(),
        timeline_command_receiver,
        control_events.clone(),
    ));
    let control_task = tokio::spawn(control_loop(
        control_client,
        checkout_connector.clone(),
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
                title: tr(lang.get(), "プラグイン一覧を取得できません").to_owned(),
                message: tr(lang.get(), "デーモンのコマンドキューがいっぱいです").to_owned(),
            },
        );
    }

    let _ = control_commands.try_send(ControlCommand::LoadPluginSettings);
    let mut plugin_panels = match PluginPanelSupervisor::spawn(
        control_commands.clone(),
        events.clone(),
        waker.clone(),
        &home,
        checkout_connector.manager_id.as_str(),
        cache.role,
        lang.clone(),
        plugin_timelines::spawn(checkout_connector.clone()),
    ) {
        Ok(supervisor) => Some(supervisor),
        Err(error) => {
            let _ = emit(
                events,
                waker,
                BridgeEvent::Error {
                    title: tr(lang.get(), "プラグインパネルが利用できません").to_owned(),
                    message: trf(
                        lang.get(),
                        "プラグインパネルのワーカーを起動できませんでした: {0}",
                        &[&error.to_string()],
                    ),
                },
            );
            None
        }
    };

    let mut older_reads = HashMap::<String, OlderRequest>::new();
    let mut live = LiveSubscriptions::for_client(&events_client);
    let mut peer_reads = HashMap::<String, String>::new();
    let mut sidebar = SidebarRequests::new(lang.clone());
    let mut observed_setup = BTreeSet::new();
    let mut file_search: Option<FileSearch> = None;
    let mut diagnostics: Option<DiagnosticsProbe> = None;
    let mut track_requests = tracks::Requests::new(lang.clone());
    let usage_supported = usage_reports && events_client.supports_usage_reports();
    sidebar.legacy_usage = usage_supported && !events_client.supports_usage_sources();
    if !usage_supported {
        // The footer must not keep showing an earlier host's usage.
        let _ = emit(
            events,
            waker,
            BridgeEvent::UsageReports {
                reports: Vec::new(),
            },
        );
    }
    let supports = |key: &str| {
        events_client
            .server_info()
            .features
            .as_ref()
            .and_then(|features| features.get(key))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    };
    // Send on the events socket without request(), which could consume unrelated directory replies.
    // Connected hosts belong to the manager, so a routed session reads them on its own manager connection.
    let hosts_request = (!routed && supports("connectedHosts")).then(new_request_id);
    let accounts_request = supports("daemonAccounts").then(new_request_id);
    cache.mcp_watches.set(
        Vec::new(),
        &mut cache.host_tasks,
        &checkout_connector,
        events,
        waker,
    );
    cache.account.close();
    let (found, mcp_server) = mcp_server::Follow::new(&events_client);
    emit(events, waker, found);
    let known_hosts = std::sync::Arc::new(std::sync::Mutex::new(
        None::<Vec<paseo_protocol::ConnectedHost>>,
    ));
    let (manager_event_tx, mut manager_event_rx) = tokio_mpsc::unbounded_channel::<ManagerEvent>();
    let manager_session = routed.then(|| {
        let connector = checkout_connector.clone();
        let events = events.clone();
        let waker = waker.clone();
        let known_hosts = known_hosts.clone();
        let initial_heartbeat = cache.last_heartbeat.clone();
        let (heartbeat_tx, heartbeat_rx) = tokio_mpsc::unbounded_channel();
        let task = tokio::spawn(run_manager_hosts_directory(
            connector,
            events,
            waker,
            known_hosts,
            manager_event_tx,
            heartbeat_rx,
            initial_heartbeat,
        ));
        (task, heartbeat_tx)
    });
    let (manager_hosts_task, manager_heartbeat_tx) = match manager_session {
        Some((task, heartbeat_tx)) => (Some(task), Some(heartbeat_tx)),
        None => (None, None),
    };
    let diagnostics_supported = supports("daemonDiagnostics");
    let agent_history_search = supports("agentHistorySearch");
    let archived_agents_filter = supports("archivedAgentsFilter");
    directory.prs.pr_writes = events_client
        .server_info()
        .capabilities
        .as_ref()
        .and_then(|caps| caps.pull_request_writes.clone());
    directory.server_id = events_client.server_info().server_id.as_str().to_owned();
    directory.saved_timelines = Some(timeline_cache::directory(&home, &directory.server_id));
    directory.saving = (!routed && cache.role == crate::live::WindowRole::Primary)
        .then(|| saved_directory::Saving::new(&home));
    let _ = emit(
        events,
        waker,
        BridgeEvent::ServerIdentity {
            supports_rewind: events_client.supports_rewind(),
            agent_history_search,
            archived_agents_filter,
            server_id: directory.server_id.clone(),
            endpoint: endpoint.clone(),
            connect_listen,
            local_daemon,
            home: home.clone(),
        },
    );
    let _ = emit(
        events,
        waker,
        BridgeEvent::ImportFeatures {
            workspace_target: events_client.supports_import_session_workspace_target(),
            search: events_client.supports_import_session_search(),
        },
    );
    let _ = emit(
        events,
        waker,
        workspace_actions::features(&events_client, local),
    );
    let _ = emit(
        events,
        waker,
        BridgeEvent::Track(tracks::features(&events_client)),
    );
    if events_client.supports_workspace_labels() {
        let replica = cache
            .labels
            .remove(&directory.server_id)
            .unwrap_or_default();
        let _ = emit(events, waker, replica.catalog());
        sidebar.labels = Some(LabelSubscription::new(
            events_client.subscribe_request(),
            replica,
            lang.clone(),
        ));
    }
    let cached = cache.projects.remove(&directory.server_id);
    let project_list = events_client.supports_project_list().then(|| {
        let sync = events_client.supports_directory_sync();
        if sync {
            directory.projects = cached.unwrap_or_default();
        }
        directory.request_projects(sync)
    });
    // The footer's usage is read on connect and every five minutes (upstream `useUsageHostReports`).
    let mut usage_due = usage_supported.then(|| time::Instant::now() + USAGE_POLL_INTERVAL);
    let mut queue = queue::QueueRequests::new(lang.clone());
    let queue_supported = events_client.supports_agent_message_queue();
    let browser_host = &mut cache.browser_host;
    let plugin_notifications = if routed {
        None
    } else {
        live.plugin_notifications_request(&events_client)
    };
    let initial_requests = [
        hosts_request
            .as_deref()
            .map(|id| paseo_client::hosts_list_request(id, true)),
        accounts_request
            .as_deref()
            .map(host_devices::accounts_request),
        live.events_request(&events_client),
        plugin_notifications,
        viewed
            .focused
            .as_deref()
            .filter(|_| queue_supported)
            .map(|id| queue.subscribe(id)),
        live.subscribe_timeline(&events_client, &directory.shown, viewed),
        usage_supported.then(|| sidebar.usage_request(false)),
        project_list,
        sidebar.labels.as_mut().map(LabelSubscription::request),
        browser_host.connect(),
    ];
    let mcp_requests = mcp_server.iter().flat_map(mcp_server::Follow::requests);
    for message in initial_requests.into_iter().chain(mcp_requests).flatten() {
        if let Err(error) = events_client.send(message).await {
            if let Some(mut supervisor) = plugin_panels.take() {
                supervisor.shutdown(Duration::from_secs(1));
            }
            control_task.abort();
            timeline_task.abort();
            composer_task.abort();
            directory.save_projects(&mut cache.projects);
            if let Some(labels) = sidebar.labels {
                cache.labels.insert(directory.server_id, labels.replica);
            }
            *shown_timelines = std::mem::take(&mut directory.shown);
            return LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
        }
    }

    directory.provider_icon_hash = cache.provider_icon_hashes.remove(&directory.server_id);
    let mut remote_heartbeats = remote_heartbeat::RemoteHeartbeats::new(
        checkout_connector.clone(),
        events.clone(),
        waker.clone(),
    );
    let mut remote_agent_live = remote_agent_live::RemoteAgentLive::new(
        checkout_connector.clone(),
        events.clone(),
        waker.clone(),
    );
    let mut plugin_hosts = plugin_hosts::PluginHosts::new(
        checkout_connector.clone(),
        cache.role,
        events.clone(),
        waker.clone(),
    );
    let mut terminals =
        terminals::Terminals::new(checkout_connector.clone(), events.clone(), waker.clone());
    let mut command_tick = time::interval(UI_COMMAND_POLL);
    command_tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    // Wait for capacity without blocking delivery of control replies or directory updates.
    let mut archive_batches = VecDeque::new();
    let mut plugin_list_pending = false;
    let mut control_events_open = true;
    let mut file_events: Option<ProjectReply<FileBridgeEvent>> = None;
    let exit = 'connected: loop {
        directory.save_due();
        let include_background = events_client
            .supports_background_workspaces()
            .then_some(true);
        for request in directory.next_pages(include_background) {
            if let Err(error) = events_client.send(request).await {
                break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
            }
        }
        // request() consumes unrelated frames. Give each concurrent scan its own
        // socket, leaving control reads and the events socket's archive preflight alone.
        while let Some(request) = directory.prs.next_request() {
            if let Err(error) = events_client.send(request).await {
                break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
            }
        }
        if let Some((cwd, request_id)) = sidebar.checkout_request() {
            let connector = checkout_connector.clone();
            checkout_tasks.spawn(async move {
                let Ok(mut client) = connector.connect_displayed().await else {
                    return Err(request_id);
                };
                let request = paseo_client::checkout_status_request(&request_id, &cwd);
                match client.request(request, &request_id).await {
                    Ok(SessionOutboundMessage::CheckoutStatusResponse { payload })
                        if payload.cwd == cwd =>
                    {
                        Ok(payload)
                    }
                    _ => Err(request_id),
                }
            });
        }
        tokio::select! {
                    permit = control_commands.reserve(), if plugin_list_pending => {
                        let Ok(permit) = permit else {
                            break 'connected LoopExit::Disconnected(tr(lang.get(), "プラグインの制御チャネルが閉じられました").into());
                        };
                        plugin_list_pending = false;
                        permit.send(ControlCommand::ListPlugins);
                    }
                    permit = control_commands.reserve(), if !archive_batches.is_empty() => {
                        let Ok(permit) = permit else {
                            break 'connected LoopExit::Disconnected(tr(lang.get(), "アーカイブの制御チャネルが閉じられました").into());
                        };
                        permit.send(ControlCommand::ArchiveAgents(archive_batches.pop_front().unwrap()));
                    }
                    request = cache.daemon.owned_request() => break 'connected LoopExit::Owned(request),
                    Some(event) = manager_event_rx.recv(), if routed => {
                        match event {
                            ManagerEvent::PluginNotification(payload) => {
                                if !emit(events, waker, BridgeEvent::PluginNotification(payload)) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            ManagerEvent::Status(payload) => {
                                if let Some(command) = plugin_settings_changed_command(&payload)
                                    && let Some(supervisor) = &plugin_panels
                                {
                                    supervisor.send(command);
                                }
                                if payload.status == "daemon_config_changed"
                                    && let Some(config) = payload.fields.get("config")
                                    && !emit(
                                        events,
                                        waker,
                                        BridgeEvent::ManagerConfigChanged {
                                            server_id: checkout_connector.manager_id.clone(),
                                            config: config.clone(),
                                            read_at: None,
                                        },
                                    )
                                {
                                    break 'connected LoopExit::Shutdown;
                                }
                                // The plugin control connection is the manager's while routed, so its
                                // catalog or config change refetches the manager's plugin list.
                                plugin_list_pending |= payload.status != "plugin_settings_changed";
                                if let Some(enabled) = payload
                                    .fields
                                    .get("config")
                                    .and_then(|config| config.get("pluginsEnabled"))
                                    .and_then(Value::as_bool)
                                    && !emit(
                                        events,
                                        waker,
                                        BridgeEvent::PluginGallery(PluginGalleryUpdate::Config(Some(enabled))),
                                    )
                                {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                        }
                    }
                    message = events_client.next_session_message() => {
                        if let Some(result) = file_search.as_ref().and_then(|search| search.response(&message))
                            && let Some(search) = file_search.take()
                        {
                            search.reply.send(result);
                            waker();
                            continue 'connected;
                        }
                        if let Some(event) = diagnostics.as_mut().and_then(|probe| probe.response(&message)) {
                            if !emit(events, waker, event) {
                                break 'connected LoopExit::Shutdown;
                            }
                            continue 'connected;
                        }
                        if let Some(event) = mcp_server.as_ref().and_then(|server| server.read(&message)) {
                            if !emit(events, waker, event) {
                                break 'connected LoopExit::Shutdown;
                            }
                            continue 'connected;
                        }
                        match message {
                            Ok(SessionOutboundMessage::BrowserHostRegisterResponse { payload }) => {
                                if let Some(release) = browser_host.registered(*payload)
                                    && let Err(error) = events_client.send(release).await
                                {
                                    break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                }
                            }
                            Err(ref error) if browser_host.registration_failed(error) => {}
                            Ok(SessionOutboundMessage::BrowserAutomationExecuteRequest(request)) => {
                                if browser_host.accept(&request)
                                    && !emit(events, waker, BridgeEvent::BrowserAutomationRequest(request))
                                {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            Ok(SessionOutboundMessage::HostsListResponse { payload })
                                if hosts_request.as_deref() == Some(&payload.request_id) => {
                                *known_hosts
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                    Some(payload.directory.hosts.clone());
                                checkout_connector.host_directories.retain_hosts(
                                    &checkout_connector.manager_id,
                                    &payload.directory.hosts,
                                );
                                emit(events, waker, BridgeEvent::ConnectedHosts {
                                    server_id: directory.server_id.clone(), result: Ok(payload.directory),
                                });
                            }
                            Ok(SessionOutboundMessage::HostsChanged { payload }) if hosts_request.is_some() => {
                                *known_hosts
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                    Some(payload.directory.hosts.clone());
                                checkout_connector.host_directories.retain_hosts(
                                    &checkout_connector.manager_id,
                                    &payload.directory.hosts,
                                );
                                emit(events, waker, BridgeEvent::ConnectedHosts {
                                    server_id: directory.server_id.clone(), result: Ok(payload.directory),
                                });
                            }
                            Ok(SessionOutboundMessage::AccessAccountsListResponse { payload })
                                if accounts_request.as_deref() == Some(&payload.request_id) => {
                                emit(events, waker, BridgeEvent::HostAccounts {
                                    server_id: directory.server_id.clone(), accounts: payload.accounts,
                                });
                            }
                            Ok(SessionOutboundMessage::AccessAccountsChanged { payload }) if accounts_request.is_some() => {
                                emit(events, waker, BridgeEvent::HostAccounts {
                                    server_id: directory.server_id.clone(), accounts: payload.accounts,
                                });
                            }
                            // Without the list, prompts name the authors they recorded.
                            Err(error) if matches!(&error,
                                paseo_client::ClientError::Rpc { request_id, .. }
                                | paseo_client::ClientError::InvalidResponse { request_id, .. }
                                if accounts_request.as_deref() == Some(request_id)) => {}
                            Err(error) if matches!(&error,
                                paseo_client::ClientError::Rpc { request_id, .. }
                                | paseo_client::ClientError::InvalidResponse { request_id, .. }
                                if hosts_request.as_deref() == Some(request_id)) => {
                                emit(events, waker, BridgeEvent::ConnectedHosts {
                                    server_id: directory.server_id.clone(), result: Err(connected_host_error(lang.get(), error)),
                                });
                            }
                            Ok(message) => {
                                if let SessionOutboundMessage::FetchAgentResponse { payload } = &message
                                    && let Some(agent_id) = peer_reads.remove(&payload.request_id)
                                {
                                    if !handle_peer_response(&mut directory, payload, agent_id, events, waker) {
                                        break 'connected LoopExit::Shutdown;
                                    }
                                    continue;
                                }
                                let mut actions = match live.observe(&message) {
                                    Ok(actions) => actions,
                                    Err(reason) => {
                                        // Upstream's client closes the transport and reconnects.
                                        break 'connected LoopExit::Disconnected(trf(lang.get(), "デーモンのプロトコルエラー: {0}", &[&reason]));
                                    }
                                };
                                if let Some(event) = queue.reply(&message, &mut actions.release)
                                    && !emit(events, waker, event)
                                {
                                    break 'connected LoopExit::Shutdown;
                                }
                                for subscription_id in actions.release {
                                    let release = live.release_request(&subscription_id);
                                    if let Err(error) = events_client.send(release).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(
                                            lang.get(),
                                            error,
                                        ));
                                    }
                                }
                                let mut refetch = actions.refetch;
                                if let Some(rewind) = actions.rewind {
                                    let AgentTimelineRewindPayload { agent_id, epoch, seq, retire_from_seq, .. } = rewind;
                                    match directory.shown.accept_rewind(&agent_id, &epoch, seq) {
                                        RewindAction::Ignore => continue 'connected,
                                        RewindAction::Refetch => refetch = Some(agent_id),
                                        RewindAction::Apply => {
                                            if remember_stream_position(&mut directory, &agent_id, Some(&epoch), Some(seq))
                                                && !emit(events, waker, BridgeEvent::AgentTimelineRewind {
                                                    agent_id, epoch, seq, retire_from_seq,
                                                })
                                            {
                                                break 'connected LoopExit::Shutdown;
                                            }
                                        }
                                    }
                                }
                                if let Some(agent_id) = refetch
                                    && !refetch_replaced_timeline(
                                        &mut directory,
                                        &timeline_commands,
                                        &mut live.requested,
                                        agent_id,
                                        events,
                                        waker,
                                    )
                                {
                                    break 'connected LoopExit::Shutdown;
                                }
                                if let SessionOutboundMessage::OtherStatus { payload } = &message
                                    && matches!(payload.status.as_str(), "plugin_catalog_changed" | "plugin_settings_changed" | "daemon_config_changed")
                                {
                                    let id = payload.str_field("subscriptionId").map(str::to_owned);
                                    if live.routes_event(id.as_ref()) {
                                        // The panel worker runs the manager's plugins. While a routed
                                        // host is displayed, the manager's statuses arrive as
                                        // `ManagerEvent::Status` instead.
                                        if host.is_none()
                                            && let Some(command) = plugin_settings_changed_command(payload)
                                            && let Some(supervisor) = &plugin_panels
                                        {
                                            supervisor.send(command);
                                        }
                                        if payload.status == "daemon_config_changed"
                                            && let Some(config) = payload.fields.get("config")
                                        {
                                            // A routed session carries its host's config, never the
                                            // manager's; only the manager connection speaks for it.
                                            let server_id = match &host {
                                                Some(host) => host.clone(),
                                                None => checkout_connector.manager_id.clone(),
                                            };
                                            emit(events, waker, BridgeEvent::ManagerConfigChanged {
                                                server_id,
                                                config: config.clone(),
                                                read_at: None,
                                            });
                                        }
                                        // Replacing the list also makes the panel worker re-read the catalog.
                                        plugin_list_pending |=
                                            payload.status != "plugin_settings_changed";
                                        if let Some(enabled) = payload.fields.get("config")
                                            .and_then(|config| config.get("pluginsEnabled"))
                                            .and_then(Value::as_bool)
                                        {
                                            emit(events, waker, BridgeEvent::PluginGallery(PluginGalleryUpdate::Config(Some(enabled))));
                                        }
                                    }
                                    continue 'connected;
                                }
                                if let SessionOutboundMessage::CheckoutStatusUpdate { payload } = &message
                                    && !live.routes_event(payload.subscription_id.as_ref())
                                {
                                    continue 'connected;
                                }
                                if directory.setup_message(&message, events, waker) {
                                    continue 'connected;
                                }
                                if let Some(event) = track_requests.reply(&message, &mut directory) {
                                    if !emit(events, waker, BridgeEvent::Track(event)) {
                                        break 'connected LoopExit::Shutdown;
                                    }
                                    continue 'connected;
                                }
                                if let SessionOutboundMessage::CheckoutPrStatusResponse { payload } = &message {
                                    if directory.prs.reply(payload) && directory.ready()
                                        && !emit_directory(&mut directory, events, waker)
                                    {
                                        break 'connected LoopExit::Shutdown;
                                    }
                                    continue 'connected;
                                }
                                if let Some(status) = sidebar.checkout_status(&message) {
                                    // Even when projected git counts are unchanged, individual files
                                    // may have changed. Route this push independently of directory diffs.
                                    if matches!(&message, SessionOutboundMessage::CheckoutStatusUpdate { .. }) {
                                        for ws in directory.workspaces.values().filter(|ws| ws.workspace_directory == status.cwd) {
                                            if !emit(events, waker, BridgeEvent::Explorer {
                                                workspace: ws.id.clone(),
                                                path: crate::explorer::ROOT.into(),
                                                generation: 0,
                                                result: Ok(ExplorerReply::CheckoutUpdated),
                                            }) {
                                                break 'connected LoopExit::Shutdown;
                                            }
                                        }
                                    }
                                    let pr_changed = matches!(&message,
                                        SessionOutboundMessage::CheckoutStatusUpdate { payload }
                                            if directory.prs.update(payload));
                                    if (directory.update_checkout(status) || pr_changed) && directory.ready()
                                        && !emit_directory(&mut directory, events, waker)
                                    {
                                        break 'connected LoopExit::Shutdown;
                                    }
                                    continue 'connected;
                                }
                                if sidebar.finish_add_project(&message, |project| {
                                    // Apply the response even if the project.update push has not arrived yet.
                                    directory.projects.rows.insert(project.project_id.clone(), project.clone());
                                    emit_projects(&mut directory, events, waker);
                                }) {
                                    waker();
                                    continue 'connected;
                                }
                                if sidebar.finish_project_action(&message) {
                                    continue 'connected;
                                }
                                if let SessionOutboundMessage::ProjectRemoveResponse { payload } = &message {
                                    if let Some(id) = sidebar.finish_project_remove(payload) {
                                        directory.remove_project(&id);
                                        if !emit_projects(&mut directory, events, waker)
                                            || (directory.ready() && !emit_directory(&mut directory, events, waker))
                                        {
                                            break 'connected LoopExit::Shutdown;
                                        }
                                    }
                                    continue 'connected;
                                }
                                if let Some(observed) = sidebar.observe(&message) {
                                    match &message {
                                        SessionOutboundMessage::CheckoutPrCreateResponse { payload } => directory.prs.refresh(&payload.cwd),
                                        SessionOutboundMessage::CheckoutPrMergeResponse { payload } => directory.prs.refresh(&payload.cwd),
                                        _ => {}
                                    }
                                    if let Some(follow_up) = observed.follow_up
                                        && let Err(error) = events_client.send(follow_up).await
                                    {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(
                                            lang.get(),
                                            error,
                                        ));
                                    }
                                    if let Some(workspace) = observed.created_workspace {
                                        directory.setup_descriptor(&workspace, waker);
                                        directory.workspaces.insert(workspace.id.clone(), workspace);
                                        if directory.ready()
                                            && !emit_directory(&mut directory, events, waker)
                                        {
                                            break 'connected LoopExit::Shutdown;
                                        }
                                    }
                                    for event in observed.events {
                                        if matches!(event, BridgeEvent::UsageFailed { .. }) {
                                            usage_due = Some(time::Instant::now() + USAGE_RETRY_INTERVAL);
                                        }
                                        if !emit(events, waker, event) {
                                            break 'connected LoopExit::Shutdown;
                                        }
                                    }
                                    continue 'connected;
                                }
                                // Streams are the bulk of the messages and leave the directory alone.
                                let streamed =
                                    matches!(message, SessionOutboundMessage::AgentStream { .. });
                                if !process_session_message(&mut directory, &live, message, events, waker) {
                                    break 'connected LoopExit::Shutdown;
                                }
                                if directory.project_baseline_needed {
                                    let request = directory.request_projects(true);
                                    if let Err(error) = events_client.send(request).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                live.request_visible_history(viewed, &timeline_commands, &mut directory, events, waker);
                                tell_plugins(&directory, plugin_panels.as_ref(), !streamed);
                            }
                            // A retry or timeout may have retired the request. A late
                            // error belongs to the retired probe or file search.
                            Err(paseo_client::ClientError::Rpc { ref request_id, .. }
                                | paseo_client::ClientError::InvalidResponse { ref request_id, .. })
                                if request_id.starts_with(crate::diagnostics::REQUEST_PREFIX)
                                    || request_id.starts_with(FILE_SEARCH_PREFIX) => {}
                            Err(ref error) if directory.reject_setup_run(error, waker) => {}
                            Err(ref error) if sidebar.reject_project_request(error) => waker(),
                            Err(error) => match track_requests.rejection(error).or_else(|error| {
                                if let paseo_client::ClientError::Rpc { request_id, .. }
                                    | paseo_client::ClientError::InvalidResponse { request_id, .. } = &error
                                {
                                    if directory.project_list_request.as_ref() == Some(request_id) {
                                        directory.project_list_request = None;
                                        directory.projects.cursor = None;
                                        for update in std::mem::take(&mut directory.pending_projects) {
                                            directory.apply_project_update(update);
                                        }
                                        emit_projects(&mut directory, events, waker);
                                        if directory.ready() {
                                            emit_directory(&mut directory, events, waker);
                                        }
                                    }
                                    if let Some((agent_id, message_id)) = queue.reject(request_id) {
                                        return Ok(BridgeEvent::QueueWithdrawalFailed {
                                            server_id: None,
                                            agent_id,
                                            message_id,
                                            error: Some(error.to_string()),
                                        });
                                    }
                                }
                                sidebar_rejection(lang.get(), &mut sidebar, error)
                            }) {
                                Ok(event) => {
                                    if matches!(event, BridgeEvent::UsageFailed { .. }) {
                                        usage_due = Some(time::Instant::now() + USAGE_RETRY_INTERVAL);
                                    }
                                    if !emit(events, waker, event) {
                                        break 'connected LoopExit::Shutdown;
                                    }
                                }
                                Err(error) => match event_stream_error(&directory, &mut live, error) {
                                    EventStreamError::Ignored => {}
                                    EventStreamError::SubscriptionFallback => {
                                        live.request_visible_history(viewed, &timeline_commands, &mut directory, events, waker);
                                    }
                                    EventStreamError::Rejected {
                                        event,
                                        subscription,
                                    } => {
                                        // A rejected bootstrap subscription is retried on this connection;
                                        // the other directory and the connection stay as they are.
                                        if let Some(kind) = subscription {
                                            directory.schedule_retry(kind, time::Instant::now());
                                        }
                                        if !emit(events, waker, *event) {
                                            break 'connected LoopExit::Shutdown;
                                        }
                                    }
                                    EventStreamError::Lost(reason) => {
                                        break 'connected LoopExit::Disconnected(reason);
                                    }
                                },
                            },
                        }
                    }
                    () = directory_retry_due(usage_due) => {
                        usage_due = Some(time::Instant::now() + USAGE_POLL_INTERVAL);
                        if !sidebar.usage_pending()
                            && let Err(error) = events_client.send(sidebar.usage_request(false)).await
                        {
                            break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                        }
                    }
                    Some(_) = cache.host_tasks.join_next() => {}
                    Some(finished) = import_listings.join_next() => {
                        match finished {
                            Ok(event) => {
                                if !emit(events, waker, event) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            Err(error) => break 'connected LoopExit::Disconnected(trf(lang.get(), "インポート対象の一覧を取得できませんでした: {0}", &[&error.to_string()])),
                        }
                    }
                    Some(finished) = schedule_tasks.join_next() => {
                        match finished {
                            Ok(event) => {
                                if !emit(events, waker, event) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            Err(error) => break 'connected LoopExit::Disconnected(trf(lang.get(), "スケジュールの処理に失敗しました: {0}", &[&error.to_string()])),
                        }
                    }
                    Some(finished) = checkout_tasks.join_next() => {
                        let completions = match finished {
                            Ok(Ok(payload)) => {
                                let reply = SessionOutboundMessage::CheckoutStatusResponse { payload };
                                let Some(status) = sidebar.checkout_status(&reply) else {
                                    continue 'connected;
                                };
                                if directory.update_checkout(status) && directory.ready()
                                    && !emit_directory(&mut directory, events, waker)
                                {
                                    break 'connected LoopExit::Shutdown;
                                }
                                sidebar.finish_commit(&status.cwd)
                            }
                            Ok(Err(id)) => sidebar.checkout_rejected(&id),
                            Err(error) => break 'connected LoopExit::Disconnected(trf(lang.get(), "チェックアウト処理に失敗しました: {0}", &[&error.to_string()])),
                        };
                        for event in completions {
                            if !emit(events, waker, event) {
                                break 'connected LoopExit::Shutdown;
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
                        if let Some(ControlEvent::FetchFailed { agent_id, .. }) = &control_event {
                            directory.note_read_done(agent_id);
                        }
                        match control_event {
                            Some(ControlEvent::File(event)) => {
                                if let Some(reply) = &file_events {
                                    reply.clone().send(*event);
                                    waker();
                                }
                            }
                            Some(ControlEvent::ArchivedTimeline(agent_id, reply, result)) => {
                                // Project the snapshot without recording live subscription cursors.
                                reply.send(result.map(|history| ArchivedTimelinePage {
                                    reset: history.reset,
                                    entries: history.rows.into_iter()
                                        .map(|row| projected_timeline_entry(&mut directory, &agent_id, row))
                                        .collect(),
                                    start_cursor: history.start_cursor,
                                    has_older: history.has_older,
                                }));
                                waker();
                            }
                            Some(ControlEvent::Window(request, result)) => {
                                if !request.still_current(&directory.shown) {
                                    continue 'connected;
                                }
                                let result = result.and_then(|history| navigation::window(&mut directory, &request, history));
                                if !emit(events, waker, BridgeEvent::TimelineWindowFinished {
                                    agent_id: request.agent_id, request_id: request.request_id, result,
                                }) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            Some(ControlEvent::Older(request, result)) => {
                                let agent_id = request.agent_id.clone();
                                if older_reads.get(&agent_id) != Some(&request) {
                                    continue 'connected;
                                }
                                older_reads.remove(&agent_id);
                                if !request.still_current(&directory.shown) {
                                    continue 'connected;
                                }
                                // Never feed a backward page into the contiguous forward watermark.
                                let older_request = Some(request.request_id);
                                let event = match result {
                                    Ok(history) if history.reset || history.epoch.as_ref() != Some(&request.cursor.epoch) => {
                                        if !refetch_replaced_timeline(&mut directory, &timeline_commands, &mut live.requested, agent_id, events, waker) {
                                            break 'connected LoopExit::Shutdown;
                                        }
                                        continue 'connected;
                                    }
                                    Ok(history) => BridgeEvent::AgentTimelineHistory {
                                        epoch: history.epoch,
                                        retirements: history.retirements,
                                        active_segment_start_seq: history.active_segment_start_seq,
                                        entries: history.rows.into_iter().map(|row| historical_timeline_entry(&mut directory, &agent_id, row)).collect(),
                                        agent_id, older_request, start_cursor: history.start_cursor, has_older: history.has_older,
                                    },
                                    Err(_) => BridgeEvent::AgentTimelineFailed { agent_id, older_request },
                                };
                                if !emit(events, waker, event) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            Some(ControlEvent::Fetched(fetch)) => {
                                let ControlFetch {
                                    agent_id,
                                    generation,
                                    snapshot,
                                    project,
                                    history,
                                    history_error,
                                } = *fetch;
                                // Keep the pinned cursor until the last overlapping read succeeds.
                                let read = directory.note_read_done(&agent_id);
                                let last_read = !directory.reads_in_flight.contains_key(&agent_id);
                                if generation != directory.shown.generation(&agent_id) {
                                    // Read before the agent's timeline was replaced; the refetch that
                                    // followed the replacement answers instead.
                                    continue 'connected;
                                }
                                if !directory.agents.contains_key(&agent_id) {
                                    // The agent left the directory (e.g. archived) after this read was
                                    // sent. Upstream still answers exact-id reads of archived agents;
                                    // their snapshot must not list the agent again. The directory
                                    // subscription alone decides membership; a later listing reads the
                                    // history again.
                                    live.requested.remove(&agent_id);
                                    continue 'connected;
                                }
                                let new_epoch = history.epoch.clone().filter(|epoch| {
                                    directory.shown.accept_history_epoch(&agent_id, epoch)
                                });
                                if new_epoch.is_some() || history.replacement.is_some() {
                                    older_reads.remove(&agent_id);
                                }
                                if let Some(epoch) = new_epoch {
                                    // The shown rows were retired while this bridge was not following the
                                    // timeline (unselected or disconnected): replace them with this read.
                                    // Live rows of the new epoch that arrived after the host took this
                                    // read are not in it, so they stay.
                                    if let Some(positions) =
                                        directory.seen_stream_positions.get_mut(&agent_id)
                                    {
                                        positions.retain(|(seen, _)| *seen == epoch);
                                    }
                                    if !emit(
                                        events,
                                        waker,
                                        BridgeEvent::AgentTimelineReset {
                                            agent_id: agent_id.clone(),
                                            keep_epoch: Some(epoch),
                                            keep_after: None,
                                        },
                                    ) {
                                        break 'connected LoopExit::Shutdown;
                                    }
                                } else if let (Some(epoch), Some(replacement)) =
                                    (history.epoch.as_deref(), history.replacement.as_ref())
                                {
                                    directory.shown.restart_end(&agent_id);
                                    let (keep_epoch, through) = match *replacement {
                                        HistoryReplacement::Gap(cursor) => (Some(epoch.to_owned()), cursor),
                                        HistoryReplacement::Rollback(end) => {
                                            read.rollback(&mut directory, &agent_id, epoch, end);
                                            (None, end)
                                        }
                                    };
                                    if !emit(
                                        events,
                                        waker,
                                        BridgeEvent::AgentTimelineReset {
                                            agent_id: agent_id.clone(),
                                            keep_epoch,
                                            keep_after: Some(through),
                                        },
                                    ) {
                                        break 'connected LoopExit::Shutdown;
                                    }
                                }
                                if history_error.is_none() && last_read {
                                    directory.shown.finish_catch_up(&agent_id);
                                }
                                let covered = history
                                    .covered_through()
                                    .map(|(epoch, through)| (epoch.to_owned(), through));
                                if let Some(epoch) = history.epoch.as_deref() {
                                    directory.shown.note_history_seq(
                                        &agent_id, epoch, covered.as_ref().map_or(0, |(_, end)| *end),
                                    );
                                }
                                let entries: Vec<TimelineEntry> = history
                                    .rows
                                    .into_iter()
                                    .map(|row| historical_timeline_entry(&mut directory, &agent_id, row))
                                    .collect();
                                // The agent is listed (checked above), so the directory subscription has
                                // delivered every update since: the snapshot read before this history is
                                // never newer and must not replace e.g. a permission requested meanwhile.
                                // It only fills in a placement the directory entry lacks.
                                drop(snapshot);
                                if let Some(record) = directory.agents.get_mut(&agent_id)
                                    && record.project.is_none()
                                {
                                    record.project = project;
                                }
                                if !emit_directory(&mut directory, events, waker) {
                                    break 'connected LoopExit::Shutdown;
                                }
                                let event = if history_error.is_some() {
                                    BridgeEvent::AgentTimelineFailed { agent_id: agent_id.clone(), older_request: None }
                                } else {
                                    // Empty success is significant: it ends the initial loading state.
                                    BridgeEvent::AgentTimelineHistory {
                                        epoch: history.epoch,
                                        retirements: history.retirements,
                                        active_segment_start_seq: history.active_segment_start_seq,
                                        agent_id: agent_id.clone(), entries, start_cursor: history.start_cursor,
                                        has_older: history.has_older, older_request: None,
                                    }
                                };
                                if !emit(events, waker, event) {
                                    break 'connected LoopExit::Shutdown;
                                }
                                if let Some((epoch, through)) = covered {
                                    // Live rows buffered during bootstrap that this read already shows
                                    // (perhaps projected, e.g. a completed tool call over its running
                                    // row) would replace the newer history rows.
                                    drop_covered_pending_timeline(
                                        &mut directory,
                                        &agent_id,
                                        &epoch,
                                        through,
                                    );
                                }
                                flush_pending_timeline(&mut directory, &agent_id, events, waker);
                            }
                            Some(ControlEvent::FetchFailed { agent_id, generation }) => {
                                if directory.shown.generation(&agent_id) == generation {
                                    emit(events, waker, BridgeEvent::AgentTimelineFailed { agent_id, older_request: None });
                                }
                            }
                            Some(ControlEvent::Failed { agent_id, kind, message }) => {
                                live.requested.remove(&agent_id);
                                let _ = emit(
                                    events,
                                    waker,
                                    agent_failure_event(lang.get(), &agent_id, kind, &message),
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
                                    let descriptions = plugins.iter().filter_map(|plugin| {
                                        Some((plugin.id.as_str().to_owned(), plugin.description.clone()?))
                                    }).collect();
                                    emit(events, waker, BridgeEvent::PluginGallery(PluginGalleryUpdate::Descriptions(descriptions)));
                                    if plugins.is_empty() {
                                        emit(events, waker, BridgeEvent::PluginGallery(PluginGalleryUpdate::Clients(BTreeSet::new())));
                                    }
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
                                emit(events, waker, BridgeEvent::PluginListUnavailable);
                                if !emit(
                                    events,
                                    waker,
                                    BridgeEvent::Error {
                                        title: tr(lang.get(), "プラグイン一覧を取得できません").to_owned(),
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
                            Some(ControlEvent::RefetchTimeline(agent_id)) => {
                                if !refetch_replaced_timeline(&mut directory, &timeline_commands, &mut live.requested, agent_id, events, waker) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            Some(ControlEvent::Emit(event)) => {
                                match &*event {
                                    BridgeEvent::ProvidersLoaded { hash, .. } => directory.provider_icon_hash.clone_from(hash),
                                    BridgeEvent::ProviderIconsHydrated { hash, .. } => directory.provider_icon_hash = Some(hash.clone()),
                                    BridgeEvent::AgentCreated { workspace_id, draft_id, .. }
                                    | BridgeEvent::AgentCreateFailed { workspace_id, draft_id, .. }
                                        if directory.creating.remove(&(workspace_id.clone(), draft_id.clone())).is_some() =>
                                    {
                                        show_creation(&mut directory, plugin_panels.as_ref(), events, waker);
                                    }
                                    _ => {}
                                }
                                if !emit(events, waker, *event) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            Some(ControlEvent::ControlClosed) => {
                                break 'connected LoopExit::Disconnected(
                                    tr(lang.get(), "デーモンが制御用の接続を閉じました").to_owned(),
                                );
                            }
                            Some(ControlEvent::ComposerClosed) => {
                                break 'connected LoopExit::Disconnected(
                                    tr(lang.get(), "デーモンがメッセージ作成用の接続を閉じました").to_owned(),
                                );
                            }
                            None => {
                                control_events_open = false;
                            }
                        }
                    }
                    () = directory_retry_due(directory.next_retry_due()) => {
                        for kind in directory.take_due_retries(time::Instant::now()) {
                            match send_subscription(&mut events_client, kind).await {
                                Ok(subscription) => directory.replace_subscription(kind, subscription),
                                Err(error) => {
                                    break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                }
                            }
                        }
                    }
                    _ = command_tick.tick() => {
                        if let Some(probe) = diagnostics.as_mut() {
                            let elapsed = probe.started.elapsed();
                            while let Some(event) = probe.expire(elapsed) {
                                if !emit(events, waker, event) {
                                    break 'connected LoopExit::Shutdown;
                                }
                            }
                            if !probe.ping_pending && !probe.report_pending {
                                diagnostics = None;
                            }
                        }
                        if let Some(search) = file_search.take_if(|search| time::Instant::now() >= search.deadline) {
                            search.reply.send(Err(tr(lang.get(), "ファイル検索がタイムアウトしました").into()));
                            waker();
                        }
                        directory.expire_setup_runs(time::Instant::now(), waker);
                        for event in track_requests.expire(time::Instant::now()) {
                            if !emit(events, waker, BridgeEvent::Track(event)) {
                                break 'connected LoopExit::Shutdown;
                            }
                        }
                        if live.expired(time::Instant::now()) || queue.expired(time::Instant::now()) {
                            break 'connected LoopExit::Disconnected(tr(lang.get(), "デーモンの購読がタイムアウトしました").to_owned());
                        }
                        if let Some(message) = sidebar.labels.as_mut().and_then(LabelSubscription::retry)
                            && let Err(error) = events_client.send(message).await
                        {
                            break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                        }
                        loop {
                            match commands.try_recv() {
                                Ok(BridgeCommand::Schedule(server_id, request)) => {
                                    if !routed
                                        && server_id == checkout_connector.manager_id
                                        && !matches!(request, ScheduleRequest::RunNow(_) | ScheduleRequest::Metadata(_))
                                    {
                                        queue_control_request(lang.get(), &control_commands, ControlCommand::Schedule(server_id, request), events, waker);
                                    } else {
                                        // A routed request, or the manager while another host is shown,
                                        // must not hold the displayed session's control socket.
                                        schedule_tasks.spawn(schedule_host::dispatch(checkout_connector.clone(), server_id, request));
                                    }
                                }
                                Ok(BridgeCommand::SelectHost { server_id, request_id }) => {
                                    let target = host_selection_target(
                                        &server_id,
                                        Some(checkout_connector.manager_id.as_str()),
                                    );
                                    if target == cache.active_host {
                                        let active_host = cache.active_host.clone();
                                        let _ = emit(
                                            events,
                                            waker,
                                            BridgeEvent::SelectHostFinished {
                                                request_id,
                                                result: Ok(()),
                                                active_host,
                                            },
                                        );
                                        continue;
                                    }
                                    if let Some(host) = &target {
                                        let known = known_hosts
                                            .lock()
                                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                                            .clone();
                                        let rejected = known.is_some_and(|hosts| {
                                            !hosts.iter().any(|entry| {
                                                entry.enabled
                                                    && entry.status == paseo_protocol::HostStatus::Online
                                                    && entry.server_id.as_option().is_some_and(|server| server == host)
                                            })
                                        });
                                        if rejected {
                                            let message = tr(
                                                lang.get(),
                                                "選択したホストに接続できません",
                                            )
                                            .to_owned();
                                            let _ = emit(
                                                events,
                                                waker,
                                                BridgeEvent::Error {
                                                    title: tr(lang.get(), "ホストに接続できません").to_owned(),
                                                    message: message.clone(),
                                                },
                                            );
                                            let _ = emit(
                                                events,
                                                waker,
                                                BridgeEvent::SelectHostFinished {
                                                    request_id,
                                                    result: Err(message),
                                                    active_host: cache.active_host.clone(),
                                                },
                                            );
                                            continue;
                                        }
                                    }
                                    if cache.active_host != target {
                                        // The next host has its own agents; never subscribe to the old one's.
                                        *viewed = ViewedAgents::default();
                                    }
                                    cache.pending_select = Some(PendingSelect {
                                        request_id,
                                        previous_host: cache.active_host.clone(),
                                    });
                                    cache.active_host = target;
                                    break 'connected LoopExit::SwitchHost;
                                }
                                // The manager took this client meanwhile.
                                Ok(BridgeCommand::SignIn(_)) => {}
                                Ok(BridgeCommand::SetBrowserHost(enabled)) => {
                                    if let Some(message) = browser_host.set_enabled(enabled)
                                        && let Err(error) = events_client.send(message).await
                                    {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::BrowserAutomationResponse(response)) => {
                                    if let Some(message) = browser_host.response(response)
                                        && let Err(error) = events_client.send(message).await
                                    {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::WatchFiles(reply)) => file_events = Some(reply),
                                Ok(BridgeCommand::File(request)) => {
                                    if let Err(error) = control_commands.try_send(ControlCommand::File(request))
                                        && let ControlCommand::File(request) = error.into_inner()
                                        && let Some(reply) = &file_events
                                    {
                                        reply.clone().send(request.reply(Err(tr(lang.get(), "デーモンのコマンドキューがいっぱいです").into())));
                                        waker();
                                    }
                                }
                                Ok(command @ (BridgeCommand::ExplorerList { .. }
                                    | BridgeCommand::ExplorerChanges { .. }
                                    | BridgeCommand::ExplorerChangesUnsubscribe { .. }
                                    | BridgeCommand::ExplorerSearch { .. }
                                    | BridgeCommand::ExplorerCreate { .. }
                                    | BridgeCommand::ExplorerRename { .. }
                                    | BridgeCommand::ExplorerDownload { .. }
                                    | BridgeCommand::ExplorerDuplicate { .. }
                                    | BridgeCommand::ExplorerDiscard { .. }
        | BridgeCommand::ExplorerPullRequest { .. }
                    | BridgeCommand::ExplorerDelete { .. })) => {
                                    queue_control_request(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::Explorer(Box::new(command)),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::RestartDaemon { server_id, kill_terminals }) if server_id == checkout_connector.manager_id => {
                                    // Keep the acknowledgement ordered before any subsequent handshake.
                                    if cache.daemon.owned.is_none() {
                                        cache.daemon.suppress_start_until = Some(time::Instant::now() + Duration::from_secs(60));
                                    }
                                    let result = restart_host(&checkout_connector, &server_id, kill_terminals).await;
                                    emit(events, waker, BridgeEvent::DaemonRestart { server_id, result });
                                }
                                Ok(command @ (BridgeCommand::UpdateDaemon { .. } | BridgeCommand::RestartDaemon { .. } | BridgeCommand::ConfirmRestart { .. }
                                    | BridgeCommand::HostProjectRename { .. } | BridgeCommand::HostProjectInspect { .. } | BridgeCommand::HostProjectRemove { .. } | BridgeCommand::HostProjectConfigRead { .. } | BridgeCommand::HostProjectConfigWrite { .. }
                                    | BridgeCommand::HostPluginInstallSource { .. } | BridgeCommand::HostPluginRemove { .. } | BridgeCommand::HostPluginUpdatePreview { .. } | BridgeCommand::HostPluginUpdateApply { .. }
                                    | BridgeCommand::SetHostDaemonConfig { .. } | BridgeCommand::FetchHostRemoteData { .. } | BridgeCommand::FetchHostWorkspaceDirectory { .. } | BridgeCommand::FetchRemoteSettings { .. } | BridgeCommand::SetRemotePluginsEnabled { .. }
                                    | BridgeCommand::SetHostDaemonPassword { .. } | BridgeCommand::ChangeHostAccess { .. } | BridgeCommand::InviteToHost { .. } | BridgeCommand::SaveHostProfile { .. } | BridgeCommand::SetHostTailscale { .. } | BridgeCommand::McpServer { .. }
                                    | BridgeCommand::FetchHostProviders { .. }
                                    | BridgeCommand::FetchHostProviderControls { .. }
                                    | BridgeCommand::AddConnectedHost { .. } | BridgeCommand::UpdateConnectedHost { .. }
                                    | BridgeCommand::RemoveConnectedHost { .. }
                                    | BridgeCommand::RefreshHostProvider { .. } | BridgeCommand::PatchHostProviders { .. })) => {
                                    // A long update must not block the event stream or control socket.
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let event = match command {
                                            BridgeCommand::RestartDaemon { server_id, kill_terminals } => {
                                                let result = restart_host(&connector, &server_id, kill_terminals).await;
                                                BridgeEvent::DaemonRestart { server_id, result }
                                            }
                                            BridgeCommand::ConfirmRestart { server_id } => {
                                                let result = host_settings::confirm_restart(&connector, &server_id).await;
                                                BridgeEvent::RestartConfirmed { server_id, result }
                                            }
                                            BridgeCommand::UpdateDaemon { server_id } => {
                                                let result = update_host(&connector, &server_id, |phase| {
                                                    emit(&events, &waker, BridgeEvent::DaemonUpdateProgress {
                                                        server_id: server_id.clone(), phase,
                                                    });
                                                }).await;
                                                BridgeEvent::DaemonUpdate { server_id, result }
                                            }
                                            command => settings_command(&connector, command).await,
                                        };
                                        emit(&events, &waker, event);
                                    });
                                }
                                Ok(BridgeCommand::Terminal(command)) => terminals.command(command),
                                Ok(BridgeCommand::Track(command)) => {
                                    if matches!(command, TrackCommand::Detach { .. })
                                        && !tracks::supports_detach(&events_client)
                                    {
                                        let _ = emit(events, waker, BridgeEvent::Track(TrackEvent::Finished {
                                            command,
                                            error: Some(tr(lang.get(), "このホストは切り離しに対応していません").into()),
                                        }));
                                        continue;
                                    }
                                    let request = track_requests.start(command);
                                    if let Err(error) = events_client.send(request).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(command @ (BridgeCommand::WithdrawQueued { .. } | BridgeCommand::PromoteQueued { .. })) => {
                                    let remote = matches!(
                                        &command,
                                        BridgeCommand::WithdrawQueued { server_id: Some(_), .. }
                                            | BridgeCommand::PromoteQueued { server_id: Some(_), .. }
                                    );
                                    if remote {
                                        remote_agent_live.queue_command(command);
                                    } else if queue_supported && let Err(error) = events_client.send(queue.action(command)).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::SyncQueue { server_id, agent_id }) => {
                                    if server_id.is_some() {
                                        remote_agent_live.queue_command(BridgeCommand::SyncQueue {
                                            server_id,
                                            agent_id,
                                        });
                                    } else if queue_supported && viewed.focused.as_ref() == Some(&agent_id)
                                        && let Err(error) = queue.select(&mut events_client, &mut live, Some(&agent_id)).await
                                    {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::FetchTimelineWindow { agent_id, cursor, request_id }) => {
                                    let generation = directory.shown.generation(&agent_id);
                                    let request = OlderRequest { agent_id: agent_id.clone(), cursor, generation, request_id };
                                    let error = if !request.still_current(&directory.shown) {
                                        "History changed; search again"
                                    } else if timeline_commands.try_send(TimelineCommand::Window(request)).is_err() {
                                        tr(lang.get(), "デーモンのコマンドキューがいっぱいです")
                                    } else {
                                        continue;
                                    };
                                    emit(events, waker, BridgeEvent::TimelineWindowFinished {
                                        agent_id, request_id, result: Err(error.into()),
                                    });
                                }
                                Ok(BridgeCommand::SearchTimeline { agent_id, query, cursor, request_id }) => {
                                    if timeline_commands.try_send(TimelineCommand::Search {
                                        agent_id: agent_id.clone(), request_id, query, cursor,
                                    }).is_err() {
                                        emit(events, waker, BridgeEvent::TimelineSearchFinished {
                                            agent_id, request_id, result: Err(tr(lang.get(), "デーモンのコマンドキューがいっぱいです").into()),
                                        });
                                    }
                                }
                                Ok(BridgeCommand::ListTimelinePrompts { agent_id, request_id }) => {
                                    if timeline_commands.try_send(TimelineCommand::Prompts {
                                        agent_id: agent_id.clone(), request_id,
                                    }).is_err() {
                                        emit(events, waker, BridgeEvent::TimelinePromptsFinished {
                                            agent_id, request_id, result: None,
                                        });
                                    }
                                }
                                Ok(BridgeCommand::FetchOlderTimeline { agent_id, cursor, request_id }) => {
                                    let generation = directory.shown.generation(&agent_id);
                                    let request = OlderRequest { agent_id: agent_id.clone(), cursor, generation, request_id };
                                    if directory.shown.epochs.get(&agent_id) == Some(&request.cursor.epoch)
                                        && older_reads.get(&agent_id).is_none_or(|read| read.generation != generation)
                                        && timeline_commands.try_send(TimelineCommand::Older(request.clone())).is_ok()
                                    {
                                        older_reads.insert(agent_id, request);
                                    } else {
                                        emit(events, waker, BridgeEvent::AgentTimelineFailed { agent_id, older_request: Some(request_id) });
                                    }
                                }
                                Ok(BridgeCommand::SaveTimeline { server_id, timeline }) => {
                                    if server_id == directory.server_id
                                        && let Some(folder) = directory.saved_timelines.clone()
                                    {
                                        tokio::task::spawn_blocking(move || timeline_cache::save(&folder, &timeline));
                                    }
                                }
                                Ok(BridgeCommand::RetryTimeline { agent_id }) => {
                                    if can_retry_timeline(viewed, &directory, &live, &agent_id) {
                                        live.requested.remove(&agent_id);
                                        live.confirmed.remove(&agent_id);
                                        request_agent_fetch(&timeline_commands, &mut directory, &agent_id, &mut live, events, waker);
                                    } else {
                                        emit(events, waker, BridgeEvent::AgentTimelineFailed { agent_id, older_request: None });
                                    }
                                }
                                Ok(command @ (BridgeCommand::SelectAgent { .. } | BridgeCommand::DeselectAgent | BridgeCommand::ViewAgents(_))) => {
                                    *viewed = ViewedAgents::from_command(command);
                                    // A -> B -> A may supersede B before the host accepted it.
                                    // Keep reads only for continuously visible agents.
                                    live.requested.retain(|id, _| viewed.visible.contains(id));
                                    let focused = viewed.focused.as_deref();
                                    if queue_supported && queue.selected() != focused
                                        && let Err(error) = queue.select(&mut events_client, &mut live, focused).await
                                    {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                    // The host can then say that the saved rows are current.
                                    directory.restore_timelines(viewed, events, waker);
                                    if let Some(message) = live.subscribe_timeline(&events_client, &directory.shown, viewed)
                                        && let Err(error) = events_client.send(message).await
                                    {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                    live.request_visible_history(viewed, &timeline_commands, &mut directory, events, waker);
                                }
                                Ok(BridgeCommand::SendPrompt { agent_id, text }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::SendMessage(Box::new(OutgoingMessage {
                                            send_id: None,
                                            dispatch: Default::default(),
                                            message_id: crate::composer::client_message_id(),
                                            agent_id,
                                            text,
                                            behavior: SendBehavior::Steer,
                                            images: Vec::new(),
                                            switch: None,
                                            attachments: Vec::new(),
                                        })),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::SendMessage(message)) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::SendMessage(message),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::CreateAgent(request)) => {
                                    if !directory_members(&directory).any(|(workspace, _)| workspace == request.workspace_id) {
                                        let draft = (request.workspace_id.clone(), request.draft_id.clone());
                                        directory.creating.insert(draft, crate::locale_time::iso8601_now());
                                        show_creation(&mut directory, plugin_panels.as_ref(), events, waker);
                                    }
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::CreateAgent(request, None),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::CreateForkAgent(request, setup)) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::CreateAgent(request, Some(setup)),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::Heartbeat(payload)) => {
                                    cache.last_heartbeat = Some(payload.clone());
                                    if let Some(tx) = &manager_heartbeat_tx {
                                        let _ = tx.send(manager_heartbeat(&payload));
                                    }
                                    if let Err(error) = events_client.send_client_heartbeat(payload).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::RemoteHeartbeat { server_id, payload }) => {
                                    remote_heartbeats.update(server_id, payload);
                                }
                                Ok(BridgeCommand::ClearAgentAttention(id)) => {
                                    queue_composer_command(lang.get(), &composer_commands, ComposerCommand::ClearAgentAttention(id), events, waker);
                                }
                                Ok(BridgeCommand::Rewind { agent_id, message_id, mode }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::Rewind { agent_id, message_id, mode },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::ForkContext { request_id, agent_id, boundary_cursor, boundary_message_id }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::ForkContext { request_id, agent_id, boundary_cursor, boundary_message_id },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::SetAgentConfig {
                                    agent_id,
                                    provider,
                                    seq,
                                    change,
                                }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::SetAgentConfig {
                                            agent_id,
                                            provider,
                                            seq,
                                            change,
                                        },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::DirectorySuggestions(request)) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::DirectorySuggestions(request),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::SearchAttachments(r)) => queue_composer_command(lang.get(), &composer_commands, ComposerCommand::SearchAttachments(r), events, waker),
                                Ok(BridgeCommand::ListCommands(request)) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::ListCommands(request),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::FetchMarkdownImage(request)) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::FetchMarkdownImage(request, waker.clone()),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::FetchMessageImage { server_id, path }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::FetchMessageImage { server_id, path },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::UploadFile {
                                    attachment_id,
                                    path,
                                    file_name,
                                    mime_type,
                                }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::UploadFile {
                                            attachment_id,
                                            path,
                                            file_name,
                                            mime_type,
                                        },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::FetchProviders { cwd, generation, if_none_match }) => {
                                    queue_control_request(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::FetchProviders { cwd, generation, cached_hash: if_none_match, icon_hash: directory.provider_icon_hash.clone() },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::FetchDraftControls(query)) => {
                                    queue_control_request(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::FetchDraftControls(query),
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::ArchiveAgents(ids)) => archive_batches.push_back(ids),
                                Ok(BridgeCommand::RenameAgent { agent_id, name }) => {
                                    if control_commands.try_send(ControlCommand::RenameAgent(agent_id, name)).is_err() {
                                        let _ = emit(events, waker, tab_error(tr(lang.get(), "名前の変更要求を送信できません").into()));
                                    }
                                }
                                Ok(BridgeCommand::InterruptAgent { agent_id }) => {
                                    if control_commands
                                        .try_send(ControlCommand::InterruptAgent { agent_id: agent_id.clone() })
                                        .is_err()
                                    {
                                        let _ = emit(events, waker, BridgeEvent::InterruptFailed { agent_id });
                                        let _ = emit(
                                            events,
                                            waker,
                                            BridgeEvent::Error {
                                                title: tr(lang.get(), "中断要求を送信できませんでした").to_owned(),
                                                message: tr(lang.get(), "デーモンのコマンドキューがいっぱいです").to_owned(),
                                            },
                                        );
                                    }
                                }
                                Ok(BridgeCommand::RespondPermission {
                                    agent_id,
                                    permission_id,
                                    response,
                                }) => {
                                    if control_commands
                                        .try_send(ControlCommand::RespondPermission {
                                            agent_id: agent_id.clone(),
                                            permission_id: permission_id.clone(),
                                            response,
                                        })
                                        .is_err()
                                    {
                                        let _ = emit(
                                            events,
                                            waker,
                                            BridgeEvent::PermissionResponseFailed {
                                                agent_id,
                                                permission_id,
                                            },
                                        );
                                    }
                                }
                                Ok(BridgeCommand::SetPluginApprovals { server_id, allowed, bypass }) => {
                                    if server_id == checkout_connector.manager_id && let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::SetPluginApprovals { allowed, bypass });
                                    }
                                }
                                Ok(BridgeCommand::RunHostPlugins(wanted)) => plugin_hosts.sync(wanted),
                                Ok(BridgeCommand::RefreshPlugins) => {
                                    plugin_list_pending = true;
                                    queue_plugin_control_command(lang.get(), &control_commands, ControlCommand::LoadPluginSettings, "プラグイン設定が利用できません", events, waker);
                                }
                                Ok(BridgeCommand::InstallPlugin { source, enable_first }) => {
                                    queue_plugin_control_command(lang.get(), &control_commands, ControlCommand::InstallPlugin { source, enable_first }, "プラグインのインストール要求を送信できませんでした", events, waker);
                                }
                                Ok(BridgeCommand::SetPluginsEnabled { enabled }) => {
                                    queue_plugin_control_command(lang.get(), &control_commands, ControlCommand::SetPluginsEnabled { enabled }, "プラグインの設定変更要求を送信できませんでした", events, waker);
                                }
                                Ok(BridgeCommand::RemovePlugin { plugin_id }) => {
                                    queue_plugin_control_command(lang.get(), &control_commands, ControlCommand::RemovePlugin { plugin_id }, "プラグインの削除要求を送信できませんでした", events, waker);
                                }
                                Ok(BridgeCommand::EnablePlugin { plugin_id }) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::EnablePlugin { plugin_id },
                                        "プラグインの有効化要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::DisablePlugin { plugin_id }) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::DisablePlugin { plugin_id },
                                        "プラグインの無効化要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::ReloadPlugin { plugin_id }) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::ReloadPlugin { plugin_id },
                                        "プラグインの再読み込み要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::SetPluginRequired { plugin_id, required }) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::SetPluginRequired { plugin_id, required },
                                        "プラグインの設定変更要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::FetchPluginLogs { plugin_id }) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::FetchPluginLogs { plugin_id },
                                        "プラグインのログ取得要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::FetchPluginRegistryDetail { id }) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::FetchPluginRegistryDetail { id },
                                        "プラグインの詳細取得要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::PreviewPluginUpdates) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::PreviewPluginUpdates,
                                        "プラグインのアップデート確認要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::ApplyPluginUpdates { proposals }) => {
                                    queue_plugin_control_command(
                                        lang.get(),
                                        &control_commands,
                                        ControlCommand::ApplyPluginUpdates { proposals },
                                        "プラグインのアップデート要求を送信できませんでした",
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::PluginCompact(compact)) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::CompactChanged(compact));
                                    }
                                }
                                Ok(BridgeCommand::PluginNavigation { sidebar_visible, current_screen, hidden_items, sidebar_view }) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::NavigationChanged {
                                            sidebar_visible,
                                            current_screen,
                                            hidden_items,
                                            sidebar_view,
                                        });
                                    }
                                }
                                Ok(BridgeCommand::PluginTimelineRows(rows)) => {
                                    plugin_hosts.show_rows(rows.clone());
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::TimelineRows(rows));
                                    }
                                }
                                Ok(BridgeCommand::TransformTimeline(request)) => {
                                    let server_id = request.server_id.clone();
                                    let command = PluginPanelCommand::TransformTimeline(request);
                                    if plugin_hosts.runs(&server_id) {
                                        plugin_hosts.send(&server_id, command);
                                    } else if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(command);
                                    }
                                }
                                Ok(BridgeCommand::PluginWorkspaceInput {
                                    theme,
                                    host_label,
                                    workspace_id,
                                    workspace_name,
                                    open_panels,
                                }) => {
                                    // The UI replays this selection on reconnect and directory changes,
                                    // including workspaces without a selected agent or plugin panel.
                                    sidebar.select_checkout(directory.workspaces.get(&workspace_id));
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::WorkspaceChanged {
                                            theme,
                                            host_label,
                                            workspace_id,
                                            workspace_name,
                                            open_panels,
                                        });
                                    }
                                }
                                Ok(BridgeCommand::DispatchPluginUiEvent {
                                    plugin_id,
                                    panel_id,
                                    revision,
                                    handler_id,
                                    payload,
                                }) => {
                                    let (plugin, host) = crate::state::split_host_plugin(&plugin_id);
                                    let command = PluginPanelCommand::DispatchUiEvent {
                                        plugin_id: plugin.to_owned(),
                                        panel_id,
                                        revision,
                                        handler_id,
                                        payload,
                                    };
                                    if let Some(host) = host {
                                        plugin_hosts.send(host, command);
                                    } else if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(command);
                                    }
                                }
                                Ok(BridgeCommand::RunPluginSlashCommand { plugin_id, name, args, target }) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        let command = PluginCommandRef::Slash { name, args };
                                        supervisor.send(PluginPanelCommand::RunCommand { plugin_id, command, target });
                                    }
                                }
                                Ok(BridgeCommand::OpenPluginNotification { plugin_id, opened }) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::OpenNotification { plugin_id, opened });
                                    }
                                }
                                Ok(BridgeCommand::SelectPluginCommand { plugin_id, item_id, target }) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        let command = PluginCommandRef::Item(item_id);
                                        supervisor.send(PluginPanelCommand::RunCommand { plugin_id, command, target });
                                    }
                                }
                                Ok(BridgeCommand::RunPluginAction { run_id, plugin_id, action, surfaces, target }) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        let command = PluginCommandRef::Action { run_id, id: action, surfaces };
                                        supervisor.send(PluginPanelCommand::RunCommand { plugin_id, command, target });
                                    }
                                }
                                Ok(BridgeCommand::PressPluginComposerPill {
                                    plugin_id,
                                    pill_key,
                                    path,
                                }) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::PressComposerPill {
                                            plugin_id,
                                            pill_key,
                                            path,
                                        });
                                    }
                                }
                                Ok(BridgeCommand::PluginFilePanels(mounts)) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::FilePanelsChanged(mounts));
                                    }
                                }
                                Ok(BridgeCommand::PluginPanelTabClosed { plugin_id, tab }) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        let command = PluginPanelCommand::PanelTabClosed { plugin_id, tab };
                                        supervisor.send(command);
                                    }
                                }
                                Ok(BridgeCommand::ClosePluginSidebarPopover(plugin_id)) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        let command = PluginPanelCommand::CloseSidebarPopover { plugin_id };
                                        supervisor.send(command);
                                    }
                                }
                                Ok(BridgeCommand::PluginHtmlFrame { plugin_id, frame, event }) => {
                                    let (plugin, host) = crate::state::split_host_plugin(&plugin_id);
                                    let command = PluginPanelCommand::HtmlFrame {
                                        plugin_id: plugin.to_owned(),
                                        frame,
                                        event,
                                    };
                                    if let Some(host) = host {
                                        plugin_hosts.send(host, command);
                                    } else if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(command);
                                    }
                                }
                                Ok(BridgeCommand::PluginComposer(mount)) => {
                                    if let Some(supervisor) = &plugin_panels {
                                        supervisor.send(PluginPanelCommand::ComposerChanged(mount));
                                    }
                                }
                                Ok(BridgeCommand::WatchSetup(reply)) => {
                                    directory.setup_reply = Some(reply);
                                    for workspace in directory.workspaces.values() {
                                        directory.setup_descriptor(workspace, waker);
                                    }
                                }
                                Ok(BridgeCommand::Setup(command)) => {
                                    if let Some(message) = command.request(&events_client, &mut observed_setup, &mut directory, waker)
                                        && let Err(error) = events_client.send(message).await
                                    {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::WatchProjectHeaders(reply)) => {
                                    directory.headers = Some((reply, ProjectHeaders {
                                        host: directory.server_id.clone(),
                                        remove: events_client.supports_project_remove(),
                                        icons: events_client.supports_project_custom_icon(),
                                        ..Default::default()
                                    }));
                                    publish_headers(&mut directory, waker);
                                }
                                Ok(BridgeCommand::AddProject { action, reply }) => {
                                    let Some(message) = sidebar.add_project_request(action, reply) else {
                                        waker();
                                        continue;
                                    };
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::HostProjectIcon {server_id, project_id, action, reply}) => {
                                    let connector = checkout_connector.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        reply.send(host_projects::icon(&connector, &server_id, &project_id, action).await);
                                        waker();
                                    });
                                }
                                Ok(BridgeCommand::ProjectAction {project_id, action, reply}) => {
                                    let message = sidebar.project_request(project_id, action, reply);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::RemoveProject { project_id, force, reply }) => {
                                    if !events_client.supports_project_remove() {
                                        reply.send(Err(tr(lang.get(), "プロジェクトを削除するにはホストを更新してください。").to_owned().into()));
                                        continue;
                                    }
                                    let message = sidebar.remove_project_request(project_id, force, reply);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::FetchArchivedTimeline { agent_id, before, reply }) => {
                                    if let Err(error) = timeline_commands.try_send(TimelineCommand::Archived(agent_id, before, reply))
                                        && let TimelineCommand::Archived(_, _, reply) = error.into_inner() {
                                        reply.send(Err(tr(lang.get(), "デーモンのコマンドキューがいっぱいです").into()));
                                        waker();
                                    }
                                }
                                Ok(BridgeCommand::ListArchivedWorkspaces { query, include_background, reply }) => {
                                    if let Err(error) = control_commands.try_send(ControlCommand::ListArchivedWorkspaces(query, include_background, reply, waker.clone()))
                                        && let ControlCommand::ListArchivedWorkspaces(_, _, reply, _) = error.into_inner() {
                                        reply.send(Err(tr(lang.get(), "デーモンのコマンドキューがいっぱいです").into()));
                                        waker();
                                    }
                                }
                                Ok(BridgeCommand::RecoverWorkspace { workspace_id, reply }) => {
                                    if let Err(error) = control_commands.try_send(ControlCommand::RecoverWorkspace(workspace_id, reply, waker.clone()))
                                        && let ControlCommand::RecoverWorkspace(_, reply, _) = error.into_inner() {
                                        reply.send(Err(tr(lang.get(), "デーモンのコマンドキューがいっぱいです").into()));
                                        waker();
                                    }
                                }
                                Ok(BridgeCommand::Branch(query)) => {
                                    if let BranchQuery::PullRequests { query: text, reply, .. } = &query
                                        && !text.is_empty()
                                    {
                                        // A new edit replaces the UI's slot. Wait outside the control
                                        // worker so typing never holds up unrelated requests.
                                        let slot = Arc::downgrade(reply);
                                        let lang = lang.clone();
                                        let commands = control_commands.clone();
                                        let wake = waker.clone();
                                        tokio::spawn(async move {
                                            time::sleep(Duration::from_millis(180)).await;
                                            if slot.strong_count() > 1
                                                && let Err(error) = commands.try_send(ControlCommand::Branch(query, wake.clone()))
                                                && let ControlCommand::Branch(query, _) = error.into_inner() {
                                                query.reject(tr(lang.get(), "デーモンのコマンドキューがいっぱいです"));
                                                wake();
                                            }
                                        });
                                    } else if let Err(error) = control_commands.try_send(ControlCommand::Branch(query,waker.clone()))
                                        && let ControlCommand::Branch(query, _) = error.into_inner() {
                                        query.reject(tr(lang.get(), "デーモンのコマンドキューがいっぱいです"));
                                        waker();
                                    }
                                }
                                Ok(BridgeCommand::ListImportSessions { generation, options }) => {
                                    // Dropping the previous set aborts its scan and discards any queued
                                    // result. The connection owns the replacement, just like schedule runs.
                                    import_listings = JoinSet::new();
                                    let connector = checkout_connector.clone();
                                    import_listings.spawn(async move {
                                        let result = async {
                                            let mut client = connector.connect_displayed().await?;
                                            client.fetch_recent_provider_sessions(options).await
                                        }.await.map_err(|error| error.to_string());
                                        BridgeEvent::ImportSessionsListed { generation, result }
                                    });
                                }
                                Ok(BridgeCommand::ImportSession { generation, options }) => {
                                    if control_commands.try_send(ControlCommand::ImportSession { generation, options }).is_err() {
                                        emit(events, waker, BridgeEvent::SessionImported {
                                            generation,
                                            result: Err(tr(lang.get(), "デーモンのコマンドキューがいっぱいです").into()),
                                        });
                                    }
                                }
                                Ok(BridgeCommand::WorkspaceAction(action)) => {
                                    if !action.supported(&events_client) {
                                        let _ = emit(events, waker, action.reject(tr(lang.get(), "サポートされていないワークスペース操作です").to_owned(), lang.get()));
                                        continue;
                                    }
                                    let message = sidebar.action_request(action);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::SetWorkspacePinned {
                                    workspace_id,
                                    pinned,
                                }) => {
                                    if !workspace_actions::supports_pinning(&events_client) {
                                        let _ = emit(events, waker, BridgeEvent::WorkspacePinFinished {
                                            workspace_id, error: Some(tr(lang.get(), "ワークスペースのピン留めに対応していません").to_owned()),
                                        });
                                        continue;
                                    }
                                    let message = sidebar.pin_request(workspace_id, pinned);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(
                                            lang.get(),
                                            error,
                                        ));
                                    }
                                }
                                Ok(BridgeCommand::CreateWorkspace { project_id, path }) => {
                                    let message = sidebar.create_workspace_request(project_id, path);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(
                                            lang.get(),
                                            error,
                                        ));
                                    }
                                }
                                Ok(BridgeCommand::FetchRemoteAgent {
                                    server_id,
                                    agent_id,
                                    request_id,
                                    before,
                                }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let result =
                                            remote_agent_page(&connector, &server_id, &agent_id, before)
                                                .await;
                                        emit(
                                            &events,
                                            &waker,
                                            BridgeEvent::RemoteAgent {
                                                server_id,
                                                agent_id,
                                                request_id,
                                                result,
                                            },
                                        );
                                    });
                                }
                                Ok(BridgeCommand::SendRemoteMessage {
                                    server_id,
                                    agent_id,
                                    text,
                                    request_id,
                                    message_id,
                                    images,
                                    attachments,
                                    switch,
                                    behavior,
                                }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::RemoteSendMessage {
                                            server_id,
                                            agent_id,
                                            text,
                                            request_id,
                                            message_id,
                                            images,
                                            attachments,
                                            switch,
                                            behavior,
                                        },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::InterruptRemoteAgent {
                                    server_id,
                                    agent_id,
                                }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::RemoteInterrupt {
                                            server_id,
                                            agent_id,
                                        },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::FetchRemoteProviders {
                                    server_id,
                                    generation,
                                    if_none_match,
                                    cwd,
                                }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let event = match host_client(&connector, &server_id).await {
                                            Ok(mut client) => {
                                                let event = bridge_composer::fetch_providers(
                                                    &mut client,
                                                    cwd,
                                                    generation,
                                                    if_none_match,
                                                    None,
                                                )
                                                .await;
                                                client.completed();
                                                event
                                            }
                                            Err(message) => BridgeEvent::ProvidersFailed {
                                                generation,
                                                message,
                                            },
                                        };
                                        emit(&events, &waker, event);
                                    });
                                }
                                Ok(BridgeCommand::FetchRemoteAgentControls {
                                    server_id,
                                    agent_id,
                                    query,
                                    options,
                                }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let provider = query.provider.clone();
                                        let model = query.model.clone();
                                        let event = match host_client(&connector, &server_id).await {
                                            Ok(mut client) => {
                                                let controls = bridge_composer::remote_agent_controls(
                                                    &connector.lang,
                                                    &mut client,
                                                    query,
                                                    options,
                                                )
                                                .await;
                                                client.completed();
                                                match controls {
                                                    Ok(toggles) => {
                                                        BridgeEvent::RemoteAgentControlsLoaded {
                                                            server_id,
                                                            agent_id,
                                                            provider,
                                                            model,
                                                            toggles,
                                                        }
                                                    }
                                                    Err(_) => BridgeEvent::RemoteAgentControlsFailed {
                                                        server_id,
                                                        agent_id,
                                                        provider,
                                                        model,
                                                    },
                                                }
                                            }
                                            Err(_) => BridgeEvent::RemoteAgentControlsFailed {
                                                server_id,
                                                agent_id,
                                                provider,
                                                model,
                                            },
                                        };
                                        emit(&events, &waker, event);
                                    });
                                }
                                Ok(BridgeCommand::UploadRemoteFile {
                                    server_id,
                                    attachment_id,
                                    path,
                                    file_name,
                                    mime_type,
                                }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let event = match host_client(&connector, &server_id).await {
                                            Ok(mut client) => {
                                                let event = bridge_composer::upload_file(
                                                    &mut client,
                                                    attachment_id,
                                                    path,
                                                    file_name,
                                                    mime_type,
                                                    &connector.lang,
                                                )
                                                .await;
                                                client.completed();
                                                event
                                            }
                                            Err(message) => BridgeEvent::FileUploadFinished {
                                                attachment_id,
                                                result: Err(message),
                                            },
                                        };
                                        emit(&events, &waker, event);
                                    });
                                }
                                Ok(BridgeCommand::ListRemoteCommands { server_id, request }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let event = match host_client(&connector, &server_id).await {
                                            Ok(mut client) => {
                                                let event =
                                                    bridge_composer::list_commands(&mut client, request)
                                                        .await;
                                                client.completed();
                                                event
                                            }
                                            Err(_) => BridgeEvent::ListCommands {
                                                request_id: request.request_id,
                                                commands: None,
                                            },
                                        };
                                        emit(&events, &waker, event);
                                    });
                                }
                                Ok(BridgeCommand::RemoteDirectorySuggestions { server_id, request }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let event = match host_client(&connector, &server_id).await {
                                            Ok(mut client) => {
                                                let event = bridge_composer::directory_suggestions(
                                                    &mut client, request,
                                                )
                                                .await;
                                                client.completed();
                                                event
                                            }
                                            Err(_) => BridgeEvent::DirectorySuggestions {
                                                request_id: request.request_id,
                                                entries: Vec::new(),
                                            },
                                        };
                                        emit(&events, &waker, event);
                                    });
                                }
                                Ok(BridgeCommand::RemoteExplorerList {
                                    server_id,
                                    workspace,
                                    cwd,
                                    path,
                                    generation,
                                }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let result = match host_client(&connector, &server_id).await {
                                            Ok(mut client) => {
                                                let command = BridgeCommand::ExplorerList {
                                                    workspace: workspace.clone(),
                                                    cwd,
                                                    path: path.clone(),
                                                    generation,
                                                };
                                                let result = execute_explorer(
                                                    &mut client,
                                                    &command,
                                                    &connector.lang,
                                                )
                                                .await;
                                                client.completed();
                                                result
                                            }
                                            Err(message) => Err(message),
                                        };
                                        emit(
                                            &events,
                                            &waker,
                                            BridgeEvent::Explorer {
                                                workspace,
                                                path,
                                                generation,
                                                result,
                                            },
                                        );
                                    });
                                }
                                Ok(BridgeCommand::SetRemoteAgentConfig {
                                    server_id,
                                    agent_id,
                                    provider,
                                    seq,
                                    change,
                                }) => {
                                    queue_composer_command(
                                        lang.get(),
                                        &composer_commands,
                                        ComposerCommand::RemoteSetAgentConfig {
                                            server_id,
                                            agent_id,
                                            provider,
                                            seq,
                                            change,
                                        },
                                        events,
                                        waker,
                                    );
                                }
                                Ok(BridgeCommand::WatchRemoteAgent { server_id, agent_id }) => {
                                    remote_agent_live.watch(server_id, agent_id);
                                }
                                Ok(BridgeCommand::UnwatchRemoteAgent { server_id, agent_id }) => {
                                    remote_agent_live.unwatch(server_id, agent_id);
                                }
                                Ok(BridgeCommand::ClearRemoteAgentAttention { server_id, agent_id }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let result =
                                            remote_agent_attention_clear(&connector, &server_id, &agent_id)
                                                .await;
                                        emit(
                                            &events,
                                            &waker,
                                            BridgeEvent::RemoteAttentionCleared {
                                                server_id,
                                                agent_id,
                                                result,
                                            },
                                        );
                                    });
                                }
                                Ok(BridgeCommand::RespondRemotePermission {
                                    server_id,
                                    agent_id,
                                    permission_id,
                                    response,
                                }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let result = remote_respond_permission(
                                            &connector,
                                            &server_id,
                                            &agent_id,
                                            &permission_id,
                                            response,
                                        )
                                        .await;
                                        emit(
                                            &events,
                                            &waker,
                                            BridgeEvent::RemotePermissionResponded {
                                                server_id,
                                                agent_id,
                                                permission_id,
                                                result,
                                            },
                                        );
                                    });
                                }
                                Ok(BridgeCommand::RewindRemoteAgent {
                                    server_id,
                                    agent_id,
                                    message_id,
                                    mode,
                                    request_id,
                                }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let result = remote_rewind_agent(
                                            &connector,
                                            &server_id,
                                            &agent_id,
                                            &message_id,
                                            mode,
                                        )
                                        .await;
                                        emit(
                                            &events,
                                            &waker,
                                            BridgeEvent::RemoteRewindFinished {
                                                server_id,
                                                agent_id,
                                                request_id,
                                                result,
                                            },
                                        );
                                    });
                                }
                                Ok(BridgeCommand::FetchHostDevices { server_id }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    let watch = cache.host_tasks.spawn(async move {
                                        host_devices::watch(&connector, &events, &waker, server_id).await;
                                    });
                                    if let Some(previous) = cache.device_watch.replace(watch) {
                                        previous.abort();
                                    }
                                }
                                Ok(BridgeCommand::WatchMcpServers(hosts)) => {
                                    cache.mcp_watches.set(hosts, &mut cache.host_tasks, &checkout_connector, events, waker);
                                }
                                Ok(BridgeCommand::Authentication(command)) => {
                                    cache.account.handle(command, &mut cache.host_tasks, &checkout_connector, events, waker);
                                }
                                Ok(BridgeCommand::LeaveHostDevices) => {
                                    if let Some(watch) = cache.device_watch.take() {
                                        watch.abort();
                                    }
                                }
                                Ok(BridgeCommand::FetchAccountAvatar { server_id, account_id, revision }) => {
                                    let connector = checkout_connector.clone();
                                    let events = events.clone();
                                    let waker = waker.clone();
                                    cache.host_tasks.spawn(async move {
                                        let data = host_devices::avatar(&connector, &server_id, &account_id).await;
                                        emit(&events, &waker, BridgeEvent::AccountAvatar {
                                            server_id, account_id, revision, data: data.unwrap_or_default(),
                                        });
                                    });
                                }
                                Ok(BridgeCommand::FetchPeer { server_id, agent_id }) => {
                                    if server_id != directory.server_id {
                                        let connector = checkout_connector.clone();
                                        let events = events.clone();
                                        let waker = waker.clone();
                                        cache.host_tasks.spawn(async move {
                                            let event = match remote_peer(&connector, &server_id, &agent_id).await {
                                                Ok(row) => BridgeEvent::PeerFetched { server_id, agent_id, row },
                                                Err(()) => BridgeEvent::PeerFetchFailed { server_id, agent_id },
                                            };
                                            emit(&events, &waker, event);
                                        });
                                        continue;
                                    }
                                    let request_id = new_request_id();
                                    peer_reads.insert(request_id.clone(), agent_id.clone());
                                    let message = SessionInboundMessage::FetchAgent { request_id, agent_id };
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::RefreshHistoryAgent { request_id, agent_id }) => {
                                    let message = sidebar.refresh_request(request_id, agent_id);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(BridgeCommand::CollectDiagnostics { server_id, request_id, supported }) => {
                                    // A routed session's events socket answers only for the displayed host.
                                    // Probe the manager on its own connection, as its other host requests do.
                                    if routed && server_id == checkout_connector.manager_id {
                                        let connector = checkout_connector.clone();
                                        let events = events.clone();
                                        let waker = waker.clone();
                                        cache.host_tasks.spawn(async move {
                                            for event in probe_diagnostics_host(
                                                connector, server_id, request_id, supported,
                                            )
                                            .await
                                            {
                                                let _ = emit(&events, &waker, event);
                                            }
                                        });
                                        continue;
                                    }
                                    let (mut probe, messages) = DiagnosticsProbe::start(
                                        server_id, request_id, supported && diagnostics_supported, lang.clone(),
                                    );
                                    // The connection may have changed while the command was queued.
                                    if probe.server_id != directory.server_id {
                                        let offline = tr(lang.get(), "オフライン");
                                        let _ = emit(events, waker, probe.latency(Err(offline.into())));
                                        if supported {
                                            let _ = emit(events, waker, probe.report(Err(offline.into())));
                                        }
                                        continue;
                                    }
                                    if supported && !diagnostics_supported {
                                        let _ = emit(events, waker, probe.report(Err(
                                            tr(lang.get(), "このホストではサポートされていません").into(),
                                        )));
                                    }
                                    diagnostics = Some(probe);
                                    for message in messages {
                                        if let Err(error) = events_client.send(message).await {
                                            break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                        }
                                    }
                                }
                                Ok(BridgeCommand::SearchFiles { request_id, cwd, query, reply }) => {
                                    let message = SessionInboundMessage::DirectorySuggestions(Box::new(
                                        paseo_protocol::DirectorySuggestionsRequestPayload {
                                            request_id: request_id.clone(),
                                            cwd: Some(cwd),
                                            query,
                                            include_files: Some(true),
                                            include_directories: Some(false),
                                            limit: Some(100),
                                            match_mode: None,
                                        },
                                    ));
                                    file_search = Some(FileSearch {
                                        request_id,
                                        reply,
                                        deadline: time::Instant::now() + Duration::from_secs(10),
                                    });
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(lang.get(), error));
                                    }
                                }
                                Ok(command @ (BridgeCommand::FetchHistory | BridgeCommand::FetchHistoryPage(_))) => {
                                    let query = if let BridgeCommand::FetchHistoryPage(query) = command {
                                        query
                                    } else {
                                        HistoryQuery::new("", None, None)
                                    };
                                    if query.workspace_id.is_some() && !archived_agents_filter {
                                        let _ = emit(events, waker, BridgeEvent::HistoryFailed {
                                            request_id: query.request_id,
                                            message: tr(lang.get(), "このホストはアーカイブ済みエージェントの絞り込みに対応していません").into(),
                                        });
                                        continue;
                                    }
                                    let message = sidebar.history_request(query, agent_history_search);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(
                                            lang.get(),
                                            error,
                                        ));
                                    }
                                }
                                Ok(BridgeCommand::RefreshUsage { force }) => {
                                    if !usage_supported {
                                        let _ = emit(
                                            events,
                                            waker,
                                            BridgeEvent::UsageFailed {
                                                message: tr(lang.get(), "このホストは使用状況を提供していません").to_owned(),
                                            },
                                        );
                                    } else if force || !sidebar.usage_pending() {
                                        usage_due = Some(time::Instant::now() + USAGE_POLL_INTERVAL);
                                        let message = sidebar.usage_request(force);
                                        if let Err(error) = events_client.send(message).await {
                                            break 'connected LoopExit::Disconnected(
                                                connection_lost_reason(lang.get(), error),
                                            );
                                        }
                                    }
                                }
                                Ok(BridgeCommand::RefreshAgentUsage { agent, request_id, force }) => {
                                    if agent.server_id.as_ref().is_some_and(|id| *id != directory.server_id) {
                                        let connector = checkout_connector.clone();
                                        let events = events.clone();
                                        let waker = waker.clone();
                                        cache.host_tasks.spawn(async move {
                                            host_remote_data::agent_usage(&connector, agent, request_id, force, |event| {
                                                emit(&events, &waker, event);
                                            })
                                            .await;
                                        });
                                    } else if !usage_supported || sidebar.legacy_usage {
                                        // Upstream lists nothing for an agent on hosts without usage sources.
                                        let _ = emit(events, waker, BridgeEvent::AgentUsageFinished {
                                            agent,
                                            request_id,
                                            error: None,
                                        });
                                    } else {
                                        let message = sidebar.agent_usage_request(agent, request_id, force);
                                        if let Err(error) = events_client.send(message).await {
                                            break 'connected LoopExit::Disconnected(
                                                connection_lost_reason(lang.get(), error),
                                            );
                                        }
                                    }
                                }
                                Ok(BridgeCommand::GitAction {
                                    workspace_id,
                                    cwd,
                                    request,
                                }) => {
                                    let message = sidebar.git_request(workspace_id, cwd, request);
                                    if let Err(error) = events_client.send(message).await {
                                        break 'connected LoopExit::Disconnected(connection_lost_reason(
                                            lang.get(),
                                            error,
                                        ));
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

    directory.disconnect_setup_runs(&exit, waker);
    // Nobody will answer: the rows that stay on screen no longer show a creation.
    if !std::mem::take(&mut directory.creating).is_empty() && directory.ready() {
        emit_directory(&mut directory, events, waker);
    }
    if let Some(id) = queue.release() {
        let _ = time::timeout(
            Duration::from_millis(250),
            events_client.send(live.release_request(&id)),
        )
        .await;
    }
    if let Some(search) = file_search {
        search
            .reply
            .send(Err(tr(lang.get(), "ホストとの接続が切れました").into()));
        waker();
    }
    if let Some(hash) = directory.provider_icon_hash.take() {
        cache
            .provider_icon_hashes
            .insert(directory.server_id.clone(), hash);
    }
    if let Some(write) = directory.save() {
        write();
    }
    directory.save_projects(&mut cache.projects);
    if let Some(labels) = sidebar.labels {
        if let Some(release) = labels.release() {
            // Lost transports implicitly release. On a clean exit explicitly relinquish
            // ownership without waiting for a response from a closing connection.
            let _ = time::timeout(Duration::from_millis(250), events_client.send(release)).await;
        }
        cache.labels.insert(directory.server_id, labels.replica);
    }
    if let Some(mut supervisor) = plugin_panels.take() {
        supervisor.shutdown(Duration::from_secs(1));
    }
    if let Some(task) = manager_hosts_task {
        task.abort();
    }
    control_task.abort();
    timeline_task.abort();
    composer_task.abort();
    *shown_timelines = std::mem::take(&mut directory.shown);
    exit
}

/// Hands a composer command to the composer connections. Their queue is unbounded, so this
/// fails only when the composer loop has stopped; the failure is visible, with the outcome
/// event the UI waits for where it waits for one.
fn queue_composer_command(
    lang: Lang,
    composer_commands: &tokio_mpsc::UnboundedSender<ComposerCommand>,
    command: ComposerCommand,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    let Err(error) = composer_commands.send(command) else {
        return;
    };
    for event in failed_composer_command_events(
        lang,
        error.0,
        tr(lang, "デーモンとのメッセージ作成用の接続が停止しました"),
    ) {
        let _ = emit(events, waker, event);
    }
}

/// The events a composer command that could not be sent owes the UI: a visible error for a
/// message, and the outcome event the UI waits for where it waits for one.
fn failed_composer_command_events(
    lang: Lang,
    command: ComposerCommand,
    message: &str,
) -> Vec<BridgeEvent> {
    match command {
        ComposerCommand::SendMessage(message_to_send) => {
            let mut events = Vec::new();
            if message_to_send.dispatch.fail() {
                events.push(BridgeEvent::Error {
                    title: tr(lang, crate::composer::FAILED_TO_SEND).to_owned(),
                    message: message.to_owned(),
                });
            }
            if let Some(send_id) = message_to_send.send_id {
                events.push(BridgeEvent::MessageSendFinished {
                    send_id,
                    accepted: false,
                });
            }
            events
        }
        ComposerCommand::ClearAgentAttention(agent_id) => vec![BridgeEvent::AttentionCleared {
            agent_id,
            result: Err(message.to_owned()),
        }],
        ComposerCommand::Rewind { agent_id, .. } => vec![BridgeEvent::RewindFinished {
            agent_id,
            result: Err(message.to_owned()),
        }],
        ComposerCommand::ForkContext { request_id, .. } => vec![BridgeEvent::ForkContextFinished {
            request_id,
            result: Err(message.to_owned()),
        }],
        ComposerCommand::CreateAgent(request, _) => vec![BridgeEvent::AgentCreateFailed {
            workspace_id: request.workspace_id,
            draft_id: request.draft_id,
            message: message.to_owned(),
            agent_id_spent: false,
        }],
        ComposerCommand::SetAgentConfig { agent_id, seq, .. } => {
            vec![BridgeEvent::AgentConfigFinished {
                agent_id,
                seq,
                error: Some(message.to_owned()),
                notice: None,
            }]
        }
        ComposerCommand::RemoteSendMessage {
            server_id,
            agent_id,
            request_id,
            ..
        } => vec![BridgeEvent::RemoteMessageSent {
            server_id,
            agent_id,
            request_id,
            result: Err(message.to_owned()),
        }],
        ComposerCommand::RemoteSetAgentConfig {
            server_id,
            agent_id,
            seq,
            ..
        } => vec![BridgeEvent::RemoteAgentConfigFinished {
            server_id,
            agent_id,
            seq,
            error: Some(message.to_owned()),
            notice: None,
        }],
        ComposerCommand::RemoteInterrupt {
            server_id,
            agent_id,
        } => vec![BridgeEvent::RemoteInterruptFinished {
            server_id,
            agent_id,
            result: Err(message.to_owned()),
        }],
        ComposerCommand::DirectorySuggestions(request) => vec![BridgeEvent::DirectorySuggestions {
            request_id: request.request_id,
            entries: Vec::new(),
        }],
        ComposerCommand::SearchAttachments(r) => vec![BridgeEvent::AttachmentResults(
            r.id().to_owned(),
            Err(message.to_owned()),
        )],
        ComposerCommand::ListCommands(request) => vec![BridgeEvent::ListCommands {
            request_id: request.request_id,
            commands: None,
        }],
        ComposerCommand::FetchMarkdownImage(request, wake) => {
            request.reply.send(None);
            wake();
            vec![]
        }
        ComposerCommand::FetchMessageImage { server_id, path } => {
            vec![BridgeEvent::MessageImageFailed { server_id, path }]
        }
        ComposerCommand::UploadFile { attachment_id, .. } => {
            vec![BridgeEvent::FileUploadFinished {
                attachment_id,
                result: Err(message.to_owned()),
            }]
        }
    }
}

/// Report a full control queue through the original request result event.
fn queue_control_request(
    lang: Lang,
    control_commands: &tokio_mpsc::Sender<ControlCommand>,
    command: ControlCommand,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    let Err(error) = control_commands.try_send(command) else {
        return;
    };
    let full = tr(lang, "デーモンのコマンドキューがいっぱいです");
    let event = match error.into_inner() {
        ControlCommand::Schedule(server_id, request) => {
            BridgeEvent::Schedule(server_id, request, Err(full.into()))
        }
        ControlCommand::Explorer(command)
            if !matches!(*command, BridgeCommand::ExplorerChangesUnsubscribe { .. }) =>
        {
            explorer_event(*command, Err(full.into()))
        }
        ControlCommand::FetchProviders { generation, .. } => BridgeEvent::ProvidersFailed {
            generation,
            message: full.to_owned(),
        },
        ControlCommand::FetchDraftControls(query) => BridgeEvent::DraftControlsFailed {
            provider: query.provider,
            workspace_id: query.workspace_id,
            draft_id: query.draft_id,
            model: query.model,
            options: query.options,
        },
        _ => BridgeEvent::Error {
            title: tr(lang, "リクエストを送信できませんでした").to_owned(),
            message: full.to_owned(),
        },
    };
    let _ = emit(events, waker, event);
}

fn queue_plugin_control_command(
    lang: Lang,
    control_commands: &tokio_mpsc::Sender<ControlCommand>,
    command: ControlCommand,
    title: &str,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    let title = tr(lang, title);
    let full = tr(lang, "デーモンのコマンドキューがいっぱいです");
    let failure_event = match &command {
        ControlCommand::InstallPlugin { .. }
        | ControlCommand::RemovePlugin { .. }
        | ControlCommand::SetPluginsEnabled { .. } => BridgeEvent::PluginGallery(
            PluginGalleryUpdate::Failed(trf(lang, "{0}：{1}", &[title, full])),
        ),
        ControlCommand::LoadPluginSettings => {
            BridgeEvent::PluginGallery(PluginGalleryUpdate::LoadFailed(full.into()))
        }
        ControlCommand::EnablePlugin { plugin_id } => BridgeEvent::PluginActionFinished {
            plugin_id: plugin_id.clone(),
            action: PluginActionKind::Enable,
            outcome: PluginActionOutcome::Failed {
                code: None,
                message: full.to_owned(),
            },
        },
        ControlCommand::DisablePlugin { plugin_id } => BridgeEvent::PluginActionFinished {
            plugin_id: plugin_id.clone(),
            action: PluginActionKind::Disable,
            outcome: PluginActionOutcome::Failed {
                code: None,
                message: full.to_owned(),
            },
        },
        ControlCommand::ReloadPlugin { plugin_id } => BridgeEvent::PluginActionFinished {
            plugin_id: plugin_id.clone(),
            action: PluginActionKind::Reload,
            outcome: PluginActionOutcome::Failed {
                code: None,
                message: full.to_owned(),
            },
        },
        ControlCommand::SetPluginRequired {
            plugin_id,
            required,
        } => BridgeEvent::PluginActionFinished {
            plugin_id: plugin_id.clone(),
            action: required_action(*required),
            outcome: PluginActionOutcome::Failed {
                code: None,
                message: full.to_owned(),
            },
        },
        ControlCommand::FetchPluginLogs { plugin_id } => BridgeEvent::PluginLogsFailed {
            plugin_id: plugin_id.clone(),
            code: None,
            message: full.to_owned(),
        },
        _ => BridgeEvent::Error {
            title: title.to_owned(),
            message: full.to_owned(),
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

/// The daemon replaced an agent's timeline (`agent.timeline.replacement`): drop the rows shown
/// for it and read its history again. Returns false when the UI is gone.
fn refetch_replaced_timeline(
    directory: &mut DirectoryState,
    timeline_commands: &tokio_mpsc::Sender<TimelineCommand>,
    requested: &mut HashMap<String, u64>,
    agent_id: String,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    directory.seen_stream_positions.remove(&agent_id);
    directory.pending_timeline.remove(&agent_id);
    // A history read still in flight was taken before the replacement; its reply is dropped.
    let generation = directory.shown.replace(&agent_id);
    if !emit(
        events,
        waker,
        BridgeEvent::AgentTimelineReset {
            agent_id: agent_id.clone(),
            keep_epoch: None,
            keep_after: None,
        },
    ) {
        return false;
    }
    if !directory.agents.contains_key(&agent_id) {
        // Not listed (e.g. archived): read again only once the directory lists it.
        return true;
    }
    if timeline_commands
        .try_send(TimelineCommand::Agent {
            agent_id: agent_id.clone(),
            generation,
            resume: None,
        })
        .is_ok()
    {
        directory.note_read_sent(&agent_id, None);
        // This read answers the selection's request too; no second read of the generation.
        if let Some(at) = requested.get_mut(&agent_id) {
            *at = generation;
        }
    } else {
        let _ = emit(
            events,
            waker,
            BridgeEvent::AgentTimelineFailed {
                agent_id,
                older_request: None,
            },
        );
    }
    true
}

/// Whether a timeline retry may fetch history for `agent_id`: the agent is shown in a pane
/// (not necessarily focused), the directory is loaded, and its timeline subscription is ready.
fn can_retry_timeline(
    viewed: &ViewedAgents,
    directory: &DirectoryState,
    live: &LiveSubscriptions,
    agent_id: &str,
) -> bool {
    viewed.visible.contains(agent_id) && directory.ready() && live.timeline_ready_for(agent_id)
}

impl LiveSubscriptions {
    fn request_visible_history(
        &mut self,
        viewed: &ViewedAgents,
        timeline_commands: &tokio_mpsc::Sender<TimelineCommand>,
        directory: &mut DirectoryState,
        events: &Sender<BridgeEvent>,
        waker: &BridgeWaker,
    ) {
        if !directory.ready() {
            return;
        }
        directory.restore_timelines(viewed, events, waker);
        // Give the focused pane the first slot on the timeline connection.
        for id in viewed.focused.iter().chain(
            viewed
                .visible
                .iter()
                .filter(|id| Some(*id) != viewed.focused.as_ref()),
        ) {
            if self.timeline_ready_for(id) {
                request_agent_fetch(timeline_commands, directory, id, self, events, waker);
            }
        }
    }
}

fn request_agent_fetch(
    timeline_commands: &tokio_mpsc::Sender<TimelineCommand>,
    directory: &mut DirectoryState,
    agent_id: &str,
    live: &mut LiveSubscriptions,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    // Only an agent the directory lists is read: upstream answers exact-id reads of archived
    // agents too, and their snapshot would list the agent again.
    if !directory.agents.contains_key(agent_id) {
        return;
    }
    let generation = directory.shown.generation(agent_id);
    // A read of an older generation was taken before the agent's shown rows were dropped; its
    // reply is discarded, so the history is requested again.
    if live.requested.get(agent_id) == Some(&generation) {
        return;
    }
    let resume = directory.shown.resume_cursor(agent_id);
    if let Some(confirmed) = live.confirmed.remove(agent_id)
        && confirmed.generation == generation
        && resume.as_ref() == Some(&confirmed.cursor)
    {
        // A subscription can be acknowledged before bootstrap completes. Only update
        // a still-listed agent, and don't overwrite a subsequent directory update.
        if let Some(snapshot) = confirmed.snapshot
            && let Some(record) = directory.agents.get_mut(agent_id)
            && snapshot.id == agent_id
            && snapshot.updated_at >= record.snapshot.updated_at
        {
            record.snapshot = snapshot;
            emit_directory(directory, events, waker);
        }
        if !directory.reads_in_flight.contains_key(agent_id) {
            directory.shown.finish_catch_up(agent_id);
        }
        live.requested.insert(agent_id.to_owned(), generation);
        emit(
            events,
            waker,
            BridgeEvent::AgentTimelineCurrent {
                agent_id: agent_id.to_owned(),
            },
        );
        return;
    }
    if timeline_commands
        .try_send(TimelineCommand::Agent {
            generation,
            resume: resume.clone(),
            agent_id: agent_id.to_owned(),
        })
        .is_ok()
    {
        directory.note_read_sent(agent_id, resume);
        emit(
            events,
            waker,
            BridgeEvent::AgentTimelineLoading {
                agent_id: agent_id.to_owned(),
            },
        );
    } else {
        emit(
            events,
            waker,
            BridgeEvent::AgentTimelineFailed {
                agent_id: agent_id.to_owned(),
                older_request: None,
            },
        );
    }
    live.requested.insert(agent_id.to_owned(), generation);
}

// Activity errors are delivered to the originating session. Each command socket
// has exactly one event subscription, lasting for the lifetime of that socket.
async fn subscribe_command_activity(
    client: &mut DaemonClient,
) -> Result<(), paseo_client::ClientError> {
    // Wait for registration before the first command can fail on this session.
    client
        .observe_events(&[SessionEventSubscription::ActivityLog], Some(false))
        .await?;
    Ok(())
}

fn command_activity(
    lang: Lang,
    server_id: &str,
    message: Result<SessionOutboundMessage, paseo_client::ClientError>,
) -> Result<Option<ControlEvent>, paseo_client::ClientError> {
    use paseo_client::ClientError;
    let event = match message {
        Ok(SessionOutboundMessage::FsFileUpdate { payload }) => {
            return Ok(Some(ControlEvent::File(Box::new(FileBridgeEvent::Update(
                payload,
            )))));
        }
        Ok(SessionOutboundMessage::ActivityLog { payload }) => BridgeEvent::ActivityLog {
            server_id: server_id.to_owned(),
            payload,
        },
        Ok(_) => return Ok(None),
        // Fire-and-forget requests can receive a late rejection on an idle socket.
        Err(error @ (ClientError::Rpc { .. } | ClientError::InvalidResponse { .. })) => {
            BridgeEvent::Error {
                title: tr(lang, "デーモンへのリクエストに失敗しました").to_owned(),
                message: error.to_string(),
            }
        }
        Err(error) => return Err(error),
    };
    Ok(Some(ControlEvent::Emit(Box::new(event))))
}

// RPC reads queue intervening events, and a daemon can also send the log just
// after its response. Poll every idle socket until it is needed for another RPC.
// next_session_message keeps partial reads on the client across cancellation.
async fn next_command_activity(
    lang: &LangHandle,
    clients: &mut [DaemonClient],
    diffs: Option<&DiffSubscriptions>,
) -> Result<ControlEvent, paseo_client::ClientError> {
    loop {
        let (index, message) = std::future::poll_fn(|cx| {
            for (index, client) in clients.iter_mut().enumerate() {
                let mut read = std::pin::pin!(client.next_session_message());
                if let std::task::Poll::Ready(message) = read.as_mut().poll(cx) {
                    return std::task::Poll::Ready((index, message));
                }
            }
            std::task::Poll::Pending
        })
        .await;
        if let Ok(SessionOutboundMessage::CheckoutDiffUpdate { payload }) = message {
            if let Some(event) = diffs.and_then(|subscriptions| subscriptions.update(*payload)) {
                return Ok(ControlEvent::Emit(Box::new(event)));
            }
            continue;
        }
        let server = clients[index].server_info().server_id.as_str();
        if let Some(event) = command_activity(lang.get(), server, message)? {
            return Ok(event);
        }
    }
}

/// Runs the composer's requests: in order within each lane ([`ComposerLane`]), and lanes at the
/// same time, up to [`MAX_COMPOSER_CONNECTIONS`] requests on connections of their own (`client`
/// first, then ones `connector` opens).
async fn composer_loop(
    client: DaemonClient,
    connector: ComposerConnector,
    mut commands: tokio_mpsc::UnboundedReceiver<ComposerCommand>,
    events: tokio_mpsc::Sender<ControlEvent>,
    prepared_sends: SharedPreparedSends,
) {
    let mut idle = vec![client];
    // The commands of each lane not run yet; a lane is listed while it has a command running
    // or waiting.
    let mut queued: HashMap<ComposerLane, VecDeque<ComposerCommand>> = HashMap::new();
    // Lanes with a command waiting and none running, in the order they became ready.
    let mut ready: VecDeque<ComposerLane> = VecDeque::new();
    let mut running: JoinSet<ComposerRun> = JoinSet::new();
    let mut commands_open = true;
    loop {
        while running.len() < MAX_COMPOSER_CONNECTIONS
            && let Some(lane) = ready.pop_front()
        {
            let Some(queue) = queued.get_mut(&lane) else {
                continue;
            };
            let Some(command) = next_composer_command(queue, &events).await else {
                queued.remove(&lane);
                continue;
            };
            running.spawn(run_composer_command(
                lane,
                idle.pop(),
                connector.clone(),
                command,
                prepared_sends.clone(),
            ));
        }
        tokio::select! {
            activity = next_command_activity(&connector.lang, &mut idle, None), if commands_open && !idle.is_empty() => {
                let Ok(event) = activity else {
                    let _ = events.send(ControlEvent::ComposerClosed).await;
                    return;
                };
                if events.send(event).await.is_err() {
                    return;
                }
            }
            // Give late frames on surplus sockets time to arrive before shrinking the pool.
            _ = time::sleep(Duration::from_secs(1)), if idle.len() > MAX_IDLE_COMPOSER_CONNECTIONS => {
                idle.truncate(MAX_IDLE_COMPOSER_CONNECTIONS);
            }
            command = commands.recv(), if commands_open => {
                let Some(command) = command else {
                    commands_open = false;
                    continue;
                };
                let lane = command.lane();
                // A lane already listed is running or ready: a running one becomes ready
                // again when its command finishes.
                let listed = queued.contains_key(&lane);
                let queue = queued.entry(lane.clone()).or_default();
                // Only the latest query can belong to the open picker.
                if lane == ComposerLane::AttachmentSearch {
                    queue.clear();
                }
                queue.push_back(command);
                if !listed {
                    ready.push_back(lane);
                }
            }
            Some(finished) = running.join_next() => {
                let Ok(run) = finished else {
                    // A request task panicked: its outcome is lost, so the bridge reconnects and
                    // the UI fails what was in flight.
                    let _ = events.send(ControlEvent::ComposerClosed).await;
                    return;
                };
                // A lost upload transport can report an error before the main connection
                // notices the disconnect. Let the disconnect itself put those files back
                // into waiting, without first reporting a permanent failure.
                if run.lane == ComposerLane::Uploads
                    && run.client.as_ref().is_none_or(DaemonClient::is_closed)
                {
                    let _ = events.send(ControlEvent::ComposerClosed).await;
                    return;
                }
                for event in run.produced {
                    if events.send(event).await.is_err() {
                        return;
                    }
                }
                if let Some(client) = run.client {
                    // A lost connection fails every later command: the bridge reconnects
                    // instead, and the UI fails what was still in flight.
                    if client.is_closed() {
                        let _ = events.send(ControlEvent::ComposerClosed).await;
                        return;
                    }
                    idle.push(client);
                }
                if queued.get(&run.lane).is_some_and(|queue| !queue.is_empty()) {
                    ready.push_back(run.lane);
                } else {
                    queued.remove(&run.lane);
                }
            }
            else => return,
        }
    }
}

/// Skip withdrawn sends without opening a connection. Report them in lane order so
/// several restored messages join oldest first, even behind a slow upload.
async fn next_composer_command(
    queue: &mut VecDeque<ComposerCommand>,
    events: &tokio_mpsc::Sender<ControlEvent>,
) -> Option<ComposerCommand> {
    while let Some(command) = queue.pop_front() {
        if let ComposerCommand::SendMessage(message) = &command
            && message.dispatch.withdrawn()
        {
            for event in withdrawn_send_events(message.send_id) {
                events.send(event).await.ok()?;
            }
        } else {
            return Some(command);
        }
    }
    None
}

/// A composer request's outcome: its events, and the connection it ran on (`None` when none
/// could be opened).
struct ComposerRun {
    lane: ComposerLane,
    client: Option<DaemonClient>,
    produced: Vec<ControlEvent>,
}

/// Runs one composer request on `client`, or on a connection opened for it.
async fn run_composer_command(
    lane: ComposerLane,
    client: Option<DaemonClient>,
    connector: ComposerConnector,
    command: ComposerCommand,
    prepared_sends: SharedPreparedSends,
) -> ComposerRun {
    let lang = &connector.lang;
    let mut client = match client {
        Some(client) => client,
        None => match connector.connect_composer().await {
            Ok(client) => client,
            Err(error) => {
                let message = trf(
                    lang.get(),
                    "デーモンとのメッセージ作成用の接続を開けませんでした: {0}",
                    &[&error.to_string()],
                );
                return ComposerRun {
                    lane,
                    client: None,
                    produced: failed_composer_command_events(lang.get(), command, &message)
                        .into_iter()
                        .map(|event| ControlEvent::Emit(Box::new(event)))
                        .collect(),
                };
            }
        },
    };
    let produced: Vec<ControlEvent> = match command {
        ComposerCommand::SendMessage(message) => {
            send_message_control_events(lang, &mut client, *message, &prepared_sends).await
        }
        ComposerCommand::CreateAgent(request, setup) => vec![ControlEvent::Emit(Box::new(
            bridge_composer::create_agent(&mut client, *request, &prepared_sends, setup, lang)
                .await,
        ))],
        ComposerCommand::ClearAgentAttention(agent_id) => {
            let result = client
                .clear_agent_attention(paseo_protocol::AgentIds::One(agent_id.clone()))
                .await
                .map_err(|error| client_error_parts(lang.get(), error).1)
                .and_then(|response| attention_clear_result(&agent_id, response));
            vec![ControlEvent::Emit(Box::new(
                BridgeEvent::AttentionCleared { agent_id, result },
            ))]
        }
        ComposerCommand::Rewind {
            agent_id,
            message_id,
            mode,
        } => {
            let result = client
                .rewind_agent(&agent_id, &message_id, mode)
                .await
                .map(|_| ())
                .map_err(|error| client_error_parts(lang.get(), error).1);
            let mut events = Vec::new();
            if result.is_ok()
                && mode != AgentRewindMode::Files
                && !client.supports_timeline_rewind_operations()
            {
                events.push(ControlEvent::RefetchTimeline(agent_id.clone()));
            }
            events.push(ControlEvent::Emit(Box::new(BridgeEvent::RewindFinished {
                agent_id,
                result,
            })));
            events
        }
        ComposerCommand::ForkContext {
            request_id,
            agent_id,
            boundary_cursor,
            boundary_message_id,
        } => {
            let result = fork_context(
                lang,
                &mut client,
                &request_id,
                &agent_id,
                boundary_cursor,
                boundary_message_id,
            )
            .await;
            vec![ControlEvent::Emit(Box::new(
                BridgeEvent::ForkContextFinished { request_id, result },
            ))]
        }
        ComposerCommand::SetAgentConfig {
            agent_id,
            provider,
            seq,
            change,
        } => vec![ControlEvent::Emit(Box::new(
            bridge_composer::apply_config(&mut client, agent_id, provider, seq, change, lang).await,
        ))],
        ComposerCommand::RemoteSendMessage {
            server_id,
            agent_id,
            text,
            request_id,
            message_id,
            images,
            attachments,
            switch,
            behavior,
        } => {
            let result = remote_send_message(
                &connector,
                &server_id,
                &agent_id,
                &text,
                &message_id,
                images,
                attachments,
                switch,
                behavior,
                &prepared_sends,
            )
            .await;
            vec![ControlEvent::Emit(Box::new(
                BridgeEvent::RemoteMessageSent {
                    server_id,
                    agent_id,
                    request_id,
                    result,
                },
            ))]
        }
        ComposerCommand::RemoteSetAgentConfig {
            server_id,
            agent_id,
            provider,
            seq,
            change,
        } => {
            let event = match host_client(&connector, &server_id).await {
                Ok(mut peer) => {
                    let answer = bridge_composer::apply_config(
                        &mut peer,
                        agent_id.clone(),
                        provider,
                        seq,
                        change,
                        lang,
                    )
                    .await;
                    peer.completed();
                    match answer {
                        BridgeEvent::AgentConfigFinished { error, notice, .. } => {
                            BridgeEvent::RemoteAgentConfigFinished {
                                server_id,
                                agent_id,
                                seq,
                                error,
                                notice,
                            }
                        }
                        _ => BridgeEvent::RemoteAgentConfigFinished {
                            server_id,
                            agent_id,
                            seq,
                            error: Some(
                                tr(lang.get(), "設定の変更要求に対するデーモンの応答が不正です")
                                    .to_owned(),
                            ),
                            notice: None,
                        },
                    }
                }
                Err(message) => BridgeEvent::RemoteAgentConfigFinished {
                    server_id,
                    agent_id,
                    seq,
                    error: Some(message),
                    notice: None,
                },
            };
            vec![ControlEvent::Emit(Box::new(event))]
        }
        ComposerCommand::RemoteInterrupt {
            server_id,
            agent_id,
        } => {
            let result = remote_cancel_agent(&connector, &server_id, &agent_id).await;
            vec![ControlEvent::Emit(Box::new(
                BridgeEvent::RemoteInterruptFinished {
                    server_id,
                    agent_id,
                    result,
                },
            ))]
        }
        ComposerCommand::DirectorySuggestions(request) => vec![ControlEvent::Emit(Box::new(
            bridge_composer::directory_suggestions(&mut client, request).await,
        ))],
        ComposerCommand::SearchAttachments(r) => vec![ControlEvent::Emit(Box::new(
            BridgeEvent::AttachmentResults(
                r.id().to_owned(),
                search_attachments(lang, &mut client, r).await,
            ),
        ))],
        ComposerCommand::ListCommands(request) => vec![ControlEvent::Emit(Box::new(
            bridge_composer::list_commands(&mut client, request).await,
        ))],
        ComposerCommand::FetchMarkdownImage(request, wake) => {
            // A reconnect may have switched daemons since the row was rendered.
            let bytes = if client.server_info().server_id.as_str() == request.server_id {
                client
                    .read_file_bytes(
                        &request.cwd,
                        &request.path,
                        Some(bridge_composer::MAX_MESSAGE_IMAGE_BYTES),
                    )
                    .await
                    .ok()
                    .map(|file| file.bytes)
            } else {
                match host_client(&connector, &request.server_id).await {
                    Ok(mut peer) if peer.server_info().server_id.as_str() == request.server_id => {
                        let bytes = peer
                            .read_file_bytes(
                                &request.cwd,
                                &request.path,
                                Some(bridge_composer::MAX_MESSAGE_IMAGE_BYTES),
                            )
                            .await
                            .ok()
                            .map(|file| file.bytes);
                        peer.completed();
                        bytes
                    }
                    _ => None,
                }
            };
            request.reply.send(bytes);
            wake();
            vec![]
        }
        ComposerCommand::FetchMessageImage { server_id, path } => {
            let pooled = server_id
                .as_deref()
                .is_none_or(|server| client.server_info().server_id.as_str() == server);
            let event = if pooled {
                bridge_composer::fetch_message_image(&mut client, server_id, path).await
            } else {
                let server = server_id.as_deref().unwrap_or_default();
                match host_client(&connector, server).await {
                    Ok(mut peer) if peer.server_info().server_id.as_str() == server => {
                        let event =
                            bridge_composer::fetch_message_image(&mut peer, server_id, path).await;
                        peer.completed();
                        event
                    }
                    _ => BridgeEvent::MessageImageFailed { server_id, path },
                }
            };
            vec![ControlEvent::Emit(Box::new(event))]
        }
        ComposerCommand::UploadFile {
            attachment_id,
            path,
            file_name,
            mime_type,
        } => vec![ControlEvent::Emit(Box::new(
            bridge_composer::upload_file(
                &mut client,
                attachment_id,
                path,
                file_name,
                mime_type,
                lang,
            )
            .await,
        ))],
    };
    ComposerRun {
        lane,
        client: Some(client),
        produced,
    }
}

const FORK_UNAVAILABLE: &str = "これを使用するにはホストを更新してください。";

/// Older hosts can fork at a message id alone. Never silently widen a cursor-only
/// boundary to the entire conversation if its host cannot accept the cursor.
fn fork_request(
    supported: bool,
    cursor_supported: bool,
    request_id: &str,
    agent_id: &str,
    cursor: Option<AgentTimelineCursor>,
    message_id: Option<String>,
) -> Result<SessionInboundMessage, &'static str> {
    let message_id = message_id.filter(|id| !id.is_empty());
    if !supported || (!cursor_supported && cursor.is_some() && message_id.is_none()) {
        return Err(FORK_UNAVAILABLE);
    }
    Ok(paseo_client::agent_fork_context_request(
        request_id,
        agent_id,
        cursor.filter(|_| cursor_supported),
        message_id,
    ))
}

async fn fork_context(
    lang: &LangHandle,
    client: &mut DaemonClient,
    request_id: &str,
    agent_id: &str,
    cursor: Option<AgentTimelineCursor>,
    message_id: Option<String>,
) -> Result<Box<TextAttachment>, String> {
    let request = fork_request(
        client.supports_agent_fork_context(),
        client.supports_agent_fork_context_cursor(),
        request_id,
        agent_id,
        cursor,
        message_id,
    )
    .map_err(|key| tr(lang.get(), key))?;
    // DaemonClient::request correlates payload.requestId and applies the 15s fork deadline.
    let response = client
        .request(request, request_id)
        .await
        .map_err(|error| error.to_string())?;
    let SessionOutboundMessage::AgentForkContextResponse { payload } = response else {
        return Err(crate::state::FORK_FAILED.to_owned());
    };
    if let Some(error) = payload
        .error
        .into_option()
        .filter(|error| !error.is_empty())
    {
        return Err(error);
    }
    payload
        .attachment
        .into_option()
        .filter(|attachment| payload.agent_id == agent_id && attachment.context_kind.is_some())
        .map(Box::new)
        .ok_or_else(|| crate::state::FORK_FAILED.to_owned())
}

async fn execute_schedule(
    client: &mut DaemonClient,
    request: &ScheduleRequest,
) -> Result<ScheduleReply, paseo_client::ClientError> {
    match request {
        ScheduleRequest::List(_) => {
            return Ok(ScheduleReply::List(client.schedule_list().await?.schedules));
        }
        ScheduleRequest::Inspect(id, _) => {
            let record = client.schedule_inspect(id).await?.schedule.0;
            return Ok(ScheduleReply::Inspect(record.map(Box::new)));
        }
        ScheduleRequest::Create(input) => {
            client
                .schedule_create(
                    &input.prompt,
                    input.cadence.clone(),
                    input.target.clone(),
                    paseo_client::ScheduleCreateOptions {
                        name: input.name.clone(),
                        max_runs: input.max_runs,
                        expires_at: input.expires_at.clone(),
                        run_on_create: input.run_on_create,
                    },
                )
                .await?;
        }
        ScheduleRequest::Update(input) => {
            client
                .schedule_update(
                    &input.schedule_id,
                    paseo_client::SchedulePatch {
                        name: input.name.clone(),
                        prompt: input.prompt.clone(),
                        cadence: input.cadence.clone(),
                        new_agent_config: input.new_agent_config.clone(),
                        max_runs: input.max_runs.clone(),
                        expires_at: input.expires_at.clone(),
                    },
                )
                .await?;
        }
        ScheduleRequest::Pause(id) => {
            client.schedule_pause(id).await?;
        }
        ScheduleRequest::Resume(id) => {
            client.schedule_resume(id).await?;
        }
        ScheduleRequest::Delete(id) => {
            client.schedule_delete(id).await?;
        }
        ScheduleRequest::RunNow(id) => {
            client
                .schedule_run_once(id, Duration::from_secs(3600))
                .await?;
        }
        ScheduleRequest::Metadata(_) => return Ok(schedule_host::metadata(client).await),
        ScheduleRequest::AgentDirectory => unreachable!("directory updates are pushed"),
    }
    Ok(ScheduleReply::Changed)
}

// Keep entry mutations FIFO within a workspace without tying up its control socket.
fn spawn_entry_worker(
    connector: ComposerConnector,
    events: tokio_mpsc::Sender<ControlEvent>,
) -> tokio_mpsc::Sender<Box<BridgeCommand>> {
    let (sender, mut commands) = tokio_mpsc::channel::<Box<BridgeCommand>>(64);
    tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            if events.is_closed() {
                break;
            }
            let result = match connector.connect_displayed().await {
                Ok(mut client) => execute_explorer(&mut client, &command, &connector.lang).await,
                Err(error) => Err(error.to_string()),
            };
            let event = explorer_event(*command, result);
            if events
                .send(ControlEvent::Emit(Box::new(event)))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    sender
}

fn provider_events(reply: BridgeEvent, generation: u64) -> Vec<ControlEvent> {
    if let BridgeEvent::ProviderIconsHydrated { hash, .. } = &reply {
        let unchanged = BridgeEvent::ProvidersNotModified {
            generation,
            hash: hash.clone(),
        };
        vec![
            ControlEvent::Emit(Box::new(reply)),
            ControlEvent::Emit(Box::new(unchanged)),
        ]
    } else {
        vec![ControlEvent::Emit(Box::new(reply))]
    }
}

/// The control connection plugin requests run on: the session's own when it shows the
/// manager, or a manager connection opened on demand for a routed session.
async fn plugin_control_client<'a>(
    session: &'a mut DaemonClient,
    connector: &ComposerConnector,
    routed: bool,
    manager: &'a mut Option<DaemonClient>,
) -> Result<&'a mut DaemonClient, paseo_client::ClientError> {
    if !routed {
        return Ok(session);
    }
    if manager.is_none() {
        *manager = Some(connector.connect_plugins().await?);
    }
    match manager {
        Some(client) => Ok(client),
        None => unreachable!("plugin manager connection was opened"),
    }
}

fn required_action(required: bool) -> PluginActionKind {
    if required {
        PluginActionKind::Require
    } else {
        PluginActionKind::Unrequire
    }
}

async fn plugin_action_events(
    client: Result<&mut DaemonClient, paseo_client::ClientError>,
    lang: &LangHandle,
    plugin_id: String,
    action: PluginActionKind,
) -> Vec<ControlEvent> {
    match client {
        Ok(client) => plugin_mutation_control_events(lang, client, plugin_id, action).await,
        Err(error) => {
            let (code, message) = client_error_parts(lang.get(), error);
            vec![ControlEvent::PluginActionFinished {
                plugin_id,
                action,
                outcome: PluginActionOutcome::Failed { code, message },
            }]
        }
    }
}

fn fail_plugin_rpc_control(request: PluginRpcControlRequest, message: String) {
    let PluginRpcControlRequest {
        operation_id,
        completion,
        cancelled,
        cancellations,
        ..
    } = request;
    {
        let mut cancellations = cancellations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cancellations.remove(&operation_id);
    }
    let result = if cancelled.load(Ordering::SeqCst) {
        Err(HostCallError::new("plugin RPC was cancelled"))
    } else {
        Err(HostCallError::new(message))
    };
    completion.complete(result);
}

/// Reads timelines on a connection of their own. The control connection answers one command at a
/// time, and a provider probe or a plugin install takes seconds.
async fn timeline_loop(
    mut client: DaemonClient,
    lang: LangHandle,
    home: PathBuf,
    mut commands: tokio_mpsc::Receiver<TimelineCommand>,
    events: tokio_mpsc::Sender<ControlEvent>,
) {
    loop {
        let command = tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { return };
                command
            }
            // It subscribes to nothing: reading only answers pings and notices a lost connection.
            activity = next_command_activity(&lang, std::slice::from_mut(&mut client), None) => {
                if activity.is_err() {
                    let _ = events.send(ControlEvent::ControlClosed).await;
                    return;
                }
                continue;
            }
        };
        let produced: Vec<ControlEvent> = match command {
            TimelineCommand::Window(request) => {
                let result = navigation::fetch_window(&lang, &mut client, &request).await;
                vec![ControlEvent::Window(request, result)]
            }
            TimelineCommand::Search {
                agent_id,
                request_id,
                query,
                cursor,
            } => {
                let result =
                    navigation::search(&lang, &mut client, &agent_id, &query, cursor).await;
                vec![ControlEvent::Emit(Box::new(
                    BridgeEvent::TimelineSearchFinished {
                        agent_id,
                        request_id,
                        result,
                    },
                ))]
            }
            TimelineCommand::Prompts {
                agent_id,
                request_id,
            } => {
                let result = navigation::prompts(&mut client, &agent_id).await;
                vec![ControlEvent::Emit(Box::new(
                    BridgeEvent::TimelinePromptsFinished {
                        agent_id,
                        request_id,
                        result,
                    },
                ))]
            }
            TimelineCommand::Archived(agent_id, before, reply) => {
                let result = match before {
                    Some(cursor) => {
                        fetch_older_history(&mut client, &home, &agent_id, cursor).await
                    }
                    None => fetch_timeline_history(&mut client, &home, &agent_id, None).await,
                };
                vec![ControlEvent::ArchivedTimeline(agent_id, reply, result)]
            }
            TimelineCommand::Older(request) => {
                let result = fetch_older_history(
                    &mut client,
                    &home,
                    &request.agent_id,
                    request.cursor.clone(),
                )
                .await;
                vec![ControlEvent::Older(request, result)]
            }
            TimelineCommand::Agent {
                agent_id,
                generation,
                resume,
            } => fetch_agent_control_event(&mut client, &home, agent_id, generation, resume)
                .await
                .map(|event| match event {
                    ControlEvent::Failed { agent_id, .. } => ControlEvent::FetchFailed {
                        agent_id,
                        generation,
                    },
                    other => other,
                })
                .into_iter()
                .collect(),
        };
        for event in produced {
            if events.send(event).await.is_err() {
                return;
            }
        }
    }
}

async fn control_loop(
    mut client: DaemonClient,
    connector: ComposerConnector,
    mut commands: tokio_mpsc::Receiver<ControlCommand>,
    events: tokio_mpsc::Sender<ControlEvent>,
) {
    let lang = &connector.lang;
    // The manager's plugins run on a connection to it while another host is displayed.
    let plugin_host = connector.plugin_host.as_ref();
    let routed =
        client.server_info().server_id.as_str() != plugin_host.unwrap_or(&connector.manager_id);
    let mut plugin_manager: Option<DaemonClient> = None;
    // Local ids exist before the subscribe round trip so a tab can close while
    // opening. Only the ids returned by this socket's daemon go on the wire.
    let mut file_subscriptions = HashMap::<String, String>::new();
    let mut diffs = DiffSubscriptions::default();
    let mut entry_workers = HashMap::new();
    loop {
        let command = tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { return };
                command
            }
            activity = next_command_activity(lang, std::slice::from_mut(&mut client), Some(&diffs)) => {
                let Ok(mut event) = activity else {
                    let _ = events.send(ControlEvent::ControlClosed).await;
                    return;
                };
                if let ControlEvent::File(file) = &mut event
                    && let FileBridgeEvent::Update(update) = file.as_mut()
                {
                    let Some((local, _)) = file_subscriptions.iter()
                        .find(|(_, wire)| **wire == update.subscription_id)
                    else { continue };
                    update.subscription_id.clone_from(local);
                }
                if events.send(event).await.is_err() {
                    return;
                }
                continue;
            }
        };
        let produced: Vec<ControlEvent> = match command {
            ControlCommand::FetchPluginCatalog {
                cached_client_bundles,
            } => match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                .await
            {
                Ok(plugin_client) => {
                    fetch_plugin_catalog_control_event(lang, plugin_client, cached_client_bundles)
                        .await
                        .into_iter()
                        .collect()
                }
                Err(error) => {
                    let (code, message) = client_error_parts(lang.get(), error);
                    vec![ControlEvent::PluginCatalogFailed { code, message }]
                }
            },
            ControlCommand::SubscribePluginRpc {
                plugin_id,
                invocation,
                events,
                cancel,
            } => {
                // recv drives its connection. Keep it independent of the command queue so
                // even an idle subscription cannot block other RPCs or its own release.
                let connector = connector.clone();
                tokio::spawn(async move {
                    if let Err(error) =
                        drive_plugin_subscription(connector, plugin_id, invocation, &events, cancel)
                            .await
                    {
                        events.send(RpcSubscriptionEvent::Closed(Some(
                            client_error_parts(Lang::En, error).1,
                        )));
                    }
                });
                Vec::new()
            }
            ControlCommand::InvokePluginRpc(request) => {
                match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                    .await
                {
                    Ok(plugin_client) => invoke_plugin_rpc_control(plugin_client, request).await,
                    Err(error) => {
                        let (_, message) = client_error_parts(lang.get(), error);
                        fail_plugin_rpc_control(request, message);
                    }
                }
                Vec::new()
            }
            ControlCommand::ImportSession {
                generation,
                options,
            } => {
                // The directory subscriptions deliver the workspace and agent upserts.
                let result = client
                    .import_agent(options)
                    .await
                    .map(Box::new)
                    .map_err(|error| error.to_string());
                vec![ControlEvent::Emit(Box::new(BridgeEvent::SessionImported {
                    generation,
                    result,
                }))]
            }
            ControlCommand::ListArchivedWorkspaces(query, include_background, reply, wake) => {
                reply.send(recovery::list(lang, &mut client, query, include_background).await);
                wake();
                Vec::new()
            }
            ControlCommand::RecoverWorkspace(workspace_id, reply, wake) => {
                reply.send(recovery::recover(lang, &mut client, &workspace_id).await);
                wake();
                Vec::new()
            }
            ControlCommand::Branch(query, wake) => {
                bridge_composer::branch_query(&mut client, query, lang).await;
                wake();
                Vec::new()
            }
            ControlCommand::Schedule(server_id, request) => {
                let result = execute_schedule(&mut client, &request)
                    .await
                    .map_err(|error| client_error_parts(lang.get(), error).1);
                vec![ControlEvent::Emit(Box::new(BridgeEvent::Schedule(
                    server_id, request, result,
                )))]
            }
            ControlCommand::File(mut request) => {
                if matches!(request.operation, FileOperation::Close) {
                    if let Some(id) = file_subscriptions.remove(&request.subscription_id) {
                        let _ = client.fs_file_unsubscribe(&id).await;
                    }
                    Vec::new()
                } else {
                    let result = request
                        .execute(&mut client, &mut file_subscriptions, lang)
                        .await;
                    vec![ControlEvent::File(Box::new(request.reply(result)))]
                }
            }
            ControlCommand::Explorer(command) => {
                if let BridgeCommand::ExplorerDuplicate { workspace, .. }
                | BridgeCommand::ExplorerDelete { workspace, .. }
                | BridgeCommand::ExplorerDiscard { workspace, .. }
                | BridgeCommand::ExplorerCreate { workspace, .. }
                | BridgeCommand::ExplorerRename { workspace, .. }
                | BridgeCommand::ExplorerPullRequest { workspace, .. } = &*command
                {
                    // A forge can take seconds to answer; file operations do not wait for it.
                    let forge = matches!(*command, BridgeCommand::ExplorerPullRequest { .. });
                    let worker = entry_workers
                        .entry((workspace.clone(), forge))
                        .or_insert_with(|| spawn_entry_worker(connector.clone(), events.clone()));
                    if let BridgeCommand::ExplorerPullRequest {
                        read: PullRequestRead::Pipeline { after, .. },
                        ..
                    } = &*command
                        && !after.is_zero()
                    {
                        let (after, worker) = (*after, worker.clone());
                        tokio::spawn(async move {
                            time::sleep(after).await;
                            let _ = worker.send(command).await;
                        });
                        continue;
                    }
                    if let Err(error) = worker.try_send(command) {
                        let event = explorer_event(
                            *error.into_inner(),
                            Err(tr(lang.get(), "ファイル操作に失敗しました").into()),
                        );
                        if events
                            .send(ControlEvent::Emit(Box::new(event)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    continue;
                }
                if let BridgeCommand::ExplorerChangesUnsubscribe { workspace } = &*command {
                    diffs.unsubscribe(&mut client, workspace).await;
                    continue;
                }
                let result = if let BridgeCommand::ExplorerChanges {
                    workspace,
                    cwd,
                    mode,
                    base_ref,
                    ignore_whitespace,
                    generation,
                } = &*command
                {
                    diffs
                        .subscribe(
                            &mut client,
                            workspace,
                            cwd,
                            paseo_protocol::CheckoutDiffCompare {
                                mode: *mode,
                                base_ref: base_ref.clone(),
                                ignore_whitespace: ignore_whitespace.then_some(true),
                            },
                            *generation,
                        )
                        .await
                // The HTTP download route is only reachable on a direct connection to the
                // displayed host; a routed session downloads over its session socket instead.
                } else if let BridgeCommand::ExplorerDownload {
                    cwd,
                    path,
                    destination,
                    ..
                } = &*command
                    && !routed
                    && let Some(transport) = download_transport(&connector.endpoint)
                {
                    match explorer_download_token(&mut client, cwd, path, lang).await {
                        Ok((token, size)) => {
                            let destination = destination.clone();
                            let events = events.clone();
                            let lang = lang.clone();
                            tokio::spawn(async move {
                                let result = download_explorer_file(
                                    transport,
                                    token,
                                    size,
                                    &destination,
                                    &lang,
                                )
                                .await;
                                let event = explorer_event(*command, result);
                                let _ = events.send(ControlEvent::Emit(Box::new(event))).await;
                            });
                            continue;
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    execute_explorer(&mut client, &command, lang).await
                };
                vec![ControlEvent::Emit(Box::new(explorer_event(
                    *command, result,
                )))]
            }
            ControlCommand::FetchProviders {
                cwd,
                generation,
                cached_hash,
                icon_hash,
            } => {
                let reply = bridge_composer::fetch_providers(
                    &mut client,
                    cwd,
                    generation,
                    cached_hash,
                    icon_hash.as_deref(),
                )
                .await;
                provider_events(reply, generation)
            }
            ControlCommand::FetchDraftControls(query) => vec![ControlEvent::Emit(Box::new(
                bridge_composer::fetch_draft_controls(lang, &mut client, query).await,
            ))],
            ControlCommand::ArchiveAgents(ids) => {
                for agent_id in ids {
                    let error = client
                        .archive_agent(&agent_id)
                        .await
                        .err()
                        .map(|e| e.to_string());
                    let event = BridgeEvent::AgentArchiveFinished { agent_id, error };
                    if events
                        .send(ControlEvent::Emit(Box::new(event)))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                continue;
            }
            ControlCommand::RenameAgent(id, name) => {
                tab_result(match client.update_agent(&id, &name).await {
                    Ok(ack) if ack.accepted => Ok(()),
                    Ok(ack) => Err(ack
                        .error
                        .as_option()
                        .cloned()
                        .unwrap_or_else(|| tr(lang.get(), "名前の変更が拒否されました").into())),
                    Err(e) => Err(e.to_string()),
                })
            }
            ControlCommand::InterruptAgent { agent_id } => {
                match interrupt_agent_control_event(lang, &mut client, agent_id.clone()).await {
                    Some(error) => vec![
                        ControlEvent::Emit(Box::new(BridgeEvent::InterruptFailed { agent_id })),
                        error,
                    ],
                    None => Vec::new(),
                }
            }
            ControlCommand::RespondPermission {
                agent_id,
                permission_id,
                response,
            } => {
                respond_permission_control_events(
                    &mut client,
                    &events,
                    agent_id,
                    permission_id,
                    response,
                )
                .await
            }
            ControlCommand::ListPlugins => {
                match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                    .await
                {
                    Ok(plugin_client) => list_plugins_control_events(lang, plugin_client).await,
                    Err(error) => {
                        let (code, message) = client_error_parts(lang.get(), error);
                        vec![ControlEvent::PluginListFailed { code, message }]
                    }
                }
            }
            ControlCommand::LoadPluginSettings => {
                match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                    .await
                {
                    Ok(plugin_client) => load_plugin_settings(lang, plugin_client).await,
                    Err(error) => vec![
                        gallery_event(PluginGalleryUpdate::Config(None)),
                        gallery_event(PluginGalleryUpdate::LoadFailed(plugin_error_message(
                            lang, error,
                        ))),
                    ],
                }
            }
            ControlCommand::SetPluginsEnabled { enabled } => {
                match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                    .await
                {
                    Ok(plugin_client) => {
                        let result = set_plugins_enabled(lang, &mut *plugin_client, enabled)
                            .await
                            .map(PluginGalleryUpdate::Enabled);
                        finish_gallery_mutation(lang, &mut *plugin_client, result).await
                    }
                    Err(error) => {
                        vec![gallery_event(PluginGalleryUpdate::Failed(
                            plugin_error_message(lang, error),
                        ))]
                    }
                }
            }
            ControlCommand::InstallPlugin {
                source,
                enable_first,
            } => match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                .await
            {
                Ok(plugin_client) => {
                    if enable_first {
                        match set_plugins_enabled(lang, &mut *plugin_client, true).await {
                            Ok(true) => {
                                if events
                                    .send(gallery_event(PluginGalleryUpdate::Config(Some(true))))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            result => {
                                let message = result.err().unwrap_or_else(|| {
                                    tr(lang.get(), "プラグインが無効になっています").into()
                                });
                                if events
                                    .send(gallery_event(PluginGalleryUpdate::Failed(message)))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                continue;
                            }
                        }
                    }
                    let result = install_plugin(lang, &mut *plugin_client, source).await;
                    finish_gallery_mutation(lang, &mut *plugin_client, result).await
                }
                Err(error) => vec![gallery_event(PluginGalleryUpdate::Failed(
                    plugin_error_message(lang, error),
                ))],
            },
            ControlCommand::RemovePlugin { plugin_id } => {
                match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                    .await
                {
                    Ok(plugin_client) => {
                        let result = remove_plugin(lang, &mut *plugin_client, plugin_id).await;
                        finish_gallery_mutation(lang, &mut *plugin_client, result).await
                    }
                    Err(error) => vec![gallery_event(PluginGalleryUpdate::Failed(
                        plugin_error_message(lang, error),
                    ))],
                }
            }
            ControlCommand::EnablePlugin { plugin_id } => {
                plugin_action_events(
                    plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                        .await,
                    lang,
                    plugin_id,
                    PluginActionKind::Enable,
                )
                .await
            }
            ControlCommand::DisablePlugin { plugin_id } => {
                plugin_action_events(
                    plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                        .await,
                    lang,
                    plugin_id,
                    PluginActionKind::Disable,
                )
                .await
            }
            ControlCommand::ReloadPlugin { plugin_id } => {
                plugin_action_events(
                    plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                        .await,
                    lang,
                    plugin_id,
                    PluginActionKind::Reload,
                )
                .await
            }
            ControlCommand::SetPluginRequired {
                plugin_id,
                required,
            } => {
                plugin_action_events(
                    plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                        .await,
                    lang,
                    plugin_id,
                    required_action(required),
                )
                .await
            }
            ControlCommand::FetchPluginLogs { plugin_id } => {
                match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                    .await
                {
                    Ok(plugin_client) => {
                        fetch_plugin_logs_control_event(lang, plugin_client, plugin_id)
                            .await
                            .into_iter()
                            .collect()
                    }
                    Err(error) => {
                        let (code, message) = client_error_parts(lang.get(), error);
                        vec![ControlEvent::PluginLogsFailed {
                            plugin_id,
                            code,
                            message,
                        }]
                    }
                }
            }
            ControlCommand::FetchPluginRegistryDetail { id } => {
                let result = match plugin_control_client(
                    &mut client,
                    &connector,
                    routed,
                    &mut plugin_manager,
                )
                .await
                {
                    Ok(plugin_client) => {
                        let request_id = new_request_id();
                        let request = SessionInboundMessage::PluginRegistryGet(Box::new(
                            paseo_protocol::PluginRegistryGetRequestPayload {
                                request_id: request_id.clone(),
                                id: id.clone(),
                            },
                        ));
                        match plugin_client.request(request, &request_id).await {
                            Ok(SessionOutboundMessage::PluginRegistryGetResponse { payload }) => {
                                plugin_registry_detail(payload.plugin)
                            }
                            Ok(_) => Err(tr(
                                lang.get(),
                                "プラグインレジストリの詳細取得に対してデーモンから予期しない応答がありました",
                            )
                            .into()),
                            Err(error) => Err(plugin_error_message(lang, error)),
                        }
                    }
                    Err(error) => Err(plugin_error_message(lang, error)),
                };
                vec![ControlEvent::Emit(Box::new(
                    BridgeEvent::PluginRegistryDetail { id, result },
                ))]
            }
            ControlCommand::PreviewPluginUpdates => {
                let result = match plugin_control_client(
                    &mut client,
                    &connector,
                    routed,
                    &mut plugin_manager,
                )
                .await
                {
                    Ok(plugin_client) => match plugin_client.preview_plugin_updates().await {
                        Err(paseo_client::ClientError::Rpc { code, message, .. })
                            if matches!(
                                code.as_deref(),
                                Some(
                                    "unknown_schema"
                                        | "unknown_request"
                                        | "unsupported_request"
                                        | "unsupported"
                                )
                            ) || (code.is_none() && {
                                let message = message.to_ascii_lowercase();
                                message.starts_with("unknown request")
                                    || message.starts_with("unsupported request")
                            }) =>
                        {
                            Ok(Vec::new())
                        }
                        result => result.map_err(|error| plugin_error_message(lang, error)),
                    },
                    Err(error) => Err(plugin_error_message(lang, error)),
                };
                vec![ControlEvent::Emit(Box::new(
                    BridgeEvent::PluginUpdatePreview { result },
                ))]
            }
            ControlCommand::ApplyPluginUpdates { proposals } => {
                match plugin_control_client(&mut client, &connector, routed, &mut plugin_manager)
                    .await
                {
                    Ok(plugin_client) => {
                        let result = plugin_client
                            .apply_plugin_updates(proposals)
                            .await
                            .map_err(|error| plugin_error_message(lang, error));
                        let mut produced = vec![ControlEvent::Emit(Box::new(
                            BridgeEvent::PluginUpdateApplied { result },
                        ))];
                        produced.extend(list_plugins_control_events(lang, plugin_client).await);
                        produced
                    }
                    Err(error) => vec![ControlEvent::Emit(Box::new(
                        BridgeEvent::PluginUpdateApplied {
                            result: Err(plugin_error_message(lang, error)),
                        },
                    ))],
                }
            }
        };
        for event in produced {
            if events.send(event).await.is_err() {
                return;
            }
        }
    }
}

fn tab_error(message: String) -> BridgeEvent {
    BridgeEvent::WorkspaceAction(WorkspaceActionEvent::Toast(message))
}

fn tab_result(result: Result<(), String>) -> Vec<ControlEvent> {
    result
        .err()
        .map(|message| ControlEvent::Emit(Box::new(tab_error(message))))
        .into_iter()
        .collect()
}

/// Code and message for a control-connection request failure. Protocol errors
/// (malformed daemon replies) carry the same `daemon protocol error` label as
/// handshake and event-stream failures.
fn client_error_parts(lang: Lang, error: paseo_client::ClientError) -> (Option<String>, String) {
    match error {
        paseo_client::ClientError::Rpc { code, message, .. } => (code, message),
        paseo_client::ClientError::Protocol { message }
        | paseo_client::ClientError::InvalidResponse { message, .. } => (
            None,
            trf(lang, "デーモンのプロトコルエラー: {0}", &[&message]),
        ),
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
    lang: Lang,
    plugin_id: &str,
) -> Result<paseo_protocol::PluginId, (Option<String>, String)> {
    paseo_protocol::PluginId::new(plugin_id).map_err(|error| {
        (
            Some("invalid_plugin_id".to_owned()),
            trf(
                lang,
                "プラグイン ID {0} が無効です: {1}",
                &[plugin_id, &error],
            ),
        )
    })
}

async fn fetch_plugin_catalog_control_event(
    lang: &LangHandle,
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
            message: tr(
                lang.get(),
                "プラグインカタログの取得に対してデーモンから予期しない応答がありました",
            )
            .to_owned(),
        },
        Err(error) => {
            let (code, message) = client_error_parts(lang.get(), error);
            ControlEvent::PluginCatalogFailed { code, message }
        }
    })
}

fn forge_auth_guidance(
    lang: Lang,
    forge: Option<&str>,
    state: Option<&str>,
    host: Option<&str>,
) -> Option<String> {
    let (brand, cli) = match forge {
        Some("gitlab") => ("GitLab", "glab"),
        Some("github") => ("GitHub", "gh"),
        _ => {
            let guidance = match state? {
                "unauthenticated" => "リポジトリのホスティングサービスにログインしてください。",
                "cli_missing" => {
                    "リポジトリのホスティングサービス用の CLI をインストールしてください。"
                }
                _ => return None,
            };
            return Some(tr(lang, guidance).to_owned());
        }
    };
    match state? {
        "unauthenticated" => {
            let command = match (forge, host.filter(|h| !h.is_empty())) {
                (Some("gitlab"), Some(host)) => format!("glab auth login --hostname {host}"),
                _ => format!("{cli} auth login"),
            };
            Some(trf(
                lang,
                "{0} の機能を使うには {1} を実行してください。",
                &[brand, &command],
            ))
        }
        "cli_missing" => Some(trf(
            lang,
            "{0} の機能を使うには {1} CLI をインストールしてください。",
            &[brand, cli],
        )),
        _ => None,
    }
}

fn decode_plugin_search(
    lang: Lang,
    schema: Option<&paseo_plugin_ui::PluginSchemaShape>,
    output: Value,
) -> Result<Items, String> {
    #[derive(serde::Deserialize)]
    struct Output {
        items: Vec<crate::composer::PluginAttachmentItem>,
    }
    let normalized = match schema {
        Some(schema) => schema.validate(&output)?,
        None => output,
    };
    serde_json::from_value::<Output>(normalized)
        .map(|o| Items::Plugin(o.items))
        .map_err(|_| tr(lang, "プラグインの検索結果を読み込めませんでした。").into())
}

#[test]
fn only_gitlab_login_targets_the_checkout_host() {
    let login = |lang, forge| {
        forge_auth_guidance(
            lang,
            Some(forge),
            Some("unauthenticated"),
            Some("gitlab.acme.com"),
        )
        .unwrap()
    };
    assert_eq!(
        login(Lang::Ja, "gitlab"),
        "GitLab の機能を使うには glab auth login --hostname gitlab.acme.com を実行してください。"
    );
    assert_eq!(
        login(Lang::En, "gitlab"),
        "Run glab auth login --hostname gitlab.acme.com to use GitLab features."
    );
    assert!(!login(Lang::Ja, "github").contains("--hostname"));
}

#[test]
fn forge_guidance_distinguishes_providers_and_unknown_hosts() {
    for (state, command) in [
        ("unauthenticated", "glab auth login"),
        ("cli_missing", "glab"),
    ] {
        let guidance = |forge| forge_auth_guidance(Lang::Ja, forge, Some(state), None).unwrap();
        assert!(guidance(Some("gitlab")).contains(command));
        assert!(guidance(Some("github")).contains("GitHub"));
        assert_eq!(guidance(None), guidance(Some("other")));
        assert!(!guidance(None).contains("GitHub"));
    }
    assert_eq!(
        forge_auth_guidance(Lang::Ja, Some("gitlab"), Some("authenticated"), None),
        None
    );
}

#[test]
fn plugin_search_applies_item_defaults_before_deserialization() {
    use paseo_plugin_ui::PluginSchemaShape as Schema;
    let mut fields = ["id", "identifier", "title", "url", "text"]
        .into_iter()
        .map(|name| (name.to_owned(), Schema::String))
        .collect::<std::collections::BTreeMap<_, _>>();
    fields.insert(
        "resourceType".into(),
        Schema::Default(Box::new(Schema::String), serde_json::json!("issue")),
    );
    let schema = Schema::Object {
        fields: [(
            "items".into(),
            Schema::Array(Box::new(Schema::Object { fields })),
        )]
        .into(),
    };
    let raw = serde_json::json!({"items":[{"id":"1","identifier":"A-1","title":"Title","url":"https://example.org","text":"Body"}]});
    assert!(decode_plugin_search(Lang::Ja, None, raw.clone()).is_err());
    let Ok(Items::Plugin(items)) = decode_plugin_search(Lang::Ja, Some(&schema), raw) else {
        panic!("default resource type should make the item valid");
    };
    assert_eq!(items[0].resource_type, "issue");
}

async fn search_attachments(
    lang: &LangHandle,
    client: &mut DaemonClient,
    search: Search,
) -> Result<Items, String> {
    match search {
        Search::Forge(request, forge, host) => {
            let response = client
                .forge_search(request)
                .await
                .map_err(|e| client_error_parts(lang.get(), e).1)?;
            let provider = response
                .items
                .iter()
                .find_map(|item| item.forge.as_deref())
                .or(forge.as_deref());
            if let Some(message) = forge_auth_guidance(
                lang.get(),
                provider,
                response.auth_state.as_deref(),
                host.as_deref(),
            ) {
                return Err(message);
            }
            if let Some(error) = response.error.into_option() {
                return Err(error);
            }
            Ok(Items::Forge(response.items))
        }
        Search::Plugin {
            plugin_id,
            method,
            query,
            request_id,
            output: schema,
        } => {
            let output = plugin_rpc(
                lang,
                client,
                plugin_id,
                method,
                serde_json::json!({"query":query}),
                request_id,
            )
            .await
            .map_err(|e| e.message)?;
            decode_plugin_search(lang.get(), schema.as_ref(), output)
        }
    }
}

async fn plugin_rpc(
    lang: &LangHandle,
    client: &mut DaemonClient,
    plugin_id: String,
    method: String,
    input: Value,
    request_id: String,
) -> Result<Value, HostCallError> {
    let plugin_id = validated_plugin_id(lang.get(), &plugin_id)
        .map_err(|(_, message)| HostCallError::new(message))?;
    let method =
        paseo_protocol::validated::NonEmptyString::new(method).map_err(HostCallError::new)?;
    let input = if input.is_null() {
        paseo_protocol::OptionalNullable::Null
    } else {
        paseo_protocol::OptionalNullable::Value(input)
    };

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
        Ok(_other) => Err(HostCallError::new(tr(
            lang.get(),
            "プラグイン RPC の呼び出しに対してデーモンから予期しない応答がありました",
        ))),
        Err(error) => {
            let (_, message) = client_error_parts(lang.get(), error);
            Err(HostCallError::new(message))
        }
    }
}

async fn drive_plugin_subscription(
    connector: ComposerConnector,
    plugin_id: String,
    invocation: RpcInvocation,
    events: &RpcEventSink,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), paseo_client::ClientError> {
    use paseo_client::PluginRpcEvent;
    let mut client = connector.connect_plugins().await?;
    if cancel.try_recv() != Err(tokio::sync::oneshot::error::TryRecvError::Empty) {
        events.send(RpcSubscriptionEvent::Closed(None));
        return Ok(());
    }
    let (id, mut receiver) = client
        .subscribe_plugin_rpc(&plugin_id, &invocation.method, invocation.input)
        .await?;
    events.send(RpcSubscriptionEvent::Ready);
    loop {
        let event = tokio::select! {
            biased;
            _ = &mut cancel => {
                client.release_subscription(&id).await?;
                events.send(RpcSubscriptionEvent::Closed(None));
                return Ok(());
            }
            event = receiver.recv(&mut client) => event?,
        };
        let output = match event {
            Some(PluginRpcEvent::Json(value)) => RpcOutput::Json(Some(value)),
            Some(PluginRpcEvent::Binary(bytes)) => RpcOutput::Binary(bytes),
            Some(PluginRpcEvent::Closed(reason)) => {
                events.send(RpcSubscriptionEvent::Closed(reason));
                return Ok(());
            }
            None => {
                events.send(RpcSubscriptionEvent::Closed(None));
                return Ok(());
            }
        };
        events.send(RpcSubscriptionEvent::Event(output));
    }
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

    // This callback returns an RPC result to plugin code, not a desktop notification.
    let result = client
        .invoke_plugin_rpc_output(&plugin_id, &method, input)
        .await
        .map(|output| match output {
            paseo_client::PluginRpcOutput::Json(value) => RpcOutput::Json(value),
            paseo_client::PluginRpcOutput::Binary(bytes) => RpcOutput::Binary(bytes),
        })
        .map_err(|error| HostCallError::new(client_error_parts(Lang::En, error).1));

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

fn gallery_event(update: PluginGalleryUpdate) -> ControlEvent {
    ControlEvent::Emit(Box::new(BridgeEvent::PluginGallery(update)))
}

fn plugin_error_message(lang: &LangHandle, error: paseo_client::ClientError) -> String {
    let (code, message) = client_error_parts(lang.get(), error);
    daemon_error_message(code, message)
}

async fn load_plugin_settings(lang: &LangHandle, client: &mut DaemonClient) -> Vec<ControlEvent> {
    use PluginGalleryUpdate::{Categories, Config, LoadFailed, Registry};
    // The config is delivered after the registry below, so a save can finish in between.
    let read_at = Some(Instant::now());
    let mut events = match client.get_daemon_config().await {
        // This manager-only read already runs on every connection, even with settings closed.
        Ok(config) => vec![
            gallery_event(Config(Some(config.plugins_enabled.unwrap_or(false)))),
            ControlEvent::Emit(Box::new(BridgeEvent::ManagerConfigChanged {
                server_id: client.server_info().server_id.as_str().to_owned(),
                config: serde_json::to_value(config).expect("serializable daemon config"),
                read_at,
            })),
        ],
        // Older daemons reject this RPC. Leave the global switch hidden.
        Err(paseo_client::ClientError::Rpc { .. }) => vec![gallery_event(Config(None))],
        Err(error) => vec![
            gallery_event(Config(None)),
            gallery_event(LoadFailed(plugin_error_message(lang, error))),
        ],
    };
    let supported = client
        .server_info()
        .features
        .as_ref()
        .and_then(|features| features.get("pluginRegistry"))
        .and_then(Value::as_bool)
        == Some(true);
    if !supported {
        events.push(gallery_event(Registry(None)));
        return events;
    }
    let request_id = new_request_id();
    let request = SessionInboundMessage::PluginRegistryList(Box::new(
        paseo_protocol::PluginRegistryListRequestPayload {
            request_id: request_id.clone(),
        },
    ));
    let registry = match client.request(request, &request_id).await {
        Ok(SessionOutboundMessage::PluginRegistryListResponse { payload }) => {
            let index = payload.index;
            let categories: Vec<(String, String)> = index
                .categories
                .iter()
                .map(|category| (category.slug.clone(), category.label.clone()))
                .collect();
            let labels = categories.iter().map(|(_, label)| label.clone());
            events.push(gallery_event(Categories(labels.collect())));
            let review_policy_url = index.registry.review_policy_url.clone();
            let featured = index.featured;
            Registry(Some(
                index
                    .plugins
                    .into_iter()
                    .map(|listing| {
                        let featured_rank = featured.iter().position(|id| *id == listing.id);
                        crate::state::PluginRegistryEntry {
                            featured_rank,
                            ..plugin_registry_entry(
                                listing,
                                &categories,
                                review_policy_url.as_deref(),
                            )
                        }
                    })
                    .collect(),
            ))
        }
        Ok(_) => LoadFailed(
            tr(
                lang.get(),
                "プラグインレジストリの一覧取得に対してデーモンから予期しない応答がありました",
            )
            .into(),
        ),
        Err(error) => LoadFailed(plugin_error_message(lang, error)),
    };
    events.push(gallery_event(registry));
    events
}

async fn set_plugins_enabled(
    lang: &LangHandle,
    client: &mut DaemonClient,
    enabled: bool,
) -> Result<bool, String> {
    client
        .set_daemon_config(paseo_protocol::MutableDaemonConfigPatch {
            plugins_enabled: Some(enabled),
            ..Default::default()
        })
        .await
        .map(|config| config.plugins_enabled.unwrap_or(false))
        .map_err(|e| plugin_error_message(lang, e))
}

async fn install_plugin(
    lang: &LangHandle,
    client: &mut DaemonClient,
    source: PluginInstallSource,
) -> Result<PluginGalleryUpdate, String> {
    let request_id = new_request_id();
    let request = match source {
        PluginInstallSource::Directory(path) => SessionInboundMessage::PluginDirectoryInstall(
            Box::new(paseo_protocol::PluginDirectoryInstallRequestPayload {
                request_id: request_id.clone(),
                path: paseo_protocol::NonEmptyString::new(path)?,
                id: None,
            }),
        ),
        PluginInstallSource::Registry(source) => SessionInboundMessage::PluginSourceInstall(
            Box::new(paseo_protocol::PluginSourceInstallRequestPayload {
                request_id: request_id.clone(),
                source: paseo_protocol::NonEmptyString::new(source)?,
                id: None,
                r#ref: None,
                plugin_path: None,
            }),
        ),
    };
    match client
        .request(request, &request_id)
        .await
        .map_err(|e| plugin_error_message(lang, e))?
    {
        SessionOutboundMessage::PluginSourceInstallResponse { .. }
        | SessionOutboundMessage::PluginDirectoryInstallResponse { .. } => {
            Ok(PluginGalleryUpdate::Installed)
        }
        _ => Err(tr(
            lang.get(),
            "プラグインのインストールに対してデーモンから予期しない応答がありました",
        )
        .into()),
    }
}

async fn remove_plugin(
    lang: &LangHandle,
    client: &mut DaemonClient,
    plugin_id: String,
) -> Result<PluginGalleryUpdate, String> {
    let request_id = new_request_id();
    let request = SessionInboundMessage::PluginRemove(Box::new(PluginIdRequestPayload {
        request_id: request_id.clone(),
        plugin_id: validated_plugin_id(lang.get(), &plugin_id).map_err(|(_, message)| message)?,
    }));
    match client
        .request(request, &request_id)
        .await
        .map_err(|e| plugin_error_message(lang, e))?
    {
        SessionOutboundMessage::PluginRemoveResponse { .. } => {
            Ok(PluginGalleryUpdate::Removed(plugin_id))
        }
        _ => Err(tr(
            lang.get(),
            "プラグインの削除に対してデーモンから予期しない応答がありました",
        )
        .into()),
    }
}

async fn finish_gallery_mutation(
    lang: &LangHandle,
    client: &mut DaemonClient,
    result: Result<PluginGalleryUpdate, String>,
) -> Vec<ControlEvent> {
    let mut events = vec![gallery_event(
        result.unwrap_or_else(PluginGalleryUpdate::Failed),
    )];
    // Enabling before an install may have succeeded even if the install failed.
    events.extend(list_plugins_control_events(lang, client).await);
    events
}

async fn list_plugins_control_events(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Vec<ControlEvent> {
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
            message: tr(
                lang.get(),
                "プラグイン一覧の取得に対してデーモンから予期しない応答がありました",
            )
            .to_owned(),
        },
        Err(error) => {
            let (code, message) = client_error_parts(lang.get(), error);
            ControlEvent::PluginListFailed { code, message }
        }
    };
    vec![event]
}

async fn plugin_mutation_control_events(
    lang: &LangHandle,
    client: &mut DaemonClient,
    plugin_id: String,
    action: PluginActionKind,
) -> Vec<ControlEvent> {
    let wire_plugin_id = match validated_plugin_id(lang.get(), &plugin_id) {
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
        PluginActionKind::Require | PluginActionKind::Unrequire => {
            SessionInboundMessage::PluginSetRequired(Box::new(PluginSetRequiredRequestPayload {
                request_id: request_id.clone(),
                plugin_id: wire_plugin_id.clone(),
                required: action == PluginActionKind::Require,
            }))
        }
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
                PluginActionKind::Require | PluginActionKind::Unrequire => {
                    matches!(
                        &message,
                        SessionOutboundMessage::PluginSetRequiredResponse { .. }
                    )
                }
            };
            if expected_response {
                PluginActionOutcome::Succeeded
            } else {
                PluginActionOutcome::Failed {
                    code: None,
                    message: tr(
                        lang.get(),
                        "プラグインの変更に対してデーモンから予期しない応答がありました",
                    )
                    .to_owned(),
                }
            }
        }
        Err(error) => {
            let (code, message) = client_error_parts(lang.get(), error);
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
    events.extend(list_plugins_control_events(lang, client).await);
    events
}

async fn fetch_plugin_logs_control_event(
    lang: &LangHandle,
    client: &mut DaemonClient,
    plugin_id: String,
) -> Option<ControlEvent> {
    let wire_plugin_id = match validated_plugin_id(lang.get(), &plugin_id) {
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
            message: tr(
                lang.get(),
                "プラグインログの取得に対してデーモンから予期しない応答がありました",
            )
            .to_owned(),
        },
        Err(error) => {
            let (code, message) = client_error_parts(lang.get(), error);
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

fn plugin_registry_entry(
    listing: paseo_protocol::PluginListing,
    categories: &[(String, String)],
    review_policy_url: Option<&str>,
) -> crate::state::PluginRegistryEntry {
    let scorecard = listing.extra.get("scorecardSummary");
    let review = scorecard.and_then(|value| value.get("review"));
    crate::state::PluginRegistryEntry {
        // As in the gallery install sheet, the daemon resolves the listing ID.
        source: listing.id.clone(),
        featured_rank: None,
        id: listing.id.clone(),
        title: listing.name,
        description: listing.description,
        author: listing
            .author
            .name
            .clone()
            .or_else(|| Some(listing.author.github.clone())),
        author_github: Some(listing.author.github.clone()),
        author_npm: listing.author.npm.clone(),
        author_bio: listing.author.bio.clone(),
        author_website: listing.author.website.clone(),
        icon: listing.icon.clone(),
        media: listing.media.clone(),
        installs: listing.installs,
        version: listing
            .artifact
            .version
            .clone()
            .or_else(|| listing.artifact.commit.as_deref().map(short_revision)),
        repository_url: Some(listing.repository.url.clone()),
        license: listing
            .extra
            .get("license")
            .and_then(Value::as_str)
            .map(str::to_owned),
        requirements_paseo: listing
            .extra
            .get("requirements")
            .and_then(|value| value.get("paseo"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        requirements_app: listing
            .extra
            .get("requirements")
            .and_then(|value| value.get("app"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        categories: listing
            .categories
            .iter()
            .map(|slug| {
                let known = categories.iter().find(|(known, _)| known == slug);
                known.map_or(slug, |(_, label)| label).clone()
            })
            .collect(),
        artifact_kind: listing.artifact.kind.clone(),
        npm_package: listing
            .artifact
            .package
            .clone()
            .filter(|_| listing.artifact.kind == "npm"),
        artifact_commit: listing.artifact.commit.clone(),
        review_policy_url: review_policy_url.map(str::to_owned),
        scorecard_health_grade: scorecard
            .and_then(|value| value.pointer("/health/grade"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        review_status: review
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        review_score: review
            .and_then(|value| value.get("score"))
            .and_then(Value::as_u64)
            .and_then(|score| u8::try_from(score).ok()),
        review_note_count: review
            .and_then(|value| value.get("noteCount"))
            .and_then(Value::as_u64),
        translations: listing
            .extra
            .get("translations")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default(),
        links: listing_links(
            &listing.extra,
            "links",
            |link: &crate::state::PluginActionLink| &link.url,
        ),
        funding: crate::plugin_funding::distinct(listing_links(
            &listing.extra,
            "funding",
            |link: &crate::state::PluginFundingLink| &link.url,
        )),
        published_at: Some(listing.published_at),
        updated_at: Some(listing.updated_at),
    }
}

/// The listing's links to `https:` addresses (upstream `pluginSafeLinks`).
fn listing_links<T: serde::de::DeserializeOwned>(
    extra: &BTreeMap<String, Value>,
    field: &str,
    url: fn(&T) -> &str,
) -> Vec<T> {
    let links = extra.get(field).and_then(Value::as_array);
    links
        .into_iter()
        .flatten()
        .filter_map(|link| serde_json::from_value(link.clone()).ok())
        .filter(|link| url(link).starts_with("https://"))
        .collect()
}

fn plugin_registry_detail(
    detail: paseo_protocol::PluginListingDetail,
) -> Result<crate::state::PluginRegistryDetail, String> {
    let extra = &detail.listing.extra;
    let overview_translations = extra
        .get("overviewTranslations")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("invalid overviewTranslations: {error}"))?
        .unwrap_or_default();
    let health = extra
        .get("health")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("invalid health scorecard: {error}"))?;
    let review = extra
        .get("review")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("invalid review scorecard: {error}"))?;
    let history = extra
        .get("history")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("invalid plugin history: {error}"))?
        .unwrap_or_default();
    Ok(crate::state::PluginRegistryDetail {
        readme: detail.readme,
        overview_translations,
        health,
        review,
        history,
    })
}

fn plugin_installation(item: DaemonPluginListItem) -> PluginInstallation {
    let DaemonPluginListItem {
        id,
        name,
        icon,
        media,
        description,
        path,
        enabled,
        required,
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
    let registry_id = installation.and_then(|installation| match installation.identity {
        PluginSourceIdentity::Git { registry, .. } | PluginSourceIdentity::Npm { registry, .. } => {
            registry.map(|listing| listing.id)
        }
        PluginSourceIdentity::Directory { .. } => None,
    });
    PluginInstallation {
        registry_id,
        title,
        version,
        source,
        enabled,
        required: required == Some(true),
        status: match status {
            DaemonPluginStatus::Running => PluginStatus::Running,
            DaemonPluginStatus::Disabled => PluginStatus::Disabled,
            DaemonPluginStatus::Failed => PluginStatus::Failed,
        },
        directory: path,
        error,
        id,
        description,
        icon,
        media: media.unwrap_or_default(),
    }
}

#[test]
fn plugin_registry_listing_and_detail_map_scorecard_history_and_author_facts() {
    let listing: paseo_protocol::PluginListing = serde_json::from_value(serde_json::json!({
        "id": "supermomonga/paseo-harness",
        "name": "Paseo Harness",
        "description": "Agent harness",
        "categories": ["providers"],
        "author": {"github": "supermomonga", "name": "supermomonga", "npm": "supermomonga", "bio": "bio", "website": "https://example.com"},
        "repository": {"url": "https://github.com/supermomonga/paseo-harness"},
        "artifact": {"kind": "npm", "package": "@supermomonga/paseo-harness-provider", "version": "0.4.0"},
        "icon": "https://example.com/icon.png",
        "media": ["https://example.com/1.png"],
        "submittedAt": "2026-12-01T00:00:00Z",
        "reviewedAt": "2026-12-01T00:00:00Z",
        "updatedAt": "2026-12-16T00:00:00Z",
        "publishedAt": "2026-12-15T00:00:00Z",
        "installs": 32,
        "license": "MIT",
        "requirements": {"paseo": ">=0.18.1"},
        "links": [
            {"label": "Docs", "url": "https://example.com/docs", "icon": "book"},
            {"label": "Unsafe", "url": "http://example.com"}
        ],
        "funding": [
            {"url": "https://github.com/sponsors/supermomonga"},
            {"url": "https://www.github.com/Sponsors/supermomonga/", "platform": "github"},
            {"url": "https://example.com/tip", "label": "Tip"}
        ],
        "scorecardSummary": {
            "health": {"grade": "excellent"},
            "review": {"status": "passed", "score": 4, "noteCount": 0}
        }
    }))
    .unwrap();
    let categories = [("providers".to_owned(), "Providers".to_owned())];
    let entry = plugin_registry_entry(listing, &categories, Some("https://example.com/review"));
    assert_eq!(entry.author.as_deref(), Some("supermomonga"));
    assert_eq!(entry.author_github.as_deref(), Some("supermomonga"));
    assert_eq!(entry.categories, vec!["Providers".to_owned()]);
    assert_eq!(entry.requirements_paseo.as_deref(), Some(">=0.18.1"));
    assert_eq!(entry.license.as_deref(), Some("MIT"));
    let urls: Vec<_> = entry.links.iter().map(|link| link.url.as_str()).collect();
    assert_eq!(urls, ["https://example.com/docs"]);
    let urls: Vec<_> = entry.funding.iter().map(|link| link.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://github.com/sponsors/supermomonga",
            "https://example.com/tip"
        ]
    );
    assert_eq!(entry.scorecard_health_grade.as_deref(), Some("excellent"));
    assert_eq!(entry.review_status.as_deref(), Some("passed"));
    assert_eq!(entry.review_score, Some(4));
    assert_eq!(
        entry.review_policy_url.as_deref(),
        Some("https://example.com/review")
    );

    let detail: paseo_protocol::PluginListingDetail = serde_json::from_value(serde_json::json!({
        "readme": "# Harness",
        "id": "supermomonga/paseo-harness",
        "name": "Paseo Harness",
        "description": "Agent harness",
        "categories": ["providers"],
        "author": {"github": "supermomonga"},
        "repository": {"url": "https://github.com/supermomonga/paseo-harness"},
        "artifact": {"kind": "npm", "package": "pkg", "version": "0.4.0"},
        "media": [],
        "submittedAt": "2026-12-01T00:00:00Z",
        "reviewedAt": "2026-12-01T00:00:00Z",
        "updatedAt": "2026-12-16T00:00:00Z",
        "publishedAt": "2026-12-15T00:00:00Z",
        "overviewTranslations": {"ja": "概要"},
        "health": {"grade": "excellent", "summary": "Good", "signals": [{"id": "hygiene", "summary": "Clean"}]},
        "review": {
            "status": "passed", "score": 4, "platforms": ["desktop", "web"],
            "notes": [], "passed": [{"id": "manifest", "summary": "Valid"}], "capabilities": []
        },
        "history": [
            {"label": "0.4.0", "kind": "npm", "publishedAt": "2026-12-16T00:00:00Z"},
            {"label": "0.3.0", "kind": "npm", "publishedAt": "2026-12-01T00:00:00Z"}
        ]
    }))
    .unwrap();
    let detail = plugin_registry_detail(detail).unwrap();
    assert_eq!(detail.readme, "# Harness");
    assert_eq!(
        detail.overview_translations.get("ja").map(String::as_str),
        Some("概要")
    );
    assert_eq!(detail.health.as_ref().unwrap().grade, "excellent");
    assert_eq!(
        detail.review.as_ref().unwrap().platforms,
        vec!["desktop", "web"]
    );
    assert_eq!(detail.history.len(), 2);
}

#[test]
fn plugin_registry_entry_keeps_listing_translations() {
    let listing: paseo_protocol::PluginListing = serde_json::from_value(serde_json::json!({
        "id": "acme/tunnel",
        "name": "Tunnel",
        "description": "Expose a port",
        "translations": {
            "ja": {"name": "トンネル", "description": "ポートを公開", "media": ["https://example.com/ja.png"]},
            "zh-CN": {"description": "公开端口"}
        },
        "categories": [],
        "author": {"github": "acme"},
        "repository": {"url": "https://github.com/acme/tunnel"},
        "artifact": {"kind": "git", "commit": "0123456789abcdef0123456789abcdef01234567"},
        "media": ["https://example.com/demo.mp4", "https://example.com/1.png"],
        "submittedAt": "2026-12-01T00:00:00Z",
        "reviewedAt": "2026-12-01T00:00:00Z",
        "updatedAt": "2026-12-16T00:00:00Z",
        "publishedAt": "2026-12-15T00:00:00Z"
    }))
    .unwrap();
    let entry = plugin_registry_entry(listing, &[], None);
    let ja = entry.translations.get("ja").unwrap();
    assert_eq!(ja.name.as_deref(), Some("トンネル"));
    assert_eq!(ja.description.as_deref(), Some("ポートを公開"));
    assert_eq!(
        ja.media.as_deref(),
        Some(&["https://example.com/ja.png".to_owned()][..])
    );
    let zh = entry.translations.get("zh-CN").unwrap();
    assert_eq!(zh.name, None);
    assert_eq!(zh.description.as_deref(), Some("公开端口"));
    assert_eq!(entry.localized_title("ja"), "トンネル");
    assert_eq!(entry.localized_title("en"), "Tunnel");
}

#[test]
fn plugin_settings_changed_status_reloads_only_that_plugins_settings() {
    let status = |status: &str, fields: &[(&str, &str)]| paseo_protocol::OtherStatusPayload {
        status: status.to_owned(),
        fields: fields
            .iter()
            .map(|(key, value)| ((*key).to_owned(), Value::from(*value)))
            .collect(),
    };
    let Some(PluginPanelCommand::SettingsChanged {
        plugin_id,
        settings_id,
    }) = plugin_settings_changed_command(&status(
        "plugin_settings_changed",
        &[("pluginId", "acme"), ("settingsId", "display")],
    ))
    else {
        panic!("expected a settings reload");
    };
    assert_eq!(
        (plugin_id.as_str(), settings_id.as_str()),
        ("acme", "display")
    );
    for payload in [
        status("plugin_settings_changed", &[("pluginId", "acme")]),
        status(
            "plugin_catalog_changed",
            &[("pluginId", "acme"), ("settingsId", "display")],
        ),
    ] {
        assert!(plugin_settings_changed_command(&payload).is_none());
    }
}

#[test]
fn plugin_installation_preserves_registry_listing_id_for_git_and_npm() {
    for mut identity in [
        serde_json::json!({"kind":"git", "remote":"repo", "pluginPath":"."}),
        serde_json::json!({"kind":"npm", "packageName":"pkg", "pluginPath":"."}),
    ] {
        identity["registry"] = serde_json::json!({"url":"https://example.org", "id":"listing"});
        let item = serde_json::from_value(serde_json::json!({
            "id":"manifest", "path":"plugins/pkg", "enabled":true, "status":"running",
            "installation":{"identity":identity}
        }))
        .unwrap();
        let plugin = plugin_installation(item);
        assert_eq!(plugin.id, "manifest");
        assert_eq!(plugin.registry_id.as_deref(), Some("listing"));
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
    generation: u64,
    resume: Option<AgentTimelineCursor>,
) -> Option<ControlEvent> {
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::FetchAgent {
                request_id: request_id.clone(),
                agent_id: agent_id.clone(),
            },
            &request_id,
        )
        .await;
    let (snapshot, project) = match response {
        Ok(SessionOutboundMessage::FetchAgentResponse { payload }) => {
            let payload = *payload;
            let project = payload.project.into_option();
            let error = payload.error.into_option();
            match payload.agent.into_option() {
                Some(snapshot) => (snapshot, project),
                None => {
                    return Some(ControlEvent::agent_failed(
                        agent_id,
                        error.unwrap_or_else(|| "agent not found".to_owned()),
                    ));
                }
            }
        }
        Ok(_other) => {
            return Some(ControlEvent::agent_failed(
                agent_id,
                "unexpected daemon response",
            ));
        }
        Err(error) => return Some(ControlEvent::agent_client_failed(agent_id, error)),
    };
    let (history, history_error) =
        match fetch_timeline_history(client, home, &agent_id, resume).await {
            Ok(history) => (history, None),
            Err(error) => (
                TimelineHistory::default(),
                Some(format!(
                    "Could not read timeline history for agent {agent_id}: {error}"
                )),
            ),
        };
    Some(ControlEvent::Fetched(Box::new(ControlFetch {
        agent_id,
        generation,
        snapshot,
        project,
        history,
        history_error,
    })))
}

/// Reads an agent's timeline the way upstream's clients do (`fetch_agent_timeline_request`,
/// `projection: projected`). Without a `resume` cursor it reads the newest tail. With one it reads
/// forward (`direction: after`) from the end of the rows already shown until caught up, as
/// upstream 0.20.3's `planTimelineResumeFetch` does; when the host cannot resume from the cursor
/// (it answers with a reset tail) or more rows follow it than the desktop keeps, the newest tail
/// replaces the shown rows instead. A daemon that rejects the request predates it; the bridge
/// then reads the timeline from the daemon home's `paseo.db`, as before.
async fn fetch_timeline_history(
    client: &mut DaemonClient,
    home: &Path,
    agent_id: &str,
    resume: Option<AgentTimelineCursor>,
) -> Result<TimelineHistory, String> {
    let Some(resume) = resume else {
        return match fetch_timeline_page(client, agent_id, AgentTimelineDirection::Tail, None).await
        {
            Ok(Some(page)) => Ok(timeline_page_history(page, TimelineHistory::default())),
            Ok(None) => fetch_agent_history(home.to_path_buf(), agent_id.to_owned(), None).await,
            Err(error) => Err(error),
        };
    };
    let replaced = |mut history: TimelineHistory| {
        if history.epoch.as_deref() == Some(resume.epoch.as_str()) {
            let end = history.covered_through().map_or(0, |(_, end)| end);
            history.replacement = Some(if end < resume.seq {
                HistoryReplacement::Rollback(end)
            } else {
                HistoryReplacement::Gap(resume.seq)
            });
        }
        history
    };
    let mut history = TimelineHistory::default();
    let mut cursor = resume.clone();
    for _ in 0..TIMELINE_CATCH_UP_MAX_PAGES {
        let page = match fetch_timeline_page(
            client,
            agent_id,
            AgentTimelineDirection::After,
            Some(cursor.clone()),
        )
        .await?
        {
            Some(page) => page,
            None => {
                return fetch_agent_history(home.to_path_buf(), agent_id.to_owned(), None)
                    .await
                    .map(replaced);
            }
        };
        if page.reset || page.epoch != cursor.epoch {
            // The host could not resume from the cursor and answered with its newest tail.
            return Ok(replaced(timeline_page_history(
                page,
                TimelineHistory::default(),
            )));
        }
        // Some hosts report the shorter window without setting reset. An empty forward
        // page alone is normal at the head and must not discard the shown rows.
        if page.window.max_seq < resume.seq
            || page
                .end_cursor
                .as_option()
                .is_some_and(|end| end.seq < resume.seq)
        {
            break;
        }
        let has_newer = page.has_newer;
        let next = page.end_cursor.as_option().cloned();
        history = timeline_page_history(page, history);
        match next {
            Some(next) if has_newer && next.seq > cursor.seq => {
                cursor = next;
            }
            _ => return Ok(history),
        }
    }
    // The forward read went backwards or exceeded the page budget. Read a fresh tail.
    match fetch_timeline_page(client, agent_id, AgentTimelineDirection::Tail, None).await? {
        Some(page) => Ok(replaced(timeline_page_history(
            page,
            TimelineHistory::default(),
        ))),
        None => fetch_agent_history(home.to_path_buf(), agent_id.to_owned(), None)
            .await
            .map(replaced),
    }
}

fn timeline_page_limit(direction: AgentTimelineDirection) -> u64 {
    match direction {
        AgentTimelineDirection::After => TIMELINE_HISTORY_LIMIT,
        AgentTimelineDirection::Tail | AgentTimelineDirection::Before => TIMELINE_PAGE_LIMIT,
    }
}

/// One `fetch_agent_timeline_request` page; `None` when the daemon rejects the request (it
/// predates it).
async fn fetch_timeline_page(
    client: &mut DaemonClient,
    agent_id: &str,
    direction: AgentTimelineDirection,
    cursor: Option<AgentTimelineCursor>,
) -> Result<Option<FetchAgentTimelineResponsePayload>, String> {
    let limit = timeline_page_limit(direction);
    let result = client
        .fetch_agent_timeline(agent_id, Some(direction), cursor, Some(limit), false)
        .await;
    timeline_page_result(agent_id, result)
}

fn timeline_page_result(
    agent_id: &str,
    result: Result<FetchAgentTimelineResponsePayload, paseo_client::ClientError>,
) -> Result<Option<FetchAgentTimelineResponsePayload>, String> {
    match result {
        Ok(payload) if payload.agent_id != agent_id => {
            Err("timeline response for another agent".to_owned())
        }
        Ok(mut payload) => match payload.error.0.take() {
            Some(error) => Err(error),
            None => Ok(Some(payload)),
        },
        Err(error) if navigation::unsupported_request(&error) => Ok(None),
        Err(error) => Err(client_error_parts(Lang::En, error).1),
    }
}

/// The rows of one timeline page appended to `rows` read before it in the same epoch. Upstream
/// 0.20.3 answers a forward page with every projected row one of whose source seqs falls in it, at
/// the row's original anchor (`selectProjectedEntriesAfter`), so a row whose source seqs straddle
/// a page boundary (a tool call completed on the next page) is on both pages: the later copy is
/// the newer projection and replaces the earlier one in place. A row anchored before the page
/// (before the cursor or within an earlier page) whose source seqs first reach this page is on
/// it alone, so the joined rows are ordered by anchor: the shown timeline merges them in order.
fn timeline_page_history(
    page: FetchAgentTimelineResponsePayload,
    previous: TimelineHistory,
) -> TimelineHistory {
    let mut rows = previous.rows;
    let mut retirements = previous.retirements;
    for cut in page.retirements.unwrap_or_default() {
        rows.retain(|row| !(cut.retire_from_seq..cut.seq).contains(&row.seq));
        retirements.push(cut);
    }
    let epoch = page.epoch;
    let start_cursor = page
        .start_cursor
        .into_option()
        .filter(|cursor| cursor.epoch == epoch);
    let end = page
        .end_cursor
        .as_option()
        .filter(|cursor| cursor.epoch == epoch)
        .map(|cursor| cursor.seq);
    for mut row in page.entries.into_iter().map(|entry| HistoricalTimelineRow {
        provider: entry.provider,
        item: entry.item,
        timestamp: entry.timestamp,
        turn_id: entry.turn_id,
        epoch: epoch.clone(),
        seq: entry.seq_start,
        seq_end: entry.seq_end,
        turn_metrics: entry.turn_metrics.unwrap_or_default(),
        covered: if entry.source_seq_ranges.is_empty() {
            vec![(entry.seq_start, entry.seq_end)]
        } else {
            entry
                .source_seq_ranges
                .iter()
                .map(|range| (range.start_seq, range.end_seq))
                .collect()
        },
    }) {
        match rows
            .iter_mut()
            .find(|read| read.epoch == row.epoch && read.seq == row.seq)
        {
            Some(read) => {
                if row.turn_metrics.is_empty() {
                    row.turn_metrics = std::mem::take(&mut read.turn_metrics);
                }
                *read = row;
            }
            None => rows.push(row),
        }
    }
    // Every row is of `epoch`: a page of another epoch ends the catch-up.
    rows.sort_by_key(|row| row.seq);
    TimelineHistory {
        retirements,
        active_segment_start_seq: page
            .active_segment_start_seq
            .or(previous.active_segment_start_seq),
        start_cursor,
        has_older: page.has_older,
        reset: page.reset || page.stale_cursor,
        epoch: Some(epoch).filter(|epoch| !epoch.is_empty()),
        rows,
        replacement: None,
        end,
    }
}

fn withdrawn_send_events(send_id: Option<u64>) -> Vec<ControlEvent> {
    send_id
        .into_iter()
        .map(|send_id| {
            ControlEvent::Emit(Box::new(BridgeEvent::MessageSendFinished {
                send_id,
                accepted: false,
            }))
        })
        .collect()
}

/// Sends a composer message; a failure is reported, and a composer send is answered with
/// `MessageSendFinished` either way so its draft is forgotten or put back.
async fn send_message_control_events(
    lang: &LangHandle,
    client: &mut DaemonClient,
    message: OutgoingMessage,
    prepared: &Mutex<bridge_composer::PreparedSends>,
) -> Vec<ControlEvent> {
    let agent_id = message.agent_id.clone();
    let send_id = message.send_id;
    let dispatch = message.dispatch.clone();
    let message_id = message.message_id.clone();
    let request_id = new_request_id();
    let mut queued = false;
    let failure =
        match bridge_composer::send_message_request(client, message, &request_id, prepared, lang)
            .await
        {
            Ok(request) if dispatch.try_dispatch() => {
                // The daemon answers once the message is dispatched, which can first relaunch
                // Claude for a config change: the connection's short default would give up on a
                // send that still goes through.
                let timeout = bridge_composer::request_timeout(&request);
                let response = client
                    .request_with_timeout(request, &request_id, timeout)
                    .await;
                queued = response.as_ref().is_ok_and(was_queued);
                let failure = send_prompt_response_event(lang.get(), agent_id, response);
                if failure.is_none() {
                    prepared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .forget(&message_id);
                }
                failure
            }
            Err(error) if dispatch.fail() => Some(ControlEvent::agent_failed(
                agent_id,
                trf(
                    lang.get(),
                    "メッセージの添付ファイルを送信できませんでした: {0}",
                    &[&error],
                ),
            )),
            _ => return withdrawn_send_events(send_id),
        };
    let accepted = failure.is_none();
    let mut events: Vec<ControlEvent> = failure.into_iter().collect();
    if let Some(send_id) = send_id {
        if queued && accepted {
            events.push(ControlEvent::Emit(Box::new(BridgeEvent::MessageQueued {
                send_id,
            })));
        }
        events.push(ControlEvent::Emit(Box::new(
            BridgeEvent::MessageSendFinished { send_id, accepted },
        )));
    }
    events
}

fn was_queued(response: &SessionOutboundMessage) -> bool {
    let status = match response {
        SessionOutboundMessage::SendAgentMessageResponse { payload } => payload.delivery_status,
        SessionOutboundMessage::AgentProviderSwitchResponse { payload } => payload.delivery_status,
        _ => None,
    };
    status.is_some()
}

/// Whether the host took a composer message, with or without a provider switch, and its error.
/// `None` for the answer to something else.
fn message_outcome(response: SessionOutboundMessage) -> Option<(bool, Option<String>)> {
    match response {
        SessionOutboundMessage::SendAgentMessageResponse { payload } => {
            Some((payload.accepted, payload.error.into_option()))
        }
        SessionOutboundMessage::AgentProviderSwitchResponse { payload } => {
            Some((payload.accepted, payload.error.into_option()))
        }
        _ => None,
    }
}

/// Control event for a composer send reply; `None` when the prompt was accepted.
fn send_prompt_response_event(
    lang: Lang,
    agent_id: String,
    response: Result<SessionOutboundMessage, paseo_client::ClientError>,
) -> Option<ControlEvent> {
    match response.map(message_outcome) {
        Ok(Some((accepted, error))) => {
            if accepted && error.is_none() {
                None
            } else {
                Some(ControlEvent::agent_failed(
                    agent_id,
                    trf(
                        lang,
                        "デーモンがプロンプトを受け付けませんでした: {0}",
                        &[error
                            .as_deref()
                            .unwrap_or_else(|| tr(lang, "リクエストが拒否されました"))],
                    ),
                ))
            }
        }
        Ok(None) => Some(ControlEvent::agent_failed(
            agent_id,
            tr(
                lang,
                "プロンプトに対してデーモンから予期しない応答がありました",
            ),
        )),
        Err(error) => Some(ControlEvent::agent_client_failed(agent_id, error)),
    }
}

async fn interrupt_agent_control_event(
    lang: &LangHandle,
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
            payload.error.into_option().map(|error| {
                ControlEvent::agent_failed(
                    agent_id,
                    trf(
                        lang.get(),
                        "デーモンが中断要求を受け付けませんでした: {0}",
                        &[&error],
                    ),
                )
            })
        }
        Ok(_other) => Some(ControlEvent::agent_failed(
            agent_id,
            tr(
                lang.get(),
                "中断要求に対してデーモンから予期しない応答がありました",
            ),
        )),
        Err(error) => Some(ControlEvent::agent_client_failed(agent_id, error)),
    }
}

async fn respond_permission_control_events(
    client: &mut DaemonClient,
    events: &tokio_mpsc::Sender<ControlEvent>,
    agent_id: String,
    permission_id: String,
    response: AgentPermissionResponse,
) -> Vec<ControlEvent> {
    const WAIT: Duration = Duration::from_secs(15);
    let failed = ControlEvent::Emit(Box::new(BridgeEvent::PermissionResponseFailed {
        agent_id: agent_id.clone(),
        permission_id: permission_id.clone(),
    }));
    let message = SessionInboundMessage::AgentPermissionResponse {
        agent_id: agent_id.clone(),
        request_id: permission_id.clone(),
        response,
    };
    if !client.owned_subscriptions() {
        // A legacy host resolves the permission on the events connection and need not answer
        // this one: send only (upstream `respondToPermission`), so the serial control loop
        // does not wait out a reply that never comes before the next prompt or interrupt.
        match time::timeout(WAIT, client.send(message)).await {
            Ok(Ok(())) => {
                // Keep the timer on this connection's channel so it cannot affect a reconnect.
                let events = events.clone();
                tokio::spawn(async move {
                    time::sleep(WAIT).await;
                    let _ = events.send(failed).await;
                });
                return Vec::new();
            }
            Ok(Err(_)) | Err(_) => return vec![failed],
        }
    }
    match client
        .request_with_timeout(message, &permission_id, WAIT)
        .await
    {
        Ok(SessionOutboundMessage::AgentPermissionResolved { payload })
            if payload.agent_id == agent_id && payload.request_id == permission_id =>
        {
            vec![ControlEvent::Emit(Box::new(
                BridgeEvent::AgentPermissionResolved {
                    agent_id,
                    permission_id,
                },
            ))]
        }
        // Permission errors belong to the pending card, not the global agent error banner.
        _ => vec![failed],
    }
}

async fn fetch_older_history(
    client: &mut DaemonClient,
    home: &Path,
    agent_id: &str,
    cursor: AgentTimelineCursor,
) -> Result<TimelineHistory, String> {
    let cursor = Some(cursor);
    match fetch_timeline_page(
        client,
        agent_id,
        AgentTimelineDirection::Before,
        cursor.clone(),
    )
    .await?
    {
        Some(page) => Ok(timeline_page_history(page, TimelineHistory::default())),
        None => fetch_agent_history(home.to_path_buf(), agent_id.to_owned(), cursor).await,
    }
}

async fn fetch_agent_history(
    home: PathBuf,
    agent_id: String,
    before: Option<AgentTimelineCursor>,
) -> Result<TimelineHistory, String> {
    match tokio::task::spawn_blocking(move || read_agent_history(home, agent_id, before)).await {
        Ok(result) => result,
        Err(error) => Err(format!("timeline history task failed: {error}")),
    }
}

fn read_agent_history(
    home: PathBuf,
    agent_id: String,
    before: Option<AgentTimelineCursor>,
) -> Result<TimelineHistory, String> {
    let database = open_paseo_database(&home, &[TIMELINE_SCHEMA])
        .map_err(|error| format!("failed to open {}: {error}", home.display()))?;
    let backend = create_sqlite_timeline_backend(&database);
    let scope = TimelineScope::root(agent_id.clone());
    if backend
        .head(&scope)
        .map_err(|error| format!("failed to inspect timeline for agent {agent_id}: {error}"))?
        .is_none()
    {
        return Ok(TimelineHistory::default());
    }
    let page = backend
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(if before.is_some() {
                    TimelineFetchDirection::Before
                } else {
                    TimelineFetchDirection::Tail
                }),
                limit: Some(TIMELINE_PAGE_LIMIT as i64),
                cursor: before.map(|cursor| paseo_core::TimelineCursor {
                    epoch: cursor.epoch,
                    seq: cursor.seq as i64,
                    retirement_count: None,
                }),
                whole_turns: false,
            },
        )
        .map_err(|error| format!("failed to fetch timeline for agent {agent_id}: {error}"))?;
    let rows = page
        .rows
        .iter()
        .filter_map(|row| {
            let item = serde_json::from_value::<AgentTimelineItem>(row.row.item.clone()).ok()?;
            let seq = u64::try_from(row.seq_start).ok()?;
            let seq_end = u64::try_from(row.seq_end).ok()?;
            let mut covered: Vec<_> = row
                .source_seq_ranges
                .iter()
                .filter_map(|range| {
                    Some((
                        u64::try_from(range.start_seq).ok()?,
                        u64::try_from(range.end_seq).ok()?,
                    ))
                })
                .collect();
            if covered.is_empty() {
                covered.push((seq, seq_end));
            }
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
                seq_end,
                covered,
                turn_metrics: row
                    .row
                    .turn_metrics
                    .as_ref()
                    .and_then(|metrics| serde_json::from_value(metrics.clone()).ok())
                    .unwrap_or_default(),
                turn_id: row.row.turn_id.clone(),
            })
        })
        .collect();
    Ok(TimelineHistory {
        retirements: page
            .retirements
            .into_iter()
            .filter_map(|cut| {
                Some(AgentTimelineRetirement {
                    seq: u64::try_from(cut.seq).ok()?,
                    retire_from_seq: u64::try_from(cut.retire_from_seq).ok()?,
                })
            })
            .collect(),
        active_segment_start_seq: u64::try_from(page.active_segment_start_seq).ok(),
        start_cursor: page.start_seq.and_then(|seq| {
            Some(AgentTimelineCursor {
                epoch: page.epoch.clone(),
                seq: u64::try_from(seq).ok()?,
            })
        }),
        has_older: page.has_older,
        reset: page.reset || page.stale_cursor,
        epoch: Some(page.epoch.clone()).filter(|epoch| !epoch.is_empty()),
        rows,
        replacement: None,
        end: page.end_seq.and_then(|seq| u64::try_from(seq).ok()),
    })
}

fn historical_timeline_entry(
    directory: &mut DirectoryState,
    agent_id: &str,
    row: HistoricalTimelineRow,
) -> TimelineEntry {
    let positions = directory
        .seen_stream_positions
        .entry(agent_id.to_owned())
        .or_default();
    let limit = MAX_REMEMBERED_STREAM_POSITIONS as u64;
    for &(start, end) in &row.covered {
        let (start, end) = (start.min(end), start.max(end));
        // Only the newest positions are remembered; a huge range cannot grow the set unbounded.
        for seq in start.max(end.saturating_sub(limit - 1))..=end {
            positions.insert((row.epoch.clone(), seq));
        }
    }
    while positions.len() > MAX_REMEMBERED_STREAM_POSITIONS {
        let Some(oldest) = positions.iter().next().cloned() else {
            break;
        };
        positions.remove(&oldest);
    }
    projected_timeline_entry(directory, agent_id, row)
}

fn projected_timeline_entry(
    directory: &mut DirectoryState,
    agent_id: &str,
    row: HistoricalTimelineRow,
) -> TimelineEntry {
    let mut entry = timeline_entry(
        directory,
        agent_id,
        &row.provider,
        &row.item,
        RowPlace {
            timestamp: &row.timestamp,
            epoch: Some(&row.epoch),
            seq: Some(row.seq),
            turn_id: row.turn_id.as_deref(),
        },
    );
    if let Some(position) = entry.position.as_mut() {
        position.seq_end = row.seq_end;
        position.covers = row.covered;
    }
    entry.turn_metrics = row.turn_metrics;
    entry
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

fn process_session_message(
    directory: &mut DirectoryState,
    live: &LiveSubscriptions,
    message: SessionOutboundMessage,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    match message {
        SessionOutboundMessage::FetchWorkspacesResponse { payload } => {
            let payload = *payload;
            if !directory
                .workspace_subscription
                .accept_response(&payload.request_id, payload.subscription_id.as_value())
            {
                return true;
            }
            for workspace in &payload.entries {
                directory.setup_descriptor(workspace, waker);
            }
            let subscription = &mut directory.workspace_subscription;
            if !subscription.continued {
                directory.workspaces.clear();
            }
            let info = &payload.page_info;
            subscription.next_page = directory_pages::next(info.has_more, &info.next_cursor);
            directory.workspaces_loaded = subscription.next_page.is_none();
            let entries = payload.entries.into_iter();
            directory
                .workspaces
                .extend(entries.map(|workspace| (workspace.id.clone(), workspace)));
            for project in payload.empty_projects {
                directory
                    .projects
                    .rows
                    .insert(project.project_id.clone(), project);
            }
            if !emit_projects(directory, events, waker) {
                return false;
            }
            !directory.ready() || emit_directory(directory, events, waker)
        }
        SessionOutboundMessage::ProjectListResponse { payload } => {
            let payload = *payload;
            if directory.project_list_request.as_deref() != Some(payload.request_id.as_str()) {
                return true;
            }
            directory.project_list_request = None;
            let changed = directory.merge_projects(payload);
            emit_projects(directory, events, waker)
                && (!changed || !directory.ready() || emit_directory(directory, events, waker))
        }
        SessionOutboundMessage::WorkspaceUpdate { payload } => {
            match *payload {
                WorkspaceUpdateKind::Upsert {
                    subscription_id,
                    workspace,
                    ..
                } => {
                    if !directory
                        .workspace_subscription
                        .routes(subscription_id.as_ref())
                    {
                        return true;
                    }
                    directory.setup_descriptor(&workspace, waker);
                    directory
                        .workspaces
                        .insert(workspace.id.clone(), *workspace);
                }
                WorkspaceUpdateKind::Remove {
                    subscription_id,
                    id,
                    empty_project,
                    removed_project_id,
                    ..
                } => {
                    if !directory
                        .workspace_subscription
                        .routes(subscription_id.as_ref())
                    {
                        return true;
                    }
                    directory.workspaces.remove(&id);
                    // Upstream keeps showing a project whose last workspace left
                    // (`emptyProject`) and drops one the host removed.
                    if let Some(project) = empty_project {
                        directory
                            .projects
                            .rows
                            .insert(project.project_id.clone(), *project);
                    }
                    if let Some(project_id) = removed_project_id {
                        directory.projects.rows.remove(&project_id);
                    }
                }
            }
            if !emit_projects(directory, events, waker) {
                return false;
            }
            !directory.ready() || emit_directory(directory, events, waker)
        }
        SessionOutboundMessage::ProvidersSnapshotUpdate { payload } => {
            if !live.routes_event(payload.subscription_id.as_ref()) {
                return true;
            }
            if payload.compact_snapshot.is_some() || !payload.entries.is_empty() {
                directory
                    .provider_icon_hash
                    .clone_from(&payload.snapshot_hash);
            }
            emit(
                events,
                waker,
                BridgeEvent::ProvidersUpdated {
                    server_id: directory.server_id.clone(),
                    payload,
                },
            )
        }
        SessionOutboundMessage::ActivityLog { payload } => {
            !live.routes_event(payload.subscription_id.as_ref())
                || emit(
                    events,
                    waker,
                    BridgeEvent::ActivityLog {
                        server_id: directory.server_id.clone(),
                        payload,
                    },
                )
        }
        SessionOutboundMessage::ProviderSubagentUpdate { payload } => {
            tracks::provider_update(*payload, directory, live)
                .is_none_or(|event| emit(events, waker, BridgeEvent::Track(event)))
        }
        SessionOutboundMessage::AgentBackgroundWorkUpdate { payload } => {
            !live.routes_event(payload.subscription_id.as_ref())
                || emit(
                    events,
                    waker,
                    BridgeEvent::Track(TrackEvent::Background {
                        parent: payload.agent_id,
                        items: payload.items,
                    }),
                )
        }
        SessionOutboundMessage::ProjectUpdate { payload } => {
            let subscription = match &*payload {
                ProjectUpdatePayload::Upsert {
                    subscription_id, ..
                }
                | ProjectUpdatePayload::Remove {
                    subscription_id, ..
                } => subscription_id,
            };
            if !live.routes_event(subscription.as_ref()) {
                return true;
            }
            if directory.project_list_request.is_some() {
                directory.pending_projects.push(*payload);
                return true;
            }
            let Some(workspaces_changed) = directory.apply_project_update(*payload) else {
                return true;
            };
            if !emit_projects(directory, events, waker) {
                return false;
            }
            !workspaces_changed || !directory.ready() || emit_directory(directory, events, waker)
        }
        SessionOutboundMessage::FetchAgentsResponse { payload } => {
            let payload = *payload;
            if !directory
                .agent_subscription
                .accept_response(&payload.request_id, payload.subscription_id.as_value())
            {
                return true;
            }
            let subscription = &mut directory.agent_subscription;
            if !subscription.continued {
                directory.agents.clear();
            }
            let info = &payload.page_info;
            subscription.next_page = directory_pages::next(info.has_more, &info.next_cursor);
            directory.agents_loaded = subscription.next_page.is_none();
            directory
                .agents
                .extend(payload.entries.into_iter().map(|entry| {
                    let agent = entry.agent;
                    (
                        agent.id.clone(),
                        BridgeAgentRecord {
                            snapshot: agent,
                            project: entry.project.0,
                        },
                    )
                }));
            directory.schedule_agents_changed = true;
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
                AgentUpdatePayload::Upsert {
                    subscription_id,
                    agent,
                    project,
                    ..
                } => {
                    if !directory
                        .agent_subscription
                        .routes(subscription_id.as_ref())
                    {
                        return true;
                    }
                    let agent_id = agent.id.clone();
                    directory.schedule_agents_changed |=
                        directory.agents.get(&agent_id).is_none_or(|old| {
                            old.snapshot.title != agent.title
                                || old.snapshot.provider != agent.provider
                        });
                    upsert_agent(directory, *agent, project.into_option());
                    if !directory.ready() {
                        return true;
                    }
                    if !emit_directory(directory, events, waker) {
                        return false;
                    }
                    flush_pending_timeline(directory, &agent_id, events, waker);
                }
                AgentUpdatePayload::Remove {
                    subscription_id,
                    agent_id,
                    ..
                } => {
                    if !directory
                        .agent_subscription
                        .routes(subscription_id.as_ref())
                    {
                        return true;
                    }
                    directory.schedule_agents_changed |=
                        directory.agents.remove(&agent_id).is_some();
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
        SessionOutboundMessage::TerminalAttentionRequired { payload } => {
            !live.routes_event(payload.subscription_id.as_ref())
                || emit(events, waker, BridgeEvent::TerminalAttention(payload))
        }
        SessionOutboundMessage::PluginNotification { payload } => {
            let Some(current) = &live.plugin_subscription else {
                return true;
            };
            payload
                .subscription_id
                .as_ref()
                .is_some_and(|id| id != current)
                || emit(events, waker, BridgeEvent::PluginNotification(payload))
        }
        SessionOutboundMessage::AgentAttentionRequired { payload } => {
            !live.routes_event(payload.subscription_id.as_ref())
                || emit(
                    events,
                    waker,
                    BridgeEvent::AgentThoughtFinished {
                        agent_id: payload.agent_id.clone(),
                    },
                ) && emit(events, waker, BridgeEvent::Attention(payload))
        }
        SessionOutboundMessage::AgentPermissionRequest { payload } => {
            let payload = *payload;
            if !directory.ready() || !live.routes_event(payload.subscription_id.as_ref()) {
                return true;
            }
            let agent_id = payload.agent_id;
            if let Some(record) = directory.agents.get(&agent_id)
                && let Some(workspace_id) = agent_workspace_id(record, &directory.workspaces)
            {
                let request = localized_permission(
                    directory.lang.get(),
                    &agent_id,
                    &workspace_id,
                    &payload.request,
                );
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
            if !directory.ready() || !live.routes_event(payload.subscription_id.as_ref()) {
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
            if !live.routes_timeline(payload.subscription_id.as_ref()) {
                return true;
            }
            match payload.event {
                AgentStreamEvent::Timeline {
                    provider,
                    item,
                    turn_id,
                    turn_metrics,
                } => {
                    let turn_metrics = turn_metrics.unwrap_or_default();
                    let duplicate = !remember_stream_position(
                        directory,
                        &payload.agent_id,
                        payload.epoch.as_deref(),
                        payload.seq,
                    ) && turn_metrics.is_empty();
                    if duplicate && !directory.reads_in_flight.contains_key(&payload.agent_id) {
                        return true;
                    }
                    let mut entry = timeline_entry(
                        directory,
                        &payload.agent_id,
                        &provider,
                        item.as_ref(),
                        RowPlace {
                            timestamp: &payload.timestamp,
                            epoch: payload.epoch.as_deref(),
                            seq: payload.seq,
                            turn_id: turn_id.as_deref(),
                        },
                    );
                    entry.turn_metrics = turn_metrics;
                    if let Some(epoch) = payload.epoch.as_deref() {
                        if let Some(seq) = payload.seq {
                            directory.remember_during_read(&payload.agent_id, epoch, seq, &entry);
                        }
                        if duplicate {
                            return true;
                        }
                        directory.shown.note_live_epoch(&payload.agent_id, epoch);
                        if let Some(seq) = payload.seq {
                            directory.shown.note_live_seq(&payload.agent_id, epoch, seq);
                        }
                    }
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
                AgentStreamEvent::TurnCompleted {
                    turn_id,
                    metrics: Some(metrics),
                    ..
                } if !metrics.is_empty() => {
                    return emit(
                        events,
                        waker,
                        BridgeEvent::AgentTurnMetrics {
                            agent_id: payload.agent_id,
                            turn_id,
                            metrics,
                        },
                    );
                }
                AgentStreamEvent::UsageUpdated { .. }
                | AgentStreamEvent::ModeChanged { .. }
                | AgentStreamEvent::SessionConfigChanged { .. }
                | AgentStreamEvent::SessionMetricsUpdated { .. }
                | AgentStreamEvent::ProviderSubagentUpserted { .. }
                | AgentStreamEvent::ProviderSubagentTimeline { .. }
                | AgentStreamEvent::BackgroundWorkChanged { .. } => {}
                AgentStreamEvent::AttentionRequired {
                    reason,
                    timestamp,
                    should_notify,
                    notification,
                    ..
                } => {
                    let agent_id = payload.agent_id;
                    return emit(
                        events,
                        waker,
                        BridgeEvent::AgentThoughtFinished {
                            agent_id: agent_id.clone(),
                        },
                    ) && emit(
                        events,
                        waker,
                        BridgeEvent::Attention(Box::new(
                            paseo_protocol::AgentAttentionRequiredPayload {
                                agent_id,
                                reason,
                                timestamp,
                                should_notify,
                                notification,
                                subscription_id: payload.subscription_id,
                            },
                        )),
                    );
                }
                AgentStreamEvent::ThreadStarted { .. }
                | AgentStreamEvent::TurnStarted { .. }
                | AgentStreamEvent::TurnCompleted { .. }
                | AgentStreamEvent::TurnFailed { .. }
                | AgentStreamEvent::TurnCanceled { .. } => {
                    return emit(
                        events,
                        waker,
                        BridgeEvent::AgentThoughtFinished {
                            agent_id: payload.agent_id,
                        },
                    );
                }
                AgentStreamEvent::PermissionRequested { request, .. } => {
                    if directory.ready()
                        && let Some(record) = directory.agents.get(&payload.agent_id)
                        && let Some(workspace_id) =
                            agent_workspace_id(record, &directory.workspaces)
                    {
                        let request = localized_permission(
                            directory.lang.get(),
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

/// Drops the agent's buffered live rows of `epoch` at or below `through`: a history read that
/// covers them was shown.
fn drop_covered_pending_timeline(
    directory: &mut DirectoryState,
    agent_id: &str,
    epoch: &str,
    through: u64,
) {
    if let Some(pending) = directory.pending_timeline.get_mut(agent_id) {
        pending.retain(|entry| {
            entry.position.as_ref().is_none_or(|position| {
                position.epoch != epoch || position.seq > through || !entry.turn_metrics.is_empty()
            })
        });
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

/// Hands the UI the host's project list when it changed.
// Icon-only upserts need to reach the sidebar even when ProjectInfo is unchanged.
fn publish_headers(directory: &mut DirectoryState, waker: &BridgeWaker) {
    if let Some((reply, headers)) = &mut directory.headers {
        headers.revisions = directory
            .projects
            .rows
            .values()
            .map(|p| {
                (
                    p.project_id.clone(),
                    (
                        p.project_icon_revision.clone(),
                        p.project_custom_icon_revision.as_value().is_some(),
                    ),
                )
            })
            .collect();
        for w in directory.workspaces.values() {
            if let Some(id) = w.project_id.as_option()
                && w.project_custom_icon_revision.as_value().is_some()
            {
                headers.revisions.entry(id.clone()).or_insert((None, true));
            }
        }
        reply.clone().send(headers.clone());
        waker();
    }
}

fn listed_projects<'a>(
    directory: &'a DirectoryState,
    rows: impl IntoIterator<Item = &'a paseo_protocol::workspace::WorkspaceProjectDescriptor>,
) -> Vec<ProjectInfo> {
    project_infos(
        &directory.server_id,
        rows,
        // Background-only projects are derived locally when their rows are shown.
        directory
            .workspaces
            .values()
            .filter(|w| w.background != Some(true)),
    )
}

fn emit_projects(
    directory: &mut DirectoryState,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    if !directory.workspaces_loaded {
        return true;
    }
    publish_headers(directory, waker);
    let projects = listed_projects(directory, directory.projects.rows.values());
    if directory.shown_projects.as_ref() == Some(&projects) {
        return true;
    }
    directory.changed();
    directory.shown_projects = Some(projects.clone());
    emit(events, waker, BridgeEvent::Projects { projects })
}

fn emit_directory(
    directory: &mut DirectoryState,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    directory.changed();
    directory.prs.observe(&directory.workspaces);
    let workspaces = directory_snapshot(directory);
    // The UI drops the timeline of an agent that leaves the list (e.g. archived); forget what
    // the bridge showed for it, so a restored agent reads its history again instead of only
    // the rows after a cursor whose rows the UI no longer holds. A history read in flight is
    // stale from here on.
    for agent_id in directory.shown.relist(&workspaces) {
        directory.seen_stream_positions.remove(&agent_id);
        directory.pending_timeline.remove(&agent_id);
        if let Some(folder) = &directory.saved_timelines {
            timeline_cache::forget(folder, &agent_id);
        }
    }
    emit_schedule_agents(directory, events, waker)
        && emit(events, waker, BridgeEvent::Directory { workspaces })
}

/// Shows that an agent is being created in a workspace, or no longer is.
fn show_creation(
    directory: &mut DirectoryState,
    plugins: Option<&PluginPanelSupervisor>,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) {
    if directory.ready() {
        emit_directory(directory, events, waker);
        tell_plugins(directory, plugins, true);
    }
}

/// Tells plugins which workspaces and agents there are, and with `entities` what they look like.
fn tell_plugins(
    directory: &DirectoryState,
    plugins: Option<&PluginPanelSupervisor>,
    entities: bool,
) {
    let Some(plugins) = plugins.filter(|_| directory.ready()) else {
        return;
    };
    plugins.send(PluginPanelCommand::DirectoryChanged {
        panel_workspaces: directory_members(directory)
            .map(|(workspace, agent)| (agent.id.clone(), workspace))
            .collect(),
        workspace_ids: directory.workspaces.keys().cloned().collect(),
        entities: entities.then(|| plugin_entities::plugin_entities(directory).into()),
    });
}

// Workspace projection can omit an agent awaiting workspace placement.
fn emit_schedule_agents(
    directory: &mut DirectoryState,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    if !std::mem::take(&mut directory.schedule_agents_changed) {
        return true;
    }
    let agents = directory
        .agents
        .values()
        .map(|record| schedule_host::agent_entry(&record.snapshot))
        .collect();
    emit(
        events,
        waker,
        BridgeEvent::Schedule(
            directory.server_id.clone(),
            ScheduleRequest::AgentDirectory,
            Ok(ScheduleReply::AgentDirectory(agents)),
        ),
    )
}

fn projected_git(
    workspace: &WorkspaceDescriptor,
    mut git: Option<crate::state::GitSummary>,
    checkout: Option<&CheckoutFacts>,
) -> Option<crate::state::GitSummary> {
    if let Some(checkout) = checkout {
        checkout.apply(workspace, &mut git);
    }
    git
}

fn directory_members(directory: &DirectoryState) -> impl Iterator<Item = (String, &AgentSnapshot)> {
    directory.agents.values().filter_map(|record| {
        if record.snapshot.archived_at.as_value().is_some() {
            return None;
        }
        let workspace = agent_workspace_id(record, &directory.workspaces)?;
        Some((workspace, &record.snapshot))
    })
}

fn directory_snapshot(directory: &DirectoryState) -> Vec<Workspace> {
    let mut grouped: BTreeMap<String, Vec<&AgentSnapshot>> = BTreeMap::new();
    for (workspace, agent) in directory_members(directory) {
        grouped.entry(workspace).or_default().push(agent);
    }

    directory
        .workspaces
        .values()
        .map(|workspace| {
            let mut agents = localized_workspace_agents(
                directory.lang.get(),
                &workspace.id,
                grouped.remove(&workspace.id).unwrap_or_default(),
            );
            for agent in &mut agents {
                let record = &directory.agents[&agent.id];
                agent.subagent = is_workspace_subagent(directory, &record.snapshot);
                // Tracks span workspaces on this host. A foreign parent can
                // reuse a local id and must never expose an unrelated Detach.
                if !local_parent(directory, &record.snapshot) {
                    agent.parent_agent_id = None;
                }
                agent.config.project = record
                    .project
                    .as_ref()
                    .map(crate::composer::ForkProject::from);
            }
            let mut facts = descriptor_facts(workspace);
            facts.git = projected_git(
                workspace,
                facts.git,
                directory.checkouts.get(&workspace.workspace_directory),
            );
            directory.prs.project(workspace, &mut facts);
            Workspace {
                server_id: directory.server_id.clone(),
                id: workspace.id.clone(),
                name: workspace.name.clone(),
                project_name: facts.project_name,
                forge: workspace.forge.clone(),
                forge_web: directory
                    .checkouts
                    .get(&workspace.workspace_directory)
                    .and_then(|c| c.forge_web.clone())
                    .or_else(|| workspace.forge_web.clone()),
                git_project: workspace.project_kind.as_option()
                    == Some(&paseo_protocol::workspace::ProjectKind::Git),
                project_id: workspace.project_id.or_empty().to_owned(),
                project_root_path: workspace.project_root_path.or_empty().to_owned(),
                path: workspace.workspace_directory.clone(),
                title: facts.title,
                branch: facts.branch,
                kind: facts.kind,
                pinned_at: workspace.pinned_at.as_value().cloned(),
                labels: workspace.labels.clone().unwrap_or_default(),
                archiving_at: workspace.archiving_at.clone(),
                server_status: directory.shown_status(&workspace.id, facts.server_status),
                waiting_on: workspace.waiting_on.unwrap_or(0),
                heartbeat_count: workspace.heartbeat_count.unwrap_or(0),
                status_entered_at: directory
                    .creating_since(&workspace.id, facts.server_status)
                    .or(workspace.status_entered_at.as_ref())
                    .cloned(),
                last_user_message_at: workspace.last_user_message_at.clone(),
                created_at: workspace.created_at.clone(),
                activity_at: workspace.activity_at.as_option().cloned(),
                diff_stat: facts.diff_stat,
                pull_request: facts.pull_request,
                git: facts.git,
                background: workspace.background.unwrap_or(false),
                agents,
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn workspace_agents(
    workspace_id: &str,
    snapshots: Vec<&AgentSnapshot>,
) -> Vec<AgentSession> {
    localized_workspace_agents(Lang::Ja, workspace_id, snapshots)
}

/// Seed missing tabs in creation order. A title or activity update must not change this order.
fn localized_workspace_agents(
    lang: Lang,
    workspace_id: &str,
    mut snapshots: Vec<&AgentSnapshot>,
) -> Vec<AgentSession> {
    snapshots.sort_by_cached_key(|snapshot| {
        (
            crate::sidebar_model::iso_millis(&snapshot.created_at),
            snapshot.id.as_str(),
        )
    });
    snapshots
        .into_iter()
        .map(|snapshot| {
            let mut session = agent_session(lang, snapshot);
            for permission in session.pending_permissions.iter_mut() {
                permission.workspace_id = workspace_id.to_owned();
            }
            session
        })
        .collect()
}

fn local_parent(directory: &DirectoryState, snapshot: &AgentSnapshot) -> bool {
    snapshot
        .labels
        .get("paseo.parent-server-id")
        .map(|id| id.trim())
        .is_none_or(|id| id.is_empty() || id == directory.server_id)
}

fn is_workspace_subagent(directory: &DirectoryState, snapshot: &AgentSnapshot) -> bool {
    fn workspace_id(snapshot: &AgentSnapshot) -> Option<&str> {
        snapshot
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }

    let label = |key: &str| {
        snapshot
            .labels
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    };
    let Some(parent_id) = label("paseo.parent-agent-id") else {
        return false;
    };
    // Missing/blank means local. An explicit server must match the connected
    // server, so it cannot match while directory.server_id is still empty.
    if !local_parent(directory, snapshot) {
        return false;
    }
    // Include archived parents. Only a known different workspace makes a local child a root.
    directory
        .agents
        .get(parent_id)
        .and_then(|parent| workspace_id(&parent.snapshot))
        .zip(workspace_id(snapshot))
        .is_none_or(|(parent, child)| parent == child)
}

fn agent_workspace_id(
    record: &BridgeAgentRecord,
    workspaces: &BTreeMap<String, WorkspaceDescriptor>,
) -> Option<String> {
    // Archive undo can restore an agent before its workspace. Never redirect
    // it to a sibling checkout while waiting for the directory update.
    if let Some(id) = record
        .snapshot
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return workspaces.contains_key(id).then(|| id.to_owned());
    }
    // A background workspace can share a checkout with a foreground one.
    // Preserve the legacy placement for records without an explicit ID.
    let by_cwd = |cwd: &str| {
        workspaces
            .values()
            .filter(|w| w.workspace_directory == cwd)
            .min_by_key(|w| w.background == Some(true))
            .map(|w| w.id.clone())
    };
    record
        .project
        .as_ref()
        .and_then(|project| by_cwd(&project.checkout.cwd))
        .or_else(|| by_cwd(&record.snapshot.cwd))
}

fn parent_agent_id(snapshot: &AgentSnapshot) -> Option<String> {
    snapshot
        .labels
        .get("paseo.parent-agent-id")
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn agent_session(lang: Lang, snapshot: &AgentSnapshot) -> AgentSession {
    let title = snapshot
        .title
        .as_option()
        .filter(|title| !title.trim().is_empty());
    let background_count = snapshot
        .background_work
        .as_ref()
        .map_or(0, |work| work.running_count.unwrap_or(work.count) as usize);
    AgentSession {
        id: snapshot.id.clone(),
        supports_rewind_conversation: snapshot.capabilities.supports_rewind_conversation,
        supports_rewind_files: snapshot.capabilities.supports_rewind_files,
        supports_rewind_both: snapshot.capabilities.supports_rewind_both,
        provider_session_id: snapshot
            .runtime_info
            .as_ref()
            .and_then(|r| r.session_id.as_option())
            .or_else(|| snapshot.persistence.as_option().map(|p| &p.session_id))
            .cloned(),
        title_is_placeholder: title.is_none(),
        title: title
            .cloned()
            .unwrap_or_else(|| trf(lang, "エージェント {0}", &[short_id(&snapshot.id)])),
        provider: provider_label(&snapshot.provider),
        status: agent_status(snapshot),
        turn_open: snapshot.active_turn.as_value().is_some(),
        turn_started_ms: snapshot
            .active_turn
            .as_value()
            .and_then(|turn| turn.started_at.as_option())
            .and_then(|at| crate::sidebar_model::iso_millis(at)),
        timeline: Vec::new(),
        pending_permissions: snapshot
            .pending_permissions
            .iter()
            .map(|request| permission_request(lang, snapshot, request))
            .collect(),
        requires_attention: snapshot.requires_attention.unwrap_or(false),
        attention_reason: snapshot.attention_reason.as_value().map(|reason| {
            match reason {
                paseo_protocol::AttentionReason::Finished => "finished",
                paseo_protocol::AttentionReason::Error => "error",
                paseo_protocol::AttentionReason::Permission => "permission",
            }
            .to_owned()
        }),
        parent_agent_id: parent_agent_id(snapshot),
        background_count,
        idle_work: snapshot.background_work.as_ref().map_or(0, |work| {
            work.count
                .saturating_sub(work.running_count.unwrap_or(work.count))
        }),
        waiting_on: snapshot.waiting_on.unwrap_or(background_count as u64),
        activity_at: snapshot
            .attention_timestamp
            .as_value()
            .cloned()
            .unwrap_or_else(|| snapshot.updated_at.clone()),
        background: snapshot.background.unwrap_or(false),
        subagent: false,
        config: bridge_composer::agent_config(snapshot),
    }
}

fn permission_request(
    lang: Lang,
    snapshot: &AgentSnapshot,
    request: &paseo_protocol::AgentPermissionRequest,
) -> PendingPermission {
    localized_permission(
        lang,
        &snapshot.id,
        snapshot.workspace_id.as_deref().unwrap_or_default(),
        request,
    )
}

pub fn permission_request_parts(
    agent_id: &str,
    workspace_id: &str,
    request: &paseo_protocol::AgentPermissionRequest,
) -> PendingPermission {
    localized_permission(Lang::Ja, agent_id, workspace_id, request)
}

fn localized_permission(
    lang: Lang,
    agent_id: &str,
    workspace_id: &str,
    request: &paseo_protocol::AgentPermissionRequest,
) -> PendingPermission {
    let summary = request
        .title
        .clone()
        .or_else(|| request.description.clone())
        .unwrap_or_else(|| trf(lang, "{0} を許可しますか？", &[&request.name]));
    let detail = permission_action_detail(request)
        .or_else(|| {
            request
                .description
                .clone()
                .or_else(|| request.title.clone())
                .map(|detail| bounded_permission_detail(&detail))
        })
        .unwrap_or_else(|| {
            tr(
                lang,
                "承認する前に操作内容を確認してください。自動的に許可されることはありません。",
            )
            .to_owned()
        });
    let input = request.input.clone().unwrap_or_default();
    let plan = request
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("planText"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .or_else(|| input.get("plan").and_then(Value::as_str))
        .map(str::to_owned);
    PendingPermission {
        id: request.id.clone(),
        workspace_id: workspace_id.to_owned(),
        agent_id: agent_id.to_owned(),
        tool_name: request.name.clone(),
        kind: request.kind,
        actions: request.actions.clone().unwrap_or_default(),
        plan,
        preview: permission_preview(lang, request),
        input,
        summary,
        detail,
    }
}

const MAX_PERMISSION_PREVIEW_BYTES: usize = 256 * 1024;

fn permission_body(lang: Lang, body: &str) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    if body.len() <= MAX_PERMISSION_PREVIEW_BYTES {
        return Some(body.to_owned());
    }
    let note = tr(lang, "\n[プレビューは 256 KiB まで表示されます]");
    let end = body.floor_char_boundary(MAX_PERMISSION_PREVIEW_BYTES - note.len());
    Some(format!("{}{note}", &body[..end]))
}

fn permission_preview(
    lang: Lang,
    request: &paseo_protocol::AgentPermissionRequest,
) -> Option<ToolCallView> {
    // Timeline sources discard long content before display. Review the original proposal.
    let preview = |detail: &ToolCallDetail| {
        let view = tool_display_with_body(
            &request.id,
            &request.name,
            &timeline::ToolSource {
                detail: detail.clone(),
                json_previews: [None, None],
                cwd: None,
                metadata: Default::default(),
                mcp: None,
                error: None,
            },
            ToolStatus::Running,
            None,
            |body| {
                if body.is_empty() && matches!(detail, ToolCallDetail::Write { .. }) {
                    Some(tr(lang, "（空のファイル）").into())
                } else {
                    permission_body(lang, body)
                }
            },
        );
        view.detail.is_some().then_some(view)
    };
    if let Some(detail @ (ToolCallDetail::Write { .. } | ToolCallDetail::Edit { .. })) =
        &request.detail
        && let Some(view) = preview(detail)
    {
        return Some(view);
    }

    // Some providers only supply raw input, or an Edit detail without MultiEdit's edits.
    let input = request.input.as_ref()?;
    let field = |key: &str| input.get(key).and_then(Value::as_str);
    let file_path = field("file_path")
        .or_else(|| field("filePath"))
        .unwrap_or_default()
        .to_owned();
    match request.name.to_ascii_lowercase().as_str() {
        "write" => preview(&ToolCallDetail::Write {
            file_path,
            content: Some(field("content")?.to_owned()),
        }),
        "edit" | "multiedit" => {
            let unified_diff = field("unified_diff")
                .or_else(|| field("unifiedDiff"))
                .map(str::to_owned)
                .or_else(|| {
                    let edits = input.get("edits")?.as_array()?;
                    let mut lines = Vec::new();
                    for edit in edits {
                        append_edit_lines(
                            &mut lines,
                            edit.get("old_string")
                                .or_else(|| edit.get("oldString"))
                                .and_then(Value::as_str),
                            edit.get("new_string")
                                .or_else(|| edit.get("newString"))
                                .and_then(Value::as_str),
                        );
                    }
                    (!lines.is_empty()).then(|| lines.join("\n"))
                });
            preview(&ToolCallDetail::Edit {
                file_path,
                old_string: field("old_string")
                    .or_else(|| field("oldString"))
                    .map(str::to_owned),
                new_string: field("new_string")
                    .or_else(|| field("newString"))
                    .map(str::to_owned),
                unified_diff,
            })
        }
        _ => None,
    }
}

fn append_edit_lines(lines: &mut Vec<String>, old: Option<&str>, new: Option<&str>) {
    for (prefix, value) in [('-', old), ('+', new)] {
        if let Some(value) = value.filter(|text| !text.is_empty()) {
            let normalized = value.replace("\r\n", "\n");
            lines.extend(normalized.split('\n').map(|line| format!("{prefix}{line}")));
        }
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
        ToolCallDetail::Shell { command, .. } => return permission_command(command),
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
    .map(|detail| bounded_permission_detail(&detail))
}

fn permission_command(command: &str) -> Option<String> {
    let command = command.trim_end_matches('\n');
    (!command.is_empty()).then(|| command.to_owned())
}

fn permission_input_detail(tool_name: &str, input: &BTreeMap<String, Value>) -> Option<String> {
    let tool_name = tool_name.to_ascii_lowercase();
    let relevant = if matches!(tool_name.as_str(), "bash" | "powershell" | "shell") {
        if let Some(command) = input
            .get("command")
            .and_then(Value::as_str)
            .and_then(permission_command)
        {
            return Some(command);
        }
        None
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
        .map(|detail| bounded_permission_detail(&detail))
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

pub(crate) fn provider_label(provider: &str) -> String {
    match provider {
        "claude" => "Claude Code".to_owned(),
        other => other.to_owned(),
    }
}

fn handle_peer_response(
    directory: &mut DirectoryState,
    payload: &paseo_protocol::FetchAgentResponsePayload,
    agent_id: String,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
) -> bool {
    // A deep link can target an active agent outside the initial directory page.
    // Publish its workspace before completing the archived-only peer lookup.
    if let Some(agent) = payload.agent.as_option()
        && agent.id == agent_id
        && agent.archived_at.as_value().is_none()
    {
        let record = BridgeAgentRecord {
            snapshot: (**agent).clone(),
            project: payload.project.as_value().cloned(),
        };
        if agent_workspace_id(&record, &directory.workspaces).is_some() {
            upsert_agent(directory, record.snapshot, record.project);
            if !emit_directory(directory, events, waker) {
                return false;
            }
            flush_pending_timeline(directory, &agent_id, events, waker);
        }
    }
    let row = peer_row(payload, &agent_id, true);
    emit(
        events,
        waker,
        BridgeEvent::PeerFetched {
            server_id: directory.server_id.clone(),
            agent_id,
            row,
        },
    )
}

fn peer_row(
    payload: &paseo_protocol::FetchAgentResponsePayload,
    agent_id: &str,
    archived_only: bool,
) -> Option<Box<HistoryEntry>> {
    payload
        .agent
        .as_option()
        .filter(|agent| {
            agent.id == agent_id && (!archived_only || agent.archived_at.as_value().is_some())
        })
        .map(|agent| {
            Box::new(HistoryEntry {
                agent_id: agent.id.clone(),
                title: agent.title.as_option().cloned().unwrap_or_default(),
                provider: provider_label(&agent.provider),
                archived: agent.archived_at.as_value().is_some(),
                workspace_id: agent.workspace_id.clone(),
                has_workspace_placement: payload
                    .project
                    .as_value()
                    .is_some_and(|project| project.workspace_name.as_value().is_some()),
                cwd: agent.cwd.clone(),
                updated: agent.updated_at.clone(),
                status_label: String::new(),
                archive: None,
            })
        })
}

async fn remote_peer(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
) -> Result<Option<Box<HistoryEntry>>, ()> {
    let mut client = host_client(connector, server_id).await.map_err(|_| ())?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(());
    }
    let request_id = new_request_id();
    let message = SessionInboundMessage::FetchAgent {
        request_id: request_id.clone(),
        agent_id: agent_id.to_owned(),
    };
    match client.request(message, &request_id).await.map_err(|_| ())? {
        SessionOutboundMessage::FetchAgentResponse { payload }
            if payload.request_id == request_id =>
        {
            Ok(peer_row(&payload, agent_id, false))
        }
        _ => Err(()),
    }
}

/// A directory state used only to project a remote timeline page; it records no live
/// subscription cursors and is discarded with the page.
fn remote_projection_directory(lang: Lang) -> DirectoryState {
    let subscription = DirectorySubscription {
        request_id: String::new(),
        requested_id: None,
        subscription_id: None,
        next_page: None,
        continued: false,
    };
    let mut directory = DirectoryState::new(subscription.clone(), subscription);
    directory.lang = LangHandle::new(lang);
    directory
}

/// A remote agent page read that failed, split by whether retrying can succeed (#583).
pub(super) enum RemoteAgentPageError {
    /// The host has no such agent; the live subscription must stop retrying.
    Terminal(String),
    /// A failure that may clear on a later attempt.
    Retry(String),
}

impl RemoteAgentPageError {
    pub(super) fn message(self) -> String {
        match self {
            Self::Terminal(message) | Self::Retry(message) => message,
        }
    }
}

/// Whether a host error says the agent does not exist, matching upstream's not-found check.
pub(crate) fn agent_not_found(message: &str) -> bool {
    let trimmed = message.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("agent not found") || trimmed.contains("エージェントが見つかりません")
}

fn classified_page_error(message: String) -> RemoteAgentPageError {
    if agent_not_found(&message) {
        RemoteAgentPageError::Terminal(message)
    } else {
        RemoteAgentPageError::Retry(message)
    }
}

/// Reads the agent snapshot from a `fetch_agent_response`; a missing agent ends the subscription.
fn fetched_agent(
    payload: Box<paseo_protocol::FetchAgentResponsePayload>,
    request_id: &str,
    lang: Lang,
    agent_id: &str,
) -> Result<Box<AgentSnapshot>, RemoteAgentPageError> {
    let payload = *payload;
    if payload.request_id != request_id {
        return Err(RemoteAgentPageError::Retry(
            tr(lang, "エージェントの操作に失敗しました").into(),
        ));
    }
    if let Some(error) = payload.error.into_option() {
        return Err(RemoteAgentPageError::Terminal(error));
    }
    let Some(agent) = payload.agent.into_option() else {
        return Err(RemoteAgentPageError::Terminal(
            tr(lang, "エージェントが見つかりません").into(),
        ));
    };
    if agent.id != agent_id {
        return Err(RemoteAgentPageError::Terminal(
            tr(lang, "エージェントが見つかりません").into(),
        ));
    }
    Ok(agent)
}

async fn remote_agent_page(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
    before: Option<AgentTimelineCursor>,
) -> Result<RemoteAgentPage, String> {
    let lang = connector.lang.get();
    let mut client = host_client(connector, server_id).await?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(tr(lang, "接続先のホストが変更されました").into());
    }
    let mut directory = remote_projection_directory(lang);
    let page = remote_agent_page_on(&mut client, lang, agent_id, before, &mut directory).await;
    client.completed();
    page.map_err(RemoteAgentPageError::message)
}

/// Reads one page on an existing client and projects it through `directory`, which keeps the
/// agent snapshot for path stripping on subsequent live rows.
async fn remote_agent_page_on(
    client: &mut DaemonClient,
    lang: Lang,
    agent_id: &str,
    before: Option<AgentTimelineCursor>,
    directory: &mut DirectoryState,
) -> Result<RemoteAgentPage, RemoteAgentPageError> {
    let host_features = Some(server_info_view(client).features);
    let mut snapshot = None;
    if before.is_none() {
        let request_id = new_request_id();
        let message = SessionInboundMessage::FetchAgent {
            request_id: request_id.clone(),
            agent_id: agent_id.to_owned(),
        };
        let payload = client
            .request(message, &request_id)
            .await
            .map_err(|error| classified_page_error(connected_host_error(lang, error)))?;
        let SessionOutboundMessage::FetchAgentResponse { payload } = payload else {
            return Err(RemoteAgentPageError::Retry(
                tr(lang, "エージェントの操作に失敗しました").into(),
            ));
        };
        snapshot = Some(fetched_agent(payload, &request_id, lang, agent_id)?);
    }
    let direction = if before.is_some() {
        AgentTimelineDirection::Before
    } else {
        AgentTimelineDirection::Tail
    };
    let mut page = match fetch_timeline_page(client, agent_id, direction, before).await {
        Ok(Some(page)) => page,
        Ok(None) => {
            return Err(RemoteAgentPageError::Retry(
                tr(lang, "このデーモンはタイムライン取得に対応していません").into(),
            ));
        }
        Err(error) => return Err(classified_page_error(error)),
    };
    if snapshot.is_none() {
        snapshot = std::mem::replace(&mut page.agent, paseo_protocol::RequiredNullable::null())
            .into_option();
    }
    let history = timeline_page_history(page, TimelineHistory::default());
    if let Some(agent) = &snapshot {
        directory.agents.insert(
            agent.id.clone(),
            BridgeAgentRecord {
                snapshot: (**agent).clone(),
                project: None,
            },
        );
    }
    let entries = history
        .rows
        .into_iter()
        .map(|row| projected_timeline_entry(directory, agent_id, row))
        .collect();
    let requires_attention = snapshot
        .as_ref()
        .map(|agent| agent.requires_attention.unwrap_or(false));
    let attention_reason = snapshot.as_ref().and_then(|agent| {
        agent.attention_reason.as_value().map(|reason| {
            match reason {
                paseo_protocol::AttentionReason::Finished => "finished",
                paseo_protocol::AttentionReason::Error => "error",
                paseo_protocol::AttentionReason::Permission => "permission",
            }
            .to_owned()
        })
    });
    let pending_permissions = snapshot.as_ref().map(|agent| {
        let workspace_id = agent.workspace_id.as_deref().unwrap_or_default();
        agent
            .pending_permissions
            .iter()
            .map(|request| localized_permission(lang, &agent.id, workspace_id, request))
            .collect()
    });
    let supports_rewind_conversation = snapshot
        .as_ref()
        .map(|agent| agent.capabilities.supports_rewind_conversation);
    let supports_rewind_files = snapshot
        .as_ref()
        .map(|agent| agent.capabilities.supports_rewind_files);
    let supports_rewind_both = snapshot
        .as_ref()
        .map(|agent| agent.capabilities.supports_rewind_both);
    Ok(RemoteAgentPage {
        title: snapshot
            .as_ref()
            .and_then(|agent| agent.title.as_option().cloned()),
        workspace_id: snapshot
            .as_ref()
            .and_then(|agent| agent.workspace_id.clone()),
        provider: snapshot
            .as_ref()
            .map(|agent| provider_label(&agent.provider)),
        status: snapshot.as_deref().map(agent_status),
        cwd: snapshot.as_ref().map(|agent| agent.cwd.clone()),
        parent_agent_id: snapshot.as_deref().map(parent_agent_id),
        config: snapshot
            .as_deref()
            .map(|agent| Box::new(bridge_composer::agent_config(agent))),
        requires_attention,
        attention_reason,
        pending_permissions,
        reset: history.reset,
        epoch: history.epoch,
        retirements: history.retirements,
        active_segment_start_seq: history.active_segment_start_seq,
        entries,
        start_cursor: history.start_cursor,
        has_older: history.has_older,
        supports_rewind: Some(client.supports_rewind()),
        rewind_applies_live: Some(client.supports_timeline_rewind_operations()),
        supports_rewind_conversation,
        supports_rewind_files,
        supports_rewind_both,
        host_features,
    })
}

/// Upstream `AGENT_RUN_START_TIMEOUT_MS`
/// (`packages/server/src/server/agent/agent-prompt.ts`): the daemon's outer bound on a run
/// reaching "started" after dispatch. The desktop's send RPC timeout below leaves room for it.
const AGENT_RUN_START_TIMEOUT: Duration = Duration::from_secs(120);

/// Upstream `SEND_AGENT_MESSAGE_TIMEOUT_MS`
/// (`packages/client/src/daemon-client-core.ts`): allow the daemon's 120-second run-start wait
/// to finish and return its result.
pub(crate) const SEND_AGENT_MESSAGE_TIMEOUT: Duration = Duration::from_secs(150);

const _: () = assert!(SEND_AGENT_MESSAGE_TIMEOUT.as_secs() > AGENT_RUN_START_TIMEOUT.as_secs());

/// The wire request for the remote view's message (`send_agent_message_request`, upstream
/// 0.20.3): images and uploaded files when the composer has them, no active-turn override.
fn remote_message_request(
    agent_id: &str,
    text: &str,
    request_id: &str,
    message_id: &str,
    images: Vec<paseo_protocol::ImageAttachment>,
    attachments: Vec<paseo_protocol::AgentAttachment>,
    active_turn_behavior: Option<paseo_protocol::AgentActiveTurnBehavior>,
) -> SessionInboundMessage {
    SessionInboundMessage::SendAgentMessage(Box::new(
        paseo_protocol::SendAgentMessageRequestPayload {
            request_id: request_id.to_owned(),
            agent_id: agent_id.to_owned(),
            text: text.to_owned(),
            source_agent_id: None,
            source_agent_server_id: None,
            session_mode: None,
            message_id: Some(message_id.to_owned()),
            active_turn_behavior,
            images: (!images.is_empty()).then_some(images),
            attachments: (!attachments.is_empty())
                .then_some(paseo_protocol::NormalizedAttachments(attachments)),
        },
    ))
}

/// Sends `cancel_agent_request` for the remote view's agent on its host, mirroring the local
/// interrupt's `CancelAgent` request on a routed connection.
async fn remote_cancel_agent(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
) -> Result<(), String> {
    let lang = connector.lang.get();
    let mut client = host_client(connector, server_id).await?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(tr(lang, "接続先のホストが変更されました").into());
    }
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::CancelAgent {
                request_id: Some(request_id.clone()),
                agent_id: agent_id.to_owned(),
            },
            &request_id,
        )
        .await
        .map_err(|error| connected_host_error(lang, error))?;
    match response {
        SessionOutboundMessage::CancelAgentResponse { payload } => {
            match payload.error.into_option() {
                Some(error) => Err(trf(
                    lang,
                    "デーモンが中断要求を受け付けませんでした: {0}",
                    &[&error],
                )),
                None => Ok(()),
            }
        }
        _ => Err(tr(
            lang,
            "中断要求に対してデーモンから予期しない応答がありました",
        )
        .into()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn remote_send_message(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
    text: &str,
    message_id: &str,
    images: Vec<ComposerImage>,
    attachments: Vec<AgentAttachment>,
    switch: Option<Box<paseo_protocol::QueuedProviderSwitch>>,
    behavior: SendBehavior,
    prepared: &Mutex<bridge_composer::PreparedSends>,
) -> Result<(), String> {
    let lang = connector.lang.get();
    let mut client = host_client(connector, server_id).await?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(tr(lang, "接続先のホストが変更されました").into());
    }
    let (inline, uploaded) = bridge_composer::prepare_send_images(
        &mut client,
        message_id,
        images,
        prepared,
        &connector.lang,
    )
    .await?;
    let attachments: Vec<AgentAttachment> = attachments.into_iter().chain(uploaded).collect();
    let request_id = new_request_id();
    let message = match switch {
        Some(switch) => bridge_composer::provider_switch_request(
            &request_id,
            agent_id,
            *switch,
            text,
            message_id,
            behavior,
            inline,
            attachments,
        )?,
        None => remote_message_request(
            agent_id,
            text,
            &request_id,
            message_id,
            inline,
            attachments,
            Some(behavior),
        ),
    };
    let response = client
        .request_with_timeout(message, &request_id, SEND_AGENT_MESSAGE_TIMEOUT)
        .await
        .map_err(|error| connected_host_error(lang, error));
    client.completed();
    let result = match message_outcome(response?) {
        Some((accepted, error)) => {
            if accepted && error.is_none() {
                Ok(())
            } else {
                Err(trf(
                    lang,
                    "デーモンがプロンプトを受け付けませんでした: {0}",
                    &[error
                        .as_deref()
                        .unwrap_or_else(|| tr(lang, "リクエストが拒否されました"))],
                ))
            }
        }
        None => Err(tr(
            lang,
            "プロンプトに対してデーモンから予期しない応答がありました",
        )
        .into()),
    };
    if result.is_ok() {
        prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget(message_id);
    }
    result
}

async fn remote_respond_permission(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
    permission_id: &str,
    response: AgentPermissionResponse,
) -> Result<(), String> {
    const WAIT: Duration = Duration::from_secs(15);
    let lang = connector.lang.get();
    let mut client = host_client(connector, server_id).await?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(tr(lang, "接続先のホストが変更されました").into());
    }
    let message = SessionInboundMessage::AgentPermissionResponse {
        agent_id: agent_id.to_owned(),
        request_id: permission_id.to_owned(),
        response,
    };
    if !client.owned_subscriptions() {
        // A legacy host resolves the permission on its session events and need not answer this
        // connection (upstream `respondToPermission`); the live subscription reflects it.
        let result = client
            .send(message)
            .await
            .map_err(|error| connected_host_error(lang, error));
        client.completed();
        return result;
    }
    match client
        .request_with_timeout(message, permission_id, WAIT)
        .await
        .map_err(|error| connected_host_error(lang, error))?
    {
        SessionOutboundMessage::AgentPermissionResolved { payload }
            if payload.agent_id == agent_id && payload.request_id == permission_id =>
        {
            Ok(())
        }
        _ => Err(tr(
            lang,
            "許可リクエストへの応答を確認できませんでした。もう一度お試しください。",
        )
        .into()),
    }
}

async fn remote_rewind_agent(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
    message_id: &str,
    mode: AgentRewindMode,
) -> Result<(), String> {
    let lang = connector.lang.get();
    let mut client = host_client(connector, server_id).await?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(tr(lang, "接続先のホストが変更されました").into());
    }
    let result = client
        .rewind_agent(agent_id, message_id, mode)
        .await
        .map(|_| ())
        .map_err(|error| client_error_parts(lang, error).1);
    client.completed();
    result
}

async fn remote_agent_attention_clear(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
) -> Result<AttentionClear, String> {
    let lang = connector.lang.get();
    let mut client = host_client(connector, server_id).await?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(tr(lang, "接続先のホストが変更されました").into());
    }
    let response = client
        .clear_agent_attention(paseo_protocol::AgentIds::One(agent_id.to_owned()))
        .await
        .map_err(|error| client_error_parts(lang, error).1);
    client.completed();
    attention_clear_result(agent_id, response?)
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

/// Where a timeline row sits and which turn it belongs to, as the daemon numbered it.
struct RowPlace<'a> {
    timestamp: &'a str,
    epoch: Option<&'a str>,
    seq: Option<u64>,
    turn_id: Option<&'a str>,
}

fn timeline_entry(
    directory: &mut DirectoryState,
    agent_id: &str,
    provider: &str,
    item: &AgentTimelineItem,
    place: RowPlace<'_>,
) -> TimelineEntry {
    let (id, position) = match (place.epoch, place.seq) {
        (Some(epoch), Some(seq)) => (
            format!("{agent_id}-{epoch}-{seq}"),
            Some(Box::new(TimelinePosition {
                epoch: epoch.to_owned(),
                seq,
                seq_end: seq,
                covers: Vec::new(),
            })),
        ),
        _ => {
            let local = directory.next_local_timeline_seq;
            directory.next_local_timeline_seq += 1;
            (format!("{agent_id}-live-{local}"), None)
        }
    };
    let lang = directory.lang.get();
    let provider = provider_label(provider);
    // Tool rows show paths from the agent's directory (upstream `stripCwdPrefix`).
    let cwd = directory
        .agents
        .get(agent_id)
        .map(|record| record.snapshot.cwd.clone());
    let mut entry = TimelineEntry {
        id,
        time: display_time(place.timestamp),
        position,
        timestamp: Some(place.timestamp.to_owned()).filter(|timestamp| !timestamp.is_empty()),
        turn_id: place.turn_id.map(str::to_owned),
        ..TimelineEntry::default()
    };
    let (kind, title, body) = match item {
        AgentTimelineItem::UserMessage {
            text,
            message_id,
            client_message_id,
            images,
            author,
        } => {
            entry.author = author.clone();
            entry.message_id = message_id.clone();
            entry.client_message_id = client_message_id.clone();
            entry.images = images
                .iter()
                .flatten()
                .map(|image| MessageImage {
                    id: image.id.clone(),
                    file_name: image.file_name.clone(),
                    path: image.path.clone(),
                })
                .collect();
            (
                TimelineKind::User,
                tr(lang, "あなた").to_owned(),
                text.clone(),
            )
        }
        AgentTimelineItem::AssistantMessage { text, message_id } => {
            entry.message_id = message_id.clone();
            (TimelineKind::Assistant, provider, text.clone())
        }
        AgentTimelineItem::Reasoning { text } => (
            TimelineKind::Reasoning,
            trf(lang, "{0} の推論", &[&provider]),
            text.clone(),
        ),
        AgentTimelineItem::ToolCall {
            agent_message: Some(message),
            ..
        } if message.event == paseo_protocol::AgentMessageEvent::Message => {
            entry.sender = Some(message.sender.clone());
            entry.delivery = serde_json::to_value(item).ok().map(Arc::new);
            (
                TimelineKind::User,
                message.sender.id.as_str().to_owned(),
                message.text.clone(),
            )
        }
        AgentTimelineItem::ToolCall {
            call_id,
            name,
            mcp,
            detail,
            metadata,
            status,
            error,
            agent_message,
        } => {
            // Any other word of an agent, which plugins read with the call.
            if agent_message.is_some() {
                entry.delivery = serde_json::to_value(item).ok().map(Arc::new);
            }
            let (view, source) = tool_call_view(
                ToolCallInput {
                    call_id,
                    name,
                    detail,
                    metadata: metadata.as_ref(),
                    mcp: mcp.as_deref(),
                    cwd: cwd.as_deref(),
                },
                *status,
                error,
            );
            entry.tool_source = Some(source.into());
            entry.streaming = view.status == ToolStatus::Running;
            let body = timeline::tool_body(view.status);
            entry.tool = Some(Box::new(view));
            (TimelineKind::Tool, name.clone(), body)
        }
        AgentTimelineItem::Todo { items } => {
            entry.todo_provider = Some(provider);
            entry.todos.clone_from(items);
            (
                TimelineKind::Todo,
                format!("{}件のタスクを作成", items.len()),
                String::new(),
            )
        }
        AgentTimelineItem::Error { message } => {
            entry.notice = Some(NoticeLevel::Error);
            (
                TimelineKind::System,
                tr(lang, "エージェントエラー").to_owned(),
                message.clone(),
            )
        }
        AgentTimelineItem::Notification { level, message } => {
            entry.notice = Some(match level {
                NotificationLevel::Info => NoticeLevel::Info,
                NotificationLevel::Warning => NoticeLevel::Warning,
                NotificationLevel::Error => NoticeLevel::Error,
            });
            entry.notified = true;
            (
                TimelineKind::System,
                tr(lang, "お知らせ").to_owned(),
                message.clone(),
            )
        }
        AgentTimelineItem::Compaction {
            status,
            trigger,
            pre_tokens,
        } => {
            let compaction = timeline::Compaction {
                loading: *status == CompactionStatus::Loading,
                trigger: trigger.map(|trigger| match trigger {
                    CompactionTrigger::Auto => timeline::CompactionTrigger::Auto,
                    CompactionTrigger::Manual => timeline::CompactionTrigger::Manual,
                }),
                // A float on the wire; a count of tokens is whole and never negative.
                pre_tokens: pre_tokens
                    .filter(|tokens| tokens.is_finite() && *tokens > 0.0)
                    .map(|tokens| tokens.round() as u64),
            };
            entry.marker = Some(TimelineMarker::Compaction(compaction));
            (
                TimelineKind::System,
                tr(lang, "コンテキストの圧縮").to_owned(),
                compaction.label(),
            )
        }
        AgentTimelineItem::Plugin {
            id,
            plugin_id,
            kind,
            version,
            data,
        } => {
            return entry.with_plugin(timeline::PluginItem {
                id: id.clone(),
                plugin_id: plugin_id.as_str().to_owned(),
                kind: kind.clone(),
                version: serde_json::Number::from_f64(*version).expect("finite JSON version"),
                data: data.clone(),
            });
        }
        AgentTimelineItem::ProviderSwitch {
            from_provider,
            to_provider,
            from_model,
            to_model,
            context,
            ..
        } => {
            entry.marker = Some(TimelineMarker::ProviderSwitch(Arc::new(
                timeline::ProviderMove {
                    from: (from_provider.clone(), from_model.as_value().cloned()),
                    to: (to_provider.clone(), to_model.as_value().cloned()),
                    context: context.clone(),
                },
            )));
            (
                TimelineKind::System,
                tr(lang, "プロバイダーの切り替え").to_owned(),
                trf(
                    lang,
                    "{0} から {1} に切り替えました",
                    &[&provider_label(from_provider), &provider_label(to_provider)],
                ),
            )
        }
    };
    entry.kind = kind;
    entry.title = title;
    entry.body = body;
    entry
}

/// What identifies and describes a tool call, for [`tool_call_view`].
struct ToolCallInput<'a> {
    call_id: &'a str,
    name: &'a str,
    detail: &'a ToolCallDetail,
    metadata: Option<&'a BTreeMap<String, Value>>,
    mcp: Option<&'a paseo_protocol::McpToolIdentity>,
    /// The agent's directory, which shown paths are relative to.
    cwd: Option<&'a str>,
}

/// Upstream `stripCwdPrefix`: `path` relative to `cwd` when it lies under it (`.` for `cwd`
/// itself), otherwise as given.
fn strip_cwd_prefix(path: &str, cwd: Option<&str>) -> String {
    let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty() && !path.is_empty()) else {
        return path.to_owned();
    };
    let cwd = cwd.replace('\\', "/");
    let cwd = cwd.trim_end_matches('/');
    let normalized = path.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix(&format!("{cwd}/")) {
        return rest.to_owned();
    }
    if normalized == cwd {
        return ".".to_owned();
    }
    path.to_owned()
}

/// What a tool call row shows (upstream `buildToolCallDisplayModel` and
/// `getToolCallIconName`'s kinds).
fn tool_call_view(
    input: ToolCallInput<'_>,
    status: ToolCallStatus,
    error: &Value,
) -> (ToolCallView, timeline::ToolSource) {
    let mut source = timeline::ToolSource {
        json_previews: [None, None],
        detail: input.detail.clone(),
        cwd: input.cwd.map(str::to_owned),
        // Plugins read all of it; a value too long to keep is left out whole.
        metadata: input
            .metadata
            .into_iter()
            .flatten()
            .filter(|(_, value)| value.to_string().len() <= timeline::TOOL_FIELD_BYTES)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        mcp: input.mcp.cloned(),
        error: Some(error)
            .filter(|error| !error.is_null() && !error.is_string())
            .filter(|error| error.to_string().len() <= timeline::TOOL_FIELD_BYTES)
            .cloned(),
    };
    source.bound_detail();
    let status = match status {
        ToolCallStatus::Running => ToolStatus::Running,
        ToolCallStatus::Completed => ToolStatus::Completed,
        ToolCallStatus::Failed => ToolStatus::Failed,
        ToolCallStatus::Canceled => ToolStatus::Canceled,
    };
    let error = match error {
        Value::Null => None,
        Value::String(message) => Some(message.trim().to_owned()).filter(|s| !s.is_empty()),
        other => compact_permission_json_value(other),
    };
    let view = tool_display(input.call_id, input.name, &source, status, error);
    source.bound_labels(&view);
    (view, source)
}

pub(crate) fn tool_display(
    call_id: &str,
    name: &str,
    source: &timeline::ToolSource,
    status: ToolStatus,
    error: Option<String>,
) -> ToolCallView {
    tool_display_with_body(
        call_id,
        name,
        source,
        status,
        error,
        timeline::bounded_detail,
    )
}

fn tool_display_with_body(
    call_id: &str,
    name: &str,
    source: &timeline::ToolSource,
    status: ToolStatus,
    error: Option<String>,
    body: impl Fn(&str) -> Option<String>,
) -> ToolCallView {
    let detail = &source.detail;
    let cwd = source.cwd.as_deref();
    let text = |value: &str| Some(value.trim().to_owned()).filter(|value| !value.is_empty());
    let shown_path = |value: &str| text(value).map(|path| strip_cwd_prefix(&path, cwd));
    let optional = |value: &Option<String>| value.as_deref().and_then(text);
    let bounded = |value: &Option<String>| value.as_deref().and_then(&body);
    let (kind, display_name, summary, detail_text, file_path) = match detail {
        ToolCallDetail::Shell {
            command, output, ..
        } => (
            ToolKind::Shell,
            "Shell".to_owned(),
            text(command),
            bounded(output),
            None,
        ),
        ToolCallDetail::Read {
            file_path, content, ..
        } => (
            ToolKind::Read,
            "Read".to_owned(),
            shown_path(file_path),
            bounded(content),
            text(file_path),
        ),
        ToolCallDetail::Edit {
            file_path,
            old_string,
            new_string,
            unified_diff,
        } => {
            let diff = unified_diff.clone().or_else(|| {
                let mut changed = Vec::new();
                append_edit_lines(&mut changed, old_string.as_deref(), new_string.as_deref());
                (!changed.is_empty()).then(|| changed.join("\n"))
            });
            (
                ToolKind::Edit,
                "Edit".to_owned(),
                shown_path(file_path),
                bounded(&diff),
                text(file_path),
            )
        }
        ToolCallDetail::Write { file_path, content } => (
            ToolKind::Write,
            "Write".to_owned(),
            shown_path(file_path),
            bounded(content),
            text(file_path),
        ),
        ToolCallDetail::Search(search) => (
            ToolKind::Search,
            "Search".to_owned(),
            text(&search.query),
            bounded(&search.content).or_else(|| {
                search
                    .file_paths
                    .as_ref()
                    .and_then(|paths| timeline::bounded_detail(&paths.join("\n")))
            }),
            None,
        ),
        ToolCallDetail::Fetch(fetch) => (
            ToolKind::Fetch,
            "Fetch".to_owned(),
            text(&fetch.url),
            bounded(&fetch.result),
            None,
        ),
        ToolCallDetail::WorktreeSetup {
            branch_name, log, ..
        } => (
            ToolKind::WorktreeSetup,
            "Worktree setup".to_owned(),
            text(branch_name),
            timeline::bounded_detail(log),
            None,
        ),
        ToolCallDetail::SubAgent {
            sub_agent_type,
            description,
            log,
            ..
        } => (
            ToolKind::SubAgent,
            optional(sub_agent_type).unwrap_or_else(|| "Task".to_owned()),
            optional(description),
            bounded(log),
            None,
        ),
        // Upstream names a plain-text call by its tool and shows the detail's label after it.
        ToolCallDetail::PlainText {
            label, text: body, ..
        } => (
            ToolKind::PlainText,
            timeline::humanize_tool_name(name),
            optional(label),
            bounded(body),
            None,
        ),
        ToolCallDetail::Plan { text: plan } => (
            ToolKind::Plan,
            "Plan".to_owned(),
            None,
            timeline::bounded_detail(plan),
            None,
        ),
        ToolCallDetail::Unknown { .. } => {
            let display_name = if name.trim().eq_ignore_ascii_case("thinking") {
                "Thinking".to_owned()
            } else {
                timeline::humanize_tool_name(name)
            };
            (ToolKind::Unknown, display_name, None, None, None)
        }
    };
    // An `unknown` detail keeps its input and output apart, so later updates merge each on
    // its own (upstream `mergeUnknownValue`); the row shows them joined.
    let unknown = match detail {
        ToolCallDetail::Unknown { input, output } => {
            let value = |value: &Value, preview: &Option<String>| {
                (!value.is_null()).then(|| UnknownValue {
                    text: preview.clone().or_else(|| {
                        compact_permission_json_value(value)
                            .and_then(|value| timeline::bounded_detail(&value))
                    }),
                    object: value.as_object().is_some_and(|object| !object.is_empty()),
                })
            };
            Some(UnknownDetail {
                input: value(input, &source.json_previews[0]),
                output: value(output, &source.json_previews[1]),
            })
        }
        _ => None,
    };
    let detail_text = detail_text.or_else(|| unknown.as_ref().and_then(UnknownDetail::text));
    // Upstream `resolveToolCallIconName`: a plain-text detail may name its own icon.
    let icon = match detail {
        ToolCallDetail::PlainText { icon, .. } => optional(icon),
        _ => None,
    };
    // Upstream `buildUnknownDetailOverride`: an unknown `Task` call is a sub-agent showing its
    // activity, and a `Terminal` call is named so whatever its detail.
    let lower_name = name.trim().to_ascii_lowercase();
    let (kind, display_name, summary) = if kind == ToolKind::Unknown && lower_name == "task" {
        let activity = source
            .metadata
            .get("subAgentActivity")
            .and_then(Value::as_str)
            .and_then(text);
        (ToolKind::SubAgent, "Task".to_owned(), activity)
    } else if lower_name == "terminal" {
        (kind, "Terminal".to_owned(), summary)
    } else {
        (kind, display_name, summary)
    };
    ToolCallView {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        kind,
        status,
        display_name,
        summary,
        detail: detail_text,
        error: error.filter(|_| status == ToolStatus::Failed),
        file_path,
        unknown,
        icon,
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
mod permission_projection_tests {
    use super::*;
    use serde_json::json;

    fn project(value: Value) -> PendingPermission {
        let request = serde_json::from_value(value).expect("permission request");
        permission_request_parts("agent", "workspace", &request)
    }

    #[test]
    fn permission_plan_prefers_metadata_then_input() {
        let mut request = json!({
            "id":"plan", "provider":"claude", "name":"ExitPlanMode", "kind":"plan",
            "metadata":{"planText":"# Proposed"}, "input":{"plan":"# Fallback"}
        });
        assert_eq!(project(request.clone()).plan.as_deref(), Some("# Proposed"));
        for missing in [json!(""), Value::Null, json!(123)] {
            request["metadata"]["planText"] = missing;
            assert_eq!(project(request.clone()).plan.as_deref(), Some("# Fallback"));
        }
    }

    #[test]
    fn permission_preview_shows_proposed_writes_and_edits() {
        for (name, detail, input, kind, expected) in [
            (
                "Write",
                json!({"type":"write","filePath":"file","content":"proposed"}),
                json!({}),
                ToolKind::Write,
                "proposed",
            ),
            (
                "Write",
                json!({"type":"write","filePath":"file","content":""}),
                json!({}),
                ToolKind::Write,
                "（空のファイル）",
            ),
            (
                "Write",
                json!({"type":"write","filePath":"file"}),
                json!({"content":""}),
                ToolKind::Write,
                "（空のファイル）",
            ),
            (
                "Write",
                json!({"type":"write","filePath":"file"}),
                json!({"content":"raw"}),
                ToolKind::Write,
                "raw",
            ),
            (
                "Edit",
                json!({"type":"edit","filePath":"file","oldString":"one","newString":"two"}),
                json!({}),
                ToolKind::Edit,
                "-one\n+two",
            ),
            (
                "Edit",
                json!({"type":"edit","filePath":"file","oldString":"abc","newString":"abc\n"}),
                json!({}),
                ToolKind::Edit,
                "-abc\n+abc\n+",
            ),
            (
                "Edit",
                json!({"type":"edit","filePath":"file","oldString":"abc\n","newString":"abc"}),
                json!({}),
                ToolKind::Edit,
                "-abc\n-\n+abc",
            ),
            (
                "MultiEdit",
                json!({"type":"edit","filePath":"file"}),
                json!({"edits":[
                    {"old_string":"","new_string":"a\r\nb\r\n"},
                    {"old_string":"c\rd\r\n","new_string":""}
                ]}),
                ToolKind::Edit,
                "+a\n+b\n+\n-c\rd\n-",
            ),
            (
                "Edit",
                json!({"type":"edit","filePath":"file","unifiedDiff":"@@ diff","oldString":"one"}),
                json!({}),
                ToolKind::Edit,
                "@@ diff",
            ),
            (
                "MultiEdit",
                json!({"type":"edit","filePath":"file"}),
                json!({"edits":[{"old_string":"a","new_string":"b"},{"old_string":"c","new_string":"d"}]}),
                ToolKind::Edit,
                "-a\n+b\n-c\n+d",
            ),
        ] {
            let request = project(json!({
                "id":"tool", "provider":"claude", "name":name, "kind":"tool",
                "detail":detail, "input":input
            }));
            let preview = request.preview.expect("permission preview");
            assert_eq!(preview.kind, kind);
            assert_eq!(preview.detail.as_deref(), Some(expected));
        }
    }

    #[test]
    fn permission_preview_keeps_long_replacements_and_marks_the_byte_limit() {
        let old = "a".repeat(5000);
        let preview = project(json!({
            "id":"tool", "provider":"claude", "name":"Edit", "kind":"tool",
            "detail":{"type":"edit","filePath":"file","oldString":old,"newString":"replacement"}
        }))
        .preview
        .unwrap();
        assert_eq!(preview.detail.unwrap(), format!("-{old}\n+replacement"));

        let content = "文".repeat(MAX_PERMISSION_PREVIEW_BYTES);
        let preview = project(json!({
            "id":"tool", "provider":"claude", "name":"Write", "kind":"tool",
            "input":{"content":content}
        }))
        .preview
        .unwrap();
        let body = preview.detail.unwrap();
        assert!(body.len() <= MAX_PERMISSION_PREVIEW_BYTES);
        assert!(body.starts_with(&"文".repeat(5000)));
        assert!(body.ends_with("[プレビューは 256 KiB まで表示されます]"));
    }

    #[test]
    fn permission_response_debug_omits_answers() {
        let command = BridgeCommand::RespondPermission {
            agent_id: "agent".into(),
            permission_id: "request".into(),
            response: AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: Some(BTreeMap::from([(
                    "answers".into(),
                    json!({"question":"secret"}),
                )])),
                updated_permissions: None,
            },
        };
        assert!(!format!("{command:?}").contains("secret"));
    }
}

#[cfg(test)]
mod tool_display_tests {
    use super::*;

    fn view(name: &str, detail: Value, metadata: Option<Value>, cwd: Option<&str>) -> ToolCallView {
        let detail: ToolCallDetail = serde_json::from_value(detail).expect("a tool call detail");
        let metadata: Option<BTreeMap<String, Value>> =
            metadata.map(|metadata| serde_json::from_value(metadata).expect("metadata"));
        tool_call_view(
            ToolCallInput {
                call_id: "call-1",
                name,
                detail: &detail,
                metadata: metadata.as_ref(),
                mcp: None,
                cwd,
            },
            ToolCallStatus::Completed,
            &Value::Null,
        )
        .0
    }

    #[test]
    fn tool_metadata_is_kept_including_null_unless_a_value_is_too_long() {
        let detail = ToolCallDetail::Unknown {
            input: Value::Null,
            output: Value::Null,
        };
        let retained = |metadata| {
            tool_call_view(
                ToolCallInput {
                    call_id: "call-1",
                    name: "Task",
                    detail: &detail,
                    metadata: Some(&metadata),
                    mcp: None,
                    cwd: None,
                },
                ToolCallStatus::Running,
                &Value::Null,
            )
            .1
            .metadata
        };
        let mut metadata = BTreeMap::from([
            ("intent".into(), "Look around".into()),
            ("subAgentActivity".into(), Value::Null),
        ]);
        let expected = metadata.clone();
        metadata.insert("raw".into(), "a".repeat(timeline::TOOL_FIELD_BYTES).into());
        assert_eq!(retained(metadata), expected);
    }

    #[test]
    fn tool_shell_retains_only_a_bounded_output_with_the_same_preview() {
        let output = "あ".repeat(350_000);
        let expected = timeline::bounded_detail(&output);
        let detail = serde_json::from_value(
            serde_json::json!({"type":"shell","command":"cat","output":output}),
        )
        .expect("shell");
        let (view, source) = tool_call_view(
            ToolCallInput {
                call_id: "id",
                name: "Shell",
                detail: &detail,
                metadata: None,
                mcp: None,
                cwd: None,
            },
            ToolCallStatus::Completed,
            &Value::Null,
        );
        let ToolCallDetail::Shell {
            output: Some(output),
            ..
        } = source.detail
        else {
            panic!("missing output")
        };
        assert!(output.capacity() <= timeline::TOOL_FIELD_BYTES);
        assert_eq!(view.detail, expected);
    }

    #[test]
    fn file_rows_show_paths_from_the_agent_directory_and_keep_the_absolute_path() {
        let edit = view(
            "Edit",
            serde_json::json!({"type": "edit", "filePath": "/repo/app/src/query/filter.rs"}),
            None,
            Some("/repo/app/"),
        );
        assert_eq!(edit.summary.as_deref(), Some("src/query/filter.rs"));
        assert_eq!(
            edit.file_path.as_deref(),
            Some("/repo/app/src/query/filter.rs")
        );
        assert_eq!(strip_cwd_prefix("/repo/app", Some("/repo/app")), ".");
        assert_eq!(
            strip_cwd_prefix("/repo/application/a.rs", Some("/repo/app")),
            "/repo/application/a.rs"
        );
        assert_eq!(strip_cwd_prefix("src/a.rs", None), "src/a.rs");
    }

    #[test]
    fn plain_text_task_and_terminal_rows_read_like_upstream() {
        let plain = view(
            "web_fetch",
            serde_json::json!({"type": "plain_text", "label": "example.com", "text": "body"}),
            None,
            None,
        );
        assert_eq!(plain.display_name, "Web fetch");
        assert_eq!(plain.summary.as_deref(), Some("example.com"));

        let task = view(
            "Task",
            serde_json::json!({"type": "unknown", "input": null, "output": null}),
            Some(serde_json::json!({"subAgentActivity": "Reading files"})),
            None,
        );
        assert_eq!(task.kind, ToolKind::SubAgent);
        assert_eq!(task.display_name, "Task");
        assert_eq!(task.summary.as_deref(), Some("Reading files"));

        let terminal = view(
            "terminal",
            serde_json::json!({"type": "shell", "command": "ls"}),
            None,
            None,
        );
        assert_eq!(terminal.display_name, "Terminal");
        assert_eq!(terminal.summary.as_deref(), Some("ls"));
    }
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
            connection_lost_reason(Lang::En, protocol_error()),
            "daemon protocol error: daemon sent a malformed frame (invalid JSON)"
        );
        assert_eq!(
            ConnectFailure::client(protocol_error()).disconnected_reason(Lang::En),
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
        }) = send_prompt_response_event(Lang::En, "agent-1".to_owned(), response)
        else {
            panic!("a failed composer send should produce an agent failure event");
        };
        agent_failure_event(Lang::En, &agent_id, kind, &message)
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
                error_code: None,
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
            client_error_parts(Lang::En, protocol_error()),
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
            connection_lost_reason(Lang::En, closed()),
            "daemon unreachable: connection lost: daemon closed the connection"
        );
        assert_eq!(
            ConnectFailure::client(closed()).disconnected_reason(Lang::En),
            "daemon unreachable: daemon closed the connection"
        );
    }
}

#[cfg(test)]
mod directory_subscription_tests {
    use super::*;

    const WORKSPACE_REQUEST: &str = "fetch-workspaces-1";
    const AGENT_REQUEST: &str = "fetch-agents-1";
    const HOST_WORKSPACE_SUBSCRIPTION: &str = "host-assigned-workspaces";

    fn modern_directory() -> DirectoryState {
        let modern = SubscribeRequest {
            subscription_id: None,
        };
        DirectoryState::new(
            DirectorySubscription::requested(WORKSPACE_REQUEST.to_owned(), &modern),
            DirectorySubscription::requested(AGENT_REQUEST.to_owned(), &modern),
        )
    }

    #[test]
    fn timeline_errors_follow_language_changes_and_preserve_daemon_text() {
        let mut directory = modern_directory();
        let mut state = crate::state::State::default();
        let mut prefs = crate::preferences::PreferenceStore::in_memory();
        let mut settings = prefs.app_settings();
        settings.set_language("en");
        prefs.set_app_settings(&settings);
        crate::state::apply_preference_store(&mut state, prefs);
        directory.lang = state.bridge_lang.clone();
        let error = AgentTimelineItem::Error {
            message: "ホストが利用できません".into(),
        };
        let project = |directory: &mut DirectoryState| {
            let row = timeline_entry(
                directory,
                "agent",
                "claude",
                &error,
                RowPlace {
                    timestamp: "",
                    epoch: None,
                    seq: None,
                    turn_id: None,
                },
            );
            assert_eq!(row.body, "ホストが利用できません");
            row.title
        };
        assert_eq!(project(&mut directory), "Agent error");
        crate::state::update_settings(&mut state, |settings| settings.set_language("ja"));
        assert_eq!(project(&mut directory), "エージェントエラー");
    }

    #[test]
    fn timeline_cards_convert_wire_fields() {
        let mut directory = modern_directory();
        let mut convert = |item: Value| {
            timeline_entry(
                &mut directory,
                "agent",
                "claude",
                &serde_json::from_value(item).unwrap(),
                RowPlace {
                    timestamp: "",
                    epoch: Some("e"),
                    seq: Some(1),
                    turn_id: None,
                },
            )
        };
        let todo = convert(
            serde_json::json!({"type":"todo","items":[{"id":"x","text":"test","completed":false,"status":"in_progress","activeForm":"testing"}]}),
        );
        assert_eq!(todo.kind, TimelineKind::Todo);
        assert_eq!(todo.todos[0].id.as_deref(), Some("x"));
        assert_eq!(timeline::task_display(&todo.todos[0]).1, "testing");
        let row = convert(
            serde_json::json!({"type":"plugin","id":"x","pluginId":"review","kind":"note","version":2,"data":{"a":[1]}}),
        );
        assert_eq!(row.kind, TimelineKind::Plugin);
        assert!(row.tool.is_none());
        assert_eq!(row.title, "review · note/2");
        assert_eq!(row.body, "プラグインのタイムライン項目を表示できません。");
        let plugin = row.plugin.unwrap();
        assert_eq!(plugin.version.as_f64(), Some(2.0));
        assert_eq!(plugin.data, serde_json::json!({"a":[1]}));
        let notified =
            convert(serde_json::json!({"type":"notification","level":"error","message":"broke"}));
        assert!(notified.notified);
        let failed = |error: Value| {
            serde_json::json!({"type":"tool_call","callId":"c","name":"Bash","status":"failed",
                "error":error,"detail":{"type":"shell","command":"ls"}})
        };
        let error = serde_json::json!({"code":2});
        let row = convert(failed(error.clone()));
        assert_eq!(row.tool_source.unwrap().error, Some(error));
        let row = convert(failed("no".into()));
        assert_eq!(row.tool_source.unwrap().error, None);
    }

    #[test]
    fn peer_messages_project_as_prompts_in_live_and_historical_rows() {
        let mut directory = modern_directory();
        let item = |event| AgentTimelineItem::ToolCall {
            agent_message: Some(Box::new(paseo_protocol::AgentMessage {
                event,
                sender: serde_json::from_value(
                    serde_json::json!({"id":"peer","serverId":"remote","title":"Reviewer"}),
                )
                .unwrap(),
                text: "Ready".into(),
            })),
            call_id: "call".into(),
            name: "agent_message".into(),
            mcp: None,
            detail: serde_json::from_value(
                serde_json::json!({"type":"unknown","input":null,"output":null}),
            )
            .unwrap(),
            metadata: None,
            status: ToolCallStatus::Completed,
            error: Value::Null,
        };
        let place = || RowPlace {
            timestamp: "2026-12-12T12:00:00Z",
            epoch: Some("epoch"),
            seq: Some(1),
            turn_id: Some("t"),
        };
        let prompt = item(paseo_protocol::AgentMessageEvent::Message);
        let live = timeline_entry(&mut directory, "agent", "claude", &prompt, place());
        let delivery = live.delivery.clone().expect("plugins read the call");
        assert_eq!(delivery["type"], "tool_call");
        assert_eq!(delivery["agentMessage"]["sender"]["title"], "Reviewer");
        let fetched = historical_timeline_entry(
            &mut directory,
            "agent",
            HistoricalTimelineRow {
                provider: "claude".into(),
                item: prompt,
                timestamp: place().timestamp.into(),
                epoch: "epoch".into(),
                seq: 1,
                seq_end: 1,
                covered: vec![(1, 1)],
                turn_metrics: vec![],
                turn_id: Some("t".into()),
            },
        );
        assert_eq!(live.sender, fetched.sender);
        for entry in [live, fetched] {
            assert_eq!(entry.kind, TimelineKind::User);
            assert_eq!(entry.body, "Ready");
            assert_eq!(entry.turn_id.as_deref(), Some("t"));
            assert_eq!(entry.timestamp.as_deref(), Some(place().timestamp));
            assert!(entry.contains_seq("epoch", 1));
            assert_eq!(entry.sender.unwrap().server_id.as_deref(), Some("remote"));
            assert!(entry.tool.is_none());
        }
        let finished = item(paseo_protocol::AgentMessageEvent::Finished);
        let notice = timeline_entry(&mut directory, "agent", "claude", &finished, place());
        assert_eq!(notice.kind, TimelineKind::Tool);
        assert!(notice.sender.is_none());
        assert_eq!(
            notice.delivery.unwrap()["agentMessage"]["event"],
            "finished"
        );
    }

    fn session(message: Value) -> SessionOutboundMessage {
        let frame = serde_json::json!({ "type": "session", "message": message }).to_string();
        match paseo_protocol::decode_ws_outbound(&frame).expect("fixture frame decodes") {
            paseo_protocol::WSOutboundMessage::Session { message } => message,
            other => panic!("expected a session frame, got {other:?}"),
        }
    }

    fn workspace(id: &str) -> Value {
        serde_json::json!({
            "id": id,
            "projectId": "prj_0123456789abcdef",
            "projectDisplayName": "repo",
            "projectRootPath": "/repo",
            "projectKind": "git",
            "workspaceKind": "directory",
            "name": id,
            "status": "done",
            "activityAt": "2026-01-01T00:00:00.000Z",
        })
    }

    fn workspaces_response(request_id: &str, subscription_id: Option<&str>) -> Value {
        let mut payload = serde_json::json!({
            "requestId": request_id,
            "entries": [workspace("wks_initial")],
            "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false },
        });
        if let Some(id) = subscription_id {
            payload["subscriptionId"] = Value::String(id.to_owned());
        }
        serde_json::json!({ "type": "fetch_workspaces_response", "payload": payload })
    }

    fn workspace_upsert(id: &str, subscription_id: Option<&str>) -> Value {
        let mut payload = serde_json::json!({ "kind": "upsert", "workspace": workspace(id) });
        if let Some(subscription_id) = subscription_id {
            payload["subscriptionId"] = Value::String(subscription_id.to_owned());
        }
        serde_json::json!({ "type": "workspace_update", "payload": payload })
    }

    fn process(directory: &mut DirectoryState, message: Value) {
        let (events, _receiver) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        assert!(process_session_message(
            directory,
            &LiveSubscriptions::default(),
            session(message),
            &events,
            &waker
        ));
    }

    fn workspace_ids(directory: &DirectoryState) -> Vec<&str> {
        directory.workspaces.keys().map(String::as_str).collect()
    }

    /// The request for the next page, as the host receives it.
    fn next_page(directory: &mut DirectoryState) -> (String, Value) {
        let requests = directory.next_pages(Some(true));
        assert_eq!(requests.len(), 1);
        let request = serde_json::to_value(&requests[0]).unwrap();
        assert_eq!(request["page"]["limit"], 200);
        assert!(request.get("subscribe").is_none());
        assert!(directory.next_pages(Some(true)).is_empty());
        let id = request["requestId"].as_str().unwrap().to_owned();
        (id, request)
    }

    #[test]
    fn a_directory_is_shown_once_its_last_page_arrived() {
        let mut directory = modern_directory();
        directory.server_id = "primary".into();
        let more = |mut response: Value| {
            response["payload"]["pageInfo"] =
                serde_json::json!({ "nextCursor": "next", "prevCursor": null, "hasMore": true });
            response
        };
        process(
            &mut directory,
            more(workspaces_response(
                WORKSPACE_REQUEST,
                Some(HOST_WORKSPACE_SUBSCRIPTION),
            )),
        );
        assert!(!directory.workspaces_loaded);
        let (id, request) = next_page(&mut directory);
        assert_eq!(request["type"], "fetch_workspaces_request");
        assert_eq!(request["page"]["cursor"], "next");
        // A rejected page starts the directory over.
        assert_eq!(
            directory.pending_subscription(&id),
            Some(DirectoryKind::Workspaces)
        );
        process(
            &mut directory,
            workspace_upsert("wks_routed", Some(HOST_WORKSPACE_SUBSCRIPTION)),
        );
        let mut last = workspaces_response(&id, None);
        last["payload"]["entries"] = serde_json::json!([workspace("wks_second")]);
        process(&mut directory, last);
        assert!(directory.workspaces_loaded);
        assert_eq!(
            workspace_ids(&directory),
            ["wks_initial", "wks_routed", "wks_second"]
        );
        assert_eq!(
            directory.workspace_subscription.subscription_id.as_deref(),
            Some(HOST_WORKSPACE_SUBSCRIPTION)
        );

        let agents = |id: &str| {
            serde_json::json!({
                "type": "fetch_agents_response",
                "payload": {
                    "requestId": id,
                    "entries": [],
                    "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false },
                }
            })
        };
        // Schedules take an agent missing from the list for one that is gone.
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        let live = LiveSubscriptions::default();
        let first = session(more(agents(AGENT_REQUEST)));
        assert!(process_session_message(
            &mut directory,
            &live,
            first,
            &events,
            &waker
        ));
        assert!(received.try_recv().is_err());
        let (id, request) = next_page(&mut directory);
        assert_eq!(request["type"], "fetch_agents_request");
        let last = session(agents(&id));
        assert!(process_session_message(
            &mut directory,
            &live,
            last,
            &events,
            &waker
        ));
        assert!(directory.ready());
        let events: Vec<_> = received.try_iter().collect();
        assert!(events.iter().any(|event| matches!(
            event,
            BridgeEvent::Schedule(server, ScheduleRequest::AgentDirectory, Ok(_))
                if server == "primary"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            BridgeEvent::Directory { workspaces } if workspaces.len() == 3
        )));
    }

    #[test]
    fn updates_are_routed_by_the_host_assigned_subscription_id() {
        let mut directory = modern_directory();

        process(
            &mut directory,
            workspace_upsert("wks_early", Some(HOST_WORKSPACE_SUBSCRIPTION)),
        );
        assert!(
            directory.workspaces.is_empty(),
            "updates for a subscription the host has not acknowledged are not routed"
        );

        process(
            &mut directory,
            workspaces_response("another-request", Some("other-subscription")),
        );
        assert!(
            !directory.workspaces_loaded,
            "responses to other requests do not complete the directory subscription"
        );

        process(
            &mut directory,
            workspaces_response(WORKSPACE_REQUEST, Some(HOST_WORKSPACE_SUBSCRIPTION)),
        );
        assert!(directory.workspaces_loaded);
        assert_eq!(
            directory.workspace_subscription.subscription_id.as_deref(),
            Some(HOST_WORKSPACE_SUBSCRIPTION)
        );
        assert_eq!(workspace_ids(&directory), ["wks_initial"]);

        process(
            &mut directory,
            workspace_upsert("wks_routed", Some(HOST_WORKSPACE_SUBSCRIPTION)),
        );
        process(
            &mut directory,
            workspace_upsert("wks_foreign", Some("other-subscription")),
        );
        process(&mut directory, workspace_upsert("wks_untagged", None));
        assert_eq!(
            workspace_ids(&directory),
            ["wks_initial", "wks_routed", "wks_untagged"]
        );
    }

    #[test]
    fn legacy_daemons_route_updates_by_the_requested_listener_id() {
        let legacy = SubscribeRequest {
            subscription_id: Some("legacy:workspaces".to_owned()),
        };
        let mut subscription =
            DirectorySubscription::requested(WORKSPACE_REQUEST.to_owned(), &legacy);
        assert!(subscription.accept_response(WORKSPACE_REQUEST, None));
        assert!(subscription.routes(Some(&"legacy:workspaces".to_owned())));
        assert!(!subscription.routes(Some(&"other".to_owned())));
    }

    #[test]
    fn rejected_subscriptions_keep_the_connection_and_name_the_request() {
        let directory = modern_directory();
        let rejected = paseo_client::ClientError::Rpc {
            request_id: WORKSPACE_REQUEST.to_owned(),
            request_type: Some("fetch_workspaces_request".to_owned()),
            code: Some("handler_error".to_owned()),
            message: "Request failed: Subscription IDs are assigned by the host".to_owned(),
        };
        assert_eq!(
            event_stream_error(&directory, &mut LiveSubscriptions::default(), rejected),
            EventStreamError::Rejected {
                event: Box::new(BridgeEvent::Error {
                    title: "ワークスペース一覧を取得できません".to_owned(),
                    message:
                        "デーモンがfetch_workspaces_requestを拒否しました: handler_error: Request \
                              failed: Subscription IDs are assigned by the host"
                            .to_owned(),
                }),
                subscription: Some(DirectoryKind::Workspaces),
            }
        );

        let agents_rejected = paseo_client::ClientError::Rpc {
            request_id: AGENT_REQUEST.to_owned(),
            request_type: None,
            code: None,
            message: "fetch failed".to_owned(),
        };
        assert_eq!(
            event_stream_error(
                &directory,
                &mut LiveSubscriptions::default(),
                agents_rejected
            ),
            EventStreamError::Rejected {
                event: Box::new(BridgeEvent::Error {
                    title: "エージェント一覧を取得できません".to_owned(),
                    message: "デーモンがリクエストを拒否しました: fetch failed".to_owned(),
                }),
                subscription: Some(DirectoryKind::Agents),
            }
        );

        let closed = paseo_client::ClientError::Closed {
            message: "daemon closed the connection".to_owned(),
        };
        assert_eq!(
            event_stream_error(&directory, &mut LiveSubscriptions::default(), closed),
            EventStreamError::Lost(
                "デーモンに接続できません。接続が切れました: daemon closed the connection"
                    .to_owned()
            )
        );
    }

    #[test]
    fn rejected_bootstrap_subscriptions_back_off_exponentially_up_to_the_cap() {
        let mut directory = modern_directory();
        let start = time::Instant::now();
        assert_eq!(directory.next_retry_due(), None);

        let delays: Vec<Duration> = (0..8)
            .map(|_| directory.schedule_retry(DirectoryKind::Workspaces, start))
            .collect();
        assert_eq!(
            delays,
            [100, 200, 400, 800, 1_600, 3_200, 5_000, 5_000].map(Duration::from_millis)
        );
        assert_eq!(
            directory.next_retry_due(),
            Some(start + DIRECTORY_RETRY_MAX)
        );

        // Each subscription keeps its own backoff; the earliest retry is due first.
        assert_eq!(
            directory.schedule_retry(DirectoryKind::Agents, start),
            DIRECTORY_RETRY_INITIAL
        );
        assert_eq!(
            directory.next_retry_due(),
            Some(start + DIRECTORY_RETRY_INITIAL)
        );
        assert!(directory.take_due_retries(start).is_empty());
        assert_eq!(
            directory.take_due_retries(start + DIRECTORY_RETRY_INITIAL),
            [DirectoryKind::Agents]
        );
        assert_eq!(
            directory.take_due_retries(start + DIRECTORY_RETRY_MAX),
            [DirectoryKind::Workspaces]
        );
        assert_eq!(directory.next_retry_due(), None);
    }

    #[test]
    fn a_retried_subscription_accepts_only_its_fresh_request() {
        let mut directory = modern_directory();
        assert_eq!(
            directory.pending_subscription(WORKSPACE_REQUEST),
            Some(DirectoryKind::Workspaces)
        );
        let modern = SubscribeRequest {
            subscription_id: None,
        };
        directory.replace_subscription(
            DirectoryKind::Workspaces,
            DirectorySubscription::requested("req-workspaces-retry".to_owned(), &modern),
        );
        // A late answer to the rejected request neither loads nor schedules anything.
        assert_eq!(directory.pending_subscription(WORKSPACE_REQUEST), None);
        process(
            &mut directory,
            workspaces_response(WORKSPACE_REQUEST, Some(HOST_WORKSPACE_SUBSCRIPTION)),
        );
        assert!(!directory.workspaces_loaded);

        process(
            &mut directory,
            workspaces_response("req-workspaces-retry", Some(HOST_WORKSPACE_SUBSCRIPTION)),
        );
        assert!(directory.workspaces_loaded);
        assert_eq!(workspace_ids(&directory), ["wks_initial"]);
        // Once the snapshot arrived, the subscription is no longer retried.
        assert_eq!(directory.pending_subscription("req-workspaces-retry"), None);
        assert_eq!(
            directory.pending_subscription(AGENT_REQUEST),
            Some(DirectoryKind::Agents)
        );
    }
}

#[cfg(test)]
mod live_subscription_tests {
    use super::*;

    fn owned() -> LiveSubscriptions {
        LiveSubscriptions {
            owned: true,
            timeline_enabled: true,
            events_enabled: true,
            ..LiveSubscriptions::default()
        }
    }

    fn timeline_request(live: &mut LiveSubscriptions, agent: Option<&str>) -> (String, Value) {
        let message = live
            .begin_timeline_request(agent)
            .map(|(request, agents)| paseo_client::timeline_subscription_request(&request, agents))
            .expect("a timeline request is sent");
        let request_id = paseo_protocol::request_id(&message)
            .expect("timeline requests carry a request id")
            .to_owned();
        let json = serde_json::to_value(&message).expect("request serializes");
        (request_id, json)
    }

    fn decode(message: Value) -> SessionOutboundMessage {
        let frame = serde_json::json!({ "type": "session", "message": message }).to_string();
        match paseo_protocol::decode_ws_outbound(&frame).expect("fixture frame decodes") {
            paseo_protocol::WSOutboundMessage::Session { message } => message,
            other => panic!("expected a session frame, got {other:?}"),
        }
    }

    fn timeline_response(
        request_id: &str,
        subscription_id: Option<&str>,
    ) -> SessionOutboundMessage {
        let mut payload = serde_json::json!({ "agentIds": [], "requestId": request_id });
        if let Some(id) = subscription_id {
            payload["subscriptionId"] = Value::String(id.to_owned());
        }
        decode(serde_json::json!({
            "type": "agent.timeline.set_subscription.response",
            "payload": payload,
        }))
    }

    fn id(value: &str) -> String {
        value.to_owned()
    }

    #[test]
    fn older_reads_require_the_same_agent_epoch_and_generation() {
        let mut shown = ShownTimelines::default();
        shown.accept_history_epoch("a", "old");
        let request = OlderRequest {
            agent_id: "a".into(),
            request_id: 42,
            generation: 0,
            cursor: AgentTimelineCursor {
                epoch: "old".into(),
                seq: 50,
            },
        };
        assert!(request.still_current(&shown));
        shown.accept_history_epoch("a", "new");
        assert!(!request.still_current(&shown));
        shown.replace("a");
        shown.accept_history_epoch("a", "old");
        assert!(!request.still_current(&shown));
    }

    #[test]
    fn the_selected_agent_is_subscribed_and_replaced_make_before_break() {
        let mut live = owned();
        assert!(
            live.begin_timeline_request(None).is_none(),
            "nothing to shrink yet"
        );
        assert!(!live.timeline_ready_for("agent-a"));

        let (first, json) = timeline_request(&mut live, Some("agent-a"));
        assert_eq!(json["type"], "agent.timeline.set_subscription.request");
        assert_eq!(json["agentIds"], serde_json::json!(["agent-a"]));
        assert!(json.get("cursors").is_none());
        assert!(
            live.begin_timeline_request(Some("agent-a")).is_none(),
            "an already requested agent is not requested again"
        );
        assert!(!live.timeline_ready_for("agent-a"), "not accepted yet");
        assert!(
            !live.routes_timeline(Some(&id("sub-a"))),
            "frames are routed only after the host accepted the subscription"
        );

        let actions = live
            .observe(&timeline_response(&first, Some("sub-a")))
            .expect("accepted");
        assert_eq!(actions, LiveActions::default());
        assert!(live.timeline_ready_for("agent-a"));
        assert!(live.routes_timeline(Some(&id("sub-a"))));
        assert!(!live.routes_timeline(Some(&id("sub-foreign"))));
        assert!(
            live.routes_timeline(None),
            "untagged frames are implicit delivery"
        );

        let (second, json) = timeline_request(&mut live, Some("agent-b"));
        assert_eq!(json["agentIds"], serde_json::json!(["agent-b"]));
        assert!(
            live.routes_timeline(Some(&id("sub-a"))),
            "the previous subscription keeps delivering until the new one is accepted"
        );
        let actions = live
            .observe(&timeline_response(&second, Some("sub-b")))
            .expect("accepted");
        assert_eq!(
            actions.release,
            ["sub-a"],
            "the previous subscription is released"
        );
        assert!(live.timeline_ready_for("agent-b"));
        assert!(!live.timeline_ready_for("agent-a"));
        assert!(!live.routes_timeline(Some(&id("sub-a"))));

        let (cleared, json) = timeline_request(&mut live, None);
        assert_eq!(
            json["agentIds"],
            serde_json::json!([]),
            "deselecting shrinks to []"
        );
        let actions = live
            .observe(&timeline_response(&cleared, Some("sub-empty")))
            .expect("accepted");
        assert_eq!(actions.release, ["sub-b"]);
        assert!(live.begin_timeline_request(None).is_none());
    }

    #[test]
    fn a_superseded_subscription_is_released_when_its_answer_arrives() {
        let mut live = owned();
        let (first, _) = timeline_request(&mut live, Some("agent-a"));
        let (second, _) = timeline_request(&mut live, Some("agent-b"));
        let actions = live
            .observe(&timeline_response(&first, Some("sub-a")))
            .expect("a stale answer is not an error");
        assert_eq!(actions.release, ["sub-a"]);
        assert!(!live.timeline_ready_for("agent-a"));
        let actions = live
            .observe(&timeline_response(&second, Some("sub-b")))
            .expect("accepted");
        assert!(actions.release.is_empty());
        assert!(live.timeline_ready_for("agent-b"));
    }

    #[test]
    fn unmatched_replies_leave_both_subscription_deadlines_running() {
        let mut live = owned();
        let (request, _) = timeline_request(&mut live, Some("agent-a"));
        let deadline = live.timeline_pending.as_ref().unwrap().deadline;
        live.observe(&timeline_response("wrong", Some("other")))
            .unwrap();
        assert!(!live.expired(deadline - Duration::from_millis(1)));
        assert!(live.expired(deadline));
        live.observe(&timeline_response(&request, Some("sub-a")))
            .unwrap();
        assert!(!live.expired(deadline));

        live.events_pending = Some(PendingSubscription::new(id("events-1"), Vec::new()));
        let deadline = live.events_pending.as_ref().unwrap().deadline;
        live.observe(&decode(serde_json::json!({
            "type": "session.events.set_subscription.response",
            "payload": { "requestId": "wrong", "subscriptionId": "other" },
        })))
        .unwrap();
        assert!(!live.expired(deadline - Duration::from_millis(1)));
        assert!(live.expired(deadline));
        assert_eq!(live.reject("events-1"), Some(LiveRejection::Fallback));
        assert!(!live.expired(deadline));
    }

    #[test]
    fn an_interrupted_initial_tail_stays_pinned_across_an_older_reply() {
        let mut shown = ShownTimelines::default();
        shown.pin_catch_up("a", None);
        shown.accept_history_epoch("a", "epoch");
        shown.note_history_seq("a", "epoch", 3);
        shown.note_live_seq("a", "epoch", 6);
        shown.begin_catch_up();
        assert!(shown.resume_cursor("a").is_none());
        shown.finish_catch_up("a");
        assert_eq!(shown.resume_cursor("a").unwrap().seq, 3);
    }

    #[test]
    fn an_owned_subscribe_response_without_an_id_is_a_protocol_failure() {
        let mut live = owned();
        let (request, _) = timeline_request(&mut live, Some("agent-a"));
        assert_eq!(
            live.observe(&timeline_response(&request, None)),
            Err(paseo_client::OMITTED_SUBSCRIPTION_ID.to_owned())
        );

        live.events_pending = Some(PendingSubscription::new(id("events-1"), Vec::new()));
        let response = decode(serde_json::json!({
            "type": "session.events.set_subscription.response",
            "payload": { "requestId": "events-1" },
        }));
        assert_eq!(
            live.observe(&response),
            Err(paseo_client::OMITTED_SUBSCRIPTION_ID.to_owned())
        );
    }

    #[test]
    fn legacy_hosts_accept_subscriptions_without_ids() {
        let mut live = LiveSubscriptions {
            owned: false,
            timeline_enabled: true,
            ..LiveSubscriptions::default()
        };
        let (request, _) = timeline_request(&mut live, Some("agent-a"));
        live.observe(&timeline_response(&request, None))
            .expect("legacy hosts strip the id");
        assert!(live.timeline_ready_for("agent-a"));
        assert!(live.routes_timeline(None));

        let disabled = LiveSubscriptions::default();
        assert!(
            disabled.timeline_ready_for("agent-a"),
            "a host without timeline subscriptions streams implicitly"
        );
    }

    #[test]
    fn rejected_subscriptions_fall_back_to_implicit_delivery() {
        let mut live = owned();
        let (request, _) = timeline_request(&mut live, Some("agent-a"));
        assert!(live.owns_request(&request));
        assert_eq!(live.reject(&request), Some(LiveRejection::Fallback));
        assert!(live.timeline_ready_for("agent-a"));
        assert!(live.begin_timeline_request(Some("agent-b")).is_none());

        live.events_pending = Some(PendingSubscription::new(id("events-1"), Vec::new()));
        assert_eq!(live.reject("events-1"), Some(LiveRejection::Fallback));
        assert!(!live.events_enabled);
        assert_eq!(live.reject("unrelated"), None);
    }

    #[test]
    fn a_failed_release_disconnects_and_an_echo_completes_it() {
        let mut live = owned();
        let release = live.release_request("sub-a");
        let request_id = paseo_protocol::request_id(&release)
            .expect("release carries a request id")
            .to_owned();
        assert_eq!(
            serde_json::to_value(&release).expect("serializes")["subscriptionId"],
            "sub-a"
        );
        assert!(live.owns_request(&request_id));
        let directory = DirectoryState::new(
            DirectorySubscription::requested(
                id("w"),
                &SubscribeRequest {
                    subscription_id: None,
                },
            ),
            DirectorySubscription::requested(
                id("a"),
                &SubscribeRequest {
                    subscription_id: None,
                },
            ),
        );
        let rejected = paseo_client::ClientError::Rpc {
            request_id: request_id.clone(),
            request_type: Some(id("subscription.release.request")),
            code: Some(id("handler_error")),
            message: id("boom"),
        };
        assert!(matches!(
            event_stream_error(&directory, &mut live, rejected),
            EventStreamError::Lost(reason) if reason.contains("購読の解除に失敗しました")
        ));

        let second = live.release_request("sub-b");
        let second_id = paseo_protocol::request_id(&second)
            .expect("release carries a request id")
            .to_owned();
        let echo = decode(serde_json::json!({
            "type": "subscription.release.response",
            "payload": { "requestId": second_id, "subscriptionId": "sub-b" },
        }));
        live.observe(&echo).expect("echo accepted");
        assert!(!live.owns_request(&second_id));
    }

    #[test]
    fn rejected_subscription_requests_are_not_reported_to_the_user() {
        let mut live = owned();
        let (request, _) = timeline_request(&mut live, Some("agent-a"));
        let directory = DirectoryState::new(
            DirectorySubscription::requested(
                id("w"),
                &SubscribeRequest {
                    subscription_id: None,
                },
            ),
            DirectorySubscription::requested(
                id("a"),
                &SubscribeRequest {
                    subscription_id: None,
                },
            ),
        );
        let rejected = paseo_client::ClientError::Rpc {
            request_id: request,
            request_type: Some(id("agent.timeline.set_subscription.request")),
            code: Some(id("unknown_schema")),
            message: id("Unknown request"),
        };
        assert_eq!(
            event_stream_error(&directory, &mut live, rejected),
            EventStreamError::SubscriptionFallback
        );
    }

    #[test]
    fn early_owned_row_prevents_current_from_skipping_catch_up() {
        for agent in ["agent-a", "agent-b", "unrelated"] {
            let mut live = owned();
            let agents = ["agent-a", "agent-b"];
            let (request, _) = live.begin_timeline_request(agents).unwrap();
            for checked in agents {
                live.checking.insert(
                    id(checked),
                    (
                        0,
                        AgentTimelineCursor {
                            epoch: id("e"),
                            seq: 1,
                        },
                    ),
                );
            }
            let row = decode(serde_json::json!({
                "type": "agent_stream",
                "payload": {
                    "agentId": agent, "subscriptionId": "sub-a",
                    "timestamp": "2026-01-01T00:00:01.000Z", "epoch": "e", "seq": 2,
                    "event": { "type": "timeline", "provider": "claude",
                        "item": { "type": "assistant_message", "text": "early" } }
                }
            }));
            assert!(!live.routes_timeline(Some(&id("sub-a"))));
            live.observe(&row).unwrap();
            live.observe(&decode(serde_json::json!({
                "type": "agent.timeline.set_subscription.response",
                "payload": { "requestId": request, "subscriptionId": "sub-a",
                    "agentIds": agents, "timelines": { "agent-a": "current", "agent-b": "current" } }
            })))
            .unwrap();
            assert!(live.routes_timeline(Some(&id("sub-a"))));
            for checked in agents {
                assert!(live.timeline_ready_for(checked));
                assert_eq!(live.confirmed.contains_key(checked), agent != checked);
            }
        }
    }

    #[test]
    fn rewind_frames_follow_the_owned_subscription_and_epoch() {
        let mut live = owned();
        let (request, _) = timeline_request(&mut live, Some("agent-a"));
        live.observe(&timeline_response(&request, Some("sub-a")))
            .unwrap();
        let rewind = |subscription_id: &str| {
            decode(serde_json::json!({
                "type": "agent.timeline.rewind",
                "payload": { "subscriptionId": subscription_id, "agentId": "agent-a",
                    "epoch": "e1", "seq": 5, "retireFromSeq": 2 },
            }))
        };
        assert!(live.observe(&rewind("sub-other")).unwrap().rewind.is_none());
        let cut = live.observe(&rewind("sub-a")).unwrap().rewind.unwrap();
        let mut shown = ShownTimelines::default();
        shown.accept_history_epoch(&cut.agent_id, &cut.epoch);
        shown.note_history_seq(&cut.agent_id, &cut.epoch, 4);
        assert!(matches!(
            shown.accept_rewind(&cut.agent_id, "old", cut.seq),
            RewindAction::Ignore
        ));
        assert!(matches!(
            shown.accept_rewind(&cut.agent_id, &cut.epoch, cut.seq),
            RewindAction::Apply
        ));
        assert_eq!(shown.resume_cursor(&cut.agent_id).unwrap().seq, 5);
    }

    #[test]
    fn replaced_timelines_of_the_subscription_are_refetched() {
        let mut live = owned();
        let (request, _) = timeline_request(&mut live, Some("agent-a"));
        live.observe(&timeline_response(&request, Some("sub-a")))
            .expect("accepted");
        let replacement = |subscription_id: &str| {
            decode(serde_json::json!({
                "type": "agent.timeline.replacement",
                "payload": { "subscriptionId": subscription_id, "agentId": "agent-a", "epoch": "e2" },
            }))
        };
        assert_eq!(
            live.observe(&replacement("sub-a")).expect("routed").refetch,
            Some(id("agent-a"))
        );
        assert_eq!(
            live.observe(&replacement("sub-other"))
                .expect("dropped")
                .refetch,
            None
        );
    }

    #[test]
    fn session_events_are_routed_by_the_events_subscription_id() {
        let mut live = owned();
        live.events_pending = Some(PendingSubscription::new(id("events-1"), Vec::new()));
        let response = decode(serde_json::json!({
            "type": "session.events.set_subscription.response",
            "payload": { "requestId": "events-1", "subscriptionId": "sub-events" },
        }));
        live.observe(&response).expect("accepted");
        assert!(live.routes_event(Some(&id("sub-events"))));
        assert!(!live.routes_event(Some(&id("sub-other"))));
        assert!(live.routes_event(None));
    }

    #[test]
    fn retry_is_allowed_for_a_visible_but_unfocused_agent() {
        let mut live = owned();
        let (request, _) = live
            .begin_timeline_request(["agent-a", "agent-b"])
            .expect("timeline request");
        live.observe(&timeline_response(&request, Some("sub")))
            .expect("accepted");
        let subscribe = SubscribeRequest {
            subscription_id: None,
        };
        let mut directory = DirectoryState::new(
            DirectorySubscription::requested(id("workspaces"), &subscribe),
            DirectorySubscription::requested(id("agents"), &subscribe),
        );
        let mut viewed = ViewedAgents {
            focused: Some(id("agent-b")),
            visible: BTreeSet::from([id("agent-b")]),
        };
        assert!(!can_retry_timeline(&viewed, &directory, &live, "agent-a"));
        viewed.visible.insert(id("agent-a"));
        assert!(!can_retry_timeline(&viewed, &directory, &live, "agent-a"));
        directory.workspaces_loaded = true;
        directory.agents_loaded = true;
        assert!(
            can_retry_timeline(&viewed, &directory, &live, "agent-a"),
            "a visible but unfocused agent's retry is accepted"
        );
        assert!(can_retry_timeline(&viewed, &directory, &live, "agent-b"));
        assert!(!can_retry_timeline(
            &viewed,
            &directory,
            &live,
            "agent-hidden"
        ));
    }
}

#[cfg(test)]
mod sidebar_projection_tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::sidebar_model::{CheckSummary, DiffStat, PrState, StatusBucket};
    use crate::state::WorkspaceKind;

    #[test]
    fn provider_hydration_updates_icons_without_reinstalling_catalog() {
        let reply = bridge_composer::provider_hydration(
            Some("cached"),
            Some("cached"),
            "host",
            &mut HashMap::from([("provider".into(), "svg".into())]),
        )
        .unwrap();
        let events = provider_events(reply, 7);
        assert!(matches!(events.as_slice(),
            [ControlEvent::Emit(icons), ControlEvent::Emit(unchanged)]
            if matches!(icons.as_ref(), BridgeEvent::ProviderIconsHydrated { server_id, icons, .. }
                if server_id == "host" && icons["provider"] == "svg")
            && matches!(unchanged.as_ref(), BridgeEvent::ProvidersNotModified { generation: 7, hash } if hash == "cached")
        ));
    }

    #[test]
    fn diagnostics_correlates_the_ping_and_report_independently() {
        let (mut probe, messages) =
            DiagnosticsProbe::start("srv".into(), "new".into(), true, LangHandle::new(Lang::Ja));
        let [
            SessionInboundMessage::Ping {
                request_id: ping, ..
            },
            SessionInboundMessage::Diagnostics { request_id },
        ] = messages.as_slice()
        else {
            panic!("expected a ping and report request");
        };
        assert_eq!(request_id, "new");
        assert_ne!(ping, request_id);

        let report = |id: &str| {
            Ok(session(json!({
                "type": "diagnostics.response",
                "payload": { "requestId": id, "diagnostic": "ok" }
            })))
        };
        let pong = |id: &str| {
            Ok(session(json!({
                "type": "pong",
                "payload": { "requestId": id, "serverReceivedAt": 1, "serverSentAt": 2 }
            })))
        };
        assert!(probe.response(&report("old")).is_none());
        assert!(probe.response(&pong(request_id)).is_none());
        assert_eq!(
            probe.response(&report(request_id)),
            Some(BridgeEvent::DiagnosticsReport {
                server_id: "srv".into(),
                request_id: "new".into(),
                result: Ok("ok".into()),
            })
        );
        assert!(probe.response(&report(request_id)).is_none());
        assert!(matches!(
            probe.response(&pong(ping)),
            Some(BridgeEvent::DiagnosticsLatency {
                request_id, result: Ok(_), ..
            }) if request_id == "new"
        ));
        assert!(probe.expire(DIAGNOSTICS_TIMEOUT).is_none());
    }

    #[test]
    fn diagnostics_has_separate_deadlines_and_only_pings_unsupported_hosts() {
        for supported in [false, true] {
            let (mut probe, messages) = DiagnosticsProbe::start(
                "srv".into(),
                "run".into(),
                supported,
                LangHandle::new(Lang::Ja),
            );
            if !supported {
                assert!(matches!(
                    messages.as_slice(),
                    [SessionInboundMessage::Ping { .. }]
                ));
            }
            assert!(probe.expire(Duration::from_secs(4)).is_none());
            assert!(matches!(
                probe.expire(Duration::from_secs(5)),
                Some(BridgeEvent::DiagnosticsLatency { result: Err(error), .. })
                    if error == "タイムアウトしました"
            ));
            assert!(probe.expire(Duration::from_secs(59)).is_none());
            assert_eq!(
                probe.expire(Duration::from_secs(60)),
                supported.then(|| BridgeEvent::DiagnosticsReport {
                    server_id: "srv".into(),
                    request_id: "run".into(),
                    result: Err("タイムアウトしました".into()),
                })
            );
        }
    }

    #[test]
    fn idle_command_reader_reports_request_errors_without_closing() {
        use paseo_client::ClientError;
        for error in [
            ClientError::Rpc {
                request_id: "r".into(),
                request_type: None,
                code: None,
                message: "rejected".into(),
            },
            ClientError::InvalidResponse {
                request_id: "r".into(),
                response_type: "reply".into(),
                message: "invalid".into(),
            },
        ] {
            assert!(
                matches!(command_activity(Lang::Ja, "host", Err(error)), Ok(Some(ControlEvent::Emit(event))) if matches!(*event, BridgeEvent::Error { .. }))
            );
        }
        let closed = ClientError::Closed {
            message: "closed".into(),
        };
        assert!(matches!(
            command_activity(Lang::Ja, "host", Err(closed)),
            Err(ClientError::Closed { .. })
        ));
    }

    #[test]
    fn command_activity_forwards_tagged_and_legacy_entries() {
        for tag in [Some("composer"), None] {
            let mut payload = json!({
                "id": "entry", "type": "error", "content": "failed",
                "timestamp": "2026-01-01T00:00:00.000Z"
            });
            if let Some(id) = tag {
                payload["subscriptionId"] = json!(id);
            }
            let message = session(json!({"type": "activity_log", "payload": payload}));
            let Some(ControlEvent::Emit(event)) =
                command_activity(Lang::Ja, "host", Ok(message)).unwrap()
            else {
                panic!("missing command activity");
            };
            assert!(
                matches!(*event, BridgeEvent::ActivityLog { server_id, payload }
                if server_id == "host" && payload.id == "entry")
            );
        }
    }

    #[test]
    fn notifications_terminal_routing_survives_plugin_subscription_rejection() {
        assert!(
            DESKTOP_SESSION_EVENTS.contains(&SessionEventSubscription::TerminalAttentionRequired)
        );
        let mut directory = directory();
        let mut live = LiveSubscriptions {
            owned: true,
            events_enabled: true,
            events_pending: Some(PendingSubscription::new("events".into(), Vec::new())),
            plugin_pending: Some("plugin".into()),
            ..LiveSubscriptions::default()
        };
        assert!(matches!(
            live.reject("plugin"),
            Some(LiveRejection::Fallback)
        ));
        assert!(live.events_enabled);
        live.observe(&session(json!({
            "type": "session.events.set_subscription.response",
            "payload": {"requestId": "events", "subscriptionId": "current"}
        })))
        .unwrap();
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        for id in ["old", "current"] {
            let message = session(json!({
                "type": "terminal_attention_required",
                "payload": {
                    "subscriptionId": id, "terminalId": "term", "cwd": "/work",
                    "reason": "finished", "title": "Terminal finished",
                    "body": "shell", "shouldNotify": true
                }
            }));
            assert!(process_session_message(
                &mut directory,
                &live,
                message,
                &events,
                &waker
            ));
        }
        assert!(matches!(
            received.try_recv(),
            Ok(BridgeEvent::TerminalAttention(payload))
                if payload.subscription_id.as_deref() == Some("current")
        ));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn session_events_provider_update_routes_only_the_current_subscription_with_its_host() {
        assert!(
            DESKTOP_SESSION_EVENTS.contains(&SessionEventSubscription::ProvidersSnapshotUpdate)
        );
        let mut directory = directory();
        directory.server_id = "host".into();
        let live = LiveSubscriptions {
            events_current: Some(LiveSubscription {
                request_id: "request".into(),
                agent_ids: Vec::new(),
                subscription_id: Some("current".into()),
            }),
            ..LiveSubscriptions::default()
        };
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        for id in ["old", "current"] {
            let message = session(json!({
                "type": "providers_snapshot_update",
                "payload": {
                    "subscriptionId": id, "entries": [], "snapshotHash": "hash",
                    "generatedAt": "2026-01-01T00:00:00.000Z"
                }
            }));
            assert!(process_session_message(
                &mut directory,
                &live,
                message,
                &events,
                &waker
            ));
        }
        assert!(matches!(
            received.try_recv(),
            Ok(BridgeEvent::ProvidersUpdated { server_id, payload })
                if server_id == "host" && payload.subscription_id.as_deref() == Some("current")
        ));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn activity_log_routes_only_the_current_subscription_with_its_host() {
        assert!(DESKTOP_SESSION_EVENTS.contains(&SessionEventSubscription::ActivityLog));
        let mut directory = directory();
        directory.server_id = "host".into();
        let live = LiveSubscriptions {
            events_current: Some(LiveSubscription {
                request_id: "request".into(),
                agent_ids: Vec::new(),
                subscription_id: Some("current".into()),
            }),
            ..LiveSubscriptions::default()
        };
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        for id in ["old", "current"] {
            let message = session(json!({
                "type": "activity_log",
                "payload": {
                    "subscriptionId": id, "id": "entry", "type": "system",
                    "timestamp": "2026-01-01T00:00:00.000Z", "content": "connected"
                }
            }));
            assert!(process_session_message(
                &mut directory,
                &live,
                message,
                &events,
                &waker
            ));
        }
        assert!(matches!(
            received.try_recv(),
            Ok(BridgeEvent::ActivityLog { server_id, payload })
                if server_id == "host" && payload.subscription_id.as_deref() == Some("current")
        ));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn file_search_and_diagnostics_route_client_errors_by_request_id() {
        use paseo_client::ClientError;
        let search = FileSearch {
            request_id: "files".into(),
            reply: ProjectReply::channel().0,
            deadline: time::Instant::now() + Duration::from_secs(10),
        };
        for malformed in [false, true] {
            let failure = |id: &str| {
                Err(if malformed {
                    ClientError::InvalidResponse {
                        request_id: id.into(),
                        response_type: "unknown".into(),
                        message: "failed".into(),
                    }
                } else {
                    ClientError::Rpc {
                        request_id: id.into(),
                        request_type: None,
                        code: None,
                        message: "failed".into(),
                    }
                })
            };
            let (mut probe, _) = DiagnosticsProbe::start(
                "srv".into(),
                "run".into(),
                true,
                LangHandle::new(Lang::Ja),
            );
            assert!(search.response(&failure("run")).is_none());
            assert!(probe.response(&failure("files")).is_none());
            assert_eq!(
                search.response(&failure("files")),
                Some(Err("failed".into()))
            );
            assert!(matches!(
                probe.response(&failure("run-ping")),
                Some(BridgeEvent::DiagnosticsLatency { result: Err(message), .. }) if message == "failed"
            ));
            assert!(matches!(
                probe.response(&failure("run")),
                Some(BridgeEvent::DiagnosticsReport { result: Err(message), .. }) if message == "failed"
            ));
        }
    }

    #[test]
    fn file_search_correlates_replies_and_preserves_file_order() {
        let search = FileSearch {
            request_id: "current".into(),
            reply: ProjectReply::channel().0,
            deadline: time::Instant::now() + Duration::from_secs(10),
        };
        let response = |id: &str, error: Option<&str>| {
            Ok(session(json!({
                "type": "directory_suggestions_response",
                "payload": {
                    "requestId": id, "directories": [], "error": error,
                    "entries": [
                        {"kind": "file", "path": "z.rs"},
                        {"kind": "directory", "path": "src"},
                        {"kind": "file", "path": "a.rs"}
                    ]
                }
            })))
        };
        assert_eq!(search.response(&response("old", None)), None);
        assert_eq!(
            search.response(&response("current", None)),
            Some(Ok(vec!["z.rs".into(), "a.rs".into()]))
        );
        assert_eq!(
            search.response(&response("current", Some("failed"))),
            Some(Err("failed".into()))
        );
    }

    const WORKSPACE_REQUEST: &str = "fetch-workspaces-1";
    const SUBSCRIPTION: &str = "host-workspaces";

    fn session(message: Value) -> SessionOutboundMessage {
        let frame = json!({ "type": "session", "message": message }).to_string();
        match paseo_protocol::decode_ws_outbound(&frame).expect("frame decodes") {
            paseo_protocol::WSOutboundMessage::Session { message } => message,
            other => panic!("expected a session frame, got {other:?}"),
        }
    }

    fn git_runtime_descriptor() -> Value {
        let path = crate::test_paths::manifest_dir()
            .join("../../tests/fixtures/protocol/workspace_update_git_runtime.json");
        let frame: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        frame["message"]["payload"]["workspace"].clone()
    }

    fn directory() -> DirectoryState {
        let request = SubscribeRequest {
            subscription_id: None,
        };
        DirectoryState::new(
            DirectorySubscription::requested(WORKSPACE_REQUEST.to_owned(), &request),
            DirectorySubscription::requested("fetch-agents-1".to_owned(), &request),
        )
    }

    #[test]
    fn removing_a_projects_last_workspace_keeps_the_project_listed() {
        let mut directory = directory();
        directory.server_id = "srv_1".to_owned();
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        let mut entry = git_runtime_descriptor();
        entry["projectId"] = json!("proj_app");
        let listing = session(json!({
            "type": "fetch_workspaces_response",
            "payload": {
                "requestId": WORKSPACE_REQUEST,
                "subscriptionId": SUBSCRIPTION,
                "entries": [entry],
                "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false }
            }
        }));
        assert!(process_session_message(
            &mut directory,
            &LiveSubscriptions::default(),
            listing,
            &events,
            &waker
        ));
        directory.project_list_request = Some("projects-1".to_owned());
        let list = session(json!({
            "type": "project.list.response",
            "payload": {
                "requestId": "projects-1",
                "projects": [{
                    "projectId": "proj_app",
                    "projectKey": "remote:github.com/acme/app",
                    "projectDisplayName": "app",
                    "projectRootPath": "/src/app",
                    "projectKind": "git"
                }]
            }
        }));
        assert!(process_session_message(
            &mut directory,
            &LiveSubscriptions::default(),
            list,
            &events,
            &waker
        ));
        let workspace_id = directory.workspaces.keys().next().unwrap().clone();
        let removal = session(json!({
            "type": "workspace_update",
            "payload": {
                "kind": "remove",
                "subscriptionId": SUBSCRIPTION,
                "id": workspace_id,
                "emptyProject": {
                    "projectId": "proj_app",
                    "projectKey": "remote:github.com/acme/app",
                    "projectDisplayName": "app",
                    "projectRootPath": "/src/app",
                    "projectKind": "git"
                }
            }
        }));
        assert!(process_session_message(
            &mut directory,
            &LiveSubscriptions::default(),
            removal,
            &events,
            &waker
        ));
        let lists: Vec<Vec<ProjectInfo>> = received
            .try_iter()
            .filter_map(|event| match event {
                BridgeEvent::Projects { projects } => Some(projects),
                _ => None,
            })
            .collect();
        // The listing derives the project; project.list names its key; the removal changes
        // nothing about the project list, so it is not re-sent.
        assert_eq!(lists.len(), 2, "{lists:?}");
        assert_eq!(lists[0][0].view_key, r#"["srv_1","proj_app"]"#);
        assert_eq!(lists[1][0].id, "proj_app");
        assert_eq!(lists[1][0].view_key, "remote:github.com/acme/app");
        assert!(directory.workspaces.is_empty());

        let removal = session(json!({
            "type": "workspace_update",
            "payload": {
                "kind": "remove",
                "subscriptionId": SUBSCRIPTION,
                "id": "gone",
                "removedProjectId": "proj_app"
            }
        }));
        assert!(process_session_message(
            &mut directory,
            &LiveSubscriptions::default(),
            removal,
            &events,
            &waker
        ));
        let last = received
            .try_iter()
            .filter_map(|event| match event {
                BridgeEvent::Projects { projects } => Some(projects),
                _ => None,
            })
            .last()
            .expect("the removed project leaves the list");
        assert!(last.is_empty());
    }

    fn protocol_fixture(name: &str) -> SessionOutboundMessage {
        let path =
            crate::test_paths::manifest_dir().join(format!("../../tests/fixtures/protocol/{name}"));
        let frame = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        match paseo_protocol::decode_ws_outbound(&frame).expect("frame decodes") {
            paseo_protocol::WSOutboundMessage::Session { message } => message,
            other => panic!("expected a session frame, got {other:?}"),
        }
    }

    #[test]
    fn project_updates_rename_add_and_remove_listed_projects() {
        let mut directory = directory();
        let live = LiveSubscriptions {
            events_current: Some(LiveSubscription {
                request_id: "events-1".to_owned(),
                agent_ids: Vec::new(),
                subscription_id: Some("sub_events".to_owned()),
            }),
            ..LiveSubscriptions::default()
        };
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        let projects = |received: &std::sync::mpsc::Receiver<BridgeEvent>| {
            received
                .try_iter()
                .filter_map(|event| match event {
                    BridgeEvent::Projects { projects } => Some(projects),
                    _ => None,
                })
                .last()
        };
        let mut entry = git_runtime_descriptor();
        entry["projectDisplayName"] = json!("libesim-old");
        let listing = session(json!({
            "type": "fetch_workspaces_response",
            "payload": {
                "requestId": WORKSPACE_REQUEST,
                "subscriptionId": SUBSCRIPTION,
                "entries": [entry],
                "emptyProjects": [{
                    "projectId": "proj_old",
                    "projectDisplayName": "old",
                    "projectRootPath": "/Users/dev/src/old",
                    "projectKind": "git"
                }],
                "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false }
            }
        }));
        assert!(process_session_message(
            &mut directory,
            &live,
            listing,
            &events,
            &waker
        ));
        let names: Vec<_> = projects(&received)
            .expect("listed projects")
            .into_iter()
            .map(|project| (project.id, project.name))
            .collect();
        assert_eq!(
            names,
            [
                ("proj_old".to_owned(), "old".to_owned()),
                ("proj_libesim".to_owned(), "libesim-old".to_owned())
            ]
        );

        // A rename of the workspace's project reaches the project list and the workspace.
        let upsert = protocol_fixture("project_update_upsert.json");
        assert!(process_session_message(
            &mut directory,
            &live,
            upsert,
            &events,
            &waker
        ));
        let listed = projects(&received).expect("renamed project");
        let renamed = listed
            .iter()
            .find(|project| project.id == "proj_libesim")
            .expect("libesim stays listed");
        assert_eq!(renamed.name, "libesim");
        assert_eq!(
            directory.workspaces["ws_libesim_317"]
                .project_display_name
                .or_empty(),
            "libesim"
        );

        // A removal routed to another subscription is not ours.
        let foreign = session(json!({
            "type": "project.update",
            "payload": { "kind": "remove", "projectId": "proj_old", "subscriptionId": "sub_other" }
        }));
        assert!(process_session_message(
            &mut directory,
            &live,
            foreign,
            &events,
            &waker
        ));
        assert!(directory.projects.rows.contains_key("proj_old"));

        let removal = protocol_fixture("project_update_remove.json");
        assert!(process_session_message(
            &mut directory,
            &live,
            removal,
            &events,
            &waker
        ));
        let ids: Vec<_> = projects(&received)
            .expect("the removed project leaves the list")
            .into_iter()
            .map(|project| project.id)
            .collect();
        assert_eq!(ids, ["proj_libesim"]);

        // Removing a project drops its workspaces too (upstream `applyProjectDeltaToBatch`).
        let removal = session(json!({
            "type": "project.update",
            "payload": { "kind": "remove", "projectId": "proj_libesim" }
        }));
        assert!(process_session_message(
            &mut directory,
            &live,
            removal,
            &events,
            &waker
        ));
        assert!(directory.workspaces.is_empty());
        assert_eq!(projects(&received), Some(Vec::new()));
    }

    #[test]
    fn checkout_refresh_coalesces_per_directory() {
        let mut sidebar = SidebarRequests::default();
        let mut workspace: WorkspaceDescriptor =
            serde_json::from_value(git_runtime_descriptor()).unwrap();
        sidebar.select_checkout(Some(&workspace));
        let (cwd, first) = sidebar.checkout_request().unwrap();
        let original = workspace.clone();
        workspace.workspace_directory.push_str("/other");
        sidebar.select_checkout(Some(&workspace));
        assert_eq!(
            sidebar.checkout_request().unwrap().0,
            workspace.workspace_directory
        );
        for _ in 0..2 {
            sidebar.select_checkout(None);
            sidebar.select_checkout(Some(&original));
            assert!(sidebar.checkout_request().is_none());
        }
        sidebar.checkout_rejected(&first);
        let (path, second) = sidebar.checkout_request().unwrap();
        assert_eq!(path, cwd);
        assert_ne!(first, second);
        assert!(sidebar.checkout_request().is_none());
    }

    #[test]
    fn unlisted_checkout_push_is_cached_without_a_directory_update() {
        let mut directory = directory();
        let frame: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/protocol/checkout_status_response_git.json"
        ))
        .unwrap();
        let mut message = frame["message"].clone();
        message["type"] = json!("checkout_status_update");
        let update = session(message);
        let mut sidebar = SidebarRequests::default();
        let status = sidebar.checkout_status(&update).unwrap();
        assert!(!directory.update_checkout(status));
        assert!(directory.checkouts.contains_key(&status.cwd));
    }

    #[test]
    fn git_checkout_reads_and_updates_project_only_for_the_matching_branch() {
        use crate::state::{GitSyncRemotes, GitUpstreamState};
        let mut directory = directory();
        let mut descriptor = git_runtime_descriptor();
        descriptor["gitRuntime"]["behindOfOrigin"] = json!(2);
        descriptor["gitRuntime"]["aheadBehind"] = Value::Null;
        let workspace: WorkspaceDescriptor = serde_json::from_value(descriptor).unwrap();
        let mut sidebar = SidebarRequests::default();
        sidebar.select_checkout(Some(&workspace));
        let Some((cwd, request_id)) = sidebar.checkout_request() else {
            panic!("expected checkout read");
        };
        sidebar.select_checkout(Some(&workspace));
        assert!(sidebar.checkout_request().is_none());
        assert_eq!(cwd, workspace.workspace_directory);
        directory.workspaces.insert(workspace.id.clone(), workspace);
        let git =
            |directory: &DirectoryState| directory_snapshot(directory)[0].git.clone().unwrap();
        let original = git(&directory);
        let frame: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/protocol/checkout_status_response_git.json"
        ))
        .unwrap();
        let mut message = frame["message"].clone();
        message["payload"]["aheadBehind"]["behind"] = json!(4);
        message["payload"]["pullRemote"] = Value::Null;
        message["payload"]["pushRemote"] = json!("fork");
        message["payload"]["upstreamState"] = json!("gone");
        message["payload"]["behindOfOrigin"] = Value::Null;
        message["payload"]["aheadOfOrigin"] = Value::Null;
        message["payload"]["isDirty"] = json!(false);
        message["payload"]["isPaseoOwnedWorktree"] = json!(true);
        message["payload"]["mainRepoRoot"] = json!("/Users/dev/src/main");
        assert!(sidebar.checkout_status(&session(message.clone())).is_none());
        message["payload"]["requestId"] = json!(request_id);
        let reply = session(message.clone());
        assert!(directory.update_checkout(sidebar.checkout_status(&reply).unwrap()));
        let summary = git(&directory);
        assert_eq!(
            summary.sync_remotes,
            Some(GitSyncRemotes {
                pull: false,
                push: true
            })
        );
        assert_eq!(summary.upstream_state, Some(GitUpstreamState::Gone));
        assert!(summary.has_first_push_remote);
        assert_eq!(original.behind, Some(2));
        assert_eq!(summary.behind, None);
        assert_eq!(summary.ahead, None);
        assert_eq!(summary.ahead_of_base, 3);
        assert_eq!(summary.behind_of_base, 4);
        assert_eq!(
            summary.base_ref.as_deref(),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(
            crate::sidebar_actions::primary_git_action(&directory_snapshot(&directory)[0]),
            Some(GitAction::Push)
        );

        message["type"] = json!("checkout_status_update");
        message["payload"]["aheadBehind"] = Value::Null;
        message["payload"]["hasRemote"] = json!(false);
        message["payload"]
            .as_object_mut()
            .unwrap()
            .remove("pushRemote");
        let update = session(message.clone());
        assert!(directory.update_checkout(sidebar.checkout_status(&update).unwrap()));
        assert_eq!(git(&directory).sync_remotes, None);
        assert_eq!(git(&directory).ahead_of_base, 0);
        assert!(!git(&directory).has_remote);
        assert_eq!(git(&directory).upstream_state, Some(GitUpstreamState::Gone));
        message["payload"]["currentBranch"] = json!("other");
        let update = session(message.clone());
        assert!(directory.update_checkout(sidebar.checkout_status(&update).unwrap()));
        assert_eq!(git(&directory), original);

        message["payload"]["hasRemote"] = json!(true);
        let mismatch = session(message.clone());
        assert!(!directory.update_checkout(sidebar.checkout_status(&mismatch).unwrap()));

        let mut detached = git_runtime_descriptor();
        detached["gitRuntime"]["currentBranch"] = Value::Null;
        let workspace: WorkspaceDescriptor = serde_json::from_value(detached).unwrap();
        directory.workspaces.insert(workspace.id.clone(), workspace);
        message["payload"]["currentBranch"] = Value::Null;
        let update = session(message);
        assert!(directory.update_checkout(sidebar.checkout_status(&update).unwrap()));
        assert_eq!(git(&directory).upstream_state, Some(GitUpstreamState::Gone));

        let mut status = sidebar.checkout_status(&update).unwrap().clone();
        status.is_dirty = paseo_protocol::RequiredNullable::null();
        assert!(directory.update_checkout(&status));
        assert!(git(&directory).is_dirty);
        status.is_git = false;
        assert!(directory.update_checkout(&status));
        assert_eq!(git(&directory).upstream_state, None);
    }

    #[test]
    fn workspace_listing_projects_sidebar_fields_and_empty_projects() {
        let mut directory = directory();
        let mut entry = git_runtime_descriptor();
        entry["title"] = json!("Tenant isolation");
        entry["background"] = json!(false);
        let message = session(json!({
            "type": "fetch_workspaces_response",
            "payload": {
                "requestId": WORKSPACE_REQUEST,
                "subscriptionId": SUBSCRIPTION,
                "entries": [entry],
                "emptyProjects": [{
                    "projectId": "proj_saidebar",
                    "projectDisplayName": "saidebar",
                    "projectRootPath": "/Users/dev/src/saidebar",
                    "projectKind": "git"
                }],
                "pageInfo": { "nextCursor": null, "prevCursor": null, "hasMore": false }
            }
        }));
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        assert!(process_session_message(
            &mut directory,
            &LiveSubscriptions::default(),
            message,
            &events,
            &waker
        ));
        let projects = received
            .try_iter()
            .find_map(|event| match event {
                BridgeEvent::Projects { projects } => Some(projects),
                _ => None,
            })
            .expect("projects event");
        // The empty project, then the workspace's own project (upstream's legacy derivation).
        let ids: Vec<_> = projects.iter().map(|project| project.id.as_str()).collect();
        assert_eq!(ids, ["proj_saidebar", "proj_libesim"]);
        assert_eq!(projects[0].name, "saidebar");

        let snapshot = directory_snapshot(&directory);
        let workspace = &snapshot[0];
        assert_eq!(workspace.id, "ws_libesim_317");
        assert_eq!(workspace.display_title(), "Tenant isolation");
        assert_eq!(workspace.project_id, "proj_libesim");
        assert_eq!(workspace.project_root_path, "/Users/dev/src/libesim");
        assert_eq!(workspace.branch.as_deref(), Some("feature/libesim-317"));
        assert_eq!(workspace.kind, WorkspaceKind::LocalCheckout);
        assert_eq!(
            workspace.pinned_at.as_deref(),
            Some("2026-12-10T09:30:00.000Z")
        );
        assert_eq!(
            workspace.created_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
        assert_eq!(
            workspace.activity_at.as_deref(),
            Some("2026-12-12T04:00:00.000Z")
        );
        assert_eq!(workspace.server_status, StatusBucket::Done);
        assert_eq!(
            workspace.diff_stat,
            Some(DiffStat {
                additions: 11,
                deletions: 1
            })
        );
        let pull_request = workspace.pull_request.as_ref().expect("pull request");
        assert_eq!(pull_request.number, Some(366));
        assert_eq!(pull_request.state, PrState::Merged);
        assert_eq!(pull_request.checks, Some(CheckSummary::Passed));
        assert!(workspace.git.as_ref().expect("git").is_dirty);
        assert!(!workspace.background);
    }

    fn projection_agent() -> AgentSnapshot {
        serde_json::from_value(json!({
            "id": "agt_1", "provider": "claude", "cwd": "/repo", "model": null,
            "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-02T00:00:00.000Z",
            "lastUserMessageAt": null, "status": "idle",
            "capabilities": {
                "supportsStreaming": true, "supportsSessionPersistence": true,
                "supportsDynamicModes": true, "supportsMcpServers": true,
                "supportsReasoningStream": true, "supportsToolInvocations": true
            },
            "currentModeId": null, "availableModes": [], "pendingPermissions": [],
            "persistence": null, "title": null,
            "requiresAttention": true, "attentionReason": "finished",
            "attentionTimestamp": "2026-01-03T00:00:00.000Z",
            "backgroundWork": { "count": 2, "runningCount": 1 }
        }))
        .unwrap()
    }

    fn shared_checkout_directory() -> DirectoryState {
        let mut directory = directory();
        for id in ["wks_a", "wks_b"] {
            let mut descriptor: WorkspaceDescriptor =
                serde_json::from_value(git_runtime_descriptor()).unwrap();
            descriptor.id = id.to_owned();
            descriptor.workspace_directory = "/repo".to_owned();
            directory.workspaces.insert(id.to_owned(), descriptor);
        }
        directory
    }

    #[test]
    fn active_peer_outside_first_page_is_listed_before_peer_completion() {
        let mut directory = shared_checkout_directory();
        let mut agent = projection_agent();
        agent.workspace_id = Some("wks_b".into());
        assert!(!directory.agents.contains_key(&agent.id));
        let payload = paseo_protocol::FetchAgentResponsePayload {
            request_id: "peer".into(),
            agent: paseo_protocol::RequiredNullable::value(Box::new(agent)),
            project: Default::default(),
            error: paseo_protocol::RequiredNullable::null(),
        };
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        assert!(handle_peer_response(
            &mut directory,
            &payload,
            "agt_1".into(),
            &events,
            &waker,
        ));
        assert_eq!(directory_members(&directory).next().unwrap().0, "wks_b");
        let BridgeEvent::Directory { workspaces } = received.try_recv().unwrap() else {
            panic!("expected directory before peer completion");
        };
        let workspace = workspaces.iter().find(|w| w.id == "wks_b").unwrap();
        assert_eq!(workspace.agents[0].id, "agt_1");
        assert!(matches!(
            received.try_recv().unwrap(),
            BridgeEvent::PeerFetched { agent_id, row: None, .. } if agent_id == "agt_1"
        ));
    }

    #[test]
    fn plugin_panel_membership_includes_background_workspace_without_enumerating_it() {
        let mut directory = shared_checkout_directory();
        directory.workspaces.get_mut("wks_b").unwrap().background = Some(true);
        let mut agent = projection_agent();
        agent.workspace_id = Some("wks_b".into());
        upsert_agent(&mut directory, agent, None);
        assert_eq!(directory_members(&directory).next().unwrap().0, "wks_b");
    }

    #[test]
    fn plugin_entities_name_their_host_and_relations() {
        let mut directory = shared_checkout_directory();
        directory.server_id = "host".into();
        directory
            .workspaces
            .get_mut("wks_b")
            .unwrap()
            .parent_workspace_id = Some("wks_a".into());
        let mut agent = projection_agent();
        agent.workspace_id = Some("wks_b".into());
        agent.labels = BTreeMap::from([
            ("paseo.parent-agent-id".into(), "boss".into()),
            ("paseo.parent-server-id".into(), "remote".into()),
        ]);
        // An idle root touched later does not take the workspace over from one needing attention.
        let mut idle = projection_agent();
        idle.id = "idle".into();
        idle.workspace_id = Some("wks_b".into());
        idle.requires_attention = Some(false);
        idle.attention_reason = paseo_protocol::OptionalNullable::Missing;
        idle.attention_timestamp = paseo_protocol::OptionalNullable::Missing;
        idle.active_turn = paseo_protocol::OptionalNullable::Missing;
        idle.waiting_on = Some(0);
        idle.background_work = None;
        idle.updated_at = "2026-01-09T00:00:00.000Z".into();
        let bucket = crate::sidebar_model::agent_bucket(&agent_session(Lang::Ja, &agent));
        assert_ne!(bucket, crate::sidebar_model::StatusBucket::Done);
        upsert_agent(&mut directory, agent, None);
        upsert_agent(&mut directory, idle, None);
        let entities = plugin_entities::plugin_entities(&directory);
        let read = |text: &String| serde_json::from_str::<Value>(text).unwrap();
        let agent = read(&entities.agents[0]);
        assert_eq!(agent["ref"], json!(["agent", "host", "agt_1"]));
        assert_eq!(agent["workspace"], json!(["workspace", "host", "wks_b"]));
        assert_eq!(agent["parentAgent"], json!(["agent", "remote", "boss"]));
        let workspaces: Vec<_> = entities.workspaces.iter().map(read).collect();
        let workspace = workspaces.iter().find(|w| w["id"] == "wks_b").unwrap();
        assert_eq!(
            workspace["parentWorkspace"],
            json!(["workspace", "host", "wks_a"])
        );
        assert_eq!(workspace["parentAgent"], json!(["agent", "remote", "boss"]));
        assert_eq!(workspace["project"][0], "project");
        assert_eq!(workspace["status"], "done");
        assert_eq!(workspace["indicator"], bucket.wire());
        assert_eq!(
            workspace["indicatorLabel"],
            bucket.label(directory.lang.get())
        );
        // Until the host answers, a workspace whose agent is created runs.
        let started = "2026-12-25T00:00:00.000Z";
        let draft = ("wks_b".into(), "draft".into());
        directory.creating.insert(draft, started.into());
        let entities = plugin_entities::plugin_entities(&directory);
        let workspaces: Vec<_> = entities.workspaces.iter().map(read).collect();
        let indicator = |id: &str| {
            let workspace = workspaces.iter().find(|w| w["id"] == id).unwrap();
            workspace["indicator"].clone()
        };
        assert_eq!(
            (indicator("wks_a"), indicator("wks_b")),
            (json!("done"), json!("running"))
        );
        let rows = directory_snapshot(&directory);
        let shown = rows.iter().find(|row| row.id == "wks_b").unwrap();
        assert_eq!(shown.server_status, StatusBucket::Running);
        assert_eq!(shown.status_entered_at.as_deref(), Some(started));
    }

    #[test]
    fn explicit_workspace_waits_for_directory_before_projection() {
        let mut directory = shared_checkout_directory();
        let mut agent = projection_agent();
        assert!(agent.workspace_id.is_none());
        upsert_agent(&mut directory, agent.clone(), None);
        assert_eq!(directory_snapshot(&directory)[0].agents.len(), 1);
        agent.workspace_id = Some("wks_restored".to_owned());
        upsert_agent(&mut directory, agent, None);
        assert!(
            directory_snapshot(&directory)
                .iter()
                .all(|row| row.agents.is_empty())
        );

        let mut restored = directory.workspaces["wks_b"].clone();
        restored.id = "wks_restored".to_owned();
        directory.workspaces.insert(restored.id.clone(), restored);
        let rows = directory_snapshot(&directory);
        assert!(rows[0].agents.is_empty() && rows[1].agents.is_empty());
        assert_eq!(rows[2].agents[0].id, "agt_1");
    }

    #[test]
    fn shared_checkout_placement_does_not_supply_a_missing_workspace_id() {
        let mut directory = shared_checkout_directory();
        let mut parent = projection_agent();
        let mut child = projection_agent();
        child.id = "child".into();
        child
            .labels
            .insert("paseo.parent-agent-id".into(), parent.id.clone());
        child.workspace_id = Some("wks_b".into());
        upsert_agent(&mut directory, parent.clone(), None);
        upsert_agent(&mut directory, child.clone(), None);
        let rows = directory_snapshot(&directory);
        assert_eq!(rows[0].agents[0].id, parent.id);
        assert!(rows[1].agents[0].subagent);

        parent.workspace_id = Some("wks_b".into());
        child.workspace_id = Some("  ".into());
        upsert_agent(&mut directory, parent, None);
        upsert_agent(&mut directory, child, None);
        assert!(directory_snapshot(&directory)[0].agents[0].subagent);
    }

    #[test]
    fn projection_resolves_workspace_roots_across_host_agents() {
        let mut directory = shared_checkout_directory();
        directory.server_id = "local".to_owned();
        let mut child = projection_agent();
        child.id = "child".to_owned();
        child.workspace_id = Some("wks_a".to_owned());
        let projected = |directory: &DirectoryState| {
            directory_snapshot(directory)[0]
                .agents
                .iter()
                .find(|agent| agent.id == "child")
                .unwrap()
                .subagent
        };
        upsert_agent(&mut directory, child.clone(), None);
        assert!(!projected(&directory));
        child
            .labels
            .insert("paseo.parent-agent-id".into(), " agt_1 ".into());
        upsert_agent(&mut directory, child.clone(), None);
        assert!(projected(&directory));

        let mut parent = projection_agent();
        upsert_agent(&mut directory, parent.clone(), None);
        let rows = directory_snapshot(&directory);
        assert_eq!(rows[0].agents.len(), 2);
        assert!(!rows[0].agents[0].subagent);
        assert!(projected(&directory));
        parent.archived_at = paseo_protocol::OptionalNullable::Value("2026-01-04T00:00:00Z".into());
        upsert_agent(&mut directory, parent.clone(), None);
        assert!(projected(&directory));
        child
            .labels
            .insert("paseo.parent-server-id".into(), "remote".into());
        upsert_agent(&mut directory, child.clone(), None);
        assert!(!projected(&directory));
        child
            .labels
            .insert("paseo.parent-server-id".into(), " local ".into());
        upsert_agent(&mut directory, child, None);
        parent.workspace_id = Some(" wks_a ".into());
        upsert_agent(&mut directory, parent.clone(), None);
        assert!(projected(&directory));
        parent.workspace_id = Some("missing".into());
        upsert_agent(&mut directory, parent.clone(), None);
        assert!(!projected(&directory));
        parent.workspace_id = Some("wks_b".into());
        upsert_agent(&mut directory, parent, None);
        assert!(!projected(&directory));
        assert_eq!(
            directory_snapshot(&directory)[0].agents[0]
                .parent_agent_id
                .as_deref(),
            Some("agt_1")
        );
    }

    #[test]
    fn tab_menu_session_id_prefers_runtime_and_falls_back_on_null() {
        let mut snapshot = projection_agent();
        snapshot.persistence = serde_json::from_value(serde_json::json!({
            "provider": "claude", "sessionId": "persisted"
        }))
        .unwrap();
        for (runtime, expected) in [(Some("running"), "running"), (None, "persisted")] {
            snapshot.runtime_info = Some(
                serde_json::from_value(serde_json::json!({
                    "provider": "claude", "sessionId": runtime
                }))
                .unwrap(),
            );
            assert_eq!(
                agent_session(Lang::Ja, &snapshot)
                    .provider_session_id
                    .as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn agent_sessions_carry_what_the_status_bucket_reads() {
        let mut snapshot = projection_agent();
        let session = agent_session(Lang::Ja, &snapshot);
        assert!(session.requires_attention);
        assert_eq!(session.attention_reason.as_deref(), Some("finished"));
        assert!(session.waiting_on > 0);
        assert_eq!(session.background_count, 1);
        snapshot.background_work.as_mut().unwrap().running_count = None;
        assert_eq!(agent_session(Lang::Ja, &snapshot).background_count, 2);
        assert_eq!(session.activity_at, "2026-01-03T00:00:00.000Z");
        assert!(!session.background);

        snapshot.attention_timestamp = paseo_protocol::OptionalNullable::Missing;
        snapshot.background = Some(true);
        let session = agent_session(Lang::Ja, &snapshot);
        assert_eq!(session.activity_at, "2026-01-02T00:00:00.000Z");
        assert!(session.background);
    }

    #[test]
    fn rpc_errors_for_sidebar_requests_become_their_failures() {
        let mut sidebar = SidebarRequests::default();
        let request = sidebar.history_request(HistoryQuery::new("", None, None), true);
        let request_id = paseo_protocol::request_id(&request).unwrap().to_owned();
        let rejected = paseo_client::ClientError::Rpc {
            request_id,
            request_type: Some("fetch_agent_history_request".to_owned()),
            code: Some("handler_error".to_owned()),
            message: "Request failed: boom".to_owned(),
        };
        assert!(matches!(
            sidebar_rejection(Lang::Ja, &mut sidebar, rejected),
            Ok(BridgeEvent::HistoryFailed { message,.. }) if message.contains("boom")
        ));
        let other = paseo_client::ClientError::Rpc {
            request_id: "directory".to_owned(),
            request_type: None,
            code: None,
            message: "nope".to_owned(),
        };
        assert!(sidebar_rejection(Lang::Ja, &mut sidebar, other).is_err());
    }
}

#[cfg(test)]
mod composer_withdrawal_tests {
    use super::*;
    use crate::composer::SendDispatch;

    #[test]
    fn withdrawal_and_dispatch_are_mutually_exclusive() {
        let send = SendDispatch::default();
        assert!(send.try_dispatch());
        assert!(!send.withdraw());
        assert!(!send.try_dispatch());

        let send = SendDispatch::default();
        assert!(send.withdraw());
        assert!(!send.try_dispatch());
        assert!(!send.fail());

        let send = SendDispatch::default();
        let other = send.clone();
        let stop = thread::spawn(move || other.withdraw());
        let dispatched = send.try_dispatch();
        assert_ne!(dispatched, stop.join().unwrap());
    }

    #[tokio::test]
    async fn withdrawn_sends_leave_the_config_change_in_the_lane() {
        let send = |id| {
            ComposerCommand::SendMessage(Box::new(OutgoingMessage {
                send_id: Some(id),
                dispatch: Default::default(),
                message_id: format!("msg_{id}"),
                agent_id: "a".to_owned(),
                text: "hello".to_owned(),
                behavior: SendBehavior::Steer,
                images: Vec::new(),
                switch: None,
                attachments: Vec::new(),
            }))
        };
        let change = ComposerCommand::SetAgentConfig {
            agent_id: "a".to_owned(),
            provider: "claude".to_owned(),
            seq: 9,
            change: ConfigChange::Mode("plan".to_owned()),
        };
        let mut queue = VecDeque::from([send(1), change, send(2)]);
        for command in &queue {
            assert_eq!(command.lane(), ComposerLane::Agent("a".to_owned()));
            if let ComposerCommand::SendMessage(message) = command {
                assert!(message.dispatch.withdraw());
            }
        }
        let (events, mut received) = tokio_mpsc::channel(4);
        assert!(matches!(
            next_composer_command(&mut queue, &events).await,
            Some(ComposerCommand::SetAgentConfig { seq: 9, .. })
        ));
        assert_eq!(received.len(), 1);
        assert!(next_composer_command(&mut queue, &events).await.is_none());
        for id in [1, 2] {
            assert!(matches!(
                received.try_recv(),
                Ok(ControlEvent::Emit(event)) if *event == BridgeEvent::MessageSendFinished {
                    send_id: id,
                    accepted: false,
                }
            ));
        }
        assert!(received.is_empty());
    }

    #[tokio::test]
    async fn remote_config_change_and_the_following_send_share_one_target_lane() {
        let change = ComposerCommand::RemoteSetAgentConfig {
            server_id: "remote".to_owned(),
            agent_id: "agent-review".to_owned(),
            provider: "claude".to_owned(),
            seq: 5,
            change: ConfigChange::Mode("plan".to_owned()),
        };
        let send =
            |server_id: &str, agent_id: &str, request_id| ComposerCommand::RemoteSendMessage {
                server_id: server_id.to_owned(),
                agent_id: agent_id.to_owned(),
                text: "hello".to_owned(),
                request_id,
                message_id: format!("msg_{request_id}"),
                images: Vec::new(),
                switch: None,
                attachments: Vec::new(),
                behavior: SendBehavior::Steer,
            };
        let interrupt = ComposerCommand::RemoteInterrupt {
            server_id: "remote".to_owned(),
            agent_id: "agent-review".to_owned(),
        };
        let lane = ComposerLane::RemoteAgent {
            server_id: "remote".to_owned(),
            agent_id: "agent-review".to_owned(),
        };
        assert_eq!(change.lane(), lane);
        assert_eq!(send("remote", "agent-review", 1).lane(), lane);
        assert_eq!(interrupt.lane(), lane);
        assert_ne!(
            send("remote", "agent-other", 1).lane(),
            lane,
            "another agent on the same host runs in its own lane"
        );
        assert_ne!(
            send("other-host", "agent-review", 1).lane(),
            lane,
            "the same agent id on another host runs in its own lane"
        );

        // Within a lane the config change is taken first and only then the send.
        let mut queue = VecDeque::from([change, send("remote", "agent-review", 1)]);
        let (events, mut received) = tokio_mpsc::channel(4);
        assert!(matches!(
            next_composer_command(&mut queue, &events).await,
            Some(ComposerCommand::RemoteSetAgentConfig { seq: 5, .. })
        ));
        assert!(matches!(
            next_composer_command(&mut queue, &events).await,
            Some(ComposerCommand::RemoteSendMessage { request_id: 1, .. })
        ));
        assert!(next_composer_command(&mut queue, &events).await.is_none());
        assert!(received.try_recv().is_err());
    }
}

#[cfg(test)]
mod disconnected_command_tests {
    use std::sync::mpsc::channel;

    use super::*;
    use crate::composer::DraftControlsQuery;

    #[test]
    fn disconnected_import_session_commands_preserve_generations() {
        let (commands, receiver) = channel();
        let (events, received) = channel();
        let waker: BridgeWaker = Arc::new(|| {});
        commands
            .send(BridgeCommand::ListImportSessions {
                generation: 3,
                options: Default::default(),
            })
            .unwrap();
        commands
            .send(BridgeCommand::ImportSession {
                generation: 4,
                options: Default::default(),
            })
            .unwrap();
        assert!(!drain_disconnected_commands(
            Lang::Ja,
            &receiver,
            &mut ViewedAgents::default(),
            &mut Default::default(),
            &mut None,
            &mut None,
            &mut None,
            None,
            &events,
            &waker
        ));
        assert!(matches!(
            received.try_recv(),
            Ok(BridgeEvent::ImportSessionsListed {
                generation: 3,
                result: Err(_)
            })
        ));
        assert!(matches!(
            received.try_recv(),
            Ok(BridgeEvent::SessionImported {
                generation: 4,
                result: Err(_)
            })
        ));
    }

    /// A composer command the UI sends while the bridge reconnects is answered with its
    /// failure, so no upload, creation, change, send or catalogue request waits forever.
    #[test]
    fn dropped_composer_commands_are_answered_with_their_failures() {
        let (commands, receiver) = channel();
        let (events, received) = channel();
        let waker: BridgeWaker = Arc::new(|| {});
        let sends = [
            BridgeCommand::UploadFile {
                attachment_id: 7,
                path: PathBuf::from("/tmp/report.pdf"),
                file_name: "report.pdf".to_owned(),
                mime_type: "application/pdf".to_owned(),
            },
            BridgeCommand::SendMessage(Box::new(OutgoingMessage {
                send_id: Some(3),
                dispatch: Default::default(),
                message_id: "msg_test".to_owned(),
                agent_id: "agent-1".to_owned(),
                text: "hello".to_owned(),
                behavior: SendBehavior::Steer,
                images: Vec::new(),
                switch: None,
                attachments: Vec::new(),
            })),
            BridgeCommand::SetAgentConfig {
                agent_id: "agent-1".to_owned(),
                provider: "claude".to_owned(),
                seq: 4,
                change: ConfigChange::Mode("plan".to_owned()),
            },
            BridgeCommand::FetchProviders {
                cwd: None,
                generation: 1,
                if_none_match: None,
            },
            BridgeCommand::FetchDraftControls(DraftControlsQuery {
                provider: "claude".to_owned(),
                workspace_id: "ws".to_owned(),
                draft_id: "draft:1".to_owned(),
                cwd: "/tmp".to_owned(),
                model: None,
                mode_id: None,
                thinking_option_id: None,
                options: Default::default(),
            }),
        ];
        for command in sends {
            commands.send(command).expect("queue command");
        }
        let mut viewed = ViewedAgents::default();
        assert!(!drain_disconnected_commands(
            Lang::Ja,
            &receiver,
            &mut viewed,
            &mut Default::default(),
            &mut None,
            &mut None,
            &mut None,
            None,
            &events,
            &waker
        ));
        let answered: Vec<BridgeEvent> = received.try_iter().collect();
        assert!(answered.iter().any(|event| matches!(
            event,
            BridgeEvent::FileUploadFinished {
                attachment_id: 7,
                result: Err(_)
            }
        )));
        assert!(answered.iter().any(|event| matches!(
            event,
            BridgeEvent::MessageSendFinished {
                send_id: 3,
                accepted: false
            }
        )));
        assert!(answered.iter().any(|event| matches!(
            event,
            BridgeEvent::AgentConfigFinished {
                seq: 4,
                error: Some(_),
                ..
            }
        )));
        assert!(
            answered
                .iter()
                .any(|event| matches!(event, BridgeEvent::ProvidersFailed { .. }))
        );
        assert!(
            answered
                .iter()
                .any(|event| matches!(event, BridgeEvent::DraftControlsFailed { .. }))
        );
    }
}

#[cfg(test)]
mod remote_agent_tests {
    use super::*;

    #[test]
    fn remote_message_request_is_a_plain_send_agent_message() {
        let message = remote_message_request(
            "agent-review",
            "hello remote",
            "request-1",
            "msg-1",
            Vec::new(),
            Vec::new(),
            None,
        );
        let value = serde_json::to_value(message).unwrap();
        assert_eq!(value["type"], "send_agent_message_request");
        assert_eq!(value["requestId"], "request-1");
        assert_eq!(value["agentId"], "agent-review");
        assert_eq!(value["text"], "hello remote");
        assert_eq!(value["messageId"], "msg-1");
        for field in [
            "sourceAgentId",
            "sourceAgentServerId",
            "sessionMode",
            "activeTurnBehavior",
            "images",
            "attachments",
        ] {
            assert!(
                value.get(field).is_none(),
                "{field} should be omitted: {value}"
            );
        }
        let queued = remote_message_request(
            "agent-review",
            "queued",
            "request-2",
            "msg-2",
            Vec::new(),
            Vec::new(),
            Some(SendBehavior::Queue),
        );
        let value = serde_json::to_value(queued).unwrap();
        assert_eq!(value["activeTurnBehavior"], "queue");
    }

    #[test]
    fn remote_send_timeouts_match_upstream() {
        assert_eq!(SEND_AGENT_MESSAGE_TIMEOUT, Duration::from_secs(150));
        assert_eq!(AGENT_RUN_START_TIMEOUT, Duration::from_secs(120));
    }

    #[test]
    fn fetch_agent_without_a_target_is_a_terminal_page_error() {
        let payload = paseo_protocol::FetchAgentResponsePayload {
            request_id: "req-1".into(),
            agent: paseo_protocol::RequiredNullable::null(),
            project: Default::default(),
            error: paseo_protocol::RequiredNullable::value("Agent not found: gone".into()),
        };
        let error = fetched_agent(Box::new(payload), "req-1", Lang::En, "gone").err();
        assert!(matches!(
            error,
            Some(RemoteAgentPageError::Terminal(message)) if message == "Agent not found: gone"
        ));
        let missing = paseo_protocol::FetchAgentResponsePayload {
            request_id: "req-2".into(),
            agent: paseo_protocol::RequiredNullable::null(),
            project: Default::default(),
            error: paseo_protocol::RequiredNullable::null(),
        };
        assert!(matches!(
            fetched_agent(Box::new(missing), "req-2", Lang::En, "gone"),
            Err(RemoteAgentPageError::Terminal(_))
        ));
        assert!(agent_not_found("Agent not found: gone"));
        assert!(agent_not_found("agent not found"));
        assert!(agent_not_found("エージェントが見つかりません"));
        assert!(!agent_not_found("connection closed"));
        assert!(matches!(
            classified_page_error("connection closed".into()),
            RemoteAgentPageError::Retry(_)
        ));
        assert!(matches!(
            classified_page_error("Agent not found: gone".into()),
            RemoteAgentPageError::Terminal(_)
        ));
    }

    #[test]
    fn disconnected_remote_send_is_answered_with_a_failure() {
        let (commands, receiver) = std::sync::mpsc::channel();
        let (events, received) = std::sync::mpsc::channel();
        let waker: BridgeWaker = Arc::new(|| {});
        commands
            .send(BridgeCommand::SendRemoteMessage {
                server_id: "remote".into(),
                agent_id: "agent-review".into(),
                text: "hello".into(),
                request_id: 7,
                message_id: "msg-7".into(),
                images: Vec::new(),
                switch: None,
                attachments: Vec::new(),
                behavior: SendBehavior::Steer,
            })
            .unwrap();
        assert!(!drain_disconnected_commands(
            Lang::Ja,
            &receiver,
            &mut ViewedAgents::default(),
            &mut Default::default(),
            &mut None,
            &mut None,
            &mut None,
            None,
            &events,
            &waker
        ));
        let answered: Vec<BridgeEvent> = received.try_iter().collect();
        assert!(
            answered.iter().any(|event| matches!(
                event,
                BridgeEvent::RemoteMessageSent {
                    server_id,
                    agent_id,
                    request_id: 7,
                    result: Err(_),
                } if server_id == "remote" && agent_id == "agent-review"
            )),
            "{answered:?}"
        );
    }
}

#[cfg(test)]
mod turn_tests;

#[cfg(test)]
mod offer_tests {
    use super::*;

    #[test]
    fn a_wrong_password_stays_on_screen_until_the_user_tries_again() {
        let refusal = |reason: &str| {
            Some(Box::new(HostRefusal {
                reason: reason.into(),
                message: String::new(),
                action: None,
                password: true,
                invite: false,
            }))
        };
        let shown = |offers: &mut Offers, reason, answered| {
            offers.next(refusal(reason), answered).map(|own| own.reason)
        };
        let mut offers = Offers::default();
        let required = Some("password_required".to_owned());
        assert_eq!(shown(&mut offers, "password_required", false), required);
        assert_eq!(shown(&mut offers, "password_required", false), None);
        for _ in 0..2 {
            let wrong = Some("incorrect_password".to_owned());
            assert_eq!(shown(&mut offers, "incorrect_password", true), wrong);
        }
        // The next attempts of the bridge send no password.
        assert_eq!(shown(&mut offers, "password_required", false), None);
        assert_eq!(offers.next(None, false), None);
        assert_eq!(shown(&mut offers, "password_required", false), None);
    }
}
