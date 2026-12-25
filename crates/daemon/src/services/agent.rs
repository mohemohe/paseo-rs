mod approvals;
mod attention;
mod background;
pub(crate) mod catalog;
pub(crate) mod change_request_delivery;
mod children;
mod clear_attention;
mod config;
mod create_config;
mod directory;
mod executions;
mod finish_store;
mod fork_context;
pub(crate) mod guidance;
mod history;
mod idle_runtime_cleanup;
mod import;
mod messaging;
mod paseo_mcp;
mod peer_window;
mod plugin_events;
mod plugin_policy;
mod prompt;
mod provider_archive;
mod provider_instances;
mod provider_options;
mod provider_snapshot;
mod provider_switch;
mod provider_work;
mod queue_recovery;
mod queue_sync;
mod recent;
mod restart_recovery;
mod resume;
mod rewind;
pub(super) mod run_start;
mod timeline_search;
mod tool_actions;
mod turn_metrics;
pub(crate) mod work;
mod workspace_actions;
mod workspace_create;

use directory::{DirectoryFilter, effective_thinking, subscriber_accepts};
use provider_instances::{Instance, InstanceLaunch, instance_of};
use workspace_actions::{apply_status, bucket, set_attention, update_activity};
pub(crate) use workspace_actions::{contribute_status, workspace_statuses, workspace_work};

use super::SharedRegistries;
use super::paseo_tools::plugin_tools::PluginLaunch;
use super::plugin::caller::{self, Caller};
use super::plugin::lifecycle;
use super::schedule::service::ScheduleService;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, Weak};

use futures_util::future::BoxFuture;
use paseo_agent::providers::{
    ProviderKind, ProviderLaunchSpec, ProviderModelOverride, ProviderOverrideInput,
    ProviderSession, ResolvedProviderConfig, derive_provider, launch_wrap_unsupported,
    locate_executable, merge_provider_options, resolve_provider_registry,
};
use paseo_agent::{
    ClaudeAgentSession, ClaudeCliLauncher, ClaudeCliLocator, ClaudeControlError, ClaudeError,
    ClaudeInterruptReceipt, ClaudePermissionMode, ClaudeProcessState, ClaudeSessionOptions,
    ClaudeSessionSelection, supports_independent_claude_ultracode,
};
use paseo_core::agent_message_queue::{
    AGENT_MESSAGE_QUEUE_SCHEMA, EnqueueStoreInput, EnqueueStoreResult, PersistedQueuedMessage,
    QueuedMessageState, QueuedMessageUrgency, WithdrawStoreResult,
    create_sqlite_agent_message_queue_store,
};
use paseo_core::agent_storage::{
    AgentPersistenceHandle as StoredHandle, AgentStorage, SerializableAgentConfig,
    StoredAgentRecord,
};
use paseo_core::atomic_file::write_json_file_atomic;
use paseo_core::config::read_persisted_config;
use paseo_core::database::{DaemonDatabase, open_paseo_database};
use paseo_core::registry::{
    CheckoutPlacementInput, ProjectRecord, ProjectRegistry, WorkspaceRecord, WorkspaceRegistry,
    create_workspace_record, get_or_create_active_project, initial_checkout_workspace_placement,
};
use paseo_core::storage_json::{
    OptionalNullable as StoredOptionalNullable, RequiredNullable as StoredRequiredNullable,
};
use paseo_core::timeline::{
    TIMELINE_SCHEMA, TimelineEntry, TimelineScope, create_sqlite_timeline_backend,
};
use paseo_core::workspace_provisioning::{GitClient, SystemProcessRunner, expand_tilde};
use paseo_core::{LosslessJson, Utf16Text};
use paseo_protocol::{
    AgentActiveTurn, AgentActiveTurnBehavior, AgentCapabilityFlags, AgentCreateFailedStatusLiteral,
    AgentCreateFailedStatusPayload, AgentCreateRequest, AgentCreateResponsePayload,
    AgentCreatedStatusLiteral, AgentCreatedStatusPayload, AgentDirectoryResponseEntry,
    AgentMetricTone as WireMetricTone, AgentPageInfo, AgentPermissionRequestPayload,
    AgentPermissionResolvedPayload, AgentPermissionResponse as AgentPermissionResponsePayload,
    AgentSnapshot, AgentStatus, AgentStatusPayload, AgentStreamEvent, AgentStreamPayload,
    AgentTimelineItem, AgentTimelineListPromptsRequestPayload, AgentTimelineSearchRequestPayload,
    AgentUpdatePayload, CancelAgentResponsePayload, CreateAgentWorktreeTarget,
    FetchAgentResponsePayload, FetchAgentTimelineRequestPayload, FetchAgentsRequestPayload,
    FetchAgentsResponsePayload, NonEmptyString, OptionalNullable, QueuedDeliveryStatus,
    RequiredNullable, SendAgentMessageRequestPayload, SendAgentMessageResponsePayload,
    SessionEventSubscription, SessionEventsSetSubscriptionRequestPayload,
    SessionEventsSetSubscriptionResponsePayload, SessionInboundMessage, SessionOutboundMessage,
    SetAgentTimelineSubscriptionRequestPayload, SetAgentTimelineSubscriptionResponsePayload,
    TimelineFreshness, WaitForFinishRequestPayload, WorktreeAction,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use super::workspace::worktree as workspace_worktree;
use super::workspace::{WorkspaceAgentReceipt, WorkspaceUpdatePublisher};
use crate::router::{OutboundSender, OwnedSubscriptionIds, SessionContext, iso8601_utc_now};
use crate::services::access::grant::Needs;

/// Upstream `delivery.begin("timelines", ...)` family (also the legacy slot).
const TIMELINES_SUBSCRIPTION_FAMILY: &str = "timelines";
/// Upstream `delivery.begin("events", ...)` family (also the legacy slot).
const EVENTS_SUBSCRIPTION_FAMILY: &str = "events";

/// Upstream launches every Claude query with `includePartialMessages: true`
/// (packages/server/src/server/agent/providers/claude/agent.ts:4300), which the SDK passes to
/// the CLI as `--include-partial-messages`. Without it the real CLI emits no `stream_event`
/// frames and assistant text only arrives once a message is complete.
const CLAUDE_INCLUDE_PARTIAL_MESSAGES: bool = true;
/// Upstream `delivery.begin("agents", ...)` family (also the legacy slot).
const AGENTS_SUBSCRIPTION_FAMILY: &str = "agents";

/// Upstream's classification of a failed resume (session.ts:5458 and 5497: `agent_resume_failed`).
const AGENT_RESUME_FAILED_CODE: &str = "agent_resume_failed";

/// Client-facing prefix for resume failures, matching upstream's
/// `Failed to resume agent: ${message}` (session.ts:5505).
const AGENT_RESUME_FAILED_PREFIX: &str = "Failed to resume agent:";

pub(crate) enum AgentRequest {
    Create(Box<AgentCreateRequest>),
    LegacyCreate(Box<AgentCreateRequest>),
    Fetch {
        request_id: String,
        agent_id: String,
    },
    FetchList(Box<FetchAgentsRequestPayload>),
    QueueSync(Box<paseo_protocol::AgentQueueSyncRequestPayload>),
    QueueWithdraw(Box<paseo_protocol::AgentQueueWithdrawRequestPayload>),
    QueuePromote(Box<paseo_protocol::AgentQueuePromoteRequestPayload>),
    Send(Box<SendAgentMessageRequestPayload>),
    Recent(Box<paseo_protocol::FetchRecentProviderSessionsRequestPayload>),
    Import(Box<paseo_protocol::ImportAgentRequestPayload>),
    Resume(Box<paseo_protocol::ResumeAgentRequestPayload>),
    Refresh(Box<paseo_protocol::RefreshAgentRequestPayload>),
    Cancel {
        request_id: Option<String>,
        agent_id: String,
    },
    PermissionResponse {
        agent_id: String,
        request_id: String,
        response: AgentPermissionResponsePayload,
    },
    SetTimelineSubscription(Box<SetAgentTimelineSubscriptionRequestPayload>),
    SetEventsSubscription(Box<SessionEventsSetSubscriptionRequestPayload>),
    FetchTimeline(Box<FetchAgentTimelineRequestPayload>),
    AppendTimeline(Box<paseo_protocol::AgentTimelineAppendRequestPayload>),
    SearchTimeline(Box<AgentTimelineSearchRequestPayload>),
    ListTimelinePrompts(Box<AgentTimelineListPromptsRequestPayload>),
    SwitchProvider(Box<paseo_protocol::AgentProviderSwitchRequestPayload>),
    Rewind {
        request_id: String,
        agent_id: String,
        message_id: String,
        mode: paseo_protocol::AgentRewindMode,
    },
    ForkContext {
        request_id: String,
        agent_id: String,
        boundary_cursor: Option<paseo_protocol::AgentTimelineCursor>,
        boundary_message_id: Option<String>,
    },
    WaitForFinish(Box<WaitForFinishRequestPayload>),
    SetMode(Box<paseo_protocol::SetAgentModeRequestPayload>),
    SetModel(Box<paseo_protocol::SetAgentModelRequestPayload>),
    SetThinking(Box<paseo_protocol::SetAgentThinkingRequestPayload>),
    SetFeature(Box<paseo_protocol::SetAgentFeatureRequestPayload>),
    ConfigApply(Box<paseo_protocol::AgentConfigApplyRequestPayload>),
    ListProviderFeatures(Box<paseo_protocol::ListProviderFeaturesRequestPayload>),
    ListAvailableProviders(Box<paseo_protocol::ListAvailableProvidersRequestPayload>),
    RefreshProvidersSnapshot(Box<paseo_protocol::RefreshProvidersSnapshotRequestPayload>),
    ProvidersSnapshot(Box<paseo_protocol::GetProvidersSnapshotRequestPayload>),
    ProviderControls(Box<paseo_protocol::ProviderControlsListRequestPayload>),
    ListModels(Box<paseo_protocol::ListProviderCatalogRequestPayload>),
    ListModes(Box<paseo_protocol::ListProviderCatalogRequestPayload>),
}

#[derive(Clone, Copy)]
enum AgentCreateReplyKind {
    Modern,
    Legacy,
}

/// How many live sessions a queued send offers its queue to before it takes the message back:
/// the session it found, and one re-resolved after that one stopped without taking the queue.
const QUEUE_HANDOFF_ATTEMPTS: usize = 2;

/// The outcome of loading an agent's live session, shared by every send waiting on that load.
type AgentLoadOutcome = Result<mpsc::Sender<SessionCommand>, AgentResumeError>;

// Refresh callers sharing a restart must also share its pre-dispatch history result.
#[derive(Clone)]
struct CompletedLoad {
    session: AgentLoadOutcome,
    history_diverged: Option<bool>,
}

/// Relaunches a stored agent's provider session (upstream `resumeAgentFromPersistence` /
/// `createAgentFromRecord`). Production uses [`resume_agent_session`].
type AgentResumer = Arc<
    dyn Fn(Arc<AgentServiceInner>, String) -> BoxFuture<'static, AgentLoadOutcome> + Send + Sync,
>;

fn default_agent_resumer() -> AgentResumer {
    Arc::new(|inner, agent_id| {
        Box::pin(async move { resume_agent_session(inner, &agent_id).await })
    })
}

pub(super) struct AgentLaunch {
    pub(super) snapshot: AgentSnapshot,
    pub(super) prompt_started: bool,
    pub(super) run_start: Option<run_start::RunStart>,
}

pub(super) struct AgentLaunchError {
    pub(super) message: String,
    pub(super) code: &'static str,
}

impl From<String> for AgentLaunchError {
    fn from(message: String) -> Self {
        Self {
            message,
            code: "unknown",
        }
    }
}

struct AgentServiceInner {
    paseo_mcp: std::sync::OnceLock<super::paseo_tools::ToolContext>,
    daemon_config: Option<super::daemon_config::DaemonConfigStore>,
    usage: Option<super::usage::UsageService>,
    /// Takes the account usage agents report, for the plugin usage sources.
    account_usage: std::sync::OnceLock<AccountUsageSender>,
    attention: std::sync::OnceLock<attention::Delivery>,
    paseo_home: PathBuf,
    claude_executable: Option<PathBuf>,
    storage: AgentStorage,
    projects: ProjectRegistry,
    workspaces: WorkspaceRegistry,
    /// Publishes newly registered workspaces and agent state changes.
    workspace_updates: WorkspaceUpdatePublisher,
    // Serialize publication through outbound enqueue, without holding state during I/O.
    directory_publication: Mutex<()>,
    state: Mutex<AgentServiceState>,
    finish_store: finish_store::Store,
    /// Agents whose work changed and have to be published again.
    work_changes: work::Changes,
    sessions: Mutex<HashMap<String, AgentSessionHandle>>,
    resume: AgentResumer,
    next_session_generation: AtomicU64,
    idle_cleanup: idle_runtime_cleanup::Worker,
    /// Bumped whenever an agent's record changes (every agent upsert) or a row leaves or is
    /// held in its message queue, so waits on an agent's state (`wait_for_finish_request`)
    /// re-check it.
    agent_changes: watch::Sender<u64>,
    // The schedule runner owns an AgentService, so the archive hook must be weak.
    schedules: std::sync::OnceLock<Weak<ScheduleService>>,
    /// Admission, retry and startup recovery hold a [`QueueClaim`] until hand-off ends.
    /// A plain mutex lets the claim wake waiters even when its task is aborted.
    claimed_queues: std::sync::Mutex<HashMap<String, usize>>,
    queue_sync: queue_sync::QueueCollections,
    claude_discovery: catalog::DiscoveryCache,
    claude_versions: config::VersionCache,
    availability: catalog::AvailabilityCache,
    snapshots: provider_snapshot::SnapshotManager,
    instances: provider_instances::ProviderInstances,
    executions: executions::Executions,
    /// Plugin providers registered by enabled server plugins (weak to avoid a cycle).
    plugin: std::sync::OnceLock<std::sync::Weak<super::PluginService>>,
    /// Creations and background queue resumes can outlive the requesting connection.
    /// Teardown drains both before releasing the daemon home.
    creations: std::sync::Mutex<CreationTasks>,
    /// How long an interrupt waits for Claude's control response, in milliseconds
    /// (default [`INTERRUPT_SESSION_TIMEOUT`]; overridable by tests).
    interrupt_session_timeout_ms: AtomicU64,
    /// Test-only pause point before a withdrawn turn's cancellation report is persisted.
    before_cancel_withdrawn_turns: std::sync::Mutex<Option<BeforeCancelWithdrawnTurnsHook>>,
    #[cfg(test)]
    subscription_hooks: SubscriptionTestHooks,
}

/// Daemon-owned creation and queue recovery tasks drained together at teardown.
#[derive(Default)]
struct CreationTasks {
    /// Teardown began: no more launches.
    closed: bool,
    tasks: JoinSet<()>,
}

/// A test-only pause point: each call returns a future the request awaits there.
#[cfg(test)]
type SubscriptionTestHook = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// A test-only pause point before `cancel_withdrawn_turns` persists a withdrawn turn's
/// cancellation report; `None` in production.
pub(crate) type BeforeCancelWithdrawnTurnsHook =
    Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Pause points in directory subscription setup, so tests can interleave other work (or an
/// abort) at an exact await.
#[cfg(test)]
#[derive(Default)]
struct SubscriptionTestHooks {
    /// After the bootstrap snapshot is read and before `fetch_agents_response` is sent.
    before_bootstrap_response: std::sync::Mutex<Option<SubscriptionTestHook>>,
    /// Where a legacy subscription awaits the teardown of the subscription it displaced.
    before_displaced_release: std::sync::Mutex<Option<SubscriptionTestHook>>,
    /// Each time a `wait_for_finish_request` finds the agent unsettled, before it waits for
    /// the next change.
    wait_for_finish_unsettled: std::sync::Mutex<Option<SubscriptionTestHook>>,
    /// Where a `wait_for_finish_request` that still waits for admitted rows to dispatch has
    /// read the agent for its checkpoint, before it lists the queue.
    wait_for_finish_before_queue_read: std::sync::Mutex<Option<SubscriptionTestHook>>,
    /// Between a `wait_for_finish_request`'s two reads of the agent's state: its session
    /// and its snapshot.
    wait_for_finish_between_reads: std::sync::Mutex<Option<SubscriptionTestHook>>,
}

#[cfg(test)]
impl SubscriptionTestHooks {
    async fn run(slot: &std::sync::Mutex<Option<SubscriptionTestHook>>) {
        let hook = slot.lock().expect("test hook mutex poisoned").clone();
        if let Some(hook) = hook {
            hook().await;
        }
    }
}

impl AgentServiceInner {
    async fn append_system_prompt(&self) -> Option<String> {
        match &self.daemon_config {
            Some(store) => store.append_system_prompt().await,
            None => None,
        }
    }

    fn interrupt_session_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.interrupt_session_timeout_ms.load(Ordering::Relaxed))
    }
}

impl Drop for AgentServiceInner {
    fn drop(&mut self) {
        for session in self.sessions.get_mut().values() {
            session.join.abort();
        }
    }
}

/// Observations by agent id.
pub(crate) type AccountUsageSender =
    mpsc::UnboundedSender<(String, paseo_agent::providers::ObservedAccountUsage)>;

/// Upstream `AgentUsageSession`.
pub(crate) struct AgentUsageScope {
    generation: u64,
    pub(crate) provider: String,
    pub(crate) model: Option<String>,
    /// The environment the session was launched with.
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) launch: UsageLaunch,
}

/// The command of upstream `buildProviderUsageLaunch`; its env travels beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UsageLaunch {
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
}

/// Upstream `ProviderUsageEnvironment`: an enabled provider with its own env or command, whose
/// login host usage discovery looks for.
#[derive(Clone, Debug)]
pub(crate) struct ProviderUsageEnvironment {
    /// The base provider of a derived one, or its own id.
    pub(crate) provider: String,
    pub(crate) label: String,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) configured_env_keys: Vec<String>,
    pub(crate) launch: UsageLaunch,
}

/// Whether the user gave the provider, or the one it derives from, its own command.
fn configures_command(
    overrides: &BTreeMap<String, paseo_core::config::ProviderOverride>,
    resolved: &ResolvedProviderConfig,
) -> bool {
    [Some(resolved.id.as_str()), resolved.derived_from.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|id| overrides.get(id))
        .any(|provider| provider.command.as_ref().is_some_and(|c| !c.is_empty()))
}

fn usage_launch(
    overrides: &BTreeMap<String, paseo_core::config::ProviderOverride>,
    resolved: &ResolvedProviderConfig,
) -> UsageLaunch {
    // Paseo's own arguments, such as Codex's `app-server`, are not the user's. ACP commands
    // include theirs.
    let own_args = matches!(
        resolved.kind,
        ProviderKind::Claude
            | ProviderKind::Codex
            | ProviderKind::OpenCode
            | ProviderKind::Pi
            | ProviderKind::Omp
    ) && !configures_command(overrides, resolved);
    UsageLaunch {
        command: resolved.program().unwrap_or_default().to_owned(),
        args: if own_args {
            Vec::new()
        } else {
            resolved.args().to_vec()
        },
    }
}

impl AgentUsageScope {
    /// Upstream `agentSessionIdentity`.
    pub(crate) fn identity(&self) -> String {
        format!(
            "{}\0{}\0{}",
            self.generation,
            self.provider,
            self.model.as_deref().unwrap_or_default()
        )
    }
}

struct AgentSessionHandle {
    /// Set only while the actor is waiting for input with an idle provider.
    idle: Arc<std::sync::atomic::AtomicBool>,
    uses_daemon_login: bool,
    commands: mpsc::Sender<SessionCommand>,
    join: JoinHandle<()>,
    /// Identifies this session among the agent's successive sessions, so a stopped session's
    /// teardown only ever removes its own handle.
    generation: u64,
    /// Turns true once the session's teardown (terminal status, handle removal) is done.
    torn_down: watch::Receiver<bool>,
}

/// What a session actor did with a queue flush it was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum QueueFlushOutcome {
    /// The live actor owns the queue: it dispatched the next message, or the queue is waiting
    /// for the running turn, held, or already being dispatched.
    Owned,
    /// The actor could not take ownership of this dispatch.
    DispatchFailed(String),
}

struct DispatchBoundary {
    ready: oneshot::Sender<()>,
    proceed: oneshot::Receiver<Result<(), String>>,
}

#[derive(Clone, Copy)]
enum DirectDelivery {
    Client(AgentActiveTurnBehavior),
    Background,
    RestartRecovery,
}

enum SessionCommand {
    Rewind {
        message_id: String,
        mode: paseo_protocol::AgentRewindMode,
        respond: oneshot::Sender<Result<(), String>>,
    },
    StopTask {
        item_id: String,
        stop_token: String,
        respond: oneshot::Sender<Result<(), String>>,
    },
    Retire(Option<Box<idle_runtime_cleanup::Request>>),
    SendPrompt {
        prompt: Box<prompt::AgentPrompt>,
        delivery: DirectDelivery,
        session_mode: Option<String>,
        queue_stop_generation: u64,
        before_dispatch: Option<DispatchBoundary>,
        caller: Option<Box<Caller>>,
        respond: oneshot::Sender<Result<Option<run_start::RunStart>, String>>,
    },
    /// Dispatch what the queue holds; the actor answers once it has taken the queue.
    FlushPersistedQueue,
    FlushQueue {
        done: oneshot::Sender<QueueFlushOutcome>,
    },
    Refresh {
        respond: oneshot::Sender<Result<bool, String>>,
    },
    Interrupt {
        respond: oneshot::Sender<Result<bool, String>>,
    },
    Permission {
        request_id: String,
        response: AgentPermissionResponsePayload,
        caller: Option<Box<Caller>>,
        respond: oneshot::Sender<Result<(), String>>,
    },
    /// Apply config changes to the live session, in order, then store the change and mark a
    /// relaunch it needs, all before the actor takes its next command or event (so no prompt
    /// can be dispatched on the old process in between).
    Configure {
        actions: Vec<config::LiveConfigAction>,
        change: config::RecordChange,
        respond: oneshot::Sender<Result<(), String>>,
    },
}

enum AutoArchiveTarget {
    Agent,
    Worktree(String),
}

#[derive(Default)]
struct AgentServiceState {
    restarting: HashSet<String>,
    peer_windows: peer_window::PeerWindows,
    children: children::Children,
    // Managed-agent usage survives provider teardown, but is not written to disk.
    last_usage: HashMap<String, paseo_protocol::AgentUsage>,
    // One-shot registrations survive a provider relaunch, but not daemon restart.
    auto_archive: HashMap<String, AutoArchiveTarget>,
    finish_subscriptions: messaging::FinishSubscriptions,
    subscribers: HashMap<String, AgentSubscriber>,
    observers: HashMap<u64, AgentStreamObserver>,
    agent_event_connections: HashMap<u64, AgentEventConnection>,
    /// Sources owning timeline or event subscriptions, by connection id.
    delivery_connections: HashMap<u64, SessionContext>,
    live: HashMap<String, LiveAgentState>,
    message_receipt_locks: HashMap<String, Arc<Mutex<()>>>,
    direct_message_claims: HashMap<String, DirectMessageClaim>,
    /// Upstream `pendingAgentInitializations` (agent-loading.ts:111): the load in flight for an
    /// agent, whose outcome (success or failure) every send already waiting on it receives.
    pending_loads: HashMap<String, Arc<watch::Sender<Option<CompletedLoad>>>>,
    /// Queued messages whose hand-off to a live session is in flight, by receipt key. A
    /// repeated send of the message shares the hand-off's outcome instead of starting its own.
    queued_handoffs: HashMap<String, QueuedHandoff>,
    /// Only sessions that requested this receipt can observe its dispatch error.
    queue_listeners: HashMap<String, HashMap<u64, oneshot::Sender<&'static str>>>,
    /// A provider submission or permanent discard whose SQLite cleanup failed.
    settled_queue_rows: HashSet<(String, Utf16Text)>,
    /// If SQLite cannot persist a hold, live flushes and waits still honor it.
    unpersisted_holds: HashSet<String>,
    /// How often each agent's queue was stopped, by agent id (upstream counts stops in the
    /// recipient's inbox, delivery.ts:1134). It outlives the agent's provider sessions, so a
    /// replacement session does not reset it.
    queue_stop_generations: HashMap<String, u64>,
    /// Agents whose submitted queue batch is awaiting the provider's run start. Upstream
    /// `delivery.ts` serializes dispatches per recipient: the next flush waits until the
    /// outcome of the in-flight batch is known.
    queued_dispatches_in_flight: HashMap<String, QueuedDispatchInFlight>,
}

/// What a queued message's hand-off settled as: accepted once a live session took the queue.
type QueuedHandoffOutcome = Result<(), SendAgentError>;

struct QueuedHandoff {
    fingerprint: String,
    /// Published once the hand-off settles. The send running the hand-off owns the sender, so
    /// a hand-off that ends without settling closes the channel instead of stranding waiters.
    outcome: Weak<watch::Sender<Option<QueuedHandoffOutcome>>>,
    /// Set by the session actor once it has submitted the message to the provider: a row that
    /// left the queue counts as delivered only with this receipt.
    disposition: Option<PromptDisposition>,
    /// Set by the session actor when it discarded the message because its prompt could not be
    /// resolved: the hand-off is rejected with this error.
    discarded: Option<String>,
    /// The actor may fail between the SQLite insert and listener registration.
    dispatch_failure: Option<&'static str>,
}

#[derive(Clone, Copy)]
struct AgentPermissionEventAccess {
    request: bool,
    resolution: bool,
}

struct AgentSubscriber {
    source: SessionContext,
    updates: OutboundSender,
    connection_id: u64,
    /// Subscription id the client sees on every `agent_update`.
    response_id: String,
    outbound: OutboundSender,
    permission_access: AgentPermissionEventAccess,
    /// Whether the directory subscriber also stands in for upstream's implicit delivery.
    implicit: ImplicitAgentDelivery,
    filter: Arc<DirectoryFilter>,
    sync_generation: Option<String>,
    last_sequence: u64,
    /// A paginated snapshot may omit agents the client already holds.
    delivered: Option<HashSet<String>>,
    /// `Some` until the subscription's `fetch_agents_response` is sent: the `agent_update`s
    /// produced meanwhile wait here, latest per agent, so none reaches the client before the
    /// snapshot (upstream `isBootstrapping` / `pendingUpdatesByAgentId`).
    bootstrap: Option<Vec<PendingAgentUpdate>>,
}

/// An `agent_update` held back while its subscription bootstraps.
struct PendingAgentUpdate {
    seq: Option<u64>,
    agent_id: String,
    deleted: bool,
    /// Removals don't carry an agent snapshot.
    updated_at: Option<String>,
    frame: String,
}

impl PendingAgentUpdate {
    /// Filter exits only affect prior recipients. Permanent deletion goes to everyone.
    fn track(&self, delivered: &mut Option<HashSet<String>>) -> bool {
        let Some(ids) = delivered else { return true };
        if self.updated_at.is_none() {
            return ids.remove(&self.agent_id) || self.deleted;
        }
        ids.insert(self.agent_id.clone());
        true
    }
}

struct AgentStreamObserver {
    outbound: OutboundSender,
    permission_access: AgentPermissionEventAccess,
    implicit: ImplicitAgentDelivery,
    agent_ids: HashSet<String>,
}

struct AgentEventConnection {
    implicit: ImplicitAgentDelivery,
    outbound: OutboundSender,
    permission_access: AgentPermissionEventAccess,
}

#[derive(Default)]
struct LiveAgentState {
    effective_options: paseo_protocol::ProviderOptions,
    // A provider can observe a queued prompt before its timeline row is committed.
    queue_publication: Arc<Mutex<()>>,
    slash_commands: Vec<paseo_protocol::AgentSlashCommand>,
    capabilities: Option<AgentCapabilityFlags>,
    /// The provider takes no message into a running turn.
    cannot_steer: bool,
    active_turn: Option<AgentActiveTurn>,
    // New-agent schedules dispatch the first turn. Preserve its outcome even
    // if a queued successor finishes before the schedule waiter resumes.
    first_turn_canceled: Option<bool>,
    // The Claude init frame can omit the prompt id even when the result includes it.
    // Keep submission order when a successor is dispatched before the previous result.
    pending_turn_ids: VecDeque<String>,
    // Waiters for the run a direct prompt opens (upstream `waitForAgentRunStart`).
    run_start_waiters: run_start::RunStartWaiters,
    // Claude can name a steer as the primary ID of a merged result.
    steer_origins: HashMap<String, String>,
    // Distinct assistant turn IDs in order of their latest timeline event.
    reply_turns: Vec<String>,
    pending_permissions: BTreeMap<String, paseo_protocol::AgentPermissionRequest>,
    /// The request plugins are deciding on. It is not pending for a person yet.
    held_permission: Option<String>,
    /// Who caused the running turn. `None` is the daemon.
    turn_caller: Option<Caller>,
    /// The turn a new prompt interrupted and who caused it, until that turn reports its end.
    replaced_turn: Option<(String, Option<Caller>)>,
    /// Who answered a permission request that the provider has not resolved yet.
    permission_callers: HashMap<String, Caller>,
    internal: bool,
    reopen_queue_on_turn_started: bool,
    queued_successor_turns: BTreeSet<String>,
    /// The session generation this state belongs to.
    session_generation: u64,
    runtime_opened_at: i64,
    /// A config change needs the Claude process relaunched before the next prompt (upstream
    /// `queryRestartNeeded`).
    restart_needed: bool,
    background: background::Inventory,
    mode: Option<RequiredNullable<String>>,
    modes: Vec<paseo_protocol::AgentMode>,
}

impl LiveAgentState {
    /// The prompts a started run consumed: the turn it names, every earlier prompt still
    /// awaiting its start (the provider keeps stdin submission order and can merge them into
    /// one run tagged with a later prompt id), and the turns a steer was steered into.
    fn run_start_turns(&self, primary: &str) -> Vec<String> {
        fn push_unique(turns: &mut Vec<String>, turn: &str) {
            if !turns.iter().any(|known| known == turn) {
                turns.push(turn.to_owned());
            }
        }
        let mut turns = Vec::new();
        push_unique(&mut turns, primary);
        if let Some(position) = self
            .pending_turn_ids
            .iter()
            .position(|pending| pending == primary)
        {
            for pending in self.pending_turn_ids.iter().take(position + 1) {
                push_unique(&mut turns, pending);
            }
        }
        let mut index = 0;
        while index < turns.len() {
            let turn = turns[index].clone();
            index += 1;
            if let Some(origin) = self.steer_origins.get(&turn) {
                push_unique(&mut turns, origin);
            }
            for (steer, origin) in &self.steer_origins {
                if origin == &turn {
                    push_unique(&mut turns, steer);
                }
            }
        }
        turns
    }
}

impl Clone for LiveAgentState {
    fn clone(&self) -> Self {
        Self {
            effective_options: self.effective_options.clone(),
            queue_publication: self.queue_publication.clone(),
            slash_commands: self.slash_commands.clone(),
            capabilities: self.capabilities.clone(),
            cannot_steer: self.cannot_steer,
            active_turn: self.active_turn.clone(),
            first_turn_canceled: self.first_turn_canceled,
            pending_turn_ids: self.pending_turn_ids.clone(),
            // Snapshots never carry live waiters.
            run_start_waiters: run_start::RunStartWaiters::default(),
            steer_origins: self.steer_origins.clone(),
            reply_turns: self.reply_turns.clone(),
            pending_permissions: self.pending_permissions.clone(),
            held_permission: self.held_permission.clone(),
            turn_caller: self.turn_caller.clone(),
            replaced_turn: self.replaced_turn.clone(),
            permission_callers: self.permission_callers.clone(),
            internal: self.internal,
            reopen_queue_on_turn_started: self.reopen_queue_on_turn_started,
            queued_successor_turns: self.queued_successor_turns.clone(),
            session_generation: self.session_generation,
            runtime_opened_at: self.runtime_opened_at,
            restart_needed: self.restart_needed,
            background: self.background.clone(),
            mode: self.mode.clone(),
            modes: self.modes.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct AgentService {
    inner: Arc<AgentServiceInner>,
}

impl AgentService {
    pub(crate) fn set_account_usage_sender(&self, sender: AccountUsageSender) {
        let _ = self.inner.account_usage.set(sender);
    }

    pub(crate) fn plugins(&self) -> Option<Arc<super::PluginService>> {
        self.inner.plugin.get()?.upgrade()
    }

    pub(crate) fn attach_plugin(&self, plugin: std::sync::Weak<super::PluginService>) {
        let _ = self.inner.plugin.set(plugin);
    }

    /// Test-only override of the interrupt response timeout, so integration tests do not
    /// wait [`INTERRUPT_SESSION_TIMEOUT`] for a Claude that never answers.
    pub(crate) fn set_interrupt_session_timeout(&self, timeout: std::time::Duration) {
        self.inner.interrupt_session_timeout_ms.store(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Test-only pause point before withdrawn turns' cancellation reports are persisted.
    pub(crate) fn set_before_cancel_withdrawn_turns_hook(
        &self,
        hook: Option<BeforeCancelWithdrawnTurnsHook>,
    ) {
        *self
            .inner
            .before_cancel_withdrawn_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    // Never execute configured commands or include provider errors, env, or agent text.
    pub(super) async fn diagnostic_summary(&self) -> String {
        let availability = match claude_provider(&self.inner).await {
            Ok(provider) if provider.enabled == Some(false) => "disabled",
            Ok(provider) => match resolve_claude_launch(&self.inner, &provider, None) {
                Ok(launch) => {
                    if tokio::task::spawn_blocking(move || {
                        ClaudeCliLocator::with_executable(launch.executable)
                            .locate_with_env(&launch.env)
                            .is_ok()
                    })
                    .await
                    .unwrap_or(false)
                    {
                        "available"
                    } else {
                        "unavailable"
                    }
                }
                Err(_) => "invalid command",
            },
            Err(_) => "unknown",
        };
        let agents = match load_agent_records(self.inner.clone()).await {
            Ok(records) => {
                let mut counts = BTreeMap::new();
                for record in &records {
                    let provider = match record.provider.as_str() {
                        "claude" | "codex" | "opencode" | "gemini" => record.provider.as_str(),
                        _ => "other",
                    };
                    let status = wire_status_name(wire_status(record.last_status));
                    *counts.entry((provider, status)).or_insert(0usize) += 1;
                }
                let mut lines = vec![format!("Stored agents: {}", records.len())];
                for ((provider, status), count) in counts {
                    lines.push(format!("  {provider} / {status}: {count}"));
                }
                lines.join("\n")
            }
            Err(_) => "Stored agents: unknown".into(),
        };
        format!("{agents}\nProviders (CLI discovery)\n  claude: {availability}")
    }

    pub(crate) fn new(
        paseo_home: PathBuf,
        registries: &SharedRegistries,
        workspace_updates: WorkspaceUpdatePublisher,
        usage: super::usage::UsageService,
        daemon_config: super::daemon_config::DaemonConfigStore,
    ) -> Self {
        Self::with_claude_executable(
            paseo_home,
            registries,
            workspace_updates,
            None,
            usage,
            daemon_config,
        )
    }

    /// Test/daemon-internal override used when a caller must select a deterministic
    /// Claude-compatible executable without changing daemon public configuration.
    #[allow(dead_code)]
    pub(crate) fn with_claude_executable(
        paseo_home: PathBuf,
        registries: &SharedRegistries,
        workspace_updates: WorkspaceUpdatePublisher,
        claude_executable: Option<PathBuf>,
        usage: super::usage::UsageService,
        daemon_config: super::daemon_config::DaemonConfigStore,
    ) -> Self {
        let storage = workspace_updates.agent_storage();
        let merge_enabled = daemon_config.archive_after_merge.clone();
        let cleanup_enabled = daemon_config.idle_runtime_cleanup.clone();
        let instances = provider_instances::ProviderInstances::new(&paseo_home);
        let service = Self {
            inner: Arc::new(AgentServiceInner {
                daemon_config: Some(daemon_config),
                usage: Some(usage),
                attention: Default::default(),
                storage,
                projects: registries.projects.clone(),
                workspaces: registries.workspaces.clone(),
                workspace_updates,
                paseo_home,
                claude_executable,
                directory_publication: Mutex::new(()),
                state: Mutex::new(AgentServiceState::default()),
                sessions: Mutex::new(HashMap::new()),
                resume: default_agent_resumer(),
                next_session_generation: AtomicU64::new(1),
                executions: Default::default(),
                idle_cleanup: Default::default(),
                agent_changes: watch::channel(0).0,
                paseo_mcp: Default::default(),
                account_usage: Default::default(),
                finish_store: Default::default(),
                work_changes: Default::default(),
                schedules: Default::default(),
                claimed_queues: std::sync::Mutex::default(),
                queue_sync: Default::default(),
                claude_discovery: Default::default(),
                claude_versions: Default::default(),
                availability: Default::default(),
                snapshots: Default::default(),
                instances,
                plugin: std::sync::OnceLock::new(),
                creations: std::sync::Mutex::default(),
                interrupt_session_timeout_ms: AtomicU64::new(
                    u64::try_from(INTERRUPT_SESSION_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
                ),
                before_cancel_withdrawn_turns: std::sync::Mutex::default(),
                #[cfg(test)]
                subscription_hooks: SubscriptionTestHooks::default(),
            }),
        };
        work::start(&service.inner);
        let weak = Arc::downgrade(&service.inner);
        service
            .inner
            .workspace_updates
            .git_runtime()
            .install_merge_archive(merge_enabled, registries.workspaces.clone(), move || {
                let inner = weak.upgrade()?;
                Some((inner.workspace_updates.clone(), Self { inner }))
            });
        // Scheduled creation has only the publisher. Avoid a strong cycle back to agents.
        let weak = Arc::downgrade(&service.inner);
        service
            .inner
            .idle_cleanup
            .start(weak.clone(), cleanup_enabled);
        service
            .inner
            .workspace_updates
            .set_naming_launch(Box::new(move |cwd, env, selection| {
                let weak = weak.clone();
                Box::pin(async move {
                    let inner = weak.upgrade().ok_or("Agent service closed")?;
                    let blocking_inner = inner.clone();
                    let (spec, host, config, provider) = tokio::task::spawn_blocking(move || {
                        let config = read_persisted_config(&blocking_inner.paseo_home, true)
                            .map_err(|e| e.to_string())?
                            .agents
                            .unwrap_or_default();
                        let provider = config
                            .providers
                            .as_ref()
                            .and_then(|providers| providers.get("claude"))
                            .cloned()
                            .unwrap_or_default();
                        let launch =
                            resolve_claude_launch(&blocking_inner, &provider, env.as_ref())?;
                        let host = config
                            .metadata_generation
                            .as_ref()
                            .and_then(|metadata| metadata.instructions.clone());
                        Ok::<_, String>((
                            paseo_agent::StructuredGenerationSpec {
                                executable: launch.executable,
                                command_args: launch.args,
                                env: launch.env,
                                cwd,
                            },
                            host,
                            config,
                            provider,
                        ))
                    })
                    .await
                    .map_err(|error| error.to_string())??;
                    let models = catalog::generation_models(&inner, &provider).await;
                    let selection = selection
                        .as_ref()
                        .and_then(super::structured_generation::GenerationSelection::candidate);
                    let candidates = super::structured_generation::resolve_generation_candidates(
                        &config,
                        &models,
                        selection.as_ref(),
                    );
                    Ok((spec, host, candidates))
                })
            }));
        service
    }

    /// Only an open Claude session using the daemon login has a report scope.
    pub(crate) async fn usage_session(&self, id: &str) -> Result<Option<u64>, String> {
        if let Some(session) = self.inner.sessions.lock().await.get(id) {
            return Ok((session.uses_daemon_login && !session.commands.is_closed())
                .then_some(session.generation));
        }
        if agent_exists(self.inner.clone(), id.to_owned()).await? {
            Ok(None)
        } else {
            Err(format!("Unknown agent: {id}"))
        }
    }

    /// Where an open session reads its usage from, for plugin usage sources. `None` without a
    /// session, or when its provider has no usage of its own (upstream `usageSession`).
    pub(crate) async fn usage_scope(&self, id: &str) -> Option<AgentUsageScope> {
        let generation = {
            let sessions = self.inner.sessions.lock().await;
            let session = sessions.get(id)?;
            (!session.commands.is_closed()).then_some(session.generation)?
        };
        let record = lookup_agent_record(&self.inner, id).await.ok()??;
        let (overrides, registry, plugins) = self.usage_providers().await.ok()?;
        let model = record
            .runtime_info
            .as_ref()
            .and_then(|runtime| runtime.model.as_option().cloned())
            .or_else(|| {
                let config = record.config.as_option();
                config.and_then(|config| config.model.as_option().cloned())
            });
        let mut plugins = plugins.into_iter();
        if let Some(plugin) = plugins.find(|plugin| plugin.config.id == record.provider) {
            let mut usage = self.plugin_usage_environment(&plugin).await?;
            if usage.launch.command.is_empty() {
                return None;
            }
            usage.env.extend(record.launch_env.unwrap_or_default());
            return Some(AgentUsageScope {
                generation,
                provider: usage.provider,
                model,
                env: usage.env,
                launch: usage.launch,
            });
        }
        let resolved = registry
            .into_iter()
            .find(|provider| provider.id == record.provider)?;
        let launch = usage_launch(&overrides, &resolved);
        let base = resolved.derived_from.as_deref().unwrap_or(&resolved.id);
        let provider = match resolved.kind {
            ProviderKind::Claude
            | ProviderKind::Codex
            | ProviderKind::OpenCode
            | ProviderKind::Pi
            | ProviderKind::Omp => resolved.kind.as_str(),
            ProviderKind::GenericAcp if base == "cursor" => "cursor",
            ProviderKind::Copilot
            | ProviderKind::Antigravity
            | ProviderKind::Muse
            | ProviderKind::GenericAcp
            | ProviderKind::Plugin => return None,
        };
        // Resolved again as a launch would, so the session never keeps a copy of credentials.
        let mut env = if resolved.kind == ProviderKind::Claude {
            claude_provider_for(&self.inner, &record.provider)
                .await
                .ok()?
                .env
                .unwrap_or_default()
        } else {
            resolved.env
        };
        env.extend(record.launch_env.clone().unwrap_or_default());
        Some(AgentUsageScope {
            generation,
            provider: provider.to_owned(),
            model,
            env: paseo_agent::login_shell::launch_env(env),
            launch,
        })
    }

    async fn usage_providers(
        &self,
    ) -> Result<
        (
            BTreeMap<String, paseo_core::config::ProviderOverride>,
            Vec<ResolvedProviderConfig>,
            Vec<PluginProvider>,
        ),
        String,
    > {
        let home = self.inner.paseo_home.clone();
        let overrides = tokio::task::spawn_blocking(move || read_provider_overrides(&home))
            .await
            .map_err(|error| format!("config read task failed: {error}"))??;
        let (registry, plugins) = all_providers(&self.inner).await?;
        Ok((overrides, registry, plugins))
    }

    /// Upstream `listProviderEnvironments`.
    pub(crate) async fn provider_usage_environments(&self) -> Vec<ProviderUsageEnvironment> {
        let (overrides, registry, plugins) = match self.usage_providers().await {
            Ok(providers) => providers,
            Err(error) => {
                eprintln!("usage discovery cannot read the providers: {error}");
                return Vec::new();
            }
        };
        let plugins = self.plugin_usage_environments(&overrides, plugins).await;
        registry
            .into_iter()
            .filter(|provider| {
                provider.enabled
                    && (!provider.env.is_empty() || configures_command(&overrides, provider))
            })
            .map(|provider| ProviderUsageEnvironment {
                launch: usage_launch(&overrides, &provider),
                configured_env_keys: provider.env.keys().cloned().collect(),
                env: paseo_agent::login_shell::launch_env(provider.env),
                provider: provider.derived_from.unwrap_or(provider.id),
                label: provider.label,
            })
            .chain(plugins)
            .collect()
    }

    /// Upstream `isProviderActiveForUsage` for every provider at once: the ids that are enabled
    /// and installed, with the providers they derive from. `None` when that cannot be told.
    pub(crate) async fn active_usage_providers(&self) -> Option<BTreeSet<String>> {
        // A plugin's provider is registered only while the plugin runs.
        let (registry, plugins) = all_providers(&self.inner).await.ok()?;
        tokio::task::spawn_blocking(move || {
            registry
                .into_iter()
                .filter(|provider| {
                    provider.enabled
                        && provider.program().is_some_and(|program| {
                            locate_executable(Path::new(program), &provider.env).is_ok()
                        })
                })
                .flat_map(|provider| [Some(provider.id), provider.derived_from])
                .flatten()
                .chain(plugins.into_iter().map(|plugin| plugin.config.id))
                .collect()
        })
        .await
        .ok()
    }

    /// Whether `agent_id` has a live provider session (upstream
    /// `agentManager.getAgent(id) !== null`).
    pub(crate) async fn has_live_agent(&self, agent_id: &str) -> bool {
        self.inner.sessions.lock().await.contains_key(agent_id)
    }

    /// Upstream `getFocusedAgentSelectionForCwd`: the agent's provider, model
    /// and thinking option, only when the agent exists and its cwd equals
    /// `cwd`. Runtime values take precedence over the configured ones.
    pub(crate) async fn generation_selection_for_agent(
        &self,
        agent_id: &str,
        cwd: &str,
    ) -> Option<super::structured_generation::GenerationSelection> {
        let record = lookup_agent_record(&self.inner, agent_id).await.ok()??;
        focused_agent_selection(Some(&record), cwd)
    }

    /// Selection for this connection's latest client heartbeat.
    pub(crate) async fn focused_generation_selection(
        &self,
        ctx: &SessionContext,
        cwd: &str,
    ) -> Option<super::structured_generation::GenerationSelection> {
        let agent_id = ctx.heartbeat()?.focused_agent_id.into_option()?;
        self.generation_selection_for_agent(&agent_id, cwd).await
    }

    pub(crate) async fn list_commands(
        &self,
        request: &paseo_protocol::ListCommandsRequest,
    ) -> Result<Vec<paseo_protocol::AgentSlashCommand>, String> {
        let stored = lookup_agent_record(&self.inner, &request.agent_id).await?;
        let provider = stored.as_ref().map(|record| record.provider.clone());
        let mut commands = self.known_commands(request, stored).await?;
        if let Some(provider) = provider
            && let Ok(Some(provider)) = resolve_provider(&self.inner, &provider).await
            && provider.kind == ProviderKind::Codex
        {
            paseo_agent::providers::refresh_codex_prompts(&provider, &mut commands);
        }
        Ok(commands)
    }

    async fn known_commands(
        &self,
        request: &paseo_protocol::ListCommandsRequest,
        stored: Option<StoredAgentRecord>,
    ) -> Result<Vec<paseo_protocol::AgentSlashCommand>, String> {
        let id = &request.agent_id;
        let cwd = if let Some(record) = stored.filter(|r| r.archived_at.as_option().is_none()) {
            if let Some(live) = self.inner.state.lock().await.live.get(id) {
                return Ok(live.slash_commands.clone());
            }
            if record.provider != "claude" {
                if let Some(commands) = stored_list(record.last_commands.as_ref()) {
                    return Ok(commands);
                }
                ensure_agent_session(self.inner.clone(), id)
                    .await
                    .map_err(|error| error.client_message())?;
                let state = self.inner.state.lock().await;
                let live = state.live.get(id);
                return Ok(live
                    .map(|live| live.slash_commands.clone())
                    .unwrap_or_default());
            }
            // Inspect the project without resuming an inactive conversation.
            PathBuf::from(record.cwd)
        } else if let Some(draft) = &request.draft_config {
            if draft.provider != "claude" {
                return Box::pin(self.list_draft_commands(draft)).await;
            }
            PathBuf::from(expand_tilde(&draft.cwd))
        } else {
            return Err(format!("Agent not found: {id}"));
        };
        self.list_claude_commands("claude", &cwd).await
    }

    async fn list_claude_commands(
        &self,
        provider: &str,
        cwd: &Path,
    ) -> Result<Vec<paseo_protocol::AgentSlashCommand>, String> {
        let settings = claude_provider_for(&self.inner, provider).await?;
        if settings.enabled == Some(false) {
            return Err(format!("Provider '{provider}' is disabled"));
        }
        let launch = resolve_claude_launch(&self.inner, &settings, None)?;
        let launcher = ClaudeCliLauncher::new(launch.executable);
        paseo_agent::discover_claude_commands(&launcher, &launch.args, &launch.env, cwd)
            .await
            .map_err(|e| e.to_string())
    }

    /// The commands the provider offers for the agent being composed. Without a model there is
    /// nothing to open a session with, as upstream.
    async fn list_draft_commands(
        &self,
        draft: &paseo_protocol::ProviderDraftConfig,
    ) -> Result<Vec<paseo_protocol::AgentSlashCommand>, String> {
        let Some(mut provider) = resolve_provider(&self.inner, &draft.provider).await? else {
            return Ok(vec![]);
        };
        if draft.model.is_none() {
            return Ok(vec![]);
        }
        if !provider.enabled {
            return Err(format!("Provider '{}' is disabled", provider.id));
        }
        let cwd = PathBuf::from(expand_tilde(&draft.cwd));
        if provider.kind == ProviderKind::Codex {
            return paseo_agent::providers::list_codex_commands(&provider, &cwd).await;
        }
        if provider.kind == ProviderKind::OpenCode {
            return paseo_agent::providers::list_opencode_commands(&provider, &cwd).await;
        }
        if provider.kind == ProviderKind::Claude {
            return self.list_claude_commands(&provider.id, &cwd).await;
        }
        let (connection, executable) = if provider.kind == ProviderKind::Plugin {
            let connection = connect_plugin_provider(&self.inner, &provider).await?;
            // The connection has the command and its environment.
            provider.command.clear();
            provider.env.clear();
            (Some(connection), PathBuf::new())
        } else {
            let program = provider
                .program()
                .ok_or_else(|| format!("Provider '{}' has empty command", provider.id))?;
            (None, locate_executable(Path::new(program), &provider.env)?)
        };
        let spec = ProviderLaunchSpec {
            args: provider.args().to_vec(),
            provider_id: provider.id,
            label: provider.label,
            kind: provider.kind,
            executable,
            env: provider.env,
            cwd,
            model: draft.model.clone(),
            mode_id: draft.mode_id.clone().or(provider.default_mode_id),
            thinking_option_id: draft.thinking_option_id.clone(),
            system_prompt: None,
            provider_options: provider.options.into_iter().collect(),
            mcp_servers: BTreeMap::new(),
            resume_session_id: None,
            native_handle: None,
            disallowed_tools: Vec::new(),
            tool_policy: None,
            launch_wrap: Vec::new(),
            instruction_receipt: None,
            plugin_instructions: false,
            opencode_service: false,
        };
        let mut commands = match connection {
            Some(connection) => {
                paseo_agent::providers::list_plugin_commands(spec, connection).await?
            }
            None => Box::pin(paseo_agent::providers::list_session_commands(spec)).await?,
        };
        let mut names = HashSet::new();
        commands.retain(|command| names.insert(command.name.clone()));
        Ok(commands)
    }

    pub(crate) async fn register_agent_event_connection(
        &self,
        ctx: &SessionContext,
        send_hello: impl Future<Output = bool>,
    ) -> bool {
        register_after_hello(self.inner.clone(), ctx, send_hello).await
    }

    /// The session has other permissions than when its agent events were set up.
    pub(crate) async fn permissions_changed(&self, ctx: &SessionContext) {
        let access = agent_permission_event_access(ctx);
        let id = ctx.connection_id();
        let mut state = self.inner.state.lock().await;
        if let Some(connection) = state.agent_event_connections.get_mut(&id) {
            connection.permission_access = access;
        }
        if let Some(observer) = state.observers.get_mut(&id) {
            observer.permission_access = access;
        }
        let subscribers = state.subscribers.values_mut();
        for subscriber in subscribers.filter(|own| own.connection_id == id) {
            subscriber.permission_access = access;
        }
    }

    pub(crate) async fn handle(&self, ctx: &SessionContext, message: AgentRequest) {
        register_agent_event_connection(self.inner.clone(), ctx).await;
        match message {
            AgentRequest::Create(payload) => {
                self.handle_create(ctx, *payload, AgentCreateReplyKind::Modern)
                    .await;
            }
            AgentRequest::LegacyCreate(payload) => {
                self.handle_create(ctx, *payload, AgentCreateReplyKind::Legacy)
                    .await;
            }
            AgentRequest::Fetch {
                request_id,
                agent_id,
            } => self.handle_fetch(ctx, request_id, agent_id).await,
            AgentRequest::FetchList(payload) => self.handle_fetch_list(ctx, *payload).await,
            AgentRequest::QueueSync(payload) => self.handle_queue_sync(ctx, *payload).await,
            AgentRequest::QueueWithdraw(payload) => self.handle_queue_withdraw(ctx, *payload).await,
            AgentRequest::QueuePromote(payload) => self.handle_queue_promote(ctx, *payload).await,
            AgentRequest::Send(payload) => self.handle_send(ctx, *payload).await,
            AgentRequest::Recent(payload) => self.handle_recent(ctx, *payload).await,
            AgentRequest::Import(payload) => self.handle_import(ctx, *payload).await,
            AgentRequest::Resume(payload) => self.handle_resume(ctx, *payload).await,
            AgentRequest::Refresh(payload) => self.handle_refresh(ctx, *payload).await,
            AgentRequest::Cancel {
                request_id,
                agent_id,
            } => self.handle_cancel(ctx, request_id, agent_id).await,
            AgentRequest::PermissionResponse {
                agent_id,
                request_id,
                response,
            } => {
                self.handle_permission_response(ctx, agent_id, request_id, response)
                    .await;
            }
            AgentRequest::SetTimelineSubscription(payload) => {
                self.handle_set_timeline_subscription(ctx, *payload).await;
            }
            AgentRequest::SetEventsSubscription(payload) => {
                self.handle_set_events_subscription(ctx, *payload).await;
            }
            AgentRequest::AppendTimeline(payload) => {
                self.handle_append_timeline(ctx, *payload).await;
            }
            AgentRequest::SearchTimeline(payload) => {
                self.handle_search_timeline(ctx, *payload).await;
            }
            AgentRequest::ListTimelinePrompts(payload) => {
                self.handle_list_timeline_prompts(ctx, *payload).await;
            }
            AgentRequest::FetchTimeline(payload) => {
                self.handle_fetch_timeline(ctx, *payload).await;
            }
            AgentRequest::SwitchProvider(payload) => {
                self.handle_provider_switch(ctx, *payload).await;
            }
            AgentRequest::Rewind {
                request_id,
                agent_id,
                message_id,
                mode,
            } => {
                self.handle_rewind(ctx, request_id, agent_id, message_id, mode)
                    .await;
            }
            AgentRequest::ForkContext {
                request_id,
                agent_id,
                boundary_cursor,
                boundary_message_id,
            } => {
                self.handle_fork_context(
                    ctx,
                    request_id,
                    agent_id,
                    boundary_cursor,
                    boundary_message_id,
                )
                .await;
            }
            AgentRequest::WaitForFinish(payload) => {
                self.handle_wait_for_finish(ctx, *payload).await;
            }
            AgentRequest::SetMode(payload) => {
                let payload = *payload;
                let bundle = config::ConfigBundle {
                    mode: Some(payload.mode_id),
                    ..config::ConfigBundle::default()
                };
                self.handle_config(
                    ctx,
                    config::ConfigRequest {
                        kind: config::ConfigRequestKind::Mode,
                        request_id: payload.request_id,
                        agent_id: payload.agent_id,
                        expected_provider: payload.expected_provider,
                        bundle,
                    },
                )
                .await;
            }
            AgentRequest::SetModel(payload) => {
                let payload = *payload;
                let bundle = config::ConfigBundle {
                    model: Some(payload.model_id.into_option()),
                    ..config::ConfigBundle::default()
                };
                self.handle_config(
                    ctx,
                    config::ConfigRequest {
                        kind: config::ConfigRequestKind::Model,
                        request_id: payload.request_id,
                        agent_id: payload.agent_id,
                        expected_provider: payload.expected_provider,
                        bundle,
                    },
                )
                .await;
            }
            AgentRequest::SetThinking(payload) => {
                let payload = *payload;
                let bundle = config::ConfigBundle {
                    thinking: Some(payload.thinking_option_id.into_option()),
                    ..config::ConfigBundle::default()
                };
                self.handle_config(
                    ctx,
                    config::ConfigRequest {
                        kind: config::ConfigRequestKind::Thinking,
                        request_id: payload.request_id,
                        agent_id: payload.agent_id,
                        expected_provider: payload.expected_provider,
                        bundle,
                    },
                )
                .await;
            }
            AgentRequest::SetFeature(payload) => {
                let payload = *payload;
                // COMPAT(featureValues): a feature is a one-key options patch.
                let bundle = config::ConfigBundle {
                    options: BTreeMap::from([(payload.feature_id, payload.value)]),
                    ..config::ConfigBundle::default()
                };
                self.handle_config(
                    ctx,
                    config::ConfigRequest {
                        kind: config::ConfigRequestKind::Feature,
                        request_id: payload.request_id,
                        agent_id: payload.agent_id,
                        expected_provider: payload.expected_provider,
                        bundle,
                    },
                )
                .await;
            }
            AgentRequest::ConfigApply(payload) => {
                let payload = *payload;
                let bundle = config::ConfigBundle::from_apply(payload.config);
                self.handle_config(
                    ctx,
                    config::ConfigRequest {
                        kind: config::ConfigRequestKind::Apply,
                        request_id: payload.request_id,
                        agent_id: payload.agent_id,
                        expected_provider: payload.expected_provider,
                        bundle,
                    },
                )
                .await;
            }
            AgentRequest::ListProviderFeatures(payload) => {
                self.list_provider_features(ctx, *payload).await;
            }
            AgentRequest::ListAvailableProviders(payload) => {
                self.list_available_providers(ctx, *payload).await;
            }
            AgentRequest::RefreshProvidersSnapshot(payload) => {
                self.refresh_providers_snapshot(ctx, *payload).await;
            }
            AgentRequest::ProvidersSnapshot(payload) => {
                self.handle_providers_snapshot(ctx, *payload).await;
            }
            AgentRequest::ProviderControls(payload) => {
                self.handle_provider_controls(ctx, *payload).await;
            }
            AgentRequest::ListModels(payload) => {
                self.handle_list_provider_models(ctx, *payload).await;
            }
            AgentRequest::ListModes(payload) => {
                self.handle_list_provider_modes(ctx, *payload).await;
            }
        }
    }

    async fn handle_create(
        &self,
        ctx: &SessionContext,
        request: AgentCreateRequest,
        reply: AgentCreateReplyKind,
    ) {
        let request_id = request.request_id.clone();
        let validation = match reply {
            AgentCreateReplyKind::Modern => validate_public_create(&request),
            AgentCreateReplyKind::Legacy if request.idempotency_key.is_some() => {
                self.create_keyed(ctx, request).await;
                return;
            }
            AgentCreateReplyKind::Legacy => validate_create_request_supported(&request),
        };
        if let Err(error) = validation {
            self.send_create_error_for_reply(ctx, &request_id, error, reply)
                .await;
            return;
        }

        match reply {
            AgentCreateReplyKind::Modern => {
                if request
                    .agent_id
                    .as_ref()
                    .is_some_and(|id| self.inner.storage.is_delete_fenced(id.as_str()))
                {
                    self.send_create_error(ctx, &request_id, "agent_id_conflict".into())
                        .await;
                    return;
                }
                let progress = (request.subscribe == Some(true)).then(|| ctx.outbound());
                let service = self.clone();
                let publisher = self.inner.workspace_updates.clone();
                let connection = ctx.clone();
                let result = self
                    .run_creation_task(async move {
                        publisher
                            .create_standalone_agent(
                                service,
                                request,
                                progress,
                                None,
                                Some(connection),
                            )
                            .await
                    })
                    .await;
                match result {
                    Ok(creation) => {
                        ctx.send_session(SessionOutboundMessage::AgentCreateResponse {
                            payload: Box::new(AgentCreateResponsePayload {
                                request_id,
                                agent: RequiredNullable::from(creation.agent.clone()),
                                error: creation.error.clone(),
                                creation: Some(creation),
                            }),
                        })
                        .await;
                    }
                    Err(error) => self.send_create_error(ctx, &request_id, error).await,
                }
            }
            AgentCreateReplyKind::Legacy => {
                match self.start_creation(request, None, Some(ctx.clone())).await {
                    Ok(AgentLaunch { snapshot, .. }) => {
                        Self::send_agent_status_reply(
                            ctx,
                            AgentCreatedStatusPayload {
                                status: AgentCreatedStatusLiteral,
                                agent_id: snapshot.id.clone(),
                                request_id,
                                agent: Box::new(snapshot),
                            },
                        )
                        .await;
                    }
                    Err(error) => {
                        let code = create_error_code(&error);
                        self.send_legacy_create_error(ctx, &request_id, error, code)
                            .await
                    }
                }
            }
        }
    }

    /// `create_agent_request` with a key: a retry gets the agent of the first attempt as it is
    /// now. Whoever sends one, such as a Hub, sends the prompt afterwards.
    async fn create_keyed(&self, ctx: &SessionContext, request: AgentCreateRequest) {
        let request_id = request.request_id.clone();
        match self.keyed_agent(ctx, request).await {
            Ok(snapshot) => {
                let payload = AgentCreatedStatusPayload {
                    status: AgentCreatedStatusLiteral,
                    agent_id: snapshot.id.clone(),
                    request_id,
                    agent: Box::new(snapshot),
                };
                Self::send_agent_status_reply(ctx, payload).await;
            }
            Err((code, error)) => {
                let code = code.unwrap_or_else(|| create_error_code(&error).to_owned());
                self.send_legacy_create_error(ctx, &request_id, error, &code)
                    .await;
            }
        }
    }

    async fn keyed_agent(
        &self,
        ctx: &SessionContext,
        request: AgentCreateRequest,
    ) -> Result<AgentSnapshot, (Option<String>, String)> {
        let failed = |error: String| (None, error);
        if request.fields.initial_prompt.is_some() {
            let error = "Idempotent creation requires sending the initial prompt separately";
            return Err(failed(error.to_owned()));
        }
        validate_public_create(&request).map_err(failed)?;
        let service = self.clone();
        let publisher = self.inner.workspace_updates.clone();
        let connection = ctx.clone();
        let creation = self
            .run_creation_task(async move {
                publisher
                    .create_standalone_agent(service, request, None, None, Some(connection))
                    .await
            })
            .await
            .map_err(failed)?;
        if let Some(error) = creation.error.into_option() {
            return Err((creation.error_code, error));
        }
        let agent = creation.agent.ok_or_else(|| {
            let error = "Agent creation failed";
            failed(error.to_owned())
        })?;
        let record = lookup_agent_record(&self.inner, &agent.id)
            .await
            .map_err(failed)?
            .ok_or_else(|| failed("Previously created agent no longer exists".to_owned()))?;
        Ok(snapshot_from_record_live(self.inner.clone(), &record).await)
    }

    async fn send_create_error_for_reply(
        &self,
        ctx: &SessionContext,
        request_id: &str,
        error: String,
        reply: AgentCreateReplyKind,
    ) {
        match reply {
            AgentCreateReplyKind::Modern => self.send_create_error(ctx, request_id, error).await,
            AgentCreateReplyKind::Legacy => {
                let code = create_error_code(&error);
                self.send_legacy_create_error(ctx, request_id, error, code)
                    .await;
            }
        }
    }

    async fn send_create_error(&self, ctx: &SessionContext, request_id: &str, error: String) {
        ctx.send_activity_log_error(format!("Failed to create agent: {error}"))
            .await;
        ctx.send_session(SessionOutboundMessage::AgentCreateResponse {
            payload: Box::new(AgentCreateResponsePayload {
                request_id: request_id.to_owned(),
                agent: RequiredNullable::null(),
                error: RequiredNullable::value(error),
                creation: None,
            }),
        })
        .await;
    }

    async fn send_legacy_create_error(
        &self,
        ctx: &SessionContext,
        request_id: &str,
        error: impl Into<String> + Send,
        error_code: &str,
    ) {
        let error = error.into();
        Self::send_agent_status_reply(
            ctx,
            AgentCreateFailedStatusPayload {
                status: AgentCreateFailedStatusLiteral,
                request_id: request_id.to_owned(),
                error: error.clone(),
                error_code: Some(error_code.to_owned()),
            },
        )
        .await;
        ctx.send_activity_log_error(format!("Failed to create agent: {error}"))
            .await;
    }

    async fn send_agent_status_reply(ctx: &SessionContext, payload: impl Serialize + Send) {
        let payload = serde_json::to_value(payload).expect("agent status payloads serialize");
        let frame = json!({
            "type": "session",
            "message": {
                "type": "status",
                "payload": payload,
            },
        });
        ctx.outbound().send_text(frame.to_string()).await;
    }

    async fn start_creation(
        &self,
        request: AgentCreateRequest,
        workspace_prompt: Option<workspace_create::WorkspacePrompt>,
        connection: Option<SessionContext>,
    ) -> Result<AgentLaunch, String> {
        let service = self.clone();
        let mut launch = self
            .run_creation_task(async move {
                service
                    .launch_agent(request, workspace_prompt, None, None, connection)
                    .await
                    .map_err(|error| error.message)
            })
            .await?;
        // The session monitor is released before its launch returns, so the
        // initial turn can open while the creation response is still pending.
        let agent_id = launch.snapshot.id.clone();
        let started = launch.run_start.take();
        if let Err(error) =
            wait_for_initial_prompt_start(&mut launch.prompt_started, started, &agent_id).await
        {
            eprintln!("Failed to run initial prompt: agent_id={agent_id} error={error}");
        }
        Ok(launch)
    }

    pub(super) fn set_schedule_service(&self, schedules: Weak<ScheduleService>) {
        self.inner
            .schedules
            .set(schedules)
            .expect("schedule service already installed");
    }

    pub(super) async fn create_scheduled_agent(
        &self,
        mut request: AgentCreateRequest,
    ) -> Result<paseo_protocol::CreationSnapshot, String> {
        Box::pin(self.complete_config(&mut request.fields.config, None, true)).await?;
        self.create_standalone(request, None).await
    }

    async fn create_standalone(
        &self,
        request: AgentCreateRequest,
        runtime_cwd: Option<String>,
    ) -> Result<paseo_protocol::CreationSnapshot, String> {
        validate_public_create(&request)?;
        let service = self.clone();
        let publisher = self.inner.workspace_updates.clone();
        self.run_creation_task(async move {
            publisher
                .create_standalone_agent(service, request, None, runtime_cwd, None)
                .await
        })
        .await
    }

    pub(super) async fn schedule_target(
        &self,
        id: &str,
    ) -> Result<Option<StoredAgentRecord>, String> {
        lookup_agent_record(&self.inner, id).await
    }

    pub(super) async fn send_schedule_prompt(&self, id: &str, text: String) -> Result<(), String> {
        self.send_background_prompt(id, text, DirectDelivery::Background)
            .await
    }

    async fn send_background_prompt(
        &self,
        id: &str,
        text: String,
        delivery: DirectDelivery,
    ) -> Result<(), String> {
        let commands = ensure_agent_session(self.inner.clone(), id)
            .await
            .map_err(|error| error.client_message())?;
        if agent_has_in_flight_run(self.inner.clone(), id).await {
            return Err(format!("Agent {id} already has an active run"));
        }
        let mut prompt = prompt::AgentPrompt::default();
        prompt.text = text;
        send_direct_prompt(
            &commands,
            id,
            prompt,
            delivery,
            None,
            current_queue_stop_generation(self.inner.clone(), id).await,
            None,
        )
        .await
    }

    pub(super) async fn wait_for_schedule_turn(
        &self,
        id: &str,
    ) -> (paseo_protocol::WaitForFinishResponsePayload, bool) {
        let result = history::wait_for_finish(
            self.inner.clone(),
            &WaitForFinishRequestPayload {
                agent_id: id.to_owned(),
                request_id: String::new(),
                timeout_ms: None,
            },
        )
        .await;
        let first_turn_canceled = self
            .inner
            .state
            .lock()
            .await
            .live
            .get(id)
            .is_some_and(|live| live.first_turn_canceled == Some(true));
        (result, first_turn_canceled)
    }

    pub(super) async fn launch_standalone_agent(
        &self,
        mut request: AgentCreateRequest,
        receipt: WorkspaceAgentReceipt,
        mut runtime_cwd: Option<String>,
        connection: Option<SessionContext>,
    ) -> Result<AgentLaunch, AgentLaunchError> {
        let mut parent_workspace = None;
        if let Some(id) = request
            .fields
            .caller_agent_id
            .as_ref()
            .filter(|id| !id.is_empty())
        {
            let live = self.has_live_agent(id).await;
            let caller = self
                .inner
                .workspace_updates
                .agent_caller(id.clone(), live)
                .await?;
            request
                .fields
                .labels
                .insert("paseo.parent-agent-id".into(), id.clone());
            if request.worktree.is_some() {
                parent_workspace = caller.workspace_id.clone().filter(|id| !id.is_empty());
                request.fields.background = request
                    .fields
                    .background
                    .or(caller.background.filter(|v| *v));
            } else {
                request.fields.background = request.fields.background.or(caller.background);
            }
            if request.worktree.is_none() && request.workspace_id.is_none() {
                let workspace = caller
                    .workspace_id
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| format!("Caller agent {id} has no workspace"))?;
                request.workspace_id = Some(workspace);
                runtime_cwd = Some(caller.cwd);
            }
        }
        let mut prompt = prompt::resolve_prompt(
            self.inner.paseo_home.clone(),
            request
                .fields
                .initial_prompt
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_owned(),
            request.fields.images.take().unwrap_or_default(),
            request.attachments.take().unwrap_or_default(),
            true,
        )
        .await?;
        if let Some(id) = request
            .fields
            .caller_agent_id
            .as_ref()
            .filter(|id| !id.is_empty())
        {
            prompt.set_caller(NonEmptyString::new(id.clone())?);
        }
        let prepared = workspace_create::WorkspacePrompt { prompt, receipt };
        // Standalone creations from a client connection keep the created agent
        // when its initial prompt does not start; tool and schedule creations
        // report the start failure (upstream "throw" / "return-error").
        let client_creation = connection.is_some();
        let mut agent = self
            .launch_agent(
                request,
                Some(prepared),
                runtime_cwd,
                parent_workspace,
                connection,
            )
            .await?;
        // A failed initial dispatch still leaves a registered agent. The receipt
        // stays at the prompt boundary so it cannot be sent again on retry.
        if let Some(error) = &agent.snapshot.last_error {
            return Err(error.clone().into());
        }
        let agent_id = agent.snapshot.id.clone();
        let started = agent.run_start.take();
        if let Err(error) =
            wait_for_initial_prompt_start(&mut agent.prompt_started, started, &agent_id).await
        {
            if client_creation {
                eprintln!("Failed to run initial prompt: agent_id={agent_id} error={error}");
            } else {
                return Err(error.into());
            }
        }
        Ok(agent)
    }

    async fn launch_agent(
        &self,
        mut request: AgentCreateRequest,
        prepared: Option<workspace_create::WorkspacePrompt>,
        runtime_cwd: Option<String>,
        parent_workspace: Option<String>,
        connection: Option<SessionContext>,
    ) -> Result<AgentLaunch, AgentLaunchError> {
        let fields = &request.fields;
        let prompted = match &prepared {
            Some(prepared) => !prepared.prompt.is_empty(),
            None => {
                fields
                    .initial_prompt
                    .as_deref()
                    .is_some_and(|prompt| !prompt.trim().is_empty())
                    || fields
                        .images
                        .as_ref()
                        .is_some_and(|images| !images.is_empty())
                    || request
                        .attachments
                        .as_ref()
                        .is_some_and(|attachments| !attachments.is_empty())
            }
        };
        if connection.is_some() && prompted {
            if request.agent_id.is_none() {
                request.agent_id = Some(paseo_protocol::UuidString::new(
                    uuid::Uuid::new_v4().to_string(),
                )?);
            }
            plugin_policy::check_initial_prompt(&self.inner, &request).await?;
        }
        if let Some(target) = request.worktree.clone() {
            return self
                .create_agent_in_new_worktree(
                    request,
                    target,
                    prepared,
                    parent_workspace,
                    connection,
                )
                .await;
        }
        let (mut resolved, _creation) =
            resolve_workspace_for_create(self.inner.clone(), &request).await?;
        if let Some(cwd) = runtime_cwd {
            resolved.cwd = cwd;
        }
        self.create_agent_in_workspace(request, resolved, prepared)
            .await
            .map_err(Into::into)
    }

    async fn run_creation_task<T: Send + 'static>(
        &self,
        task: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
    ) -> Result<T, String> {
        // The daemon finishes or rolls back creation even if the requester
        // disconnects, so a worktree cannot be stranded without its agent.
        // The task is the daemon's, not the connection's: teardown waits for it (see
        // [`Self::finish_creations`]), so it never persists an agent or starts its prompt once
        // another daemon may own the home.
        let (outcome_tx, outcome_rx) = oneshot::channel();
        {
            let mut creations = self
                .inner
                .creations
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if creations.closed {
                return Err("The daemon is shutting down".to_owned());
            }
            // Finished creations leave their slot here.
            while creations.tasks.try_join_next().is_some() {}
            creations.tasks.spawn(caller::carry(async move {
                let _ = outcome_tx.send(task.await);
            }));
        }
        outcome_rx
            .await
            .map_err(|_| "agent creation task failed: it was aborted".to_owned())?
    }

    /// Daemon teardown gives creations and background queue resumes `grace` to finish.
    pub(crate) async fn finish_creations(&self, grace: std::time::Duration) {
        self.inner.idle_cleanup.stop().await;
        let mut tasks = {
            let mut creations = self
                .inner
                .creations
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            creations.closed = true;
            std::mem::take(&mut creations.tasks)
        };
        self.inner.snapshots.stop_refresh_worker().await;
        let finished =
            tokio::time::timeout(grace, async { while tasks.join_next().await.is_some() {} }).await;
        if finished.is_err() {
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        }
        self.capture_running_agents().await;
    }

    /// Upstream `createSessionAgent` (session.ts:5300-5380): create the worktree workspace
    /// first, start the agent in it, and remove the worktree again when the agent fails.
    async fn create_agent_in_new_worktree(
        &self,
        request: AgentCreateRequest,
        target: CreateAgentWorktreeTarget,
        prepared: Option<workspace_create::WorkspacePrompt>,
        parent_workspace: Option<String>,
        connection: Option<SessionContext>,
    ) -> Result<AgentLaunch, AgentLaunchError> {
        let workspace_id = paseo_core::registry::generate_workspace_id();
        let _creation = self.inner.workspace_updates.creation_guard(&workspace_id);
        let provisioned = provision_agent_worktree(
            self.inner.clone(),
            &request,
            target,
            workspace_id,
            parent_workspace,
        )
        .await?;
        let resolved = CreateResolution {
            workspace_id: provisioned.workspace.workspace_id.clone(),
            cwd: provisioned.workspace.cwd.clone(),
            created_workspace: true,
        };
        let seed = super::workspace::naming::Seed::agent(
            &request.fields,
            prepared.as_ref().map_or_else(
                || request.attachments.as_deref().unwrap_or_default(),
                |p| &p.prompt.attachments,
            ),
            prepared.as_ref().map(|p| p.prompt.images.len()),
        );
        let created = self
            .create_agent_in_workspace(request, resolved, prepared)
            .await;
        if created.is_err() {
            rollback_agent_worktree(self.inner.clone(), provisioned).await;
        } else {
            self.schedule_agent_worktree_naming(
                connection.as_ref(),
                &provisioned.workspace.workspace_id,
                &provisioned.workspace.cwd,
                seed,
            )
            .await;
            self.inner
                .workspace_updates
                .schedule_worktree_setup(&provisioned.workspace.workspace_id)
                .await;
        }
        created.map_err(Into::into)
    }

    /// Upstream schedules naming for an agent-created worktree with the
    /// requesting connection's `currentSelection` (`getFocusedAgentSelectionForCwd`
    /// for the new workspace cwd).
    async fn schedule_agent_worktree_naming(
        &self,
        connection: Option<&SessionContext>,
        workspace_id: &str,
        cwd: &str,
        seed: Option<super::workspace::naming::Seed>,
    ) {
        let selection = match connection {
            Some(connection) => self.focused_generation_selection(connection, cwd).await,
            None => None,
        };
        self.inner
            .workspace_updates
            .schedule_naming(workspace_id, seed, true, selection)
            .await;
    }

    async fn create_agent_in_workspace(
        &self,
        mut request: AgentCreateRequest,
        resolved: CreateResolution,
        workspace_prompt: Option<workspace_create::WorkspacePrompt>,
    ) -> Result<AgentLaunch, String> {
        Box::pin(self.read_legacy_config(&mut request.fields.config)).await?;
        let inner = self.inner.clone();
        let now = iso8601_utc_now();
        let cwd_path = PathBuf::from(resolved.cwd.clone());
        if !cwd_path.is_dir() {
            return Err(format!(
                "Working directory does not exist or is not a directory: {}",
                resolved.cwd
            ));
        }

        let agent_id = request
            .agent_id
            .as_ref()
            .map(|id| id.as_str().to_owned())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        // Upstream `createAgent` runs in the agent's lifecycle lane (agent-manager.ts:2115),
        // which loads serialize with (agent-loading.ts:109). A send that sees the stored record
        // before this create registers its session waits here instead of starting a second
        // Claude child for the same agent.
        let lifecycle = agent_lifecycle_lock(inner.clone(), &agent_id).await;
        let guard = lifecycle.lock().await;
        let auto_archive = (request.fields.auto_archive == Some(true)).then(|| {
            if request.worktree.is_some() && resolved.created_workspace {
                AutoArchiveTarget::Worktree(resolved.workspace_id.clone())
            } else {
                AutoArchiveTarget::Agent
            }
        });
        let created_workspace = resolved
            .created_workspace
            .then(|| resolved.workspace_id.clone());
        let created = self
            .create_agent_in_lifecycle(
                request,
                resolved,
                cwd_path,
                agent_id.clone(),
                now,
                workspace_prompt,
            )
            .await;
        drop(guard);
        release_agent_lifecycle_lock(inner.clone(), &agent_id, &lifecycle).await;
        let (record, snapshot, monitor) = created?;
        lifecycle::emit_agent(&inner.paseo_home, "agent.create.after", &record);
        // Subscribers place the agent by its workspace, so a workspace this create registered
        // reaches them before any agent upsert, and the created agent before the state its
        // session monitor publishes once released (upstream publishes the workspace during
        // registration, before the agent exists: workspace-provisioning-service.ts:356-359).
        if let Some(workspace_id) = created_workspace {
            inner.workspace_updates.publish_upsert(&workspace_id).await;
        } else if let Some(id) = &record.workspace_id
            && record.background != Some(true)
            && bucket(&record) != paseo_protocol::WorkspaceStatus::Done
        {
            inner.workspace_updates.publish_agent_status(id).await;
        }
        if let Some(target) = auto_archive {
            inner
                .state
                .lock()
                .await
                .auto_archive
                .insert(agent_id, target);
        }
        broadcast_agent_upsert(inner, record, None).await;
        monitor.release();
        Ok(snapshot)
    }

    /// Creates the agent while its lifecycle lock is held: the stored record and the live
    /// session are registered together.
    async fn create_agent_in_lifecycle(
        &self,
        mut request: AgentCreateRequest,
        resolved: CreateResolution,
        cwd_path: PathBuf,
        agent_id: String,
        now: String,
        workspace_prompt: Option<workspace_create::WorkspacePrompt>,
    ) -> Result<(StoredAgentRecord, AgentLaunch, SessionMonitorRelease), String> {
        let inner = self.inner.clone();
        // Deletion may have won the lifecycle lock after admission.
        if inner.storage.is_delete_fenced(&agent_id) {
            return Err("agent_id_conflict".into());
        }
        if agent_exists(inner.clone(), agent_id.clone()).await? {
            return Err(format!("Agent already exists: {agent_id}"));
        }
        lifecycle::before_agent_create(
            &inner.paseo_home,
            &mut request.fields,
            &resolved.cwd,
            &resolved.workspace_id,
        )
        .await?;

        let requested_provider = request.fields.config.provider.trim().to_owned();
        let requested_provider = if requested_provider.is_empty() {
            "claude".to_owned()
        } else {
            requested_provider
        };
        let Some(resolved_provider) = resolve_provider(&inner, &requested_provider).await? else {
            return Err(format!("Unknown provider '{requested_provider}'"));
        };
        if !resolved_provider.enabled {
            return Err(format!("Provider '{requested_provider}' is disabled"));
        }
        config::settle_create_options(&resolved_provider, &mut request.fields.config)
            .map_err(paseo_protocol::HubExecutionAgentCreateError::into_message)?;

        if resolved_provider.kind != ProviderKind::Claude {
            return self
                .create_non_claude_agent_in_lifecycle(
                    request,
                    resolved,
                    cwd_path,
                    agent_id,
                    now,
                    workspace_prompt,
                    resolved_provider,
                )
                .await;
        }

        let provider = claude_provider_for(&inner, &resolved_provider.id).await?;
        if provider.enabled == Some(false) {
            return Err(format!("Provider '{}' is disabled", resolved_provider.id));
        }
        let launch = resolve_claude_launch(&inner, &provider, request.fields.env.as_ref())?;
        let (executable, version) = config::session_cli(&inner, &launch)
            .await
            .map_err(|error| format!("Failed to locate Claude Code CLI: {error}"))?;
        let independent_ultracode = supports_independent_claude_ultracode(version.as_deref());
        let launcher = ClaudeCliLauncher::new(executable);
        let permission_mode = request
            .fields
            .config
            .mode_id
            .as_deref()
            .map(parse_claude_permission_mode)
            .transpose()?;
        // Upstream's Claude agent constructor: feature values fold into the options, fast mode
        // opens off on a model without it, and legacy Ultracode thinking sets the option.
        let mut agent_config = request.fields.config.clone();
        agent_config.cwd.clone_from(&resolved.cwd);
        // Upstream `normalizeConfig` (agent-manager.ts:8318-8329): a blank or "default" model
        // becomes the catalogue's default before the provider settings are applied, so the
        // stored config names it and its Fast mode stays on.
        agent_config.model = agent_config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty() && *model != "default")
            .map(ToOwned::to_owned);
        if agent_config.model.is_none() {
            agent_config.model = catalog::claude_default_model_id(
                &inner,
                launcher.program(),
                &provider,
                version.as_deref(),
            )
            .await;
        }
        agent_config.provider_options = config::normalize_create_options(
            agent_config.model.as_deref(),
            agent_config.thinking_option_id.as_deref(),
            agent_config.provider_options.take(),
            independent_ultracode,
        );
        let stored_config = serializable_config(&agent_config)?;
        let effective =
            config::effective_options(&provider, agent_config.provider_options.as_ref());
        let settings = config::model_settings(
            agent_config.model.as_deref(),
            agent_config.thinking_option_id.as_deref(),
            &effective,
            independent_ultracode,
        );
        let mut launch_options = ClaudeSessionOptions {
            cwd: cwd_path,
            permission_mode,
            include_partial_messages: CLAUDE_INCLUDE_PARTIAL_MESSAGES,
            session: ClaudeSessionSelection::New,
            env: launch.env,
            ..config::launch_defaults(
                &provider,
                effective.clone(),
                Some(&stored_config),
                inner.append_system_prompt().await,
                false,
            )?
        };
        settings
            .apply_to_launch(&mut launch_options)
            .map_err(|error| match error {
                ClaudeError::Unsupported { reason, .. } => reason,
                ClaudeError::InvalidState { actual, .. } => actual,
                other => other.to_string(),
            })?;
        let spec = launcher
            .build_spec_blocking(&launch_options)
            .await
            .map_err(|error| format!("Failed to build Claude launch command: {error}"))?;
        // The initial prompt's uploaded images are read before anything starts.
        let (mut initial_prompt, receipt) = match workspace_prompt {
            Some(prepared) => (prepared.prompt, Some(prepared.receipt)),
            None => (
                prompt::resolve_prompt(
                    inner.paseo_home.clone(),
                    request.fields.initial_prompt.clone().unwrap_or_default(),
                    request.fields.images.clone().unwrap_or_default(),
                    request.attachments.clone().unwrap_or_default(),
                    true,
                )
                .await?,
                None,
            ),
        };
        initial_prompt.client_message_id = request.fields.client_message_id.clone();
        let capabilities = claude_live_capabilities();
        let explicit_title = request
            .fields
            .config
            .title
            .as_value()
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty());
        let provisional_title = explicit_title.clone().or_else(|| {
            request
                .fields
                .initial_prompt
                .as_deref()
                .and_then(derive_initial_agent_title)
        });

        let mut record = StoredAgentRecord::minimal(
            agent_id.clone(),
            resolved_provider.id.clone(),
            resolved.cwd.clone(),
            now.clone(),
        );
        record.owner = inner.executions.owner(&agent_id);
        record.workspace_id = Some(resolved.workspace_id.clone());
        record.title = optional_string_to_stored(provisional_title);
        record.labels = request.fields.labels.clone();
        record.metadata =
            sanitize_agent_metadata(request.fields.metadata.clone().unwrap_or_default())
                .into_iter()
                .collect();
        record.config = StoredOptionalNullable::Value(stored_config);
        record.controls = config::stored_controls(&paseo_agent::claude_option_controls(
            agent_config.model.as_deref(),
            independent_ultracode,
        ));
        record.launch_env = request.fields.env.clone();
        record.internal = request.fields.internal.filter(|value| *value);
        record.background = request.fields.background.filter(|value| *value);
        record.archived_at = StoredOptionalNullable::Null;
        set_attention(&mut record, None, &now);
        record.last_error = StoredOptionalNullable::Null;
        record.last_user_message_at = StoredOptionalNullable::Null;
        record.last_mode_id = optional_string_to_stored(request.fields.config.mode_id.clone());

        let mut session = ProviderSession::wrap_claude(
            record.provider.clone(),
            Box::pin(paseo_mcp::start(
                &inner,
                spec,
                &record,
                "create",
                version.as_deref(),
            ))
            .await
            .map_err(|error| format!("Failed to start Claude session: {error}"))?,
        );
        config::apply_post_launch_settings(&inner.paseo_home, &mut session, &settings).await?;
        // The session handshake has completed. Without a first prompt there
        // is no turn event to settle it for mark-unread (agent-manager.ts:6514).
        record.last_status = if initial_prompt.is_empty() {
            paseo_core::agent_storage::AgentStatus::Idle
        } else {
            paseo_core::agent_storage::AgentStatus::Initializing
        };

        // Upstream commits agent creation before starting the first turn: the record exists
        // before the prompt is sent or recorded in the agent's timeline, so a creation that
        // fails here has sent nothing, and a resend under the same agent id finds the agent
        // instead of running the prompt (and recording it) a second time.
        persist_agent_record(inner.clone(), record.clone()).await?;
        if let Some(receipt) = receipt {
            let ready = snapshot_from_record_with_live(
                &record,
                true,
                Some(effective.clone()),
                Some(capabilities.clone()),
                request.fields.config.mode_id.clone(),
            );
            receipt
                .agent_ready(ready, !initial_prompt.is_empty())
                .await?;
        }
        let mut initial_turn = None;
        let mut notify_failure = false;
        if !initial_prompt.is_empty() {
            match session.send_prompt(initial_prompt.to_claude()).await {
                Ok(turn_id) => {
                    record_submitted_prompt(
                        inner.clone(),
                        &agent_id,
                        &initial_prompt,
                        &turn_id,
                        None,
                    )
                    .await;
                    initial_turn = Some(turn_id);
                    let prompt_at = iso8601_utc_now();
                    if initial_prompt.is_from_user() {
                        record.last_user_message_at =
                            StoredOptionalNullable::Value(prompt_at.clone());
                    }
                    record.last_activity_at = Some(prompt_at);
                    record.last_status = paseo_core::agent_storage::AgentStatus::Running;
                }
                Err(error) => {
                    // Initial-prompt failures belong to the created agent rather than
                    // discarding it as a create failure.
                    let prompt_error = format!("Failed to forward initial prompt: {error}");
                    record.last_error = StoredOptionalNullable::Value(prompt_error);
                    let failed_at = iso8601_utc_now();
                    notify_failure = apply_status(
                        &mut record,
                        paseo_core::agent_storage::AgentStatus::Error,
                        &failed_at,
                    );
                    record.updated_at = failed_at;
                }
            }
            // The agent exists already; a record that cannot be updated keeps its creation
            // state until the session monitor stores the next one.
            if let Err(error) = persist_agent_record(inner.clone(), record.clone()).await {
                eprintln!(
                    "agent record update after initial prompt failed: agent_id={agent_id} error={error}"
                );
            }
        }

        let snapshot = snapshot_from_record_with_live(
            &record,
            true,
            Some(effective.clone()),
            Some(capabilities),
            request.fields.config.mode_id.clone(),
        );
        let prompt_started = initial_turn.is_some();
        let (_, monitor, run_start) = spawn_held_session_monitor(
            inner.clone(),
            agent_id,
            session,
            &record,
            initial_turn,
            effective,
        )
        .await;
        if notify_failure {
            Box::pin(attention::broadcast(&inner, &record, None)).await;
        }
        Ok((
            record,
            AgentLaunch {
                snapshot,
                prompt_started,
                run_start,
            },
            monitor,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_non_claude_agent_in_lifecycle(
        &self,
        request: AgentCreateRequest,
        resolved: CreateResolution,
        _cwd_path: PathBuf,
        agent_id: String,
        now: String,
        workspace_prompt: Option<workspace_create::WorkspacePrompt>,
        resolved_provider: ResolvedProviderConfig,
    ) -> Result<(StoredAgentRecord, AgentLaunch, SessionMonitorRelease), String> {
        let inner = self.inner.clone();
        let mut agent_config = request.fields.config.clone();
        agent_config.cwd.clone_from(&resolved.cwd);
        agent_config.provider = resolved_provider.id.clone();
        agent_config.model = agent_config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != "default")
            .map(ToOwned::to_owned);
        if agent_config.mode_id.is_none() {
            agent_config.mode_id = resolved_provider.default_mode_id.clone();
        }
        let stored_config = serializable_config(&agent_config)?;
        let effective = config::merged_options(
            resolved_provider.options.clone(),
            agent_config.provider_options.as_ref(),
        );

        let (mut initial_prompt, receipt) = match workspace_prompt {
            Some(prepared) => (prepared.prompt, Some(prepared.receipt)),
            None => (
                prompt::resolve_prompt(
                    inner.paseo_home.clone(),
                    request.fields.initial_prompt.clone().unwrap_or_default(),
                    request.fields.images.clone().unwrap_or_default(),
                    request.attachments.clone().unwrap_or_default(),
                    true,
                )
                .await?,
                None,
            ),
        };
        initial_prompt.client_message_id = request.fields.client_message_id.clone();

        let explicit_title = request
            .fields
            .config
            .title
            .as_value()
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty());
        let provisional_title = explicit_title.or_else(|| {
            request
                .fields
                .initial_prompt
                .as_deref()
                .and_then(derive_initial_agent_title)
        });

        let mut record = StoredAgentRecord::minimal(
            agent_id.clone(),
            resolved_provider.id.clone(),
            resolved.cwd.clone(),
            now.clone(),
        );
        record.owner = inner.executions.owner(&agent_id);
        record.workspace_id = Some(resolved.workspace_id.clone());
        record.title = optional_string_to_stored(provisional_title);
        record.labels = request.fields.labels.clone();
        record.metadata =
            sanitize_agent_metadata(request.fields.metadata.clone().unwrap_or_default())
                .into_iter()
                .collect();
        record.config = StoredOptionalNullable::Value(stored_config);
        record.launch_env = request.fields.env.clone();
        record.internal = request.fields.internal.filter(|value| *value);
        record.background = request.fields.background.filter(|value| *value);
        record.archived_at = StoredOptionalNullable::Null;
        set_attention(&mut record, None, &now);
        record.last_error = StoredOptionalNullable::Null;
        record.last_user_message_at = StoredOptionalNullable::Null;
        record.last_mode_id = optional_string_to_stored(agent_config.mode_id.clone());

        let mut session =
            start_non_claude_for_record(&inner, &record, None, None, "create").await?;
        let capabilities = session.capabilities();
        if let Some(session_id) = session.session_id() {
            let handle = session_handle(&resolved_provider.id, &session, session_id);
            record.persistence = StoredOptionalNullable::Value(handle);
        }
        config::store_session_controls(&mut record, &session);
        record.last_status = if initial_prompt.is_empty() {
            paseo_core::agent_storage::AgentStatus::Idle
        } else {
            paseo_core::agent_storage::AgentStatus::Initializing
        };

        persist_agent_record(inner.clone(), record.clone()).await?;
        if let Some(receipt) = receipt {
            let ready = snapshot_from_record_with_live(
                &record,
                false,
                Some(effective.clone()),
                Some(capabilities.clone()),
                agent_config.mode_id.clone(),
            );
            receipt
                .agent_ready(ready, !initial_prompt.is_empty())
                .await?;
        }

        let mut initial_turn = None;
        let mut notify_failure = false;
        if !initial_prompt.is_empty() {
            let prompt = initial_prompt.to_claude();
            let sent = match &request.fields.output_schema {
                Some(schema) => session.send_structured_prompt(prompt, &json!(schema)).await,
                None => session.send_prompt(prompt).await,
            };
            match sent {
                Ok(turn_id) => {
                    record_submitted_prompt(
                        inner.clone(),
                        &agent_id,
                        &initial_prompt,
                        &turn_id,
                        None,
                    )
                    .await;
                    initial_turn = Some(turn_id);
                    let prompt_at = iso8601_utc_now();
                    if initial_prompt.is_from_user() {
                        record.last_user_message_at =
                            StoredOptionalNullable::Value(prompt_at.clone());
                    }
                    record.last_activity_at = Some(prompt_at);
                    record.last_status = paseo_core::agent_storage::AgentStatus::Running;
                }
                Err(error) => {
                    let prompt_error = format!("Failed to forward initial prompt: {error}");
                    record.last_error = StoredOptionalNullable::Value(prompt_error);
                    let failed_at = iso8601_utc_now();
                    notify_failure = apply_status(
                        &mut record,
                        paseo_core::agent_storage::AgentStatus::Error,
                        &failed_at,
                    );
                    record.updated_at = failed_at;
                }
            }
            if let Err(error) = persist_agent_record(inner.clone(), record.clone()).await {
                eprintln!(
                    "agent record update after initial prompt failed: agent_id={agent_id} error={error}"
                );
            }
        }

        let snapshot = snapshot_from_record_with_live(
            &record,
            false,
            Some(effective.clone()),
            Some(capabilities),
            agent_config.mode_id.clone(),
        );
        let prompt_started = initial_turn.is_some();
        let (_, monitor, run_start) = spawn_held_session_monitor(
            inner.clone(),
            agent_id,
            session,
            &record,
            initial_turn,
            effective,
        )
        .await;
        if notify_failure {
            Box::pin(attention::broadcast(&inner, &record, None)).await;
        }
        Ok((
            record,
            AgentLaunch {
                snapshot,
                prompt_started,
                run_start,
            },
            monitor,
        ))
    }

    async fn handle_fetch(&self, ctx: &SessionContext, request_id: String, agent_id: String) {
        let inner = self.inner.clone();
        let records = match load_agent_records(inner.clone()).await {
            Ok(records) => records,
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("fetch_agent_request".to_owned()),
                    error,
                    Some("fetch_agent_failed".to_owned()),
                )
                .await;
                return;
            }
        };
        let resolution = resolve_agent_identifier(&records, &agent_id);
        let Some(resolved_id) = resolution.resolved else {
            send_fetch_agent_response(
                ctx,
                request_id,
                None,
                None,
                if resolution.not_found {
                    None
                } else {
                    Some(resolution.error)
                },
            )
            .await;
            return;
        };
        let Some(record) = records
            .iter()
            .find(|record| record.id == resolved_id)
            .cloned()
        else {
            send_fetch_agent_response(ctx, request_id, None, None, None).await;
            return;
        };
        let snapshot = snapshot_from_record_live(inner.clone(), &record).await;
        let placement = match placement_for_record(inner, &record).await {
            Ok(Some((placement, _))) if placement.project.is_none() && ctx.hides_projectless() => {
                send_fetch_agent_response(ctx, request_id, None, None, None).await;
                return;
            }
            Ok(placement) => placement.and_then(|(placement, _)| placement.project),
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("fetch_agent_request".to_owned()),
                    error,
                    Some("fetch_agent_failed".to_owned()),
                )
                .await;
                return;
            }
        };
        send_fetch_agent_response(ctx, request_id, Some(snapshot), placement, None).await;
    }

    async fn handle_fetch_list(&self, ctx: &SessionContext, request: FetchAgentsRequestPayload) {
        let subscription = match request.subscribe.as_ref() {
            Some(subscribe) => match ctx
                .begin_subscription(&request.request_id, subscribe.subscription_id.as_deref())
            {
                Ok(ids) => Some(ids),
                Err(message) => {
                    ctx.send_handler_error(request.request_id, "fetch_agents_request", message)
                        .await;
                    return;
                }
            },
            None => None,
        };

        if request.sync.is_some() && (request.scope.is_none() || request.filter.is_some()) {
            ctx.send_rpc_error(
                request.request_id,
                Some("fetch_agents_request".to_owned()),
                "Sequenced agent directory reads require scope=active and no filter.",
                Some("invalid_request".to_owned()),
            )
            .await;
            return;
        }

        // Internal registry key used for release; the client sees `response_id`.
        let subscription_id = subscription.as_ref().map(|ids| ids.id.clone());
        let response_subscription_id = subscription.as_ref().map(|ids| ids.response_id.clone());
        let mut filter = DirectoryFilter::new(&request, ctx.supports_background_agents());
        filter.hide_projectless = ctx.hides_projectless();
        let filter = Arc::new(filter);
        if let Some(ids) = subscription {
            let generation = request
                .sync
                .as_ref()
                .map(|_| filter.generation(self.inner.workspace_updates.directory_sync()));
            self.register_agent_subscriber(ctx, ids, filter.clone(), generation)
                .await;
        }

        match self.fetch_agent_entries(&request, &filter).await {
            Ok(directory::Listing {
                entries,
                info: page_info,
                sync,
                snapshot_updated_at,
            }) => {
                let complete = sync.is_some()
                    || (!page_info.has_more
                        && request
                            .page
                            .as_ref()
                            .is_none_or(|page| page.cursor.is_none()));
                #[cfg(test)]
                SubscriptionTestHooks::run(
                    &self.inner.subscription_hooks.before_bootstrap_response,
                )
                .await;
                ctx.send_session(SessionOutboundMessage::FetchAgentsResponse {
                    payload: Box::new(FetchAgentsResponsePayload {
                        request_id: request.request_id,
                        subscription_id: match response_subscription_id {
                            Some(id) => OptionalNullable::Value(id),
                            None => OptionalNullable::Null,
                        },
                        entries,
                        page_info,
                        sync,
                    }),
                })
                .await;
                // Upstream `flushBootstrapped` (session.ts:7525): updates held back during the
                // bootstrap follow the response.
                if let Some(subscription_id) = subscription_id.as_deref() {
                    flush_agent_subscriber_bootstrap(
                        &self.inner,
                        subscription_id,
                        &snapshot_updated_at,
                        complete,
                    )
                    .await;
                }
            }
            Err(error) => {
                if let Some(subscription_id) = subscription_id
                    && let Some(release) = ctx.take_subscription_release(&subscription_id)
                {
                    release().await;
                }
                ctx.send_rpc_error(
                    request.request_id,
                    Some("fetch_agents_request".to_owned()),
                    error.message(),
                    Some(error.code().to_owned()),
                )
                .await;
            }
        }
    }

    async fn handle_send(&self, ctx: &SessionContext, request: SendAgentMessageRequestPayload) {
        let request_id = request.request_id.clone();
        let inner = self.inner.clone();
        let records = match load_agent_records(inner.clone()).await {
            Ok(records) => records,
            Err(error) => {
                send_agent_message_response(
                    ctx,
                    &request_id,
                    &request.agent_id,
                    Err(SendAgentError::Rejected(error)),
                )
                .await;
                return;
            }
        };
        let resolution = resolve_agent_identifier(&records, &request.agent_id);
        let Some(agent_id) = resolution.resolved else {
            send_agent_message_response(
                ctx,
                &request_id,
                &request.agent_id,
                Err(SendAgentError::Rejected(resolution.error)),
            )
            .await;
            return;
        };

        register_agent_observer(inner.clone(), ctx, agent_id.clone()).await;
        // Stored receipts and conflicts are answered before the agent is loaded
        // (session.ts:10277 `messageReceipts.accept` / `send`): only a message that still has
        // to be dispatched loads the stored agent (agent-prompt.ts:535 `ensureAgentLoaded`).
        let queue_requested = request.source_agent_id.is_some()
            || request.active_turn_behavior == Some(AgentActiveTurnBehavior::Queue);
        let result = if queue_requested {
            let requested = request
                .active_turn_behavior
                .unwrap_or(AgentActiveTurnBehavior::Steer);
            let behavior = if !ctx.supports_agent_active_turn_behaviors()
                && requested != AgentActiveTurnBehavior::Interrupt
            {
                AgentActiveTurnBehavior::Queue
            } else {
                requested
            };
            let title = request
                .source_agent_id
                .as_ref()
                .filter(|_| request.source_agent_server_id.is_none())
                .and_then(|id| records.iter().find(|record| record.id == id.as_str()))
                .and_then(|record| record.title.as_option())
                .filter(|title| !title.is_empty())
                .cloned();
            send_queued_message(
                inner.clone(),
                &agent_id,
                &request,
                QueuedDelivery {
                    insert_before: None,
                    behavior,
                    requested,
                    title,
                    requester: Some(ctx.clone()),
                    immediate_when_idle: false,
                    provider_switch: None,
                },
            )
            .await
        } else {
            let behavior = request
                .active_turn_behavior
                .unwrap_or(AgentActiveTurnBehavior::Interrupt);
            send_direct_message(inner.clone(), &agent_id, &request, behavior, ctx, None).await
        };
        send_agent_message_response(ctx, &request_id, &agent_id, result).await;
    }

    async fn handle_cancel(
        &self,
        ctx: &SessionContext,
        request_id: Option<String>,
        agent_id: String,
    ) {
        let result = self.cancel_agent(ctx, &agent_id).await;
        let Some(request_id) = request_id else {
            if let Err(error) = result {
                ctx.send_activity_log_error(format!("Failed to cancel agent: {error}"))
                    .await;
            }
            return;
        };
        match result {
            Ok(snapshot) => {
                ctx.send_session(SessionOutboundMessage::CancelAgentResponse {
                    payload: Box::new(CancelAgentResponsePayload {
                        request_id,
                        agent_id,
                        agent: RequiredNullable::value(Box::new(snapshot)),
                        error: OptionalNullable::Null,
                    }),
                })
                .await;
            }
            Err(error) => {
                ctx.send_activity_log_error(format!("Failed to cancel agent: {error}"))
                    .await;
                ctx.send_session(SessionOutboundMessage::CancelAgentResponse {
                    payload: Box::new(CancelAgentResponsePayload {
                        request_id,
                        agent_id,
                        agent: RequiredNullable::null(),
                        error: OptionalNullable::Value(error),
                    }),
                })
                .await;
            }
        }
    }

    async fn cancel_agent(
        &self,
        ctx: &SessionContext,
        identifier: &str,
    ) -> Result<AgentSnapshot, String> {
        let inner = self.inner.clone();
        let records = load_agent_records(inner.clone()).await?;
        let resolution = resolve_agent_identifier(&records, identifier);
        let agent_id = resolution.resolved.ok_or(resolution.error)?;
        register_agent_observer(inner.clone(), ctx, agent_id.clone()).await;
        self.interrupt_agent(&agent_id).await?;
        let record = load_agent_record(&inner, &agent_id).await?;
        Ok(snapshot_from_record_live(inner.clone(), &record).await)
    }

    pub(crate) async fn interrupt_agent(&self, agent_id: &str) -> Result<bool, String> {
        if let Some(commands) = session_command_sender(self.inner.clone(), agent_id).await {
            let (respond, response) = oneshot::channel();
            commands
                .send(SessionCommand::Interrupt { respond })
                .await
                .map_err(|_| "Agent session is no longer running".to_owned())?;
            return response
                .await
                .map_err(|_| "Agent session stopped before the interrupt completed".to_owned())?;
        }

        Ok(false)
    }

    async fn handle_permission_response(
        &self,
        ctx: &SessionContext,
        identifier: String,
        request_id: String,
        response: AgentPermissionResponsePayload,
    ) {
        match self
            .respond_to_permission(ctx, &identifier, &request_id, response.clone())
            .await
        {
            Ok(()) => {
                // Upstream `handleAgentPermissionResponse` (session.ts:6111-6134): a modern
                // request's outcome is its own reply, whether or not the source observes the
                // agent's permission events.
                if ctx.owned_subscriptions() {
                    ctx.send_session(SessionOutboundMessage::AgentPermissionResolved {
                        payload: Box::new(AgentPermissionResolvedPayload {
                            subscription_id: None,
                            agent_id: identifier,
                            request_id,
                            resolution: response,
                        }),
                    })
                    .await;
                }
            }
            Err(error) => {
                // Upstream logs the failure, then rethrows it: the session dispatcher answers
                // the request with `handler_error`.
                ctx.send_activity_log_error(format!(
                    "Failed to respond to agent permission: {error}"
                ))
                .await;
                ctx.send_handler_error(request_id, "agent_permission_response", &error)
                    .await;
            }
        }
    }

    async fn handle_append_timeline(
        &self,
        ctx: &SessionContext,
        request: paseo_protocol::AgentTimelineAppendRequestPayload,
    ) {
        let result = self
            .append_timeline(
                ctx.plugin_id.as_ref(),
                &request.agent_id,
                request.item,
                ctx.applies_timeline_rewinds(),
            )
            .await;
        match result {
            Ok((seq, epoch)) => {
                ctx.send_session(SessionOutboundMessage::AgentTimelineAppendResponse {
                    payload: Box::new(paseo_protocol::AgentTimelineAppendResponsePayload {
                        request_id: request.request_id,
                        seq,
                        epoch,
                    }),
                })
                .await;
            }
            Err(error) => {
                ctx.send_handler_error(request.request_id, "agent.timeline.append.request", &error)
                    .await;
            }
        }
    }

    pub(super) async fn append_timeline(
        &self,
        plugin_id: Option<&paseo_protocol::PluginId>,
        agent_id: &str,
        item: paseo_protocol::AgentTimelineAppendItem,
        applies_rewinds: bool,
    ) -> Result<(u64, String), String> {
        let plugin_id = plugin_id.ok_or("Only plugin sessions can append plugin timeline items")?;
        let paseo_protocol::AgentTimelineAppendItem::Plugin {
            id,
            kind,
            version,
            data,
        } = item;
        let kind = paseo_protocol::PluginId::new(kind.clone()).map_err(|_| format!(
            "Plugin timeline item kind must start with a lowercase letter and contain only lowercase letters, digits, and dashes: {}", json!(kind)
        ))?;
        if serde_json::to_vec(&data)
            .map_err(|error| error.to_string())?
            .len()
            > 65_536
        {
            return Err("Plugin timeline item data exceeds 65536 bytes".into());
        }

        if !self.has_live_agent(agent_id).await {
            return Err(format!("Unknown agent '{agent_id}'"));
        }
        let record = load_agent_record(&self.inner, agent_id).await?;
        check_visible_agent(agent_id, Some(&record), None)?;
        let provider = record.provider;
        let item = AgentTimelineItem::Plugin {
            id,
            plugin_id: plugin_id.clone(),
            kind: kind.into_string(),
            version: version.0 as f64,
            data,
        };
        let (seq, epoch, count) = persist_timeline_event(
            self.inner.clone(),
            agent_id,
            &provider,
            &item,
            None,
            None,
            None,
        )
        .await
        .ok_or("Failed to persist plugin timeline item")?;
        deliver_agent_stream(
            self.inner.clone(),
            agent_id,
            AgentStreamPayload {
                subscription_id: None,
                agent_id: agent_id.to_owned(),
                event: AgentStreamEvent::Timeline {
                    provider,
                    item: Box::new(item),
                    turn_id: None,
                    turn_metrics: None,
                },
                timestamp: iso8601_utc_now(),
                seq: Some(seq),
                epoch: Some(epoch.clone()),
            },
            count,
        )
        .await;
        update_activity(&self.inner, agent_id, |record| {
            record.updated_at = workspace_actions::next_updated_at(record);
        })
        .await
        .ok_or("Failed to persist agent snapshot")?;
        Ok((seq, history::wire_epoch(&epoch, count, applies_rewinds)))
    }

    /// Upstream `handleAgentTimelineSubscription` (session.ts:1673-1705): a new owned
    /// subscription per request (replace semantics for legacy sources), attached before the
    /// response so a row appended meanwhile is delivered live. Agent ids are not validated and
    /// an empty list is a valid subscription that delivers nothing. No rows are replayed;
    /// history is read with `fetch_agent_timeline_request`.
    async fn handle_set_timeline_subscription(
        &self,
        ctx: &SessionContext,
        request: SetAgentTimelineSubscriptionRequestPayload,
    ) {
        let ids = match ctx.begin_subscription(&request.request_id, None) {
            Ok(ids) => ids,
            Err(message) => {
                ctx.send_handler_error(
                    request.request_id,
                    "agent.timeline.set_subscription.request",
                    message,
                )
                .await;
                return;
            }
        };
        let agent_ids: BTreeSet<String> = request.agent_ids.into_iter().collect();
        register_delivery_connection(self.inner.clone(), ctx).await;
        let release = ctx.timeline_subscription_release(ids.id.clone());
        let subscription_id = ctx.owned_frame_tag(&ids.response_id);
        for displaced in ctx.register_subscription_with_publish(
            TIMELINES_SUBSCRIPTION_FAMILY,
            ids.clone(),
            release,
            || {
                ctx.add_timeline_subscription(&ids, agent_ids.clone());
            },
        ) {
            displaced().await;
        }
        let place =
            json!({"type": "agent.timeline.set_subscription.request", "agentIds": agent_ids});
        ctx.hold_subscription_to(&ids.id, Needs::scope(place));
        let mut payload = SetAgentTimelineSubscriptionResponsePayload {
            subscription_id,
            agent_ids: agent_ids.into_iter().collect(),
            request_id: request.request_id,
            timelines: None,
            agents: None,
        };
        if let Some(cursors) = request.cursors {
            self.answer_timeline_freshness(&mut payload, cursors, ctx.applies_timeline_rewinds())
                .await;
        }
        ctx.send_session(
            SessionOutboundMessage::AgentTimelineSetSubscriptionResponse {
                payload: Box::new(payload),
            },
        )
        .await;
    }

    async fn answer_timeline_freshness(
        &self,
        payload: &mut SetAgentTimelineSubscriptionResponsePayload,
        mut cursors: BTreeMap<String, paseo_protocol::AgentTimelineCursor>,
        applies_rewinds: bool,
    ) {
        let timelines = payload.timelines.insert(BTreeMap::new());
        let agents = payload.agents.insert(BTreeMap::new());
        // Read all snapshots before comparing heads so writes during snapshot
        // collection force a catch-up. A persisted record alone is never current.
        let mut candidates = Vec::new();
        for id in &payload.agent_ids {
            let Some(cursor) = cursors.remove(id) else {
                continue;
            };
            timelines.insert(id.clone(), TimelineFreshness::Behind);
            if let LiveSession::Open(session) = live_session(&self.inner, id).await
                && let Ok(record) = load_agent_record(&self.inner, id).await
            {
                let snapshot = snapshot_from_record_live(self.inner.clone(), &record).await;
                candidates.push((snapshot, session, cursor));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let current = with_agent_database(self.inner.paseo_home.clone(), move |database| {
            let backend = create_sqlite_timeline_backend(database);
            let mut current = Vec::new();
            for (snapshot, session, cursor) in candidates {
                let scope = TimelineScope::root(snapshot.id.clone());
                if let Ok(Some(head)) = backend.head(&scope)
                    && !session.is_closed()
                    && u64::try_from(head.seq) == Ok(cursor.seq)
                    && history::wire_epoch(&head.epoch, head.retirement_count, applies_rewinds)
                        == cursor.epoch
                {
                    current.push(snapshot);
                }
            }
            Ok(current)
        })
        .await;
        for snapshot in current.unwrap_or_default() {
            timelines.insert(snapshot.id.clone(), TimelineFreshness::Current);
            agents.insert(snapshot.id.clone(), snapshot);
        }
    }

    /// Upstream `session.events.set_subscription.request` (session.ts:3501-3525): a new owned
    /// subscription per request (replace semantics for legacy sources); no snapshot.
    async fn handle_set_events_subscription(
        &self,
        ctx: &SessionContext,
        request: SessionEventsSetSubscriptionRequestPayload,
    ) {
        let ids = match ctx.begin_subscription(&request.request_id, None) {
            Ok(ids) => ids,
            Err(message) => {
                ctx.send_handler_error(
                    request.request_id,
                    "session.events.set_subscription.request",
                    message,
                )
                .await;
                return;
            }
        };
        register_delivery_connection(self.inner.clone(), ctx).await;
        let release = ctx.event_subscription_release(ids.id.clone());
        let subscription_id = ctx.owned_frame_tag(&ids.response_id);
        let executions = &SessionEventSubscription::HubExecutionAgentUpdate;
        let observes_executions = request.events.contains(executions);
        for displaced in ctx.register_subscription_with_publish(
            EVENTS_SUBSCRIPTION_FAMILY,
            ids.clone(),
            release,
            || {
                ctx.add_event_subscription(
                    &ids,
                    request.events.into_iter().collect(),
                    request.notifications == Some(true),
                );
            },
        ) {
            displaced().await;
        }
        ctx.send_session(
            SessionOutboundMessage::SessionEventsSetSubscriptionResponse {
                payload: Box::new(SessionEventsSetSubscriptionResponsePayload {
                    request_id: request.request_id,
                    subscription_id: subscription_id.clone(),
                }),
            },
        )
        .await;
        if observes_executions {
            self.replay_executions(ctx, subscription_id).await;
        }
    }

    async fn respond_to_permission(
        &self,
        ctx: &SessionContext,
        identifier: &str,
        request_id: &str,
        response: AgentPermissionResponsePayload,
    ) -> Result<(), String> {
        let inner = self.inner.clone();
        let records = load_agent_records(inner.clone()).await?;
        let resolution = resolve_agent_identifier(&records, identifier);
        let agent_id = resolution.resolved.ok_or(resolution.error)?;
        register_agent_observer(inner.clone(), ctx, agent_id.clone()).await;
        self.answer_agent_permission(&agent_id, request_id, response)
            .await
    }

    /// Who causes the tool calls of an agent.
    pub(crate) async fn tool_caller(&self, agent_id: &str) -> Caller {
        plugin_events::turn_caller(&self.inner, agent_id)
            .await
            .with_agent(agent_id)
    }

    pub(crate) async fn answer_agent_permission(
        &self,
        agent_id: &str,
        request_id: &str,
        response: AgentPermissionResponsePayload,
    ) -> Result<(), String> {
        let commands = session_command_sender(self.inner.clone(), agent_id)
            .await
            .ok_or_else(|| {
                ClaudeError::UnknownPermission {
                    id: request_id.to_owned(),
                }
                .to_string()
            })?;
        let (respond, outcome) = oneshot::channel();
        commands
            .send(SessionCommand::Permission {
                request_id: request_id.to_owned(),
                response,
                caller: caller::current().map(Box::new),
                respond,
            })
            .await
            .map_err(|_| "Agent session is no longer running".to_owned())?;
        outcome.await.map_err(|_| {
            "Agent session stopped before the permission response completed".to_owned()
        })?
    }

    /// Registers one directory subscriber under its host-assigned id; updates
    /// carry the id the client sees (`response_id`). A legacy source's earlier
    /// agent subscription is released first (upstream legacy slot).
    async fn register_agent_subscriber(
        &self,
        ctx: &SessionContext,
        ids: OwnedSubscriptionIds,
        filter: Arc<DirectoryFilter>,
        sync_generation: Option<String>,
    ) {
        let subscription_id = ids.id.clone();
        let subscriber = AgentSubscriber {
            source: ctx.clone(),
            updates: ctx.subscription_outbound(&ids.id),
            connection_id: ctx.connection_id(),
            response_id: ids.response_id.clone(),
            outbound: ctx.outbound(),
            permission_access: agent_permission_event_access(ctx),
            implicit: implicit_agent_delivery(ctx),
            filter,
            sync_generation,
            last_sequence: 0,
            delivered: None,
            bootstrap: Some(Vec::new()),
        };
        self.inner
            .state
            .lock()
            .await
            .subscribers
            .insert(subscription_id.clone(), subscriber);

        // Watch before awaiting displaced releases so disconnect removes this
        // subscriber even while registration is still finishing.
        let inner = self.inner.clone();
        let disconnect_subscription_id = subscription_id.clone();
        let disconnect_watch = ctx.disconnect_watch();
        tokio::spawn(async move {
            let mut disconnect_watch = disconnect_watch;
            let _ = disconnect_watch
                .wait_for(|disconnected| *disconnected)
                .await;
            inner
                .state
                .lock()
                .await
                .subscribers
                .remove(&disconnect_subscription_id);
        });

        let inner = self.inner.clone();
        let release_subscription_id = subscription_id.clone();
        let release = move || -> crate::router::SubscriptionReleaseFuture {
            let inner = inner.clone();
            let subscription_id = release_subscription_id.clone();
            Box::pin(async move {
                inner
                    .state
                    .lock()
                    .await
                    .subscribers
                    .remove(&subscription_id);
            })
        };
        for displaced in
            ctx.register_subscription(AGENTS_SUBSCRIPTION_FAMILY, ids, Box::new(release))
        {
            #[cfg(test)]
            SubscriptionTestHooks::run(&self.inner.subscription_hooks.before_displaced_release)
                .await;
            displaced().await;
        }
    }

    async fn fetch_agent_entries(
        &self,
        request: &FetchAgentsRequestPayload,
        filter: &DirectoryFilter,
    ) -> Result<directory::Listing, directory::ListingError> {
        directory::list(self.inner.clone(), request, filter).await
    }
}

/// Why a send was not accepted.
#[derive(Clone, Debug)]
enum SendAgentError {
    /// The stored agent could not be loaded; reported like upstream `agent_resume_failed`.
    Resume(AgentResumeError),
    Rejected(String),
}

impl From<String> for SendAgentError {
    fn from(error: String) -> Self {
        Self::Rejected(error)
    }
}

/// A queued send (upstream session.ts:10277): the receipt store admits the message, and only
/// a message the queue now owns is handed to the agent's live session for dispatch.
///
/// Admission and the hand-off (or the withdrawal of a message no session took) run on a
/// daemon task, as upstream schedules dispatch from admission itself (delivery.ts:982-1007):
/// a sender that disconnects while the agent loads does not strand its durable row.
async fn send_queued_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    request: &SendAgentMessageRequestPayload,
    delivery: QueuedDelivery,
) -> Result<Option<QueuedSendReceipt>, SendAgentError> {
    // Upstream resolves the prompt before admitting it anywhere: an unreadable uploaded image
    // rejects the send instead of failing its later dispatch.
    send_request_prompt(&inner, request, false).await?;
    let agent_id = agent_id.to_owned();
    let request = request.clone();
    caller::spawn(async move { admit_queued_message(inner, &agent_id, &request, delivery).await })
        .await
        .map_err(|error| format!("agent message queue task failed: {error}"))?
}

async fn admit_queued_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    request: &SendAgentMessageRequestPayload,
    delivery: QueuedDelivery,
) -> Result<Option<QueuedSendReceipt>, SendAgentError> {
    let message_id = request
        .message_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let behavior = delivery.behavior;
    let immediate = delivery.immediate_when_idle || request.source_agent_id.is_none();
    let admission = accept_queued_message_with_receipt(
        inner.clone(),
        agent_id,
        &message_id,
        request,
        &delivery,
    )
    .await?;
    match admission {
        QueuedMessageAdmission::Inserted { outcome, claim } => {
            let mut receipt = queued_send_receipt(
                inner.clone(),
                agent_id,
                message_id.clone(),
                behavior,
                immediate,
            )
            .await;
            let result = hand_queue_to_session(inner.clone(), agent_id, &message_id).await;
            // Avoid rewriting the record on every send. Recheck under the storage lock.
            if result.is_ok()
                && request.source_agent_id.is_none()
                && let Some(title) = derive_initial_agent_title(&request.text)
                && load_agent_record(&inner, agent_id)
                    .await
                    .as_ref()
                    .is_ok_and(needs_provisional_title)
                && let Some((record, true)) = update_activity(&inner, agent_id, move |record| {
                    set_provisional_title(record, Some(title))
                })
                .await
            {
                broadcast_agent_status(inner.clone(), agent_id, record).await;
            }
            receipt.disposition =
                settle_queued_handoff(&inner, agent_id, &message_id, &outcome, result.clone())
                    .await;
            // Even a failed withdrawal ends this attempt. The durable row still owns delivery.
            drop(claim);
            result.map(|()| Some(receipt))
        }
        QueuedMessageAdmission::HandingOff(mut outcome) => {
            let receipt = queued_send_receipt(
                inner.clone(),
                agent_id,
                message_id.clone(),
                behavior,
                immediate,
            )
            .await;
            let settled = outcome
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|settled| settled.clone());
            settled
                .unwrap_or_else(|| Err(SendAgentError::Rejected(agent_session_stopped_message())))
                .map(|()| Some(receipt))
        }
        // Upstream answers a matching duplicate with the queue's existing receipt
        // (delivery.ts:1259-1264). Resume if its original session has since stopped.
        QueuedMessageAdmission::AlreadyQueued { held } => {
            resume_on_retry(&inner, agent_id, &message_id, held).await;
            let receipt =
                queued_send_receipt(inner.clone(), agent_id, message_id, behavior, immediate).await;
            Ok(Some(receipt))
        }
        QueuedMessageAdmission::AlreadyDelivered => Ok(None),
        QueuedMessageAdmission::Conflict => Err(SendAgentError::Rejected(
            "agent_request_key_conflict".to_owned(),
        )),
        QueuedMessageAdmission::Full { limit } => Err(SendAgentError::Rejected(format!(
            "Agent message queue is full (limit {limit})"
        ))),
    }
}

/// A direct send. With a message id the receipt store answers retries and conflicts first
/// (`messageReceipts.send`); the agent is loaded only to dispatch a new message.
async fn send_direct_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    request: &SendAgentMessageRequestPayload,
    behavior: AgentActiveTurnBehavior,
    ctx: &SessionContext,
    provider_switch: Option<&paseo_protocol::QueuedProviderSwitch>,
) -> Result<Option<QueuedSendReceipt>, SendAgentError> {
    if let Some(message_id) = request.message_id.as_deref() {
        return match send_direct_with_receipt(
            inner,
            agent_id,
            message_id,
            request,
            behavior,
            ctx,
            provider_switch,
        )
        .await?
        {
            DirectSendAdmission::Delivered => Ok(None),
            DirectSendAdmission::Queued(receipt) => Ok(Some(receipt)),
        };
    }
    plugin_policy::check_message(&inner, agent_id, request, None, behavior, false).await?;
    let prompt = send_request_prompt(&inner, request, true).await?;
    let commands = resume::session_for_message(inner.clone(), agent_id)
        .await
        .map_err(SendAgentError::Resume)?;
    let queue_stop_generation = current_queue_stop_generation(inner, agent_id).await;
    send_direct_prompt(
        &commands,
        agent_id,
        prompt,
        DirectDelivery::Client(behavior),
        request.session_mode.clone(),
        queue_stop_generation,
        Some(ctx),
    )
    .await?;
    Ok(None)
}

async fn is_claude_agent(inner: &AgentServiceInner, agent_id: &str) -> Result<bool, String> {
    let Some(record) = lookup_agent_record(inner, agent_id).await? else {
        return Ok(false);
    };
    let provider = resolve_provider(inner, &record.provider).await?;
    Ok(provider.is_none_or(|provider| provider.kind == ProviderKind::Claude))
}

/// A direct send's prompt, with its uploaded images read back (upstream `resolveAgentPrompt`
/// runs before the message is admitted, so a failure rejects the send).
async fn send_request_prompt(
    inner: &Arc<AgentServiceInner>,
    request: &SendAgentMessageRequestPayload,
    store_inline: bool,
) -> Result<prompt::AgentPrompt, SendAgentError> {
    if let Some(mode) = request
        .session_mode
        .as_deref()
        .filter(|mode| !mode.is_empty())
        && is_claude_agent(inner, &request.agent_id)
            .await
            .map_err(SendAgentError::Rejected)?
    {
        config::validate_claude_mode(mode).map_err(SendAgentError::Rejected)?;
    }
    let mut prompt = prompt::resolve_prompt(
        inner.paseo_home.clone(),
        request.text.clone(),
        request.images.clone().unwrap_or_default(),
        request
            .attachments
            .as_ref()
            .map(|attachments| attachments.0.clone())
            .unwrap_or_default(),
        store_inline,
    )
    .await
    .map_err(SendAgentError::Rejected)?;
    prompt.client_message_id = request.message_id.clone();
    Ok(prompt)
}

impl AgentServiceState {
    fn watch_dispatch(&mut self, key: &str, ctx: Option<&SessionContext>) {
        let Some(ctx) = ctx else { return };
        let handoff = self.queued_handoffs.get(key);
        if handoff.is_some_and(|h| h.disposition.is_some()) {
            return;
        }
        let (send, receive) = oneshot::channel();
        if let Some(reason) = handoff.and_then(|h| h.dispatch_failure) {
            let _ = send.send(reason);
        } else {
            let listeners = self.queue_listeners.entry(key.to_owned()).or_default();
            listeners.retain(|_, sender| !sender.is_closed());
            listeners.insert(ctx.connection_id(), send);
        }
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut disconnected = ctx.disconnect_watch();
            let result = tokio::select! {
                _ = disconnected.wait_for(|closed| *closed) => return,
                result = receive => result,
            };
            if let Ok(reason) = result {
                ctx.send_activity_log_error(format!(
                    "Failed to dispatch queued agent message: {reason}"
                ))
                .await;
            }
        });
    }
}

impl AgentServiceInner {
    async fn dispatch_failed(&self, agent_id: &str, message_id: &str, reason: &'static str) {
        let key = direct_message_receipt_key(agent_id, message_id);
        let mut state = self.state.lock().await;
        let removed = state
            .finish_subscriptions
            .reject_queued(&key, agent_id, message_id);
        if let Some(handoff) = state.queued_handoffs.get_mut(&key) {
            handoff.dispatch_failure = Some(reason);
        }
        if let Some(listeners) = state.queue_listeners.remove(&key) {
            for sender in listeners.into_values() {
                let _ = sender.send(reason);
            }
        }
        drop(state);
        self.forget_subscriptions(removed).await;
    }
}

// Never forward the provider's error detail (it can contain arbitrary stderr).
fn dispatch_failure_reason(error: &SendAgentError) -> &'static str {
    use AgentResumeFailureReason::*;
    let SendAgentError::Resume(error) = error else {
        return "Claude stopped before taking the queued message";
    };
    match error.reason {
        AgentNotFound => "The agent is no longer available",
        ProviderUnavailable => "The agent's provider is unavailable",
        WorkingDirectoryMissing => "The agent's working directory is missing",
        InvalidConfiguration => "The agent configuration is invalid",
        Storage => "Unable to read the stored agent",
        ClaudeCliUnavailable => "Claude Code CLI is not available",
        ClaudeExited => "Claude exited while resuming the agent",
        ClaudeInitializeTimeout => "Claude took too long to initialize",
        ClaudeLaunchFailed => "Unable to start Claude",
    }
}

/// Only retry a lost hand-off. A live actor owns ordinary failures and holds its queue.
async fn offer_queue(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: Option<&str>,
) -> Result<(), SendAgentError> {
    let mut changes = inner.agent_changes.subscribe();
    while inner.state.lock().await.restarting.contains(agent_id) {
        if changes.changed().await.is_err() {
            return Err(SendAgentError::Rejected(agent_session_stopped_message()));
        }
    }
    for _ in 0..QUEUE_HANDOFF_ATTEMPTS {
        let commands = match provider_switch::next_in_queue(inner, agent_id).await {
            Some((switch, message_id)) => {
                provider_switch::session_for(inner.clone(), agent_id, switch, message_id).await
            }
            None => resume::session_for_queue(inner.clone(), agent_id).await,
        }
        .map_err(SendAgentError::Resume)?;
        let (done, taken) = oneshot::channel();
        if commands
            .send(SessionCommand::FlushQueue { done })
            .await
            .is_err()
        {
            continue;
        }
        match taken.await {
            Ok(QueueFlushOutcome::Owned) => return Ok(()),
            Ok(QueueFlushOutcome::DispatchFailed(_)) => {
                eprintln!("queued message dispatch failed: agent_id={agent_id}");
                hold_agent_queue(inner.clone(), agent_id).await;
                if let Some(id) = message_id {
                    inner
                        .dispatch_failed(agent_id, id, "Claude could not start the queued turn")
                        .await;
                }
                return Ok(());
            }
            Err(_) => continue,
        }
    }
    Err(SendAgentError::Rejected(agent_session_stopped_message()))
}

async fn hand_queue_to_session(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
) -> Result<(), SendAgentError> {
    let Err(failure) = offer_queue(&inner, agent_id, Some(message_id)).await else {
        return match queued_message_discarded(&inner, agent_id, message_id).await {
            Some(error) => Err(SendAgentError::Rejected(error)),
            None => Ok(()),
        };
    };
    match withdraw_queued_message(inner.clone(), agent_id, message_id).await {
        Ok(WithdrawStoreResult::Withdrawn { .. }) => Err(failure),
        Ok(WithdrawStoreResult::AlreadyDispatching) => Ok(()),
        Ok(WithdrawStoreResult::NotFound) => {
            if queued_message_delivered(&inner, agent_id, message_id).await {
                Ok(())
            } else {
                Err(failure)
            }
        }
        Err(error) => {
            // No confirmed withdrawal: the next flush can still deliver this row.
            eprintln!("queued message withdrawal failed: agent_id={agent_id} error={error}");
            inner
                .dispatch_failed(agent_id, message_id, dispatch_failure_reason(&failure))
                .await;
            Ok(())
        }
    }
}

async fn resume_on_retry(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
    held: bool,
) {
    if !held && !matches!(live_session(inner, agent_id).await, LiveSession::Open(_)) {
        resume_owned_queue(
            claim_agent_queue(inner, agent_id),
            Some(message_id.to_owned()),
        );
    }
}

/// Both startup and an accepted retry own the claim before returning to the caller.
/// A failed restart never withdraws an already accepted row.
fn resume_owned_queue(claim: QueueClaim, retry_id: Option<String>) {
    let inner = claim.inner.clone();
    let mut tasks = inner
        .creations
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if tasks.closed {
        return;
    }
    while tasks.tasks.try_join_next().is_some() {}
    tasks.tasks.spawn(caller::carry(async move {
        let inner = &claim.inner;
        let id = &claim.agent_id;
        if let Err(error) = offer_queue(inner, id, retry_id.as_deref()).await {
            if let SendAgentError::Resume(resume) = &error {
                resume.log(id);
            }
            let reason = dispatch_failure_reason(&error);
            eprintln!("queued message dispatch failed: agent_id={id} reason={reason}");
            hold_agent_queue(inner.clone(), id).await;
            if let Some(message_id) = retry_id {
                inner.dispatch_failed(id, &message_id, reason).await;
            }
        }
    }));
}

async fn queued_message_discarded(
    inner: &AgentServiceInner,
    agent_id: &str,
    message_id: &str,
) -> Option<String> {
    let key = direct_message_receipt_key(agent_id, message_id);
    inner
        .state
        .lock()
        .await
        .queued_handoffs
        .get(&key)
        .and_then(|handoff| handoff.discarded.clone())
}

async fn queued_message_delivered(
    inner: &AgentServiceInner,
    agent_id: &str,
    message_id: &str,
) -> bool {
    let key = direct_message_receipt_key(agent_id, message_id);
    inner
        .state
        .lock()
        .await
        .queued_handoffs
        .get(&key)
        .is_some_and(|handoff| handoff.disposition.is_some())
}

/// Publishes a hand-off's outcome to the sends sharing it, then retires the hand-off. A send
/// arriving later finds the row still queued (accepted) or gone (withdrawn) and admits itself.
async fn settle_queued_handoff(
    inner: &AgentServiceInner,
    agent_id: &str,
    message_id: &str,
    outcome: &Arc<watch::Sender<Option<QueuedHandoffOutcome>>>,
    result: QueuedHandoffOutcome,
) -> Option<PromptDisposition> {
    let key = direct_message_receipt_key(agent_id, message_id);
    let mut state = inner.state.lock().await;
    if result.is_err() {
        state.queue_listeners.remove(&key);
    }
    outcome.send_replace(Some(result));
    if state
        .queued_handoffs
        .get(&key)
        .is_some_and(|handoff| Weak::ptr_eq(&handoff.outcome, &Arc::downgrade(outcome)))
    {
        return state
            .queued_handoffs
            .remove(&key)
            .and_then(|h| h.disposition);
    }
    None
}

async fn withdraw_queued_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
) -> Result<WithdrawStoreResult, String> {
    let id = Utf16Text::from(message_id);
    let result = queue_sync::mutate_with(
        &inner,
        agent_id,
        move |store, recipient| {
            // An edit relies on getting the complete prompt back. Verify the
            // stored shape before deleting it, under the same queue write lock.
            if let Some(row) = store
                .list_by_recipient(recipient)?
                .iter()
                .find(|row| row.id == id && row.state == QueuedMessageState::Queued)
            {
                queue_sync::project(row)
                    .map_err(paseo_core::database::DatabaseError::InvalidInput)?;
            }
            store.withdraw(recipient, id)
        },
        |windows, result| {
            if let WithdrawStoreResult::Withdrawn { item } = result {
                windows.withdraw(agent_id, item.seq);
            }
        },
    )
    .await;
    if matches!(result, Ok(WithdrawStoreResult::Withdrawn { .. })) {
        let mut state = inner.state.lock().await;
        let key = direct_message_receipt_key(agent_id, message_id);
        state.queue_listeners.remove(&key);
        let removed = state.finish_subscriptions.reject(&key);
        drop(state);
        inner.forget_subscriptions(removed).await;
    }
    note_agent_change(&inner);
    result
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PromptDisposition {
    TurnStarted,
    Steered,
}

#[derive(Debug)]
pub(crate) struct QueuedSendReceipt {
    pub(crate) message_id: String,
    pub(crate) behavior: AgentActiveTurnBehavior,
    pub(crate) guidance: String,
    pub(crate) disposition: Option<PromptDisposition>,
}

/// `immediate`: an idle agent gets the message without waiting for more.
async fn queued_send_receipt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: String,
    behavior: AgentActiveTurnBehavior,
    immediate: bool,
) -> QueuedSendReceipt {
    let can_steer = can_steer(&inner, agent_id).await;
    let running = agent_has_in_flight_run(inner, agent_id).await;
    let behavior = if behavior == AgentActiveTurnBehavior::Steer && running && !can_steer {
        AgentActiveTurnBehavior::Queue
    } else {
        behavior
    };
    QueuedSendReceipt {
        message_id,
        behavior,
        guidance: guidance::message(behavior, running, can_steer, immediate),
        disposition: None,
    }
}

/// Whether a message can join a running turn of the agent.
async fn can_steer(inner: &AgentServiceInner, agent_id: &str) -> bool {
    let state = inner.state.lock().await;
    let live = state.live.get(agent_id);
    live.is_none_or(|live| !live.cannot_steer)
}

async fn agent_has_in_flight_run(inner: Arc<AgentServiceInner>, agent_id: &str) -> bool {
    let live = inner.state.lock().await.live.get(agent_id).cloned();
    let Some(live) = live else {
        return false;
    };
    if live.active_turn.is_some() {
        return true;
    }
    let storage = inner.storage.clone();
    let agent_id = agent_id.to_owned();
    match tokio::task::spawn_blocking(move || storage.get(&agent_id)).await {
        Ok(Ok(Some(record))) => {
            record.last_status == paseo_core::agent_storage::AgentStatus::Running
        }
        _ => false,
    }
}

enum DirectSendAdmission {
    Delivered,
    Queued(QueuedSendReceipt),
}

enum QueuedMessageAdmission {
    /// This send wrote the row and runs its hand-off, publishing the outcome here. The claim
    /// on the agent's queue lasts until the hand-off ends.
    Inserted {
        outcome: Arc<watch::Sender<Option<QueuedHandoffOutcome>>>,
        claim: QueueClaim,
    },
    /// An earlier send of the message is handing it off: this send shares that outcome.
    HandingOff(watch::Receiver<Option<QueuedHandoffOutcome>>),
    /// The queue already owns the message from an earlier, accepted send; `held` is whether
    /// its row waits, held, for the next prompt to reopen the queue.
    AlreadyQueued {
        held: bool,
    },
    AlreadyDelivered,
    Conflict,
    Full {
        limit: i64,
    },
}

async fn send_agent_message_response(
    ctx: &SessionContext,
    request_id: &str,
    agent_id: &str,
    result: Result<Option<QueuedSendReceipt>, SendAgentError>,
) {
    if *ctx.disconnect_watch().borrow() {
        return;
    }
    let (queued, error, error_code) = match result {
        Ok(queued) => (queued, None, None),
        Err(SendAgentError::Rejected(error)) => (None, Some(error), None),
        Err(SendAgentError::Resume(error)) => {
            error.log(agent_id);
            let message = error.client_message();
            ctx.send_activity_log_error(format!("Failed to send agent message: {message}"))
                .await;
            (
                None,
                Some(message),
                Some(AGENT_RESUME_FAILED_CODE.to_owned()),
            )
        }
    };
    ctx.send_session(SessionOutboundMessage::SendAgentMessageResponse {
        payload: Box::new(SendAgentMessageResponsePayload {
            request_id: request_id.to_owned(),
            agent_id: agent_id.to_owned(),
            accepted: error.is_none(),
            error_code,
            delivery_status: queued.as_ref().map(|_| QueuedDeliveryStatus::Queued),
            message_id: queued.as_ref().map(|receipt| receipt.message_id.clone()),
            active_turn_behavior: queued.as_ref().map(|receipt| receipt.behavior),
            guidance: queued.as_ref().map(|receipt| receipt.guidance.clone()),
            error: RequiredNullable::from(error),
        }),
    })
    .await;
}

fn agent_permission_event_access(ctx: &SessionContext) -> AgentPermissionEventAccess {
    let read_probe = SessionInboundMessage::FetchAgent {
        request_id: String::new(),
        agent_id: String::new(),
    };
    let write_probe = SessionInboundMessage::CancelAgent {
        request_id: None,
        agent_id: String::new(),
    };
    AgentPermissionEventAccess {
        request: ctx.allows_inbound(&read_probe),
        resolution: ctx.allows_inbound(&write_probe),
    }
}

/// How a source receives agent events it did not subscribe to (upstream implicit delivery,
/// `COMPAT(ownedSubscriptions)`): only legacy sources do, and each hello capability opts one
/// kind of event out.
#[derive(Clone, Copy)]
struct ImplicitAgentDelivery {
    /// `agent_stream` / `agent_status` without a timeline subscription.
    streams: bool,
    capabilities: crate::router::DeliveryCapabilities,
    /// `agent_permission_request` / `agent_permission_resolved` without an event subscription.
    events: bool,
}

fn implicit_agent_delivery(ctx: &SessionContext) -> ImplicitAgentDelivery {
    ImplicitAgentDelivery {
        streams: ctx.receives_implicit_agent_streams(),
        capabilities: ctx.delivery_capabilities(),
        events: ctx.receives_implicit_agent_events(),
    }
}

/// Registers the source for the agent's implicit stream and permission delivery. Modern
/// sources receive agent events only through their owned subscriptions, so nothing is
/// registered for them.
async fn register_agent_observer(
    inner: Arc<AgentServiceInner>,
    ctx: &SessionContext,
    agent_id: String,
) {
    let implicit = implicit_agent_delivery(ctx);
    if !implicit.streams && !implicit.events {
        return;
    }
    let connection_id = ctx.connection_id();
    {
        let mut state = inner.state.lock().await;
        state
            .observers
            .entry(connection_id)
            .or_insert_with(|| AgentStreamObserver {
                outbound: ctx.outbound(),
                permission_access: agent_permission_event_access(ctx),
                implicit,
                agent_ids: HashSet::new(),
            })
            .agent_ids
            .insert(agent_id.clone());
    }
    let disconnect_watch = ctx.disconnect_watch();
    tokio::spawn(async move {
        let mut disconnect_watch = disconnect_watch;
        let _ = disconnect_watch
            .wait_for(|disconnected| *disconnected)
            .await;
        let mut state = inner.state.lock().await;
        let remove_observer = if let Some(observer) = state.observers.get_mut(&connection_id) {
            observer.agent_ids.remove(&agent_id);
            observer.agent_ids.is_empty()
        } else {
            false
        };
        if remove_observer {
            state.observers.remove(&connection_id);
        }
    });
}

/// Legacy sources opt out of permission events and timeline streams independently.
async fn register_agent_event_connection(inner: Arc<AgentServiceInner>, ctx: &SessionContext) {
    register_after_hello(inner, ctx, std::future::ready(true)).await;
}

async fn register_after_hello(
    inner: Arc<AgentServiceInner>,
    ctx: &SessionContext,
    send_hello: impl Future<Output = bool>,
) -> bool {
    let implicit = implicit_agent_delivery(ctx);
    if !implicit.events && !implicit.streams {
        return send_hello.await;
    }
    let connection_id = ctx.connection_id();
    let connection = AgentEventConnection {
        implicit,
        outbound: ctx.outbound(),
        permission_access: agent_permission_event_access(ctx),
    };
    let should_watch = {
        let mut state = inner.state.lock().await;
        // Queue server_info first in the socket FIFO. Fan-out needs this lock,
        // so even an immediate write cannot expose a gap before registration.
        if !send_hello.await {
            return false;
        }
        state
            .agent_event_connections
            .insert(connection_id, connection)
            .is_none()
    };
    if !should_watch {
        return true;
    }
    let disconnect_watch = ctx.disconnect_watch();
    tokio::spawn(async move {
        let mut disconnect_watch = disconnect_watch;
        let _ = disconnect_watch
            .wait_for(|disconnected| *disconnected)
            .await;
        inner
            .state
            .lock()
            .await
            .agent_event_connections
            .remove(&connection_id);
    });
    true
}

/// Registers a source that owns timeline or event subscriptions, so agent events reach them
/// until the source disconnects.
async fn register_delivery_connection(inner: Arc<AgentServiceInner>, ctx: &SessionContext) {
    let connection_id = ctx.connection_id();
    let inserted = {
        let mut state = inner.state.lock().await;
        match state.delivery_connections.entry(connection_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(ctx.clone());
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    };
    if !inserted {
        return;
    }
    let disconnect_watch = ctx.disconnect_watch();
    tokio::spawn(async move {
        let mut disconnect_watch = disconnect_watch;
        let _ = disconnect_watch
            .wait_for(|disconnected| *disconnected)
            .await;
        inner
            .state
            .lock()
            .await
            .delivery_connections
            .remove(&connection_id);
    });
}

async fn send_direct_prompt(
    commands: &mpsc::Sender<SessionCommand>,
    agent_id: &str,
    prompt: prompt::AgentPrompt,
    delivery: DirectDelivery,
    session_mode: Option<String>,
    queue_stop_generation: u64,
    requester: Option<&SessionContext>,
) -> Result<(), String> {
    let (respond, response) = oneshot::channel();
    if commands
        .send(SessionCommand::SendPrompt {
            prompt: Box::new(prompt),
            delivery,
            session_mode,
            queue_stop_generation,
            before_dispatch: None,
            caller: caller::current().map(Box::new),
            respond,
        })
        .await
        .is_err()
    {
        return Err("Agent session is no longer running".to_owned());
    }
    // The actor now owns the prompt. Only the client's start wait is cancellable.
    let result = match requester {
        Some(ctx) => ctx
            .until_disconnect(response)
            .await
            .ok_or("Requester disconnected")?,
        None => response.await,
    };
    let dispatched = result.unwrap_or_else(|_| Err(agent_session_stopped_message()))?;
    let Some(started) = dispatched else {
        return Ok(());
    };
    let wait = run_start::wait_for_run_start(
        started,
        "claude",
        agent_id,
        run_start::AGENT_RUN_START_TIMEOUT,
    );
    match requester {
        Some(ctx) => ctx
            .until_disconnect(wait)
            .await
            .ok_or("Requester disconnected")?,
        None => wait.await,
    }
}

fn agent_session_stopped_message() -> String {
    "Agent session stopped before accepting the message".to_owned()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum DirectMessageReceiptState {
    Pending,
    Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectMessageReceipt {
    fingerprint: String,
    agent_id: String,
    state: DirectMessageReceiptState,
}

enum DirectPromptWait {
    BoundaryReady,
    BoundaryClosed,
    Finished(Result<Option<run_start::RunStart>, String>),
    ResponseClosed,
}

struct DirectMessageClaim {
    fingerprint: String,
    agent_id: String,
    completion: watch::Sender<bool>,
}

struct QueueOwnedMessage {
    message_id: String,
    behavior: AgentActiveTurnBehavior,
    fingerprint: Option<String>,
    held: bool,
}

enum DirectMessageClaimAdmission {
    Claimed,
    AlreadyOwned,
    QueueOwned(QueueOwnedMessage),
}

enum DirectMessageClaimStep {
    Admit(DirectMessageClaimAdmission),
    Wait(watch::Receiver<bool>),
}

async fn send_direct_with_receipt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
    request: &SendAgentMessageRequestPayload,
    behavior: AgentActiveTurnBehavior,
    ctx: &SessionContext,
    provider_switch: Option<&paseo_protocol::QueuedProviderSwitch>,
) -> Result<DirectSendAdmission, SendAgentError> {
    let key = direct_message_receipt_key(agent_id, message_id);
    let fingerprint = message_fingerprint(request, behavior, provider_switch);
    let queue_stop_generation = current_queue_stop_generation(inner.clone(), agent_id).await;
    let admission =
        claim_direct_message(inner.clone(), &key, &fingerprint, agent_id, message_id).await?;
    match admission {
        DirectMessageClaimAdmission::AlreadyOwned => {
            return Ok(DirectSendAdmission::Delivered);
        }
        DirectMessageClaimAdmission::QueueOwned(row) => {
            // A matching direct retry can also find a durable queued receipt.
            inner.state.lock().await.watch_dispatch(&key, Some(ctx));
            resume_on_retry(&inner, agent_id, message_id, row.held).await;
            let immediate = request.source_agent_id.is_none();
            let receipt =
                queued_send_receipt(inner, agent_id, row.message_id, row.behavior, immediate).await;
            return Ok(DirectSendAdmission::Queued(receipt));
        }
        DirectMessageClaimAdmission::Claimed => {}
    }
    // The daemon task must finish the claim even if the sender abandons its
    // wait on disconnect. A stranded claim would block every retry.
    let dispatch_inner = inner;
    let dispatch_agent_id = agent_id.to_owned();
    let request = request.clone();
    let provider_switch = provider_switch.cloned();
    let message_id = message_id.to_owned();
    let dispatch = caller::spawn(async move {
        // The claimed message still has to be dispatched: only now are its images read back
        // and the agent loaded. A failure leaves no receipt, so a retry tries again.
        let admitted = async {
            plugin_policy::check_message(
                &dispatch_inner,
                &dispatch_agent_id,
                &request,
                request.message_id.as_deref(),
                behavior,
                false,
            )
            .await?;
            send_request_prompt(&dispatch_inner, &request, true).await
        };
        let dispatch_result = match admitted.await {
            Err(error) => Err(error),
            Ok(mut prompt) => {
                let session = match provider_switch.clone() {
                    Some(switch) => {
                        let (inner, id) = (dispatch_inner.clone(), &dispatch_agent_id);
                        provider_switch::session_for(inner, id, switch, message_id).await
                    }
                    None => {
                        resume::session_for_message(dispatch_inner.clone(), &dispatch_agent_id)
                            .await
                    }
                };
                prompt.provider_switch = provider_switch.map(Box::new);
                match session {
                    Ok(commands) => dispatch_direct_with_receipt(
                        dispatch_inner.clone(),
                        &key,
                        &fingerprint,
                        &dispatch_agent_id,
                        DirectPrompt {
                            prompt,
                            behavior,
                            session_mode: request.session_mode,
                            queue_stop_generation,
                        },
                        &commands,
                    )
                    .await
                    .map_err(SendAgentError::Rejected),
                    Err(error) => Err(SendAgentError::Resume(error)),
                }
            }
        };
        let receipt_result = finish_direct_message_claim(
            dispatch_inner,
            &key,
            &dispatch_agent_id,
            &fingerprint,
            dispatch_result.is_ok(),
        )
        .await;
        dispatch_result.and(receipt_result.map_err(SendAgentError::Rejected))
    });
    ctx.until_disconnect(dispatch)
        .await
        .ok_or_else(|| "Requester disconnected".to_owned())?
        .map_err(|error| format!("agent message dispatch task failed: {error}"))?
        .map(|()| DirectSendAdmission::Delivered)
}

async fn claim_direct_message(
    inner: Arc<AgentServiceInner>,
    key: &str,
    fingerprint: &str,
    agent_id: &str,
    message_id: &str,
) -> Result<DirectMessageClaimAdmission, String> {
    loop {
        let lock = message_receipt_lock(inner.clone(), key).await;
        let guard = lock.lock().await;
        let step =
            direct_message_claim_step_locked(inner.clone(), key, fingerprint, agent_id, message_id)
                .await;
        drop(guard);
        release_message_receipt_lock(inner.clone(), key, &lock).await;
        match step? {
            DirectMessageClaimStep::Admit(admission) => return Ok(admission),
            DirectMessageClaimStep::Wait(mut completion) => {
                let _ = completion.wait_for(|finished| *finished).await;
            }
        }
    }
}

async fn direct_message_claim_step_locked(
    inner: Arc<AgentServiceInner>,
    key: &str,
    fingerprint: &str,
    agent_id: &str,
    message_id: &str,
) -> Result<DirectMessageClaimStep, String> {
    let claim_wait = {
        let state = inner.state.lock().await;
        if let Some(claim) = state.direct_message_claims.get(key) {
            if claim.agent_id != agent_id || claim.fingerprint != fingerprint {
                return Err("agent_request_key_conflict".to_owned());
            }
            Some(claim.completion.subscribe())
        } else {
            None
        }
    };
    if let Some(completion) = claim_wait {
        return Ok(DirectMessageClaimStep::Wait(completion));
    }

    if let Some(existing) = read_direct_message_receipt(inner.paseo_home.clone(), key).await? {
        if existing.agent_id != agent_id || existing.fingerprint != fingerprint {
            return Err("agent_request_key_conflict".to_owned());
        }
        return match existing.state {
            DirectMessageReceiptState::Completed => Ok(DirectMessageClaimStep::Admit(
                DirectMessageClaimAdmission::AlreadyOwned,
            )),
            DirectMessageReceiptState::Pending => Err("agent_request_outcome_unknown".to_owned()),
        };
    }
    if let Some(queue_owned) = queued_direct_message(inner.clone(), agent_id, message_id).await? {
        return if queue_owned.fingerprint.as_deref() == Some(fingerprint) {
            Ok(DirectMessageClaimStep::Admit(
                DirectMessageClaimAdmission::QueueOwned(queue_owned),
            ))
        } else {
            Err("agent_request_key_conflict".to_owned())
        };
    }

    let mut state = inner.state.lock().await;
    let (completion, _) = watch::channel(false);
    state.direct_message_claims.insert(
        key.to_owned(),
        DirectMessageClaim {
            fingerprint: fingerprint.to_owned(),
            agent_id: agent_id.to_owned(),
            completion,
        },
    );
    Ok(DirectMessageClaimStep::Admit(
        DirectMessageClaimAdmission::Claimed,
    ))
}

async fn queued_direct_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
) -> Result<Option<QueueOwnedMessage>, String> {
    // Even if receipt persistence failed, a submitted row still owns this id.
    let items = persisted_agent_queue(&inner, agent_id).await?;
    Ok(items
        .into_iter()
        .find(|item| {
            item.id.lossy() == message_id
                && matches!(
                    item.state,
                    QueuedMessageState::Queued | QueuedMessageState::Dispatching
                )
        })
        .map(|item| {
            let message_id = item.id.lossy().to_owned();
            let behavior = match item.urgency {
                Some(QueuedMessageUrgency::Steer) => AgentActiveTurnBehavior::Steer,
                Some(QueuedMessageUrgency::Interrupt) => AgentActiveTurnBehavior::Interrupt,
                None => AgentActiveTurnBehavior::Queue,
            };
            let fingerprint = item
                .fingerprint
                .map(|fingerprint| fingerprint.lossy().to_owned());
            QueueOwnedMessage {
                held: item.held || item.state == QueuedMessageState::Dispatching,
                message_id,
                behavior,
                fingerprint,
            }
        }))
}

/// Prompt content and queue-hold generation for one direct dispatch.
struct DirectPrompt {
    prompt: prompt::AgentPrompt,
    behavior: AgentActiveTurnBehavior,
    session_mode: Option<String>,
    queue_stop_generation: u64,
}

async fn dispatch_direct_with_receipt(
    inner: Arc<AgentServiceInner>,
    key: &str,
    fingerprint: &str,
    agent_id: &str,
    prompt: DirectPrompt,
    commands: &mpsc::Sender<SessionCommand>,
) -> Result<(), String> {
    let DirectPrompt {
        prompt,
        behavior,
        session_mode,
        queue_stop_generation,
    } = prompt;

    let (boundary_ready, boundary_ready_rx) = oneshot::channel();
    let (proceed, proceed_rx) = oneshot::channel();
    let (respond, response) = oneshot::channel();
    if commands
        .send(SessionCommand::SendPrompt {
            prompt: Box::new(prompt),
            delivery: DirectDelivery::Client(behavior),
            session_mode,
            queue_stop_generation,
            before_dispatch: Some(DispatchBoundary {
                ready: boundary_ready,
                proceed: proceed_rx,
            }),
            caller: caller::current().map(Box::new),
            respond,
        })
        .await
        .is_err()
    {
        return Err("Agent session is no longer running".to_owned());
    }
    tokio::pin!(boundary_ready_rx);
    tokio::pin!(response);

    let wait = tokio::select! {
        biased;
        boundary = boundary_ready_rx.as_mut() => {
            if boundary.is_ok() {
                DirectPromptWait::BoundaryReady
            } else {
                DirectPromptWait::BoundaryClosed
            }
        },
        result = response.as_mut() => {
            match result {
                Ok(result) => DirectPromptWait::Finished(result),
                Err(_) => DirectPromptWait::ResponseClosed,
            }
        },
    };
    let dispatched = match wait {
        DirectPromptWait::Finished(result) => result,
        DirectPromptWait::ResponseClosed => return Err(agent_session_stopped_message()),
        DirectPromptWait::BoundaryClosed => match response.as_mut().await {
            Ok(result) => result,
            Err(_) => return Err(agent_session_stopped_message()),
        },
        DirectPromptWait::BoundaryReady => {
            let pending = DirectMessageReceipt {
                fingerprint: fingerprint.to_owned(),
                agent_id: agent_id.to_owned(),
                state: DirectMessageReceiptState::Pending,
            };
            let write_result =
                write_direct_message_receipt(inner.paseo_home.clone(), key, &pending).await;
            if proceed.send(write_result).is_err() {
                return Err(agent_session_stopped_message());
            }
            match response.as_mut().await {
                Ok(result) => result,
                Err(_) => return Err(agent_session_stopped_message()),
            }
        }
    };
    match dispatched {
        Ok(Some(started)) => {
            run_start::wait_for_run_start(
                started,
                "claude",
                agent_id,
                run_start::AGENT_RUN_START_TIMEOUT,
            )
            .await
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    }
}

async fn finish_direct_message_claim(
    inner: Arc<AgentServiceInner>,
    key: &str,
    agent_id: &str,
    fingerprint: &str,
    dispatched: bool,
) -> Result<(), String> {
    let lock = message_receipt_lock(inner.clone(), key).await;
    let guard = lock.lock().await;
    let write_result = if dispatched {
        let completed = DirectMessageReceipt {
            fingerprint: fingerprint.to_owned(),
            agent_id: agent_id.to_owned(),
            state: DirectMessageReceiptState::Completed,
        };
        write_direct_message_receipt(inner.paseo_home.clone(), key, &completed).await
    } else {
        Ok(())
    };
    {
        let mut state = inner.state.lock().await;
        if let Some(claim) = state.direct_message_claims.remove(key) {
            let _ = claim.completion.send(true);
        }
    }
    drop(guard);
    release_message_receipt_lock(inner, key, &lock).await;
    write_result
}

async fn message_receipt_lock(inner: Arc<AgentServiceInner>, key: &str) -> Arc<Mutex<()>> {
    let mut state = inner.state.lock().await;
    state
        .message_receipt_locks
        .entry(key.to_owned())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

async fn release_message_receipt_lock(
    inner: Arc<AgentServiceInner>,
    key: &str,
    lock: &Arc<Mutex<()>>,
) {
    let mut state = inner.state.lock().await;
    if Arc::strong_count(lock) == 2
        && state
            .message_receipt_locks
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(existing, lock))
    {
        state.message_receipt_locks.remove(key);
    }
}

async fn read_direct_message_receipt(
    paseo_home: PathBuf,
    key: &str,
) -> Result<Option<DirectMessageReceipt>, String> {
    let path = direct_message_receipt_path(&paseo_home, key);
    tokio::task::spawn_blocking(move || match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|error| {
            format!(
                "failed to parse agent message receipt {}: {error}",
                path.display()
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "failed to read agent message receipt {}: {error}",
            path.display()
        )),
    })
    .await
    .map_err(|error| format!("agent message receipt task failed: {error}"))?
}

async fn write_direct_message_receipt(
    paseo_home: PathBuf,
    key: &str,
    receipt: &DirectMessageReceipt,
) -> Result<(), String> {
    let path = direct_message_receipt_path(&paseo_home, key);
    let receipt = receipt.clone();
    tokio::task::spawn_blocking(move || {
        write_json_file_atomic(&path, &receipt).map_err(|error| {
            format!(
                "failed to write agent message receipt {}: {error}",
                path.display()
            )
        })
    })
    .await
    .map_err(|error| format!("agent message receipt task failed: {error}"))?
}

async fn complete_agent_message_receipt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
    fingerprint: &str,
) -> Result<(), String> {
    let key = direct_message_receipt_key(agent_id, message_id);
    let lock = message_receipt_lock(inner.clone(), &key).await;
    let guard = lock.lock().await;
    let completed = DirectMessageReceipt {
        fingerprint: fingerprint.to_owned(),
        agent_id: agent_id.to_owned(),
        state: DirectMessageReceiptState::Completed,
    };
    let result = write_direct_message_receipt(inner.paseo_home.clone(), &key, &completed).await;
    drop(guard);
    release_message_receipt_lock(inner, &key, &lock).await;
    result
}

fn direct_message_receipt_path(paseo_home: &Path, key: &str) -> PathBuf {
    paseo_home
        .join("agent-requests")
        .join(format!("{key}.json"))
}

fn direct_message_receipt_key(agent_id: &str, message_id: &str) -> String {
    digest_json(&json!(["send", agent_id, message_id]))
}

fn message_fingerprint(
    request: &SendAgentMessageRequestPayload,
    behavior: AgentActiveTurnBehavior,
    provider_switch: Option<&paseo_protocol::QueuedProviderSwitch>,
) -> String {
    match provider_switch {
        Some(switch) => provider_switch::fingerprint(switch, request),
        None => send_message_fingerprint(request, behavior),
    }
}

fn send_message_fingerprint(
    request: &SendAgentMessageRequestPayload,
    behavior: AgentActiveTurnBehavior,
) -> String {
    let mut object = serde_json::Map::new();
    object.insert("prompt".to_owned(), prompt::fingerprint_prompt(request));
    if let Some(source_agent_id) = request.source_agent_id.as_ref() {
        object.insert(
            "sourceAgentId".to_owned(),
            Value::String(source_agent_id.as_str().to_owned()),
        );
    }
    if let Some(source_agent_server_id) = request.source_agent_server_id.as_ref() {
        object.insert(
            "sourceAgentServerId".to_owned(),
            Value::String(source_agent_server_id.as_str().to_owned()),
        );
    }
    if let Some(session_mode) = request.session_mode.as_ref() {
        object.insert(
            "sessionMode".to_owned(),
            Value::String(session_mode.clone()),
        );
    }
    object.insert(
        "activeTurnBehavior".to_owned(),
        Value::String(active_turn_behavior_wire(behavior).to_owned()),
    );
    digest_json(&Value::Object(object))
}

fn is_javascript_whitespace(character: char) -> bool {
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
}

fn trim_javascript_whitespace(value: &str) -> &str {
    value.trim_matches(is_javascript_whitespace)
}

/// JavaScript's string length counts UTF-16 code units. Keep a valid Rust
/// string when the cut would land between a pair of surrogates.
fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut remaining = units;
    for (index, ch) in text.char_indices() {
        let Some(left) = remaining.checked_sub(ch.len_utf16()) else {
            return &text[..index];
        };
        remaining = left;
    }
    text
}

fn is_command_prompt(text: &str) -> bool {
    let trimmed = trim_javascript_whitespace(text);
    let Some(rest) = trimmed.strip_prefix('/') else {
        return false;
    };
    let mut characters = rest.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if first == '/' || is_javascript_whitespace(first) {
        return false;
    }
    for character in characters {
        if is_javascript_whitespace(character) {
            return true;
        }
        if character == '/' {
            return false;
        }
    }
    true
}

fn active_turn_behavior_wire(behavior: AgentActiveTurnBehavior) -> &'static str {
    match behavior {
        AgentActiveTurnBehavior::Interrupt => "interrupt",
        AgentActiveTurnBehavior::Steer => "steer",
        AgentActiveTurnBehavior::Queue => "queue",
    }
}

fn digest_json(value: &Value) -> String {
    digest_bytes(canonical_json(value).as_bytes())
}

fn digest_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

fn canonical_json(value: &Value) -> String {
    let mut output = String::new();
    write_canonical_json(value, &mut output);
    output
}

fn write_canonical_json(value: &Value, output: &mut String) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(flag) => output.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => output.push_str(&number.to_string()),
        Value::String(text) => write_canonical_json_string(text, output),
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical_json(item, output);
            }
            output.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|entry| entry.0);
            output.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical_json_string(key, output);
                output.push(':');
                write_canonical_json(item, output);
            }
            output.push('}');
        }
    }
}

fn write_canonical_json_string(text: &str, output: &mut String) {
    output.push('"');
    for ch in text.chars() {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{8}' => output.push_str("\\b"),
            '\u{c}' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                output.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => output.push(ch),
        }
    }
    output.push('"');
}

async fn session_command_sender(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Option<mpsc::Sender<SessionCommand>> {
    inner
        .sessions
        .lock()
        .await
        .get(agent_id)
        .filter(|session| !session.commands.is_closed())
        .map(|session| session.commands.clone())
}

/// Why a stored agent could not be brought back. The reason is reported in the daemon log
/// next to upstream's `agent_resume_failed` classification; clients receive the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentResumeFailureReason {
    AgentNotFound,
    ProviderUnavailable,
    WorkingDirectoryMissing,
    InvalidConfiguration,
    Storage,
    ClaudeCliUnavailable,
    ClaudeExited,
    ClaudeInitializeTimeout,
    ClaudeLaunchFailed,
}

impl AgentResumeFailureReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::AgentNotFound => "agent_not_found",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::WorkingDirectoryMissing => "working_directory_missing",
            Self::InvalidConfiguration => "invalid_configuration",
            Self::Storage => "storage",
            Self::ClaudeCliUnavailable => "claude_cli_unavailable",
            Self::ClaudeExited => "claude_exited",
            Self::ClaudeInitializeTimeout => "claude_initialize_timeout",
            Self::ClaudeLaunchFailed => "claude_launch_failed",
        }
    }

    fn from_start_error(error: &ClaudeError) -> Self {
        match error {
            ClaudeError::ExecutableNotFound { .. } | ClaudeError::SpawnFailed { .. } => {
                Self::ClaudeCliUnavailable
            }
            // A control channel that closes during the initialize handshake means the
            // process went away before it answered.
            ClaudeError::UnexpectedExit { .. }
            | ClaudeError::UnexpectedEof { .. }
            | ClaudeError::Control(ClaudeControlError::ChannelClosed { .. }) => Self::ClaudeExited,
            ClaudeError::InitializeTimeout { .. } => Self::ClaudeInitializeTimeout,
            _ => Self::ClaudeLaunchFailed,
        }
    }
}

#[derive(Clone, Debug)]
struct AgentResumeError {
    reason: AgentResumeFailureReason,
    /// Whether the failed launch carried a provider session id (`--resume`).
    resuming_session: bool,
    message: String,
}

impl AgentResumeError {
    fn new(reason: AgentResumeFailureReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            resuming_session: false,
            message: message.into(),
        }
    }

    fn resuming(mut self, resuming_session: bool) -> Self {
        self.resuming_session = resuming_session;
        self
    }

    fn client_message(&self) -> String {
        format!("{AGENT_RESUME_FAILED_PREFIX} {}", self.message)
    }

    /// Logs only the classification: the detail can carry provider stderr, which stays out
    /// of the daemon log.
    fn log(&self, agent_id: &str) {
        eprintln!(
            "agent resume failed: code={AGENT_RESUME_FAILED_CODE} reason={} agent_id={agent_id} resume_session={}",
            self.reason.as_str(),
            self.resuming_session
        );
    }
}

/// The agent's registered session, if any.
enum LiveSession {
    Open(mpsc::Sender<SessionCommand>),
    /// The actor stopped taking commands; its teardown has not finished yet.
    Closing {
        generation: u64,
        torn_down: watch::Receiver<bool>,
    },
    Absent,
}

async fn live_session(inner: &AgentServiceInner, agent_id: &str) -> LiveSession {
    match inner.sessions.lock().await.get(agent_id) {
        Some(session) if !session.commands.is_closed() => {
            LiveSession::Open(session.commands.clone())
        }
        Some(session) => LiveSession::Closing {
            generation: session.generation,
            torn_down: session.torn_down.clone(),
        },
        None => LiveSession::Absent,
    }
}

/// Waits for a stopped session's teardown (upstream `waitForAgentClose`, agent-loading.ts:109),
/// so its terminal status lands before a new session for the agent starts.
async fn wait_for_session_teardown(
    inner: &AgentServiceInner,
    agent_id: &str,
    generation: u64,
    mut torn_down: watch::Receiver<bool>,
) {
    let _ = torn_down.wait_for(|done| *done).await;
    // A monitor that ended without finishing its teardown leaves nothing to wait for.
    remove_session_handle(inner, agent_id, generation).await;
}

/// Removes the agent's session handle only if it still belongs to `generation`: a stopped
/// session never removes the handle of the session that replaced it.
async fn remove_session_handle(inner: &AgentServiceInner, agent_id: &str, generation: u64) {
    {
        let mut sessions = inner.sessions.lock().await;
        if sessions
            .get(agent_id)
            .is_some_and(|session| session.generation == generation)
        {
            sessions.remove(agent_id);
            // Finish waiters may have seen the failure while the queue still had a closing actor.
            note_agent_change(inner);
        }
    }
    let mut state = inner.state.lock().await;
    if state
        .live
        .get(agent_id)
        .is_some_and(|live| live.session_generation == generation)
    {
        state.live.remove(agent_id);
        state.peer_windows.cancel(agent_id);
    }
}

/// The per-agent lifecycle lock that agent creation and loading share (upstream's lifecycle
/// lane, agent-manager.ts:2115 `runLifecycleMutation`).
async fn agent_lifecycle_lock(inner: Arc<AgentServiceInner>, agent_id: &str) -> Arc<Mutex<()>> {
    message_receipt_lock(inner, &agent_lifecycle_key(agent_id)).await
}

async fn release_agent_lifecycle_lock(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    lock: &Arc<Mutex<()>>,
) {
    release_message_receipt_lock(inner, &agent_lifecycle_key(agent_id), lock).await;
}

/// Receipt lock keys are hex digests, so this key never names a message.
fn agent_lifecycle_key(agent_id: &str) -> String {
    format!("lifecycle:{agent_id}")
}

/// Upstream `ensureAgentLoaded` (agent-loading.ts:105): returns the live session, or loads the
/// stored agent first. Every caller that arrives while a load is in flight shares that load
/// and its outcome, failure included (agent-loading.ts:111, 163); a caller that arrives after
/// it settled starts a new one.
async fn ensure_agent_session(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Result<mpsc::Sender<SessionCommand>, AgentResumeError> {
    loop {
        let outcome = match live_session(&inner, agent_id).await {
            LiveSession::Open(commands) => {
                // A refresh retains the actor while it replaces Claude. Sends and resumes
                // arriving meanwhile must see the outcome, including a failed restart.
                let pending = inner
                    .state
                    .lock()
                    .await
                    .pending_loads
                    .get(agent_id)
                    .map(|load| load.subscribe());
                let Some(pending) = pending else {
                    if commands.is_closed() {
                        continue;
                    }
                    return Ok(commands);
                };
                pending
            }
            LiveSession::Closing {
                generation,
                torn_down,
            } => {
                wait_for_session_teardown(&inner, agent_id, generation, torn_down).await;
                continue;
            }
            LiveSession::Absent => {
                join_agent_load(inner.clone(), agent_id, LoadIntent::Incidental).await
            }
        };
        return wait_for_agent_load(outcome).await;
    }
}

async fn wait_for_agent_load(outcome: watch::Receiver<Option<CompletedLoad>>) -> AgentLoadOutcome {
    completed_load(outcome).await.session
}

async fn completed_load(mut outcome: watch::Receiver<Option<CompletedLoad>>) -> CompletedLoad {
    outcome
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|outcome| outcome.clone())
        .unwrap_or_else(|| CompletedLoad {
            session: Err(AgentResumeError::new(
                AgentResumeFailureReason::ClaudeLaunchFailed,
                "agent load stopped before it settled",
            )),
            history_diverged: None,
        })
}

#[derive(Clone)]
enum LoadIntent {
    Incidental,
    Resume,
    RefreshStored,
    Refresh(mpsc::Sender<SessionCommand>),
    /// Opens the agent on another provider for the message with this id.
    Switch(Box<(paseo_protocol::QueuedProviderSwitch, String)>),
}

/// Subscribes to the agent's load in flight, or starts one.
async fn join_agent_load(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    intent: LoadIntent,
) -> watch::Receiver<Option<CompletedLoad>> {
    let mut state = inner.state.lock().await;
    if let Some(pending) = state.pending_loads.get(agent_id) {
        return pending.subscribe();
    }
    let (outcome, receiver) = watch::channel(None);
    let outcome = Arc::new(outcome);
    state
        .pending_loads
        .insert(agent_id.to_owned(), outcome.clone());
    drop(state);
    // The load runs on its own task: a caller that goes away does not abandon the callers
    // that share its load.
    caller::spawn(run_agent_load(inner, agent_id.to_owned(), outcome, intent));
    receiver
}

async fn run_agent_load(
    inner: Arc<AgentServiceInner>,
    agent_id: String,
    outcome: Arc<watch::Sender<Option<CompletedLoad>>>,
    intent: LoadIntent,
) {
    let lifecycle = agent_lifecycle_lock(inner.clone(), &agent_id).await;
    let guard = lifecycle.lock().await;
    let mut history_diverged = None;
    let loaded = loop {
        // A create or an earlier load may have registered the session meanwhile.
        match live_session(&inner, &agent_id).await {
            LiveSession::Open(commands) => {
                // Only restart the actor the refresh found. A replacement already loaded
                // while we waited for the lifecycle lock satisfies the request.
                if matches!(&intent, LoadIntent::Refresh(old) if old.same_channel(&commands)) {
                    break resume::refresh_live_session(&inner, &agent_id, commands)
                        .await
                        .map(|(commands, diverged)| {
                            history_diverged = Some(diverged);
                            commands
                        });
                }
                break Ok(commands);
            }
            LiveSession::Closing {
                generation,
                torn_down,
            } => wait_for_session_teardown(&inner, &agent_id, generation, torn_down).await,
            LiveSession::Absent => {
                break resume::load_stored_session(inner.clone(), &agent_id, intent).await;
            }
        }
    };
    drop(guard);
    release_agent_lifecycle_lock(inner.clone(), &agent_id, &lifecycle).await;
    // Settle and retire the load together: a caller that joined it receives this outcome,
    // and a caller that arrives later starts its own load.
    let mut state = inner.state.lock().await;
    if state
        .pending_loads
        .get(&agent_id)
        .is_some_and(|pending| Arc::ptr_eq(pending, &outcome))
    {
        state.pending_loads.remove(&agent_id);
    }
    outcome.send_replace(Some(CompletedLoad {
        session: loaded,
        history_diverged,
    }));
    drop(state);
    // A wait that counted on this load to dispatch the agent's queue re-checks it.
    note_agent_change(&inner);
}

/// The provider session id a stored agent resumes with (upstream `toAgentPersistenceHandle`).
fn stored_resume_session_id(record: &StoredAgentRecord) -> Option<String> {
    record
        .persistence
        .as_option()
        // Agents of derived Claude providers were once stored with the built-in one's handle.
        .filter(|handle| handle.provider == "claude" || handle.provider == record.provider)
        .map(|handle| handle.session_id.trim().to_owned())
        .filter(|session_id| !session_id.is_empty())
}

/// The session a stored agent of a provider other than Claude resumes with.
fn stored_provider_handle(record: &StoredAgentRecord) -> Option<&StoredHandle> {
    record
        .persistence
        .as_option()
        .filter(|handle| handle.provider == record.provider && !handle.session_id.trim().is_empty())
}

/// Marks the handle of an imported session, which the provider has saved even when the
/// import found no history in it.
const IMPORTED_KEY: &str = "imported";

fn is_imported(record: &StoredAgentRecord) -> bool {
    record
        .persistence
        .as_option()
        .and_then(|handle| handle.metadata.as_ref())
        .is_some_and(|metadata| metadata.contains_key(IMPORTED_KEY))
}

/// Which instructions a session was told last (upstream `paseoInstructionReceipt`).
const INSTRUCTION_RECEIPT_KEY: &str = "paseoInstructionReceipt";

fn stored_receipt(handle: &StoredHandle) -> Option<&Value> {
    handle.metadata.as_ref()?.get(INSTRUCTION_RECEIPT_KEY)
}

/// What brings a session back later.
fn session_handle(provider: &str, session: &ProviderSession, session_id: String) -> StoredHandle {
    let mut handle = StoredHandle::new(provider, session_id);
    if let Some(native) = session.native_handle() {
        handle.native_handle = StoredOptionalNullable::Value(native);
    }
    if let Some(receipt) = session.instruction_receipt() {
        let metadata = handle.metadata.get_or_insert_default();
        metadata.insert(INSTRUCTION_RECEIPT_KEY.to_owned(), receipt);
    }
    handle
}

/// Starts a provider other than Claude for a stored agent, in `session_id` when it is given,
/// and records the session it then runs. Plugins learn the `reason`.
async fn resume_non_claude(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    session_id: Option<String>,
    reason: &'static str,
) -> Result<ProviderSession, String> {
    let saved = record
        .persistence
        .as_option()
        .filter(|_| session_id.is_some());
    let native = saved
        .and_then(|handle| handle.native_handle.as_option())
        .cloned();
    let mut metadata = saved.and_then(|handle| handle.metadata.clone());
    let may_restart = session_id.is_some() && !is_imported(record);
    let session = match start_non_claude_for_record(inner, record, session_id, native, reason).await
    {
        // Providers save a session with its first turn, so an agent that never ran one has
        // nothing to go back to.
        Err(error)
            if may_restart
                && (resume::timeline_size(inner, &record.id).await == Ok(0)
                    || provider_switch::unprompted(inner, &record.id).await == Ok(true)) =>
        {
            eprintln!(
                "starting a new session for agent {} that has no turns: {error}",
                record.id
            );
            metadata = None;
            start_non_claude_for_record(inner, record, None, None, reason).await?
        }
        result => result?,
    };
    if let Some(session_id) = session.session_id() {
        let mut handle = session_handle(&record.provider, &session, session_id);
        if let Some(mut metadata) = metadata {
            metadata.extend(handle.metadata.take().unwrap_or_default());
            handle.metadata = Some(metadata);
        }
        let (storage, id) = (inner.storage.clone(), record.id.clone());
        let controls = config::stored_controls(&session.option_controls());
        let opencode = matches!(
            session,
            ProviderSession::OpenCode(_) | ProviderSession::OpenCode2(_)
        );
        let codex = matches!(session, ProviderSession::Codex(_));
        tokio::task::spawn_blocking(move || {
            storage.update_with(&id, |record| {
                if opencode {
                    create_config::upgrade_legacy_record(record);
                }
                if codex {
                    config::upgrade_codex_record(record);
                }
                if let Some(controls) = controls.filter(|controls| !controls.is_empty()) {
                    record.controls = Some(controls);
                }
                let same = record.persistence.as_option().is_some_and(|stored| {
                    stored.session_id == handle.session_id
                        && stored_receipt(stored) == stored_receipt(&handle)
                        && (handle.native_id().is_none()
                            || stored.native_id() == handle.native_id())
                });
                if !same {
                    record.persistence = StoredOptionalNullable::Value(handle);
                }
            })
        })
        .await
        .map_err(|error| format!("agent storage task failed: {error}"))?
        .map_err(io_error_message)?;
    }
    Ok(session)
}

/// Upstream `resumeAgentFromPersistence` (agent-manager.ts:2268) for a stored record with a
/// persistence handle, or `createAgentFromRecord` when it has none: relaunches Claude in the
/// record's working directory with its stored config, resuming the provider session.
async fn resume_agent_session(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Result<mpsc::Sender<SessionCommand>, AgentResumeError> {
    use AgentResumeFailureReason as Reason;

    let storage = inner.storage.clone();
    let lookup_id = agent_id.to_owned();
    let mut record = tokio::task::spawn_blocking(move || storage.get(&lookup_id))
        .await
        .map_err(|error| {
            AgentResumeError::new(
                Reason::Storage,
                format!("agent storage task failed: {error}"),
            )
        })?
        .map_err(|error| AgentResumeError::new(Reason::Storage, io_error_message(error)))?
        .ok_or_else(|| {
            AgentResumeError::new(
                Reason::AgentNotFound,
                format!("Agent not found: {agent_id}"),
            )
        })?;
    if record.archived_at.as_option().is_some() {
        return Err(AgentResumeError::new(
            Reason::AgentNotFound,
            format!("Agent not found: {agent_id}"),
        ));
    }
    let Some(resolved_provider) = resolve_provider(&inner, &record.provider)
        .await
        .map_err(|error| AgentResumeError::new(Reason::ProviderUnavailable, error))?
    else {
        return Err(AgentResumeError::new(
            Reason::ProviderUnavailable,
            format!(
                "Agent {agent_id} references unavailable provider '{}'",
                record.provider
            ),
        ));
    };
    if !resolved_provider.enabled {
        return Err(AgentResumeError::new(
            Reason::ProviderUnavailable,
            format!(
                "Agent {agent_id} references disabled provider '{}'",
                record.provider
            ),
        ));
    }
    let resume_session_id = if resolved_provider.kind == ProviderKind::Claude {
        stored_resume_session_id(&record)
    } else {
        stored_provider_handle(&record).map(|handle| handle.session_id.clone())
    };
    let resuming = resume_session_id.is_some();
    let cwd = PathBuf::from(&record.cwd);
    if !cwd.is_dir() {
        return Err(AgentResumeError::new(
            Reason::WorkingDirectoryMissing,
            format!(
                "Working directory does not exist or is not a directory: {}",
                record.cwd
            ),
        )
        .resuming(resuming));
    }

    if resolved_provider.kind != ProviderKind::Claude {
        let reason = if resuming { "resume" } else { "create" };
        if resolved_provider.kind == ProviderKind::OpenCode {
            create_config::upgrade_legacy_record(&mut record);
        }
        if resolved_provider.kind == ProviderKind::Codex {
            config::upgrade_codex_record(&mut record);
        }
        let session = resume_non_claude(&inner, &record, resume_session_id, reason)
            .await
            .map_err(|error| {
                AgentResumeError::new(Reason::ClaudeLaunchFailed, error).resuming(resuming)
            })?;
        let own = config::stored_provider_options(&record);
        let options = config::merged_options(resolved_provider.options, Some(&own));
        let commands =
            spawn_session_monitor(inner, agent_id.to_owned(), session, &record, options).await;
        if commands.is_closed() {
            return Err(AgentResumeError::new(
                Reason::ClaudeExited,
                format!(
                    "{} session stopped right after it was resumed",
                    record.provider
                ),
            )
            .resuming(resuming));
        }
        return Ok(commands);
    }

    let session_selection = match resume_session_id {
        Some(session_id) => ClaudeSessionSelection::Resume(session_id),
        None => ClaudeSessionSelection::New,
    };
    let (launch, defaults) = capture_launch_defaults(config::claude_launch_for_record(
        inner.clone(),
        &record,
        session_selection,
    ))
    .await;
    let (spec, settings, version) = launch
        .map_err(|(reason, error)| AgentResumeError::new(reason, error).resuming(resuming))?;
    let mut session = ProviderSession::wrap_claude(
        record.provider.clone(),
        Box::pin(paseo_mcp::start(
            &inner,
            spec,
            &record,
            "resume",
            version.as_deref(),
        ))
        .await
        .map_err(|error| {
            AgentResumeError::new(
                AgentResumeFailureReason::from_start_error(&error),
                format!("Failed to start Claude session: {error}"),
            )
            .resuming(resuming)
        })?,
    );
    config::apply_post_launch_settings(&inner.paseo_home, &mut session, &settings)
        .await
        .map_err(|error| {
            AgentResumeError::new(Reason::ClaudeLaunchFailed, error).resuming(resuming)
        })?;

    if resuming {
        resume::hydrate_timeline(&inner, &record)
            .await
            .map_err(|error| AgentResumeError::new(Reason::Storage, error).resuming(true))?;
    }
    let options = launched_options(&record, &defaults.expect("Claude launch resolved"));
    let commands =
        spawn_session_monitor(inner, agent_id.to_owned(), session, &record, options).await;
    eprintln!("agent resumed from persistence: agent_id={agent_id} resume_session={resuming}");
    if commands.is_closed() {
        return Err(AgentResumeError::new(
            Reason::ClaudeExited,
            "Claude session stopped right after it was resumed",
        )
        .resuming(resuming));
    }
    Ok(commands)
}

/// Upstream `readMissingResumedConversationError` (providers/claude/agent.ts:5958): Claude
/// reports a resumed session it no longer has as a failed result whose errors include
/// `No conversation found with session ID: <id>`.
fn missing_resumed_conversation_error<'a>(error: &'a str, session_id: &str) -> Option<&'a str> {
    error.lines().map(str::trim).find(|line| {
        line.strip_prefix("No conversation found with session ID:")
            .is_some_and(|rest| rest.trim() == session_id)
    })
}

/// Upstream `handleMissingResumedConversation` (providers/claude/agent.ts:5110) invalidates
/// the persisted session so the next prompt starts a new provider session instead of
/// resuming the missing one again.
async fn invalidate_missing_resumed_conversation(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    event: &AgentStreamEvent,
) -> bool {
    let AgentStreamEvent::TurnFailed {
        error,
        code: Some(code),
        turn_id,
        ..
    } = event
    else {
        return false;
    };
    if code != "error_during_execution" || !error.contains("No conversation found with session ID:")
    {
        return false;
    }
    let storage = inner.storage.clone();
    let update_agent_id = agent_id.to_owned();
    let error = error.to_owned();
    let waiter_error = error.clone();
    let turn_id = turn_id.clone();
    let invalidated = tokio::task::spawn_blocking(move || {
        let names_stored_session = |record: &StoredAgentRecord| {
            stored_resume_session_id(record).is_some_and(|session_id| {
                missing_resumed_conversation_error(&error, &session_id).is_some()
            })
        };
        if !storage
            .get(&update_agent_id)?
            .is_some_and(|record| names_stored_session(&record))
        {
            return Ok(false);
        }
        let mut invalidated = false;
        storage.update_with(&update_agent_id, |record| {
            if names_stored_session(record) {
                record.persistence = StoredOptionalNullable::Null;
                invalidated = true;
            }
        })?;
        Ok::<bool, io::Error>(invalidated)
    })
    .await;
    if let Ok(Ok(true)) = invalidated {
        // This child cannot run its submitted successors. Project the failure as terminal.
        if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
            live.queued_successor_turns.clear();
            live.pending_turn_ids.clear();
            live.run_start_waiters
                .fail(turn_id.as_deref(), waiter_error);
            live.steer_origins.clear();
            live.reply_turns.clear();
        }
        eprintln!(
            "agent resume failed: code={AGENT_RESUME_FAILED_CODE} reason=session_not_found agent_id={agent_id} resume_session=true; invalidated persisted session"
        );
        return true;
    }
    false
}

async fn with_agent_database<T>(
    paseo_home: PathBuf,
    operation: impl FnOnce(&DaemonDatabase) -> Result<T, String> + Send + 'static,
) -> Result<T, String>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let database =
            open_paseo_database(paseo_home, &[TIMELINE_SCHEMA, AGENT_MESSAGE_QUEUE_SCHEMA])
                .map_err(|error| error.to_string())?;
        operation(&database)
    })
    .await
    .map_err(|error| format!("SQLite worker failed: {error}"))?
}

struct QueuedDelivery {
    behavior: AgentActiveTurnBehavior,
    // Receipt identity must survive a reconnect with different hello capabilities.
    requested: AgentActiveTurnBehavior,
    title: Option<String>,
    requester: Option<SessionContext>,
    immediate_when_idle: bool,
    provider_switch: Option<paseo_protocol::QueuedProviderSwitch>,
    /// The queued row it goes in front of, instead of last.
    insert_before: Option<Utf16Text>,
}

impl QueuedDelivery {
    fn fingerprint(&self, request: &SendAgentMessageRequestPayload) -> String {
        message_fingerprint(request, self.requested, self.provider_switch.as_ref())
    }
}

async fn enqueue_agent_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    request: &SendAgentMessageRequestPayload,
    message_id: &str,
    delivery: &QueuedDelivery,
) -> Result<(EnqueueStoreResult, QueueClaim), String> {
    let source = request.source_agent_id.as_ref().map(|source_agent_id| {
        let mut source = json!({
            "kind": "agent-message",
            "agentId": source_agent_id.as_str(),
        });
        if let Some(server_id) = request.source_agent_server_id.as_ref()
            && let Some(object) = source.as_object_mut()
        {
            object.insert(
                "serverId".to_owned(),
                Value::String(server_id.as_str().to_owned()),
            );
        }
        if let Some(title) = &delivery.title {
            source["title"] = Value::String(title.clone());
        }
        LosslessJson::from_value(source)
    });
    let fingerprint = request
        .message_id
        .as_ref()
        .map(|_| Utf16Text::from(delivery.fingerprint(request)));
    let attachments = prompt::queued_attachments(
        inner.paseo_home.clone(),
        request.images.clone().unwrap_or_default(),
        request
            .attachments
            .as_ref()
            .map(|attachments| attachments.0.clone())
            .unwrap_or_default(),
    )
    .await?;
    let input = EnqueueStoreInput {
        id: Utf16Text::from(message_id),
        recipient_id: agent_id.to_owned(),
        enqueued_at: iso8601_utc_now(),
        text: Utf16Text::from(request.text.clone()),
        attachments,
        source,
        author: caller::current_sender(),
        session_mode: request
            .session_mode
            .as_ref()
            .map(|mode| Utf16Text::from(mode.clone())),
        provider_switch: delivery
            .provider_switch
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|error| error.to_string())?
            .map(LosslessJson::from_value),
        unarchive: true,
        clear_pending_permissions: false,
        urgency: match delivery.behavior {
            AgentActiveTurnBehavior::Steer => {
                Some(paseo_core::agent_message_queue::QueuedMessageUrgency::Steer)
            }
            AgentActiveTurnBehavior::Interrupt => {
                Some(paseo_core::agent_message_queue::QueuedMessageUrgency::Interrupt)
            }
            AgentActiveTurnBehavior::Queue => None,
        },
        held: false,
        fingerprint,
        insert_before_id: delivery.insert_before.clone(),
    };
    enqueue_row(inner, agent_id, input, delivery.immediate_when_idle).await
}

async fn enqueue_row(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    input: EnqueueStoreInput,
    immediate_when_idle: bool,
) -> Result<(EnqueueStoreResult, QueueClaim), String> {
    // Claimed before the row exists: the send that writes it hands the queue to a session,
    // holding the returned claim until that hand-off ends.
    let claim = claim_agent_queue(&inner, agent_id);
    let result = queue_sync::mutate_with(
        &inner,
        agent_id,
        move |store, _| store.enqueue(&input),
        |windows, result| {
            if let EnqueueStoreResult::Inserted { record } = result {
                if immediate_when_idle {
                    // Skip coalescing without adding urgency to a queue-only send.
                    windows.cancel(agent_id);
                } else {
                    windows.admit(record);
                }
            }
        },
    )
    .await?;
    Ok((result, claim))
}

enum AcceptQueuedMessageStep {
    Done(QueuedMessageAdmission),
    Wait(watch::Receiver<bool>),
}

async fn accept_queued_message_with_receipt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
    request: &SendAgentMessageRequestPayload,
    delivery: &QueuedDelivery,
) -> Result<QueuedMessageAdmission, String> {
    let key = direct_message_receipt_key(agent_id, message_id);
    let fingerprint = delivery.fingerprint(request);
    loop {
        let lock = message_receipt_lock(inner.clone(), &key).await;
        let guard = lock.lock().await;
        let step = accept_queued_message_step_locked(
            inner.clone(),
            &key,
            &fingerprint,
            agent_id,
            message_id,
            request,
            delivery,
        )
        .await;
        drop(guard);
        release_message_receipt_lock(inner.clone(), &key, &lock).await;
        match step? {
            AcceptQueuedMessageStep::Done(admission) => return Ok(admission),
            AcceptQueuedMessageStep::Wait(mut completion) => {
                let _ = completion.wait_for(|finished| *finished).await;
            }
        }
    }
}

async fn accept_queued_message_step_locked(
    inner: Arc<AgentServiceInner>,
    key: &str,
    fingerprint: &str,
    agent_id: &str,
    message_id: &str,
    request: &SendAgentMessageRequestPayload,
    delivery: &QueuedDelivery,
) -> Result<AcceptQueuedMessageStep, String> {
    let claim_wait = {
        let state = inner.state.lock().await;
        if let Some(claim) = state.direct_message_claims.get(key) {
            if claim.agent_id != agent_id || claim.fingerprint != fingerprint {
                return Err("agent_request_key_conflict".to_owned());
            }
            Some(claim.completion.subscribe())
        } else {
            None
        }
    };
    if let Some(completion) = claim_wait {
        return Ok(AcceptQueuedMessageStep::Wait(completion));
    }

    if let Some(existing) = read_direct_message_receipt(inner.paseo_home.clone(), key).await? {
        if existing.agent_id != agent_id || existing.fingerprint != fingerprint {
            return Err("agent_request_key_conflict".to_owned());
        }
        return match existing.state {
            DirectMessageReceiptState::Completed => Ok(AcceptQueuedMessageStep::Done(
                QueuedMessageAdmission::AlreadyDelivered,
            )),
            DirectMessageReceiptState::Pending => Err("agent_request_outcome_unknown".to_owned()),
        };
    }

    // A retry of a message that is already queued was admitted before.
    if queued_direct_message(inner.clone(), agent_id, message_id)
        .await?
        .is_none()
    {
        plugin_policy::check_message(
            &inner,
            agent_id,
            request,
            Some(message_id),
            delivery.behavior,
            true,
        )
        .await?;
    }

    // The receipt lock keeps admissions of this message apart, and a hand-off publishes its
    // outcome before it retires: a send that finds one in flight shares its outcome, and one
    // that finds none sees the row it left behind (accepted) or no row (withdrawn).
    let outcome = {
        let mut state = inner.state.lock().await;
        if let Some(handoff) = state.queued_handoffs.get(key)
            && let Some(outcome) = handoff.outcome.upgrade()
        {
            if handoff.fingerprint != fingerprint {
                return Err("agent_request_key_conflict".to_owned());
            }
            state.watch_dispatch(key, delivery.requester.as_ref());
            return Ok(AcceptQueuedMessageStep::Done(
                QueuedMessageAdmission::HandingOff(outcome.subscribe()),
            ));
        }
        // Registered before the row exists, so a session actor that delivers the row right
        // after it is written still records the delivery for this hand-off.
        let outcome = Arc::new(watch::channel(None).0);
        state.queued_handoffs.insert(
            key.to_owned(),
            QueuedHandoff {
                fingerprint: fingerprint.to_owned(),
                outcome: Arc::downgrade(&outcome),
                disposition: None,
                discarded: None,
                dispatch_failure: None,
            },
        );
        outcome
    };
    let enqueued =
        enqueue_agent_message(inner.clone(), agent_id, request, message_id, delivery).await;
    let mut state = inner.state.lock().await;
    let admission = match enqueued {
        Ok((EnqueueStoreResult::Inserted { .. }, claim)) => {
            state.watch_dispatch(key, delivery.requester.as_ref());
            return Ok(AcceptQueuedMessageStep::Done(
                QueuedMessageAdmission::Inserted { outcome, claim },
            ));
        }
        Ok((EnqueueStoreResult::Duplicate { record }, _)) => {
            state.watch_dispatch(key, delivery.requester.as_ref());
            Ok(QueuedMessageAdmission::AlreadyQueued { held: record.held })
        }
        Ok((EnqueueStoreResult::Conflict, _)) => Ok(QueuedMessageAdmission::Conflict),
        Ok((EnqueueStoreResult::Full { limit }, _)) => Ok(QueuedMessageAdmission::Full { limit }),
        Err(error) => Err(error),
    };
    // This send wrote no row, so it has no hand-off to run (its claim has ended).
    if state
        .queued_handoffs
        .get(key)
        .is_some_and(|handoff| Weak::ptr_eq(&handoff.outcome, &Arc::downgrade(&outcome)))
    {
        state.queued_handoffs.remove(key);
    }
    admission.map(AcceptQueuedMessageStep::Done)
}

async fn snapshot_from_record_live(
    inner: Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
) -> AgentSnapshot {
    let (live, usage) = {
        let state = inner.state.lock().await;
        (
            state.live.get(&record.id).cloned(),
            state.last_usage.get(&record.id).cloned(),
        )
    };
    let providers = claude_providers(&inner, [record.provider.clone()].into()).await;
    let provider = providers.get(&record.provider);
    let missing = live.is_none()
        && !missing_providers(&inner, [record.provider.clone()].into())
            .await
            .is_empty();
    let mut snapshot = snapshot_from_captured_live(record, live, usage, provider);
    if missing {
        mark_provider_unavailable(&mut snapshot, record);
    }
    work::apply(&mut snapshot, &inner.storage.work().get(&record.id));
    snapshot
}

/// Those of `ids` that neither the daemon nor a plugin has. None are while plugins still start.
async fn missing_providers(inner: &AgentServiceInner, mut ids: HashSet<String>) -> HashSet<String> {
    ids.retain(|id| ProviderKind::from_builtin_id(id).is_none());
    let plugin = inner.plugin.get().and_then(std::sync::Weak::upgrade);
    if ids.is_empty() || !plugin.is_some_and(|plugin| plugin.started()) {
        return HashSet::new();
    }
    let Ok((registry, plugins)) = all_providers(inner).await else {
        return HashSet::new();
    };
    let plugins = plugins.iter().map(|plugin| &plugin.config);
    for provider in registry.iter().chain(plugins) {
        ids.remove(&provider.id);
    }
    ids
}

/// Offers nothing that needs the provider of a stored agent (upstream `projectStored`).
fn mark_provider_unavailable(snapshot: &mut AgentSnapshot, record: &StoredAgentRecord) {
    snapshot.capabilities = resting_capabilities(record);
    snapshot.available_modes = Vec::new();
    snapshot.persistence = RequiredNullable::null();
    snapshot.provider_unavailable = Some(true);
}

/// `provider` holds the settings of a Claude agent's provider. An agent of another provider
/// has none.
fn snapshot_from_captured_live(
    record: &StoredAgentRecord,
    live: Option<LiveAgentState>,
    usage: Option<paseo_protocol::AgentUsage>,
    provider: Option<&paseo_core::config::ProviderOverride>,
) -> AgentSnapshot {
    let claude = provider.is_some() || record.provider == "claude";
    let mut snapshot = snapshot_from_record_with_live(
        record,
        claude,
        live.as_ref()
            .map(|state| state.effective_options.clone())
            .or_else(|| {
                provider.map(|provider| {
                    config::effective_options(
                        provider,
                        Some(&config::stored_provider_options(record)),
                    )
                })
            }),
        live.as_ref().map(|live| {
            let known = live.capabilities.clone();
            known.unwrap_or_else(claude_live_capabilities)
        }),
        None,
    );
    if let Some(live) = live {
        snapshot.active_turn = match live.active_turn {
            Some(active_turn) => OptionalNullable::Value(active_turn),
            None => OptionalNullable::Null,
        };
        snapshot.pending_permissions = live.pending_permissions.into_values().collect();
        if let Some(mode) = live.mode {
            snapshot.current_mode_id = mode;
        }
        if !live.modes.is_empty() {
            snapshot.available_modes = live.modes;
        }
    }
    snapshot.last_usage = usage.map(|usage| snapshot_usage(record, claude, usage));
    snapshot
}

struct CreateResolution {
    workspace_id: String,
    cwd: String,
    /// The create registered this workspace, so its upsert is published with the agent's.
    created_workspace: bool,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct ClaudeLaunch {
    args: Vec<String>,
    executable: PathBuf,
    env: BTreeMap<String, String>,
}

fn parse_claude_permission_mode(mode: &str) -> Result<ClaudePermissionMode, String> {
    match mode {
        "default" => Ok(ClaudePermissionMode::Default),
        "acceptEdits" => Ok(ClaudePermissionMode::AcceptEdits),
        "plan" => Ok(ClaudePermissionMode::Plan),
        "dontAsk" => Ok(ClaudePermissionMode::DontAsk),
        "auto" => Ok(ClaudePermissionMode::Auto),
        "bypassPermissions" => Ok(ClaudePermissionMode::BypassPermissions),
        other => Err(format!("Unsupported Claude permission mode: {other}")),
    }
}

// Compatibility gate only for legacy creation and the embedded workspace agent.
// Modern standalone requests have their own receipt and progress stream.
fn validate_create_request_supported(request: &AgentCreateRequest) -> Result<(), String> {
    if request.fields.caller_agent_id.is_some() {
        return Err(
            "create agent caller-agent workspace inheritance is not supported by paseo-rs MVP"
                .into(),
        );
    }
    if request.fields.auto_archive == Some(true) {
        return Err("create agent auto-archive is not supported by paseo-rs MVP".into());
    }
    if request.subscribe == Some(true) {
        return Err("create agent stream subscriptions are not supported by paseo-rs MVP".into());
    }
    validate_public_create(request)
}

fn validate_public_create(request: &AgentCreateRequest) -> Result<(), String> {
    if let Some(key) = &request.idempotency_key
        && !(1..=512).contains(&key.encode_utf16().count())
    {
        return Err("Invalid idempotencyKey".into());
    }
    // Upstream `validatePublicAgentWorkspaceIntent` (session.ts:5233).
    if request.worktree_name.is_some() || request.git.is_some() {
        return Err("Legacy git/worktreeName agent placement was removed. Use createWorkspace({ source, agent, idempotencyKey }) to create a workspace with an agent, or create the workspace first and pass workspaceId.".into());
    }
    // The v0.20.3 Claude adapter accepts outputSchema without applying it.
    // The launch checks the options of a provider that is based on Claude.
    if request.fields.config.provider == "claude"
        && let Some(options) = config::fold_feature_values(
            request.fields.config.feature_values.as_ref(),
            request.fields.config.provider_options.as_ref(),
        )
    {
        provider_options::check(ProviderKind::Claude, &options)?;
    }
    if request.fields.internal == Some(true) {
        return Err(
            "Public internal agents were removed; create a background workspace instead.".into(),
        );
    }
    Ok(())
}

pub(super) fn derive_initial_agent_title(prompt: &str) -> Option<String> {
    let first = prompt
        .split(['\r', '\n'])
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let normalized = first
        .split(is_javascript_whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = trim_javascript_whitespace(utf16_prefix(&normalized, 60));
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn reserved_agent_metadata(key: &str) -> bool {
    matches!(
        key,
        "mcpServers"
            | "pluginAppendSystemPrompt"
            | "daemonAppendSystemPrompt"
            | "paseoInstructionReceipt"
    )
}

fn sanitize_agent_metadata(mut metadata: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    metadata.retain(|key, _| !reserved_agent_metadata(key));
    metadata
}

fn optional_string_to_stored(value: Option<String>) -> StoredOptionalNullable<String> {
    match value {
        Some(value) => StoredOptionalNullable::Value(value),
        None => StoredOptionalNullable::Null,
    }
}

fn serializable_config(
    config: &paseo_protocol::AgentSessionConfig,
) -> Result<SerializableAgentConfig, String> {
    Ok(SerializableAgentConfig {
        mode_id: match &config.mode_id {
            Some(value) => StoredOptionalNullable::Value(value.clone()),
            None => StoredOptionalNullable::Missing,
        },
        model: match &config.model {
            Some(value) => StoredOptionalNullable::Value(value.clone()),
            None => StoredOptionalNullable::Missing,
        },
        thinking_option_id: match &config.thinking_option_id {
            Some(value) => StoredOptionalNullable::Value(value.clone()),
            None => StoredOptionalNullable::Missing,
        },
        provider_options: match &config.provider_options {
            Some(values) => StoredOptionalNullable::Value(values.clone().into_iter().collect()),
            None => StoredOptionalNullable::Missing,
        },
        tool_policy: match &config.tool_policy {
            Some(policy) => StoredOptionalNullable::Value(
                serde_json::to_value(policy)
                    .and_then(serde_json::from_value)
                    .map_err(|error| format!("Invalid Claude tool policy: {error}"))?,
            ),
            None => StoredOptionalNullable::Missing,
        },
        system_prompt: match &config.system_prompt {
            Some(value) => StoredOptionalNullable::Value(value.clone()),
            None => StoredOptionalNullable::Missing,
        },
        mcp_servers: match &config.mcp_servers {
            Some(servers) => serde_json::to_value(servers)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .map(StoredOptionalNullable::Value)
                .unwrap_or(StoredOptionalNullable::Missing),
            None => StoredOptionalNullable::Missing,
        },
    })
}

/// Upstream `createWorktreeForRequest` (agent/create-agent-lifecycle-dispatch.ts:73): map the
/// agent's worktree target onto a worktree source rooted at the requested cwd.
async fn provision_agent_worktree(
    inner: Arc<AgentServiceInner>,
    request: &AgentCreateRequest,
    target: CreateAgentWorktreeTarget,
    workspace_id: String,
    parent_workspace: Option<String>,
) -> Result<workspace_worktree::ProvisionedWorktree, AgentLaunchError> {
    let cwd = normalize_path(&expand_tilde(&request.fields.config.cwd));
    if !Path::new(&cwd).is_dir() {
        return Err(
            format!("Working directory does not exist or is not a directory: {cwd}").into(),
        );
    }
    let (action, worktree_slug, ref_name, change_request) = match target {
        CreateAgentWorktreeTarget::BranchOff { new_branch, base } => (
            WorktreeAction::BranchOff,
            Some(new_branch.into_string()),
            base.map(NonEmptyString::into_string),
            None,
        ),
        CreateAgentWorktreeTarget::CheckoutBranch { branch } => (
            WorktreeAction::Checkout,
            None,
            Some(branch.into_string()),
            None,
        ),
        CreateAgentWorktreeTarget::CheckoutPr { pr_number } => (
            WorktreeAction::Checkout,
            None,
            None,
            workspace_worktree::ChangeRequest::from_source(
                inner.workspace_updates.git_runtime(),
                None,
                Some(pr_number),
            ),
        ),
    };
    let background = request.fields.background;
    let mut worktree_request = workspace_worktree::WorktreeRequest {
        cwd: Some(cwd),
        project_id: None,
        worktree_slug,
        action: Some(action),
        ref_name,
        base_branch: None,
        branch_name: None,
        change_request,
        workspace_id,
        title: request
            .fields
            .initial_prompt
            .as_deref()
            .and_then(derive_initial_agent_title),
        metadata: None,
        background: background.unwrap_or_default(),
        parent_workspace_id: parent_workspace,
    };
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = &worktree_request.parent_workspace_id {
            let workspace = inner
                .workspaces
                .get(parent)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Caller workspace {parent} not found"))?;
            worktree_request.background = background.unwrap_or(workspace.background);
        }
        inner
            .workspace_updates
            .provision_agent_worktree(&worktree_request)
            .map_err(|error| AgentLaunchError {
                message: error.message,
                code: error.code,
            })
    })
    .await
    .map_err(|error| format!("worktree creation task failed: {error}"))?
}

async fn rollback_agent_worktree(
    inner: Arc<AgentServiceInner>,
    provisioned: workspace_worktree::ProvisionedWorktree,
) {
    let _ = tokio::task::spawn_blocking(move || {
        workspace_worktree::rollback_provisioned_worktree(&inner.workspaces, &provisioned)
    })
    .await;
}

async fn resolve_workspace_for_create(
    inner: Arc<AgentServiceInner>,
    request: &AgentCreateRequest,
) -> Result<(CreateResolution, watch::Sender<()>), String> {
    let requested_workspace_id = request.workspace_id.clone();
    let cwd = normalize_path(&expand_tilde(&request.fields.config.cwd));
    let title = request
        .fields
        .initial_prompt
        .as_deref()
        .and_then(derive_initial_agent_title);
    let background = request.fields.background.unwrap_or_default();
    caller::spawn_blocking(move || {
        if let Some(workspace_id) = requested_workspace_id {
            // Register before reading active state so archive cannot miss a launch
            // that observed the workspace before its archive stamp was written.
            let creation = inner.workspace_updates.creation_guard(&workspace_id);
            let workspace = inner
                .workspaces
                .get(&workspace_id)
                .map_err(io_error_message)?;
            let Some(workspace) = workspace else {
                return Err(format!("Workspace {workspace_id} not found"));
            };
            if workspace.archived_at.as_option().is_some() {
                return Err(format!("Workspace {workspace_id} not found"));
            }
            return Ok((
                CreateResolution {
                    workspace_id,
                    cwd: workspace.cwd,
                    created_workspace: false,
                },
                creation,
            ));
        }

        if !Path::new(&cwd).is_dir() {
            return Err(format!(
                "Working directory does not exist or is not a directory: {cwd}"
            ));
        }
        let checkout = observe_checkout(Path::new(&cwd), &inner.paseo_home);
        let now = iso8601_utc_now();
        let managed = paseo_core::managed_workspace::scope(&inner.paseo_home, &cwd);
        let project_id = if managed.is_some() {
            None
        } else {
            let project = get_or_create_active_project(
                &inner.projects,
                paseo_core::registry::ProjectAllocationInput {
                    root_path: cwd.clone(),
                    kind: if checkout.is_git {
                        paseo_core::registry::ProjectKind::Git
                    } else {
                        paseo_core::registry::ProjectKind::NonGit
                    },
                    display_name: paseo_core::paths::last_path_segment(&cwd),
                    project_key: None,
                    timestamp: now.clone(),
                },
            )
            .map_err(io_error_message)?;
            Some(project.project_id)
        };
        let placement = initial_checkout_workspace_placement(&cwd, &checkout);
        let mut workspace = create_workspace_record(
            project_id,
            cwd.clone(),
            placement.kind,
            placement.display_name,
            now,
        );
        workspace.branch = placement.branch;
        workspace.worktree_root = placement.worktree_root;
        workspace.base_branch = placement.base_branch;
        workspace.is_paseo_owned_worktree = placement.is_paseo_owned_worktree;
        workspace.main_repo_root = placement.main_repo_root;
        workspace.is_paseo_owned_directory =
            managed == Some(paseo_core::managed_workspace::Scope::Root);
        workspace.title = title.and_then(|title| {
            let title = title.trim().to_owned();
            (!title.is_empty()).then_some(title)
        });
        workspace.background = background;
        let creation = inner
            .workspace_updates
            .creation_guard(&workspace.workspace_id);
        inner
            .workspaces
            .upsert(workspace.clone())
            .map_err(io_error_message)?;
        lifecycle::emit_workspace(&inner.paseo_home, "workspace.create.after", &workspace);
        Ok((
            CreateResolution {
                workspace_id: workspace.workspace_id,
                cwd,
                created_workspace: true,
            },
            creation,
        ))
    })
    .await
    .map_err(|error| format!("workspace creation task failed: {error}"))?
}

fn observe_checkout(cwd: &Path, paseo_home: &Path) -> CheckoutPlacementInput {
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    match client.checkout(cwd) {
        Ok(checkout) => CheckoutPlacementInput {
            is_git: true,
            current_branch: checkout.branch,
            worktree_root: Some(checkout.root_path.clone()),
            is_paseo_owned_worktree: super::is_paseo_owned_worktree_path(
                &checkout.root_path,
                paseo_home,
            ),
            main_repo_root: checkout.main_repo_root,
        },
        Err(_) => CheckoutPlacementInput {
            is_git: false,
            current_branch: None,
            worktree_root: None,
            is_paseo_owned_worktree: false,
            main_repo_root: None,
        },
    }
}

fn normalize_path(input: &str) -> String {
    let path = PathBuf::from(input);
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                output.pop();
            }
            other => output.push(other.as_os_str()),
        }
    }
    output.to_string_lossy().into_owned()
}

fn io_error_message(error: io::Error) -> String {
    error.to_string()
}

async fn agent_exists(inner: Arc<AgentServiceInner>, agent_id: String) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || {
        inner
            .storage
            .get(&agent_id)
            .map(|record| record.is_some())
            .map_err(io_error_message)
    })
    .await
    .map_err(|error| format!("agent storage task failed: {error}"))?
}

async fn claude_provider(
    inner: &AgentServiceInner,
) -> Result<paseo_core::config::ProviderOverride, String> {
    let home = inner.paseo_home.clone();
    tokio::task::spawn_blocking(move || read_claude_provider(&home))
        .await
        .map_err(|error| format!("config read task failed: {error}"))?
}

fn read_claude_provider(
    home: &std::path::Path,
) -> Result<paseo_core::config::ProviderOverride, String> {
    let persisted = read_persisted_config(home, true).map_err(|error| error.to_string())?;
    Ok(persisted
        .agents
        .and_then(|agents| agents.providers)
        .and_then(|mut providers| providers.remove("claude"))
        .unwrap_or_default())
}

pub(super) fn override_to_input(
    ov: &paseo_core::config::ProviderOverride,
) -> ProviderOverrideInput {
    let map_models = |models: &Option<Vec<paseo_core::config::ProviderProfileModel>>| {
        models.as_ref().map(|rows| {
            rows.iter()
                .map(|m| ProviderModelOverride {
                    id: m.id.clone(),
                    label: m.label.clone(),
                    description: m.description.clone(),
                    is_default: m.is_default,
                    thinking_options: m.thinking_options.as_ref().map(|opts| {
                        opts.iter()
                            .map(|o| paseo_protocol::AgentSelectOption {
                                id: o.id.clone(),
                                label: o.label.clone(),
                                description: o.description.clone(),
                                is_default: o.is_default,
                                metadata: None,
                            })
                            .collect()
                    }),
                })
                .collect()
        })
    };
    ProviderOverrideInput {
        extends: ov.extends.clone(),
        label: ov.label.clone(),
        description: ov.description.clone(),
        command: ov.command.clone(),
        env: ov.env.clone(),
        options: ov.options.clone(),
        params: ov.params.clone(),
        models: map_models(&ov.models),
        additional_models: map_models(&ov.additional_models),
        shown_models: ov.shown_models.clone(),
        disallowed_tools: ov.disallowed_tools.clone(),
        enabled: ov.enabled,
        order: ov.order,
    }
}

pub(super) fn read_provider_overrides(
    home: &std::path::Path,
) -> Result<BTreeMap<String, paseo_core::config::ProviderOverride>, String> {
    let persisted = read_persisted_config(home, true).map_err(|error| error.to_string())?;
    Ok(persisted
        .agents
        .and_then(|agents| agents.providers)
        .unwrap_or_default())
}

pub(super) fn read_provider_registry(
    home: &std::path::Path,
) -> Result<Vec<ResolvedProviderConfig>, String> {
    let overrides = read_provider_overrides(home)?;
    let inputs: BTreeMap<String, ProviderOverrideInput> = overrides
        .iter()
        .map(|(id, ov)| {
            let mut input = override_to_input(ov);
            // Before the options of a provider go over those of the one that it extends.
            if id == "codex" || ov.extends.as_deref() == Some("codex") {
                for options in [&mut input.options, &mut input.params] {
                    *options = options.take().map(|options| {
                        let mut options = options.into_iter().collect();
                        // What cannot be read stays, and fails the agent that starts with it.
                        let _ = config::convert_codex_fast_mode(&mut options);
                        options.into_iter().collect()
                    });
                }
            }
            (id.clone(), input)
        })
        .collect();
    Ok(resolve_provider_registry(&inputs))
}

fn plugin_provider_metadata(
    inner: &AgentServiceInner,
) -> Vec<(String, u64, paseo_plugin_runtime::PluginProviderMetadata)> {
    inner
        .plugin
        .get()
        .and_then(std::sync::Weak::upgrade)
        .map(|plugin| plugin.provider_registrations())
        .unwrap_or_default()
}

fn plugin_metadata_from_value(
    value: Option<&Value>,
) -> Option<std::collections::BTreeMap<String, Value>> {
    let object = value?.as_object()?;
    Some(
        object
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

/// Upstream `mapModel`: a model without its own thinking options takes the catalog's.
fn plugin_model_from_value(
    provider: &str,
    value: &Value,
    catalog: &Value,
) -> Option<paseo_protocol::AgentModelDefinition> {
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?.to_owned();
    let label = object
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let own_thinking = object.get("thinkingOptions").filter(|v| v.is_array());
    let default_thinking_option_id = object
        .get("defaultThinkingOptionId")
        .or_else(|| {
            catalog
                .get("defaultThinkingOption")
                .filter(|_| own_thinking.is_none())
        })
        .and_then(Value::as_str)
        .map(str::to_owned);
    let thinking_options = own_thinking
        .or_else(|| catalog.get("thinkingOptions"))
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    let option = option.as_object()?;
                    Some(paseo_protocol::AgentSelectOption {
                        id: option.get("id")?.as_str()?.to_owned(),
                        label: option
                            .get("label")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        description: option
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        is_default: option.get("isDefault").and_then(Value::as_bool),
                        metadata: plugin_metadata_from_value(option.get("metadata")),
                    })
                })
                .collect::<Vec<_>>()
        })
        .filter(|options: &Vec<_>| !options.is_empty());
    Some(paseo_protocol::AgentModelDefinition {
        provider: provider.to_owned(),
        is_default: Some(
            object
                .get("isDefault")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    catalog.get("defaultModel").and_then(Value::as_str) == Some(id.as_str())
                }),
        ),
        id,
        aliases: object
            .get("aliases")
            .and_then(Value::as_array)
            .map(|aliases| {
                aliases
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }),
        is_selectable: object.get("isSelectable").and_then(Value::as_bool),
        label,
        description: object
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        metadata: plugin_metadata_from_value(object.get("metadata")),
        context_window_max_tokens: object.get("contextWindowMaxTokens").and_then(Value::as_u64),
        thinking_options,
        default_thinking_option_id,
        legacy: None,
    })
}

fn plugin_mode_from_value(value: &Value) -> Option<paseo_protocol::AgentMode> {
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?.to_owned();
    Some(paseo_protocol::AgentMode {
        id,
        label: object
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        description: object
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        icon: object
            .get("icon")
            .and_then(Value::as_str)
            .map(str::to_owned),
        color_tier: object
            .get("colorTier")
            .and_then(Value::as_str)
            .map(str::to_owned),
        is_unattended: object.get("isUnattended").and_then(Value::as_bool),
    })
}

/// Snapshot entries of the plugin providers `wanted` names, with their models and modes.
async fn plugin_provider_entries(
    inner: &AgentServiceInner,
    cwd: Option<&str>,
    fetched_at: &str,
    need: provider_snapshot::Need,
    wanted: impl Fn(&str) -> bool,
) -> Vec<provider_snapshot::PluginEntry> {
    let Some(plugin) = inner.plugin.get().and_then(std::sync::Weak::upgrade) else {
        return Vec::new();
    };
    let plugin = &plugin;
    let providers = plugin_providers(inner).await.unwrap_or_default();
    let catalogs = inner.snapshots.catalogs();
    let replaced = catalogs.replaced(
        providers
            .iter()
            .map(|provider| (provider.config.id.as_str(), provider.generation)),
    );
    catalogs.forget(&inner.paseo_home, &replaced).await;
    let probes = providers
        .into_iter()
        .filter(|provider| wanted(&provider.config.id))
        .map(|provider| async move {
            let (mut entry, launch) =
                plugin_provider_availability(inner, plugin, &provider, fetched_at).await;
            let mut shared = None;
            if entry.status == paseo_protocol::ProviderStatus::Ready {
                let listed = list_plugin_catalog(inner, plugin, &provider, cwd, launch, need).await;
                match listed {
                    Ok((listed, key)) => {
                        add_catalog(&mut entry, &provider.config, listed.catalog);
                        entry.fetched_at = Some(listed.fetched_at);
                        shared = key;
                    }
                    Err(error) => {
                        entry.status = paseo_protocol::ProviderStatus::Error;
                        entry.error = Some(error);
                    }
                }
            }
            provider_snapshot::PluginEntry { entry, shared }
        })
        .collect::<Vec<_>>();
    futures_util::future::join_all(probes).await
}

/// What a plugin's provider lists for a workspace, with the key that other workspaces with the
/// same models share.
async fn list_plugin_catalog(
    inner: &AgentServiceInner,
    plugin: &super::plugin::PluginService,
    provider: &PluginProvider,
    cwd: Option<&str>,
    launch: Option<Value>,
    need: provider_snapshot::Need,
) -> Result<(provider_snapshot::ListedCatalog, Option<String>), String> {
    let config = &provider.config;
    let mut options = match cwd {
        Some(cwd) => json!({"scope": "workspace", "cwd": cwd}),
        None => json!({"scope": "global"}),
    };
    options["force"] = json!(need.force());
    let executable = launch
        .as_ref()
        .and_then(|launch| launch["command"].as_str())
        .map(PathBuf::from);
    if let Some(launch) = launch {
        options["launch"] = launch;
    }
    let shared = if provider.metadata.has_catalog_cache_key {
        plugin
            .provider_catalog_key(&provider.plugin_id, &provider.metadata.id, options.clone())
            .await?
    } else {
        None
    };
    let mut key = match &shared {
        Some(key) => json!(["provider", key, config.options]),
        None => json!(["target", cwd, config.command, config.env, config.options]),
    };
    // Other settings can come with other models.
    if let (Some(instance), Some(key)) = (&provider.instance, key.as_array_mut()) {
        key.push(json!([
            instance.own_directory,
            instance.settings,
            instance.env
        ]));
    }
    let request = provider_snapshot::CatalogRequest {
        home: &inner.paseo_home,
        provider: &config.id,
        key: key.to_string(),
        on_demand: provider.metadata.catalog_refresh.as_deref() == Some("on_demand"),
        executable: executable.as_deref(),
        need,
    };
    let listed = inner
        .snapshots
        .catalogs()
        .list(request, async {
            plugin
                .provider_catalog(&provider.plugin_id, &provider.metadata.id, options)
                .await
                .map(|catalog| plugin_catalog(&config.id, &catalog))
        })
        .await?;
    Ok((listed, shared))
}

/// The same entries without asking the providers for their models.
async fn plugin_provider_availabilities(
    inner: &AgentServiceInner,
    fetched_at: &str,
) -> Vec<paseo_protocol::ProviderSnapshotEntry> {
    let Some(plugin) = inner.plugin.get().and_then(std::sync::Weak::upgrade) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for provider in plugin_providers(inner).await.unwrap_or_default() {
        let (entry, _) = plugin_provider_availability(inner, &plugin, &provider, fetched_at).await;
        entries.push(entry);
    }
    entries
}

fn plugin_catalog(provider: &str, catalog: &Value) -> paseo_agent::providers::ProviderCatalogData {
    let models = catalog
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| plugin_model_from_value(provider, model, catalog))
        .collect();
    let modes = catalog
        .get("modes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(plugin_mode_from_value)
        .collect();
    let default_mode = catalog.get("defaultMode").and_then(Value::as_str);
    paseo_agent::providers::ProviderCatalogData {
        models,
        modes,
        default_mode_id: default_mode.map(str::to_owned),
        error: None,
    }
}

/// Adds what a provider listed to its entry, with the models that the settings change.
fn add_catalog(
    entry: &mut paseo_protocol::ProviderSnapshotEntry,
    config: &ResolvedProviderConfig,
    catalog: paseo_agent::providers::ProviderCatalogData,
) {
    entry.models = Some(paseo_agent::providers::merge_provider_models(
        &config.id,
        &config.models,
        &config.additional_models,
        catalog.models,
    ));
    if !catalog.modes.is_empty() {
        entry.modes = Some(catalog.modes);
    }
    if let Some(default_mode) = catalog.default_mode_id {
        entry.default_mode_id = OptionalNullable::Value(default_mode);
    }
}

/// Whether a plugin provider can run, and the command it launches. `Ready` entries have no
/// models yet.
async fn plugin_provider_availability(
    inner: &AgentServiceInner,
    plugin: &super::plugin::PluginService,
    provider: &PluginProvider,
    fetched_at: &str,
) -> (paseo_protocol::ProviderSnapshotEntry, Option<Value>) {
    let config = &provider.config;
    let mut entry = paseo_protocol::ProviderSnapshotEntry {
        provider: config.id.clone(),
        status: paseo_protocol::ProviderStatus::Unavailable,
        enabled: Some(config.enabled),
        source: Some(config.source.to_owned()),
        error: None,
        models: None,
        modes: None,
        fetched_at: Some(fetched_at.to_owned()),
        label: Some(config.label.clone()),
        description: (!config.description.is_empty()).then(|| config.description.clone()),
        icon_svg: provider.metadata.icon.clone(),
        docs_url: config.docs_url.clone(),
        default_mode_id: OptionalNullable::Null,
        launch_wrap: config.launch_wrap.then_some(true),
        shown_models: (!config.shown_models.is_empty()).then(|| config.shown_models.clone()),
        authentication: provider.metadata.authentication.clone(),
        instance_settings: None,
    };
    if let Some(instance) = &provider.instance {
        match inner.instances.describe(instance).await {
            Ok(settings) => entry.instance_settings = settings,
            Err(error) => {
                tracing::warn!(provider = config.id, %error, "failed to read instance settings");
            }
        }
    }
    if !config.enabled {
        return (entry, None);
    }
    let instance = match provider.resolve_instance(inner, plugin).await {
        Ok(instance) => instance,
        Err(error) => {
            entry.status = paseo_protocol::ProviderStatus::Error;
            entry.error = Some(error);
            return (entry, None);
        }
    };
    // Upstream reports a missing executable as unavailable without an error.
    let Ok(launch) = plugin_provider_launch(config, &instance) else {
        return (entry, None);
    };
    entry.status = paseo_protocol::ProviderStatus::Ready;
    if provider.metadata.has_status {
        let request = launch
            .as_ref()
            .map_or_else(|| json!({}), |launch| json!({ "launch": launch }));
        match plugin
            .provider_status(&provider.plugin_id, &provider.metadata.id, request)
            .await
        {
            Ok(status) if status.get("available").and_then(Value::as_bool) == Some(true) => {}
            Ok(status) => {
                entry.status = paseo_protocol::ProviderStatus::Unavailable;
                entry.error = status
                    .get("diagnostic")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned);
            }
            Err(error) => {
                entry.status = paseo_protocol::ProviderStatus::Error;
                entry.error = Some(error);
            }
        }
    }
    (entry, launch)
}

/// A plugin's provider that agents can use, with what `agents.providers` changes about it.
struct PluginProvider {
    plugin_id: String,
    /// The plugin process that registered it.
    generation: u64,
    /// What the plugin registered. An instance has another ID than this.
    metadata: paseo_plugin_runtime::PluginProviderMetadata,
    config: ResolvedProviderConfig,
    /// `None` for a provider without instance hooks. An error when no plugin has the base.
    instance: Option<Instance>,
    missing_base: Option<String>,
}

impl PluginProvider {
    /// What its instance adds to a launch. Nothing may launch the provider while this fails.
    async fn resolve_instance(
        &self,
        inner: &AgentServiceInner,
        plugin: &super::plugin::PluginService,
    ) -> Result<InstanceLaunch, String> {
        if let Some(error) = &self.missing_base {
            return Err(error.clone());
        }
        match &self.instance {
            Some(instance) => inner.instances.resolve(plugin, instance).await,
            None => Ok(InstanceLaunch::default()),
        }
    }

    /// A provider that extends one that nothing has, such as while its plugin is off.
    fn without_base(
        id: &str,
        base: &str,
        configured: &paseo_core::config::ProviderOverride,
    ) -> Self {
        let metadata = paseo_plugin_runtime::PluginProviderMetadata {
            id: base.to_owned(),
            ..Default::default()
        };
        let config = plugin_provider_config(&metadata, None);
        let input = override_to_input(configured);
        Self {
            plugin_id: String::new(),
            generation: 0,
            config: derive_provider(id, &config, &input),
            metadata,
            instance: None,
            missing_base: Some(format!(
                "Custom provider '{id}' extends unknown provider '{base}'"
            )),
        }
    }
}

/// The daemon's own providers and those of running plugins, with one provider for each id
/// (upstream `registerPluginProviders`).
async fn all_providers(
    inner: &AgentServiceInner,
) -> Result<(Vec<ResolvedProviderConfig>, Vec<PluginProvider>), String> {
    let registered = plugin_provider_metadata(inner);
    let home = inner.paseo_home.clone();
    let config = inner.daemon_config.as_ref();
    let service = config.is_some_and(|config| config.opencode_service);
    let was_instance = inner.instances.used();
    tokio::task::spawn_blocking(move || {
        let overrides = read_provider_overrides(&home)?;
        let mut registry = read_provider_registry(&home)?;
        for provider in &mut registry {
            provider.opencode_service =
                service && paseo_agent::providers::opencode_service_fits(&provider.env);
        }
        // Upstream has these only as plugins, which therefore replace the daemon's own.
        let replaceable =
            |kind: ProviderKind| matches!(kind, ProviderKind::Antigravity | ProviderKind::Muse);
        let is_builtin = |id: &str| {
            let mut known = registry.iter().filter(|known| known.id == id);
            known.any(|known| known.source == "builtin" && !replaceable(known.kind))
        };
        // Every use of a provider goes to the plugin that registered its id first.
        let mut seen = HashSet::new();
        let plugins: Vec<PluginProvider> = registered
            .into_iter()
            .filter(|(_, _, provider)| {
                let configured = overrides.get(&provider.id);
                !is_builtin(&provider.id)
                    && configured.is_none_or(|configured| configured.extends.is_none())
                    && (configured.is_some() || provider.requires_configuration != Some(true))
                    && seen.insert(provider.id.clone())
            })
            .map(|(plugin_id, generation, metadata)| {
                let own = overrides.get(&metadata.id);
                PluginProvider {
                    config: plugin_provider_config(&metadata, own),
                    instance: instance_of(&metadata.id, &plugin_id, generation, &metadata, own),
                    plugin_id,
                    generation,
                    metadata,
                    missing_base: None,
                }
            })
            .collect();
        let extending = overrides.iter().filter_map(|(id, own)| {
            let base = own.extends.as_deref().filter(|base| *base != "acp")?;
            if ProviderKind::from_builtin_id(id).is_some() {
                return None;
            }
            if let Some(base) = plugins.iter().find(|plugin| plugin.config.id == base) {
                let (plugin, generation) = (&base.plugin_id, base.generation);
                return Some(PluginProvider {
                    plugin_id: plugin.clone(),
                    generation,
                    config: derive_provider(id, &base.config, &override_to_input(own)),
                    instance: instance_of(id, plugin, generation, &base.metadata, Some(own)),
                    metadata: base.metadata.clone(),
                    missing_base: None,
                });
            }
            // The daemon's own provider would run an instance without what the hooks of the
            // plugin's give it, which can be another account.
            let is_instance = own.instance_dir == Some(true)
                || own.instance_settings.is_some()
                || was_instance(id, base);
            let known =
                registry.iter().any(|known| known.id == *id) && (is_builtin(base) || !is_instance);
            (!known).then(|| PluginProvider::without_base(id, base, own))
        });
        let extending: Vec<_> = extending.collect();
        let plugins: Vec<_> = plugins.into_iter().chain(extending).collect();
        // A bundled provider makes way for the plugin that upstream ships for it, also while the
        // plugin is off when the user gave that one an account of its own.
        registry.retain(|known| {
            let replaced = known.source != "builtin" || replaceable(known.kind);
            let is_instance = replaced
                && overrides.get(&known.id).is_some_and(|own| {
                    own.extends.is_none()
                        && (own.instance_dir == Some(true) || own.instance_settings.is_some())
                });
            !is_instance && plugins.iter().all(|plugin| plugin.config.id != known.id)
        });
        Ok((registry, plugins))
    })
    .await
    .map_err(|error| format!("config read task failed: {error}"))?
}

async fn provider_registry(
    inner: &AgentServiceInner,
) -> Result<Vec<ResolvedProviderConfig>, String> {
    all_providers(inner).await.map(|(registry, _)| registry)
}

async fn plugin_providers(inner: &AgentServiceInner) -> Result<Vec<PluginProvider>, String> {
    all_providers(inner).await.map(|(_, plugins)| plugins)
}

/// The provider `id` names, whether the daemon has it or a plugin contributes it.
async fn resolve_provider(
    inner: &AgentServiceInner,
    id: &str,
) -> Result<Option<ResolvedProviderConfig>, String> {
    let (registry, plugins) = all_providers(inner).await?;
    Ok(registry
        .into_iter()
        .chain(plugins.into_iter().map(|plugin| plugin.config))
        .find(|provider| provider.id == id))
}

/// A plugin's provider with what `agents.providers` changes about it.
fn plugin_provider_config(
    metadata: &paseo_plugin_runtime::PluginProviderMetadata,
    overrides: Option<&paseo_core::config::ProviderOverride>,
) -> ResolvedProviderConfig {
    let input = overrides.map(override_to_input).unwrap_or_default();
    ResolvedProviderConfig {
        id: metadata.id.clone(),
        label: input.label.unwrap_or_else(|| metadata.label.clone()),
        description: input
            .description
            .or_else(|| metadata.description.clone())
            .unwrap_or_default(),
        docs_url: metadata.docs_url.clone(),
        install_url: None,
        kind: ProviderKind::Plugin,
        source: "plugin",
        derived_from: None,
        enabled: input.enabled.unwrap_or(true),
        // A provider without a command starts no program of its own, so there is none to replace.
        command: metadata
            .command
            .clone()
            .map(|command| input.command.filter(|c| !c.is_empty()).unwrap_or(command))
            .unwrap_or_default(),
        env: input.env.unwrap_or_default(),
        options: input.options.or(input.params).unwrap_or_default(),
        models: input.models.unwrap_or_default(),
        additional_models: input.additional_models.unwrap_or_default(),
        shown_models: input.shown_models.unwrap_or_default(),
        disallowed_tools: input.disallowed_tools.unwrap_or_default(),
        default_mode_id: None,
        default_modes: Vec::new(),
        order: input.order,
        launch_wrap: metadata.launch_wrap.unwrap_or(false),
        opencode_service: false,
    }
}

/// The resolved command a plugin provider launches, or `None` when it declares no command.
fn plugin_provider_launch(
    provider: &ResolvedProviderConfig,
    instance: &InstanceLaunch,
) -> Result<Option<Value>, String> {
    plugin_launch(provider, instance, |program, env| {
        Ok(json!({"command": locate_executable(program, env)?}))
    })
}

/// Adds the arguments and the environment to the command that `locate` finds.
fn plugin_launch(
    provider: &ResolvedProviderConfig,
    instance: &InstanceLaunch,
    locate: impl FnOnce(&Path, &BTreeMap<String, String>) -> Result<Value, String>,
) -> Result<Option<Value>, String> {
    let Some(program) = provider.program() else {
        return Ok(None);
    };
    let mut env = instance.env.clone().unwrap_or_default();
    env.extend(provider.env.clone());
    let mut launch = locate(Path::new(program), &env)?;
    let own = instance.args.iter().flatten();
    launch["args"] = provider.args().iter().chain(own).cloned().collect();
    let unset = instance.unset_env.as_deref().unwrap_or_default();
    launch["env"] = json!(paseo_agent::login_shell::launch_env_without(unset, env));
    Ok(Some(launch))
}

/// The running plugin that contributes `provider`.
async fn registered_plugin_provider(
    inner: &AgentServiceInner,
    provider: &ResolvedProviderConfig,
) -> Result<(Arc<super::plugin::PluginService>, PluginProvider), String> {
    let unavailable = || format!("Provider '{}' is not available", provider.id);
    let plugin = inner
        .plugin
        .get()
        .and_then(std::sync::Weak::upgrade)
        .ok_or_else(unavailable)?;
    let registered = plugin_providers(inner)
        .await?
        .into_iter()
        .find(|registered| registered.config.id == provider.id)
        .ok_or_else(unavailable)?;
    Ok((plugin, registered))
}

/// Connects to the plugin that contributes `provider`, for one agent session.
async fn connect_plugin_provider(
    inner: &AgentServiceInner,
    provider: &ResolvedProviderConfig,
) -> Result<paseo_agent::providers::PluginConnection, String> {
    let (plugin, registered) = registered_plugin_provider(inner, provider).await?;
    let instance = registered.resolve_instance(inner, &plugin).await?;
    let mut request = json!({
        "clientInfo": {
            "name": "paseo",
            "title": "Paseo",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "versions": [paseo_agent::providers::PLUGIN_PROTOCOL_VERSION],
        "capabilities": paseo_agent::providers::PLUGIN_CAPABILITIES,
    });
    if let Some(launch) = plugin_provider_launch(provider, &instance)? {
        request["launch"] = launch;
    }
    plugin
        .connect_provider(&registered.plugin_id, &registered.metadata.id, request)
        .await
}

async fn claude_provider_for(
    inner: &AgentServiceInner,
    provider_id: &str,
) -> Result<paseo_core::config::ProviderOverride, String> {
    let home = inner.paseo_home.clone();
    let id = provider_id.to_owned();
    tokio::task::spawn_blocking(move || read_claude_provider_for(&home, &id))
        .await
        .map_err(|error| format!("config read task failed: {error}"))?
}

/// The settings of those of `ids` that are Claude: the built-in provider and ones extending it.
async fn claude_providers(
    inner: &AgentServiceInner,
    mut ids: HashSet<String>,
) -> HashMap<String, paseo_core::config::ProviderOverride> {
    ids.retain(|id| id == "claude" || ProviderKind::from_builtin_id(id).is_none());
    if ids.is_empty() {
        return HashMap::new();
    }
    let home = inner.paseo_home.clone();
    let read = move || {
        let overrides = read_provider_overrides(&home).ok()?;
        let claude = |id: &String| {
            id == "claude"
                || overrides
                    .get(id)
                    .is_some_and(|provider| provider.extends.as_deref() == Some("claude"))
        };
        Some(
            ids.into_iter()
                .filter(claude)
                .map(|id| {
                    let provider = merge_claude_provider(&overrides, &id);
                    (id, provider)
                })
                .collect(),
        )
    };
    let read = tokio::task::spawn_blocking(read).await;
    read.ok().flatten().unwrap_or_default()
}

/// The settings of the built-in Claude provider, or of one that extends it.
fn read_claude_provider_for(
    home: &Path,
    id: &str,
) -> Result<paseo_core::config::ProviderOverride, String> {
    Ok(merge_claude_provider(&read_provider_overrides(home)?, id))
}

fn merge_claude_provider(
    overrides: &BTreeMap<String, paseo_core::config::ProviderOverride>,
    id: &str,
) -> paseo_core::config::ProviderOverride {
    let mut merged = overrides.get("claude").cloned().unwrap_or_default();
    if let Some(derived) = overrides.get(id).filter(|_| id != "claude") {
        if derived.command.is_some() {
            merged.command = derived.command.clone();
        }
        if let Some(extra_env) = &derived.env {
            merged
                .env
                .get_or_insert_with(BTreeMap::new)
                .extend(extra_env.clone());
        }
        if let Some(own) = derived.options.as_ref().or(derived.params.as_ref()) {
            let mut options = merged.options.take().or(merged.params.take());
            merge_provider_options(options.get_or_insert_default(), own);
            merged.options = options;
        }
        if derived.models.is_some() {
            merged.models = derived.models.clone();
        }
        if derived.additional_models.is_some() {
            merged.additional_models = derived.additional_models.clone();
        }
        if derived.shown_models.is_some() {
            merged.shown_models = derived.shown_models.clone();
        }
        if let Some(extra_tools) = &derived.disallowed_tools {
            merged
                .disallowed_tools
                .get_or_insert_with(Vec::new)
                .extend(extra_tools.clone());
        }
        if derived.enabled.is_some() {
            merged.enabled = derived.enabled;
        }
    }
    merged
}

fn create_error_code(error: &str) -> &'static str {
    if paseo_agent::providers::is_launch_wrap_unsupported(error) {
        "launch_wrap_unsupported"
    } else {
        "unknown"
    }
}

async fn is_claude_record(inner: &AgentServiceInner, record: &StoredAgentRecord) -> bool {
    if record.provider == "claude" {
        return true;
    }
    provider_registry(inner)
        .await
        .ok()
        .and_then(|reg| reg.into_iter().find(|p| p.id == record.provider))
        .is_some_and(|p| p.kind == ProviderKind::Claude)
}

async fn start_non_claude_for_record(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    resume_session_id: Option<String>,
    native_handle: Option<Value>,
    reason: &'static str,
) -> Result<ProviderSession, String> {
    let Some(provider) = resolve_provider(inner, &record.provider).await? else {
        return Err(format!("Unknown provider '{}'", record.provider));
    };
    if !provider.enabled {
        return Err(format!("Provider '{}' is disabled", record.provider));
    }
    let own = config::stored_provider_options(record);
    let options = config::merged_options(provider.options.clone(), Some(&own));
    provider_options::check(provider.kind, &options)?;
    let opened = paseo_mcp::open(inner, record, reason, provider.kind, &options).await?;
    let started = launch_non_claude(
        inner,
        record,
        provider,
        resume_session_id,
        native_handle,
        options,
        opened,
    )
    .await;
    if started.is_err() {
        paseo_mcp::launch_failed(inner, &record.id).await;
    }
    started
}

async fn launch_non_claude(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    provider: ResolvedProviderConfig,
    resume_session_id: Option<String>,
    native_handle: Option<Value>,
    options: BTreeMap<String, Value>,
    opened: PluginLaunch,
) -> Result<ProviderSession, String> {
    if !opened.launch.wrap.is_empty() && !provider.launch_wrap {
        return Err(launch_wrap_unsupported(&provider.id));
    }
    let config = record.config.as_option();
    // A plugin provider's own environment is part of the launch its connection gets.
    let plugin = provider.kind == ProviderKind::Plugin;
    let mut env = if plugin {
        BTreeMap::new()
    } else {
        provider.env.clone()
    };
    env.extend(opened.launch.env.clone());
    env.extend(paseo_mcp::identity_env(record));
    let executable = if plugin {
        PathBuf::new()
    } else {
        let program = provider
            .program()
            .ok_or_else(|| format!("Provider '{}' has empty command", provider.id))?;
        locate_executable(Path::new(program), &env)?
    };
    let sys_prompt = [
        config
            .and_then(|c| c.system_prompt.as_option())
            .map(String::as_str),
        inner.append_system_prompt().await.as_deref(),
        opened.system_prompt().as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n");
    let mut mcp_servers: BTreeMap<String, Value> =
        paseo_mcp::configured_servers(record).into_iter().collect();
    let plugin_servers: Vec<_> = opened
        .mcp_servers(|name| mcp_servers.contains_key(name))?
        .collect();
    mcp_servers.extend(plugin_servers);
    if let Some(mcp) = inner.paseo_mcp.get()
        && mcp
            .config()
            .offers_paseo_mcp(&record.id, &record.provider)
            .await
        && let Some(Value::Object(paseo)) = mcp.config().password.runtime_mcp_servers(&record.id)
    {
        for (name, server) in paseo {
            mcp_servers.entry(name).or_insert(server);
        }
    }
    let instruction_receipt = resume_session_id
        .is_some()
        .then(|| {
            record
                .persistence
                .as_option()
                .and_then(stored_receipt)
                .cloned()
        })
        .flatten();
    let spec = ProviderLaunchSpec {
        provider_id: provider.id.clone(),
        label: provider.label.clone(),
        kind: provider.kind,
        executable,
        args: provider.args().to_vec(),
        env,
        cwd: PathBuf::from(&record.cwd),
        model: config.and_then(|c| c.model.as_option()).cloned(),
        mode_id: record
            .last_mode_id
            .as_option()
            .cloned()
            .or_else(|| config.and_then(|c| c.mode_id.as_option()).cloned())
            // An imported session keeps the permissions it was saved with.
            .or_else(|| {
                (!is_imported(record))
                    .then(|| provider.default_mode_id.clone())
                    .flatten()
            }),
        thinking_option_id: config
            .and_then(|c| c.thinking_option_id.as_option())
            .cloned(),
        system_prompt: (!sys_prompt.is_empty()).then_some(sys_prompt),
        provider_options: options,
        mcp_servers,
        resume_session_id: match provider.kind {
            // A removed plugin leaves its agents to the daemon's own client.
            ProviderKind::GenericAcp | ProviderKind::Antigravity | ProviderKind::Muse => {
                resume_session_id.map(paseo_agent::providers::bare_session_id)
            }
            _ => resume_session_id,
        },
        native_handle,
        disallowed_tools: provider.disallowed_tools.clone(),
        tool_policy: config
            .and_then(|config| config.tool_policy.as_option())
            .and_then(provider_tool_policy),
        plugin_instructions: opened.system_prompt().is_some(),
        launch_wrap: opened.launch.wrap,
        instruction_receipt,
        opencode_service: provider.opencode_service,
    };
    if plugin {
        let connection = connect_plugin_provider(inner, &provider).await?;
        return paseo_agent::providers::PluginAgentSession::start(spec, connection)
            .await
            .map(ProviderSession::Plugin);
    }
    let mut session = ProviderSession::start_non_claude(spec).await?;
    session.set_image_store(config::provider_image_store(&inner.paseo_home));
    Ok(session)
}

/// Where Claude keeps the conversations of an agent. Its plugins can move that.
async fn claude_root_of(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
) -> Result<PathBuf, String> {
    let provider = claude_provider_for(inner, &record.provider).await?;
    let env = paseo_mcp::provider_env(inner, record).await?;
    claude_root(&resolve_claude_launch(inner, &provider, Some(&env))?.env)
}

fn claude_root(env: &BTreeMap<String, String>) -> Result<PathBuf, String> {
    paseo_agent::login_shell::claude_config_dir(env).map_err(io_error_message)
}

// Desktop shares the daemon's provider environment without a direct agent dependency.
impl crate::DaemonIntegrations {
    pub fn print_shell_env(marker: &str) {
        paseo_agent::login_shell::print_env_dump(marker);
    }

    pub async fn load_shell_env(
        dump_command: Vec<String>,
    ) -> Result<(), paseo_agent::login_shell::LoginShellError> {
        use paseo_agent::login_shell::{ResolveOptions, install_overlay, resolve};
        let env = resolve(ResolveOptions::inherited(dump_command)).await?;
        install_overlay(env);
        Ok(())
    }
}

// A refresh can rebuild the command while retiring the previous process. Capture
// the provider used by the final launch without a second config.json read.
tokio::task_local! {
    static LAUNCH_DEFAULTS: std::cell::RefCell<Option<paseo_core::config::ProviderOverride>>;
}

async fn capture_launch_defaults<T>(
    launch: impl std::future::Future<Output = T>,
) -> (T, Option<paseo_core::config::ProviderOverride>) {
    let launch = Box::pin(launch);
    LAUNCH_DEFAULTS
        .scope(Default::default(), async {
            let result = launch.await;
            (result, LAUNCH_DEFAULTS.with(|slot| slot.take()))
        })
        .await
}

fn launched_options(
    record: &StoredAgentRecord,
    provider: &paseo_core::config::ProviderOverride,
) -> paseo_protocol::ProviderOptions {
    let (_, options) = config::normalize_legacy_ultracode(
        record
            .config
            .as_option()
            .and_then(|config| config.thinking_option_id.as_option())
            .map(String::as_str),
        Some(config::stored_provider_options(record)),
    );
    config::effective_options(provider, options.as_ref())
}

async fn relaunch_session(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    force_missing: Option<bool>,
) -> Result<(), String> {
    let (result, defaults) = capture_launch_defaults(async {
        match force_missing {
            Some(missing) => config::relaunch(inner.clone(), agent_id, session, missing).await,
            None => config::relaunch_if_needed(inner.clone(), agent_id, session).await,
        }
    })
    .await;
    result?;
    if let Some(provider) = defaults {
        let record = load_agent_record(inner, agent_id).await?;
        if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
            live.effective_options = launched_options(&record, &provider);
        }
    }
    Ok(())
}

fn resolve_claude_launch(
    inner: &AgentServiceInner,
    provider: &paseo_core::config::ProviderOverride,
    launch_env: Option<&BTreeMap<String, String>>,
) -> Result<ClaudeLaunch, String> {
    let _ = LAUNCH_DEFAULTS.try_with(|slot| slot.replace(Some(provider.clone())));
    let mut executable = inner
        .claude_executable
        .clone()
        .unwrap_or_else(|| PathBuf::from("claude"));
    if let Some(command) = provider.command.as_ref() {
        if command.is_empty() || command.iter().any(|arg| arg.trim().is_empty()) {
            return Err(
                "Invalid Claude command: expected a non-empty array of non-empty strings".into(),
            );
        }
        executable = PathBuf::from(expand_tilde(&command[0]));
    }
    let mut env = provider.env.clone().unwrap_or_default();
    // Upstream `createProviderEnv` (providers/claude/agent.ts:1976) applies the provider's
    // configured env first and the agent's launch env as an overlay.
    if let Some(launch_env) = launch_env {
        for (key, value) in launch_env {
            env.insert(key.clone(), value.clone());
        }
    }
    // Keep offline fake sessions isolated even when a test supplies only the executable.
    if executable
        .file_stem()
        .is_some_and(|name| name == "paseo-agent-fake-claude")
    {
        env.entry("CLAUDE_CONFIG_DIR".into()).or_insert_with(|| {
            inner
                .paseo_home
                .join("fake-claude")
                .to_string_lossy()
                .into_owned()
        });
    }
    Ok(ClaudeLaunch {
        executable,
        env,
        args: provider
            .command
            .as_deref()
            .and_then(|cmd| cmd.get(1..))
            .unwrap_or_default()
            .to_vec(),
    })
}

async fn persist_agent_record(
    inner: Arc<AgentServiceInner>,
    record: StoredAgentRecord,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || inner.storage.upsert(record).map_err(io_error_message))
        .await
        .map_err(|error| format!("agent storage task failed: {error}"))?
}

async fn load_agent_record(
    inner: &AgentServiceInner,
    agent_id: &str,
) -> Result<StoredAgentRecord, String> {
    lookup_agent_record(inner, agent_id)
        .await?
        .ok_or_else(|| format!("Agent not found: {agent_id}"))
}

fn check_visible_agent(
    agent_id: &str,
    record: Option<&StoredAgentRecord>,
    live: Option<&LiveAgentState>,
) -> Result<(), String> {
    if (record.is_none() && live.is_none())
        || record.is_some_and(|r| r.internal == Some(true))
        || live.is_some_and(|l| l.internal)
    {
        return Err(format!("Unknown agent '{agent_id}'"));
    }
    if record.is_some_and(|r| r.archived_at.as_option().is_some()) {
        return Err(format!("Agent is archived: {agent_id}"));
    }
    Ok(())
}

/// Upstream `getFocusedAgentSelectionForCwd` (session.ts): only an agent that
/// exists and runs in `cwd` (exact string match) yields a selection.
fn focused_agent_selection(
    record: Option<&StoredAgentRecord>,
    cwd: &str,
) -> Option<super::structured_generation::GenerationSelection> {
    let record = record?;
    if record.cwd != cwd {
        return None;
    }
    let runtime = record.runtime_info.as_ref();
    let config = record.config.as_option();
    Some(super::structured_generation::GenerationSelection {
        provider: record.provider.clone(),
        model: runtime
            .and_then(|runtime| runtime.model.as_option().cloned())
            .or_else(|| config.and_then(|config| config.model.as_option().cloned())),
        thinking_option_id: runtime
            .and_then(|runtime| runtime.thinking_option_id.as_option().cloned())
            .or_else(|| config.and_then(|config| config.thinking_option_id.as_option().cloned())),
    })
}

async fn lookup_agent_record(
    inner: &AgentServiceInner,
    agent_id: &str,
) -> Result<Option<StoredAgentRecord>, String> {
    let storage = inner.storage.clone();
    let lookup_id = agent_id.to_owned();
    tokio::task::spawn_blocking(move || storage.get(&lookup_id))
        .await
        .map_err(|error| format!("agent storage task failed: {error}"))?
        .map_err(io_error_message)
}

async fn load_agent_records(
    inner: Arc<AgentServiceInner>,
) -> Result<Vec<StoredAgentRecord>, String> {
    tokio::task::spawn_blocking(move || inner.storage.list_all().map_err(io_error_message))
        .await
        .map_err(|error| format!("agent storage task failed: {error}"))?
}

/// Where an agent runs, as directory filters read it.
struct WorkspacePlacement {
    /// `None` in a workspace without a project.
    project: Option<paseo_protocol::ProjectPlacement>,
    workspace_name: String,
    branch: String,
    background: bool,
}

// The ordinary subscription also receives updates for archived placements.
type AgentPlacement = (WorkspacePlacement, bool);

/// Whether clients that cannot show a workspace without a project must not hear about this
/// agent. Reads nothing while no such client is connected.
async fn hidden_from_older_clients(inner: &AgentServiceInner, agent_id: &str) -> bool {
    let older_connected = {
        let state = inner.state.lock().await;
        let older = OutboundSender::hides_projectless;
        state
            .delivery_connections
            .values()
            .any(SessionContext::hides_projectless)
            || state
                .agent_event_connections
                .values()
                .any(|connection| older(&connection.outbound))
            || state.observers.values().any(|o| older(&o.outbound))
            || state.subscribers.values().any(|s| older(&s.outbound))
    };
    if !older_connected {
        return false;
    }
    let (storage, workspaces) = (inner.storage.clone(), inner.workspaces.clone());
    let agent_id = agent_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let workspace_id = storage.get(&agent_id).ok()??.workspace_id?;
        Some(workspaces.get(&workspace_id).ok()??.project_id.is_none())
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

async fn placement_for_record(
    inner: Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
) -> Result<Option<AgentPlacement>, String> {
    let Some(workspace_id) = record.workspace_id.clone() else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || {
        let Some(workspace) = inner
            .workspaces
            .get(&workspace_id)
            .map_err(io_error_message)?
        else {
            return Ok(None);
        };
        let project = inner
            .projects
            .of_workspace(&workspace)
            .map_err(io_error_message)?;
        if workspace.project_id.is_some() && project.is_none() {
            return Ok(None);
        }
        Ok(Some((
            WorkspacePlacement {
                project: project
                    .as_ref()
                    .map(|project| project_placement(&workspace, project)),
                workspace_name: workspace_name(&workspace).to_owned(),
                branch: workspace.branch.clone().unwrap_or_default(),
                background: workspace.background,
            },
            workspace.archived_at.as_option().is_none()
                && project.is_none_or(|project| project.archived_at.as_option().is_none()),
        )))
    })
    .await
    .map_err(|error| format!("workspace registry task failed: {error}"))?
}

fn workspace_checkout(workspace: &WorkspaceRecord) -> paseo_protocol::ProjectCheckoutLite {
    let is_git = !matches!(
        workspace.kind,
        paseo_core::registry::WorkspaceKind::Directory
    );
    if is_git {
        paseo_protocol::ProjectCheckoutLite {
            cwd: workspace.cwd.clone(),
            is_git: true,
            current_branch: RequiredNullable::from(workspace.branch.clone()),
            remote_url: RequiredNullable::null(),
            worktree_root: RequiredNullable::value(
                workspace
                    .worktree_root
                    .clone()
                    .unwrap_or_else(|| workspace.cwd.clone()),
            ),
            is_paseo_owned_worktree: workspace.is_paseo_owned_worktree
                && workspace.main_repo_root.is_some(),
            main_repo_root: RequiredNullable::from(workspace.main_repo_root.clone()),
        }
    } else {
        paseo_protocol::ProjectCheckoutLite {
            cwd: workspace.cwd.clone(),
            is_git: false,
            current_branch: RequiredNullable::null(),
            remote_url: RequiredNullable::null(),
            worktree_root: RequiredNullable::null(),
            is_paseo_owned_worktree: false,
            main_repo_root: RequiredNullable::null(),
        }
    }
}

fn project_placement(
    workspace: &WorkspaceRecord,
    project: &ProjectRecord,
) -> paseo_protocol::ProjectPlacement {
    let checkout = workspace_checkout(workspace);
    paseo_protocol::ProjectPlacement {
        project_key: project.project_id.clone(),
        project_name: project
            .custom_name
            .clone()
            .unwrap_or_else(|| project.display_name.clone()),
        workspace_name: OptionalNullable::Value(workspace_name(workspace).to_owned()),
        checkout,
    }
}

fn workspace_name(workspace: &WorkspaceRecord) -> &str {
    workspace.title.as_ref().unwrap_or(&workspace.display_name)
}

/// The name and branch a search reads.
fn workspace_names(workspace: &WorkspaceRecord) -> [&str; 2] {
    [
        workspace_name(workspace),
        workspace.branch.as_deref().unwrap_or_default(),
    ]
}

struct IdentifierResolution {
    resolved: Option<String>,
    not_found: bool,
    error: String,
}

fn is_full_agent_id_shape(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
            }
        })
}

fn resolve_agent_identifier(
    records: &[StoredAgentRecord],
    identifier: &str,
) -> IdentifierResolution {
    let trimmed = identifier.trim();
    if trimmed.is_empty() {
        return IdentifierResolution {
            resolved: None,
            not_found: false,
            error: "Agent identifier cannot be empty".into(),
        };
    }
    let non_internal: Vec<&StoredAgentRecord> = records
        .iter()
        .filter(|record| record.internal != Some(true))
        .collect();
    if records.iter().any(|record| record.id == trimmed) {
        return IdentifierResolution {
            resolved: Some(trimmed.to_owned()),
            not_found: false,
            error: String::new(),
        };
    }
    if is_full_agent_id_shape(trimmed) {
        return IdentifierResolution {
            resolved: None,
            not_found: true,
            error: format!("Agent not found: {trimmed}"),
        };
    }
    let prefix_matches: Vec<&str> = non_internal
        .iter()
        .map(|record| record.id.as_str())
        .filter(|id| id.starts_with(trimmed))
        .collect();
    if prefix_matches.len() == 1 {
        return IdentifierResolution {
            resolved: Some(prefix_matches[0].to_owned()),
            not_found: false,
            error: String::new(),
        };
    }
    if prefix_matches.len() > 1 {
        let listed = prefix_matches
            .iter()
            .take(5)
            .map(|id| &id[..8.min(id.len())])
            .collect::<Vec<_>>()
            .join(", ");
        return IdentifierResolution {
            resolved: None,
            not_found: false,
            error: format!(
                "Agent identifier \"{trimmed}\" is ambiguous ({listed}{})",
                if prefix_matches.len() > 5 {
                    ", …"
                } else {
                    ""
                }
            ),
        };
    }
    let title_matches: Vec<&StoredAgentRecord> = non_internal
        .iter()
        .copied()
        .filter(|record| {
            record
                .title
                .as_option()
                .is_some_and(|title| title.as_str() == trimmed)
        })
        .collect();
    if title_matches.len() == 1 {
        return IdentifierResolution {
            resolved: Some(title_matches[0].id.clone()),
            not_found: false,
            error: String::new(),
        };
    }
    if title_matches.len() > 1 {
        let listed = title_matches
            .iter()
            .take(5)
            .map(|record| &record.id[..8.min(record.id.len())])
            .collect::<Vec<_>>()
            .join(", ");
        return IdentifierResolution {
            resolved: None,
            not_found: false,
            error: format!(
                "Agent title \"{trimmed}\" is ambiguous ({listed}{})",
                if title_matches.len() > 5 { ", …" } else { "" }
            ),
        };
    }
    IdentifierResolution {
        resolved: None,
        not_found: true,
        error: format!("Agent not found: {trimmed}"),
    }
}

async fn send_fetch_agent_response(
    ctx: &SessionContext,
    request_id: String,
    agent: Option<AgentSnapshot>,
    project: Option<paseo_protocol::ProjectPlacement>,
    error: Option<String>,
) {
    ctx.send_session(SessionOutboundMessage::FetchAgentResponse {
        payload: Box::new(FetchAgentResponsePayload {
            request_id,
            agent: match agent {
                Some(agent) => RequiredNullable::value(Box::new(agent)),
                None => RequiredNullable::null(),
            },
            project: match project {
                Some(project) => OptionalNullable::Value(project),
                None => OptionalNullable::Null,
            },
            error: RequiredNullable::from(error),
        }),
    })
    .await;
}

fn wire_status(status: paseo_core::agent_storage::AgentStatus) -> AgentStatus {
    match status {
        paseo_core::agent_storage::AgentStatus::Initializing => AgentStatus::Initializing,
        paseo_core::agent_storage::AgentStatus::Idle => AgentStatus::Idle,
        paseo_core::agent_storage::AgentStatus::Running => AgentStatus::Running,
        paseo_core::agent_storage::AgentStatus::Error => AgentStatus::Error,
        paseo_core::agent_storage::AgentStatus::Closed => AgentStatus::Closed,
    }
}

fn wire_attention_reason(
    reason: paseo_core::agent_storage::AttentionReason,
) -> paseo_protocol::AttentionReason {
    match reason {
        paseo_core::agent_storage::AttentionReason::Finished => {
            paseo_protocol::AttentionReason::Finished
        }
        paseo_core::agent_storage::AttentionReason::Error => paseo_protocol::AttentionReason::Error,
        paseo_core::agent_storage::AttentionReason::Permission => {
            paseo_protocol::AttentionReason::Permission
        }
    }
}

fn claude_live_capabilities() -> AgentCapabilityFlags {
    let rewind = paseo_agent::CLAUDE_REWIND_CAPABILITIES;
    AgentCapabilityFlags {
        supports_streaming: true,
        supports_session_persistence: true,
        supports_session_listing: Some(true),
        supports_dynamic_modes: true,
        supports_mcp_servers: true,
        supports_reasoning_stream: true,
        supports_tool_invocations: true,
        supports_rewind_conversation: rewind.supports_rewind_conversation,
        supports_rewind_files: rewind.supports_rewind_files,
        supports_rewind_both: rewind.supports_rewind_both,
        extra: BTreeMap::new(),
    }
}

fn stored_list<T: serde::de::DeserializeOwned>(values: Option<&Vec<Value>>) -> Option<Vec<T>> {
    let values = values?.iter().cloned();
    values
        .map(|value| serde_json::from_value(value).ok())
        .collect()
}

/// Publishes what the session can do and offers now, and stores it for when the agent does not
/// run. A provider can start to save a session only once it was prompted.
async fn note_session(inner: &AgentServiceInner, agent_id: &str, session: &ProviderSession) {
    if session.provider_id() == "claude" {
        return;
    }
    let capabilities = session.capabilities();
    let mut commands = session.list_commands();
    let mut names = HashSet::new();
    commands.retain(|command| names.insert(command.name.clone()));
    // The modes of a session that has not named its own.
    let default_modes = if session.is_claude() {
        config::claude_modes()
    } else {
        let provider = resolve_provider(inner, session.provider_id()).await;
        let provider = provider.ok().flatten();
        provider.map_or_else(Vec::new, |provider| provider.default_modes)
    };
    let mut modes = Vec::new();
    if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
        live.capabilities = Some(capabilities.clone());
        live.slash_commands.clone_from(&commands);
        if live.modes.is_empty() {
            live.modes = default_modes;
        }
        modes.clone_from(&live.modes);
    }
    let (Ok(Value::Object(flags)), Ok(Value::Array(modes)), Ok(Value::Array(commands))) = (
        serde_json::to_value(capabilities),
        serde_json::to_value(modes),
        serde_json::to_value(commands),
    ) else {
        return;
    };
    let storage = inner.storage.clone();
    let id = agent_id.to_owned();
    let stored = tokio::task::spawn_blocking(move || {
        let Some(record) = storage.get(&id)? else {
            return Ok(());
        };
        // A session that has named no modes leaves those of the last one.
        let modes = if modes.is_empty() {
            record.last_available_modes.clone()
        } else {
            Some(modes)
        };
        let (flags, commands) = (Some(flags), Some(commands));
        if record.last_capabilities == flags
            && record.last_available_modes == modes
            && record.last_commands == commands
        {
            return Ok(());
        }
        let update = storage.update_with(&id, |record| {
            record.last_capabilities = flags;
            record.last_available_modes = modes;
            record.last_commands = commands;
        });
        update.map(|_| ())
    })
    .await;
    if let Ok(Err(error)) = stored {
        eprintln!("Failed to store what the session of agent {agent_id} offers: {error}");
    }
}

fn default_stored_capabilities(record: &StoredAgentRecord) -> AgentCapabilityFlags {
    if record.provider != "claude"
        && let Some(flags) = &record.last_capabilities
        && let Ok(capabilities) = serde_json::from_value(Value::Object(flags.clone()))
    {
        return capabilities;
    }
    resting_capabilities(record)
}

/// The capabilities of an agent that does not run and stored none.
fn resting_capabilities(record: &StoredAgentRecord) -> AgentCapabilityFlags {
    let resumable = record.provider == "claude"
        && record.archived_at.as_option().is_none()
        && stored_resume_session_id(record).is_some();
    let rewind = paseo_agent::CLAUDE_REWIND_CAPABILITIES;
    AgentCapabilityFlags {
        supports_streaming: false,
        supports_session_persistence: true,
        supports_session_listing: None,
        supports_dynamic_modes: false,
        supports_mcp_servers: false,
        supports_reasoning_stream: false,
        supports_tool_invocations: true,
        supports_rewind_conversation: resumable && rewind.supports_rewind_conversation,
        supports_rewind_files: resumable && rewind.supports_rewind_files,
        supports_rewind_both: resumable && rewind.supports_rewind_both,
        extra: BTreeMap::new(),
    }
}

fn stored_optional_string(value: &StoredOptionalNullable<String>) -> OptionalNullable<String> {
    match value {
        StoredOptionalNullable::Missing => OptionalNullable::Missing,
        StoredOptionalNullable::Null => OptionalNullable::Null,
        StoredOptionalNullable::Value(value) => OptionalNullable::Value(value.clone()),
    }
}

fn stored_required_string(value: &StoredOptionalNullable<String>) -> RequiredNullable<String> {
    RequiredNullable::from(value.as_option().cloned())
}

fn snapshot_from_record_with_live(
    record: &StoredAgentRecord,
    claude: bool,
    options: Option<paseo_protocol::ProviderOptions>,
    capabilities: Option<AgentCapabilityFlags>,
    live_mode_id: Option<String>,
) -> AgentSnapshot {
    let config = record.config.as_option();
    let model = config.and_then(|config| config.model.as_option()).cloned();
    let thinking = config
        .and_then(|config| config.thinking_option_id.as_option())
        .cloned();
    let persistence = match &record.persistence {
        StoredOptionalNullable::Value(handle) => {
            RequiredNullable::value(paseo_protocol::AgentPersistenceHandle {
                provider: handle.provider.clone(),
                session_id: handle.session_id.clone(),
                native_handle: handle.native_id().map(str::to_owned),
                metadata: handle
                    .metadata
                    .clone()
                    .map(|metadata| metadata.into_iter().collect()),
            })
        }
        StoredOptionalNullable::Missing | StoredOptionalNullable::Null => RequiredNullable::null(),
    };
    let runtime_info =
        record
            .runtime_info
            .as_ref()
            .map(|runtime| paseo_protocol::AgentRuntimeInfo {
                provider: runtime.provider.clone(),
                session_id: RequiredNullable::from(runtime.session_id.clone().into_option()),
                model: stored_optional_string(&runtime.model),
                thinking_option_id: stored_optional_string(&runtime.thinking_option_id),
                mode_id: stored_optional_string(&runtime.mode_id),
                extra: runtime
                    .extra
                    .clone()
                    .map(|extra| extra.into_iter().collect()),
            });
    let effective_thinking =
        effective_thinking(None, runtime_info.as_ref(), thinking.as_ref()).map(str::to_owned);
    let options = options.or_else(|| {
        config
            .and_then(|config| config.provider_options.as_option())
            .map(|options| options.clone().into_iter().collect())
    });
    // Upstream `toAgentPayload`: the provider's controls, `features` built from them for apps
    // that predate controls, and the provider's modes.
    let controls = config::record_controls(record, claude);
    let features = controls
        .as_deref()
        .map(|controls| config::features_from_controls(controls, options.as_ref()));
    let available_modes = if record.provider == "claude" {
        config::claude_modes()
    } else {
        stored_list(record.last_available_modes.as_ref()).unwrap_or_else(|| {
            if claude {
                config::claude_modes()
            } else {
                Vec::new()
            }
        })
    };
    AgentSnapshot {
        id: record.id.clone(),
        provider: record.provider.clone(),
        cwd: record.cwd.clone(),
        workspace_id: record.workspace_id.clone(),
        model: RequiredNullable::from(model),
        features,
        options,
        controls,
        thinking_option_id: match thinking {
            Some(value) => OptionalNullable::Value(value),
            None => OptionalNullable::Null,
        },
        effective_thinking_option_id: match effective_thinking {
            Some(value) => OptionalNullable::Value(value),
            None => OptionalNullable::Null,
        },
        created_at: record.created_at.clone(),
        updated_at: record.updated_at.clone(),
        last_user_message_at: stored_required_string(&record.last_user_message_at),
        status: wire_status(record.last_status),
        background_work: None,
        waiting_on: None,
        active_turn: OptionalNullable::Missing,
        capabilities: capabilities.unwrap_or_else(|| default_stored_capabilities(record)),
        current_mode_id: RequiredNullable::from(
            live_mode_id.or_else(|| record.last_mode_id.as_option().cloned()),
        ),
        available_modes,
        pending_permissions: Vec::new(),
        persistence,
        runtime_info,
        usage_scope_key: None,
        last_usage: None,
        session_metrics: record.session_metrics.as_ref().map(|metrics| {
            metrics
                .iter()
                .map(|metric| paseo_protocol::AgentMetric {
                    label: metric.label.clone(),
                    value: metric.value.clone(),
                    tone: metric.tone.map(|tone| match tone {
                        paseo_core::agent_storage::AgentMetricTone::Default => {
                            WireMetricTone::Default
                        }
                        paseo_core::agent_storage::AgentMetricTone::Ok => WireMetricTone::Ok,
                        paseo_core::agent_storage::AgentMetricTone::Warning => {
                            WireMetricTone::Warning
                        }
                        paseo_core::agent_storage::AgentMetricTone::Danger => {
                            WireMetricTone::Danger
                        }
                    }),
                })
                .collect()
        }),
        last_error: record.last_error.as_option().cloned(),
        title: stored_required_string(&record.title),
        labels: record.labels.clone(),
        metadata: Some(record.metadata.clone().into_iter().collect()),
        requires_attention: record.requires_attention,
        attention_reason: match &record.attention_reason {
            StoredOptionalNullable::Missing => OptionalNullable::Missing,
            StoredOptionalNullable::Null => OptionalNullable::Null,
            StoredOptionalNullable::Value(value) => {
                OptionalNullable::Value(wire_attention_reason(*value))
            }
        },
        attention_timestamp: stored_optional_string(&record.attention_timestamp),
        archived_at: stored_optional_string(&record.archived_at),
        provider_unavailable: None,
        internal: record.internal.filter(|value| *value),
        background: record.background.filter(|value| *value),
    }
}

/// Lets a session monitor spawned by [`spawn_held_session_monitor`] start processing its
/// session. Dropping it releases the monitor too, so a cancelled creation never strands the
/// live session.
struct SessionMonitorRelease(oneshot::Sender<()>);

impl SessionMonitorRelease {
    fn release(self) {
        let _ = self.0.send(());
    }
}

async fn spawn_session_monitor(
    inner: Arc<AgentServiceInner>,
    agent_id: String,
    session: ProviderSession,
    record: &StoredAgentRecord,
    effective_options: paseo_protocol::ProviderOptions,
) -> mpsc::Sender<SessionCommand> {
    let (commands, monitor, _) = spawn_held_session_monitor(
        inner.clone(),
        agent_id.clone(),
        session,
        record,
        None,
        effective_options,
    )
    .await;
    // Publish a live snapshot before the monitor can report anything newer.
    resume::publish_idle_session(inner, &agent_id).await;
    monitor.release();
    commands
}

/// Registers the live session and its monitor, which publishes nothing for the session until
/// it is released: a creation publishes the agent's workspace and the created agent first.
async fn spawn_held_session_monitor(
    inner: Arc<AgentServiceInner>,
    agent_id: String,
    session: ProviderSession,
    record: &StoredAgentRecord,
    initial_turn: Option<String>,
    effective_options: paseo_protocol::ProviderOptions,
) -> (
    mpsc::Sender<SessionCommand>,
    SessionMonitorRelease,
    Option<run_start::RunStart>,
) {
    // The actor owns the live child session, but only weakly references the
    // service. Client disconnects never own agent processes; when the daemon
    // drops the service, `AgentServiceInner::drop` aborts these actors and
    // the owned children are killed rather than being inherited by clients.
    let (commands, receiver) = mpsc::channel(32);
    let generation = inner
        .next_session_generation
        .fetch_add(1, Ordering::Relaxed);
    let (torn_down, torn_down_receiver) = watch::channel(false);
    let (registered, registration) = oneshot::channel::<()>();
    let run_start = {
        let mut state = inner.state.lock().await;
        let mut live = LiveAgentState {
            effective_options,
            slash_commands: session.list_commands(),
            capabilities: Some(session.capabilities()),
            cannot_steer: !session.can_steer(),
            internal: record.internal == Some(true),
            pending_turn_ids: initial_turn.iter().cloned().collect(),
            turn_caller: initial_turn.as_ref().and_then(|_| caller::current()),
            session_generation: generation,
            runtime_opened_at: crate::router::unix_time_ms(),
            ..LiveAgentState::default()
        };
        // Register before the monitor can process the initial turn's start.
        let run_start = initial_turn
            .as_ref()
            .map(|turn_id| live.run_start_waiters.register(turn_id.clone()));
        state.live.insert(agent_id.clone(), live);
        run_start
    };
    let policy = record
        .config
        .as_option()
        .and_then(|config| config.tool_policy.as_option())
        .cloned();
    let monitor_inner = Arc::downgrade(&inner);
    let uses_daemon_login = session.uses_daemon_login();
    let monitor_agent_id = agent_id.clone();
    let idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let monitor_idle = idle.clone();
    let join = tokio::spawn(async move {
        // The handle is registered before the actor is released, so its teardown always
        // finds it.
        let _ = registration.await;
        monitor_session(
            monitor_inner.clone(),
            monitor_agent_id.clone(),
            session,
            receiver,
            policy,
            monitor_idle,
        )
        .await;
        if let Some(inner) = monitor_inner.upgrade() {
            remove_session_handle(&inner, &monitor_agent_id, generation).await;
        }
        let _ = torn_down.send(true);
    });
    inner.sessions.lock().await.insert(
        agent_id,
        AgentSessionHandle {
            idle,
            uses_daemon_login,
            commands: commands.clone(),
            join,
            generation,
            torn_down: torn_down_receiver,
        },
    );
    (commands, SessionMonitorRelease(registered), run_start)
}

/// Upstream `sendInitialPrompt` / `startCreatedAgentInitialPrompt`: a creation's initial
/// prompt counts as started only when the run start wait succeeds. A failed wait leaves the
/// created agent in place and the caller decides whether to report it.
async fn wait_for_initial_prompt_start(
    prompt_started: &mut bool,
    started: Option<run_start::RunStart>,
    agent_id: &str,
) -> Result<(), String> {
    let Some(started) = started else {
        return Ok(());
    };
    match run_start::wait_for_run_start(
        started,
        "claude",
        agent_id,
        run_start::AGENT_RUN_START_TIMEOUT,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(error) => {
            *prompt_started = false;
            Err(error)
        }
    }
}

fn is_terminal_turn_event(event: &AgentStreamEvent) -> bool {
    matches!(
        event,
        AgentStreamEvent::TurnCompleted { .. }
            | AgentStreamEvent::TurnFailed { .. }
            | AgentStreamEvent::TurnCanceled { .. }
    )
}

enum SessionIo {
    Command(Option<SessionCommand>),
    Event(Option<AgentStreamEvent>),
    Decided(
        AgentStreamEvent,
        crate::services::plugin::PermissionDecision,
    ),
}

/// Upstream `providerToolPolicy`: providers learn of approved MCP tools only.
fn provider_tool_policy(
    policy: &paseo_core::agent_storage::SerializableToolPolicy,
) -> Option<Value> {
    let tools: Vec<_> = policy
        .preapproved
        .iter()
        .filter(|tool| matches!(tool, paseo_core::agent_storage::PreapprovedTool::Mcp { .. }))
        .collect();
    let mut told = json!({ "preapproved": tools });
    if policy.unmatched == Some(paseo_core::agent_storage::UnmatchedToolPolicy::Deny) {
        told["unmatched"] = json!("deny");
    } else if tools.is_empty() {
        return None;
    }
    Some(told)
}

fn tool_policy_response(
    policy: &paseo_core::agent_storage::SerializableToolPolicy,
    name: &str,
    mcp: Option<&paseo_protocol::McpToolIdentity>,
) -> Option<AgentPermissionResponsePayload> {
    use paseo_core::agent_storage::{PreapprovedTool, UnmatchedToolPolicy};
    const DEFAULT_DENY_MESSAGE: &str = "This request was refused automatically: no person is available to approve tools or answer questions. Do not ask. Continue without this tool call, or do the work another way that needs no approval.";
    // Claude reports the fully qualified MCP name in the request.
    if policy.preapproved.iter().any(|tool| match tool {
        PreapprovedTool::Tool { name: native } => {
            mcp.is_none() && !name.starts_with("mcp__") && native == name
        }
        PreapprovedTool::Mcp {
            server,
            tool: called,
        } => match mcp {
            Some(mcp) => mcp.server == *server && mcp.tool == *called,
            None => tool.claude_name() == name,
        },
    }) {
        return Some(AgentPermissionResponsePayload::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        });
    }
    (policy.unmatched == Some(UnmatchedToolPolicy::Deny)).then(|| {
        AgentPermissionResponsePayload::Deny {
            selected_action_id: None,
            interrupt: None,
            message: Some(
                policy
                    .deny_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_DENY_MESSAGE)
                    .to_owned(),
            ),
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionEventOutcome {
    Continue,
    Exit,
}

/// Applies one provider event exactly as the session actor does. Received events are drained
/// through this before a command that decides from run state, so a start or terminal event
/// already delivered by the provider is reflected first.
async fn process_session_event(
    inner: &Weak<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    event: AgentStreamEvent,
    gate: &mut plugin_policy::PermissionGate,
    commands: &mut mpsc::Receiver<SessionCommand>,
) -> SessionEventOutcome {
    let terminal = is_terminal_turn_event(&event);
    let Some(inner) = inner.upgrade() else {
        return SessionEventOutcome::Exit;
    };
    if invalidate_missing_resumed_conversation(inner.clone(), agent_id, &event).await {
        // Make retries wait for teardown before publishing the failure. The
        // monitor wrapper removes this generation and wakes waiting senders.
        commands.close();
        handle_session_event(inner, agent_id, event, false).await;
        let _ = session.close().await;
        // Ignore shutdown diagnostics so they cannot replace Claude's error.
        return SessionEventOutcome::Exit;
    }
    if let AgentStreamEvent::PermissionRequested { request, .. } = &event
        && let Some(response) = gate
            .policy()
            .and_then(|p| tool_policy_response(p, &request.name, request.mcp.as_ref()))
    {
        if let Err(error) = session.respond_permission(&request.id, response).await {
            eprintln!("Claude automatic permission response failed: {error}");
        } else {
            return SessionEventOutcome::Continue;
        }
    }
    let Some(event) = gate.hold(&inner, agent_id, event).await else {
        return SessionEventOutcome::Continue;
    };
    if terminal || matches!(event, AgentStreamEvent::ThreadStarted { .. }) {
        note_session(&inner, agent_id, session).await;
    }
    // The turn that replaced a stopped one can already wait for approvals of its own.
    if terminal && !matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
        approvals::drop_unanswered(&inner, agent_id, session).await;
    }
    let mut settled = messaging::SettledTerminal::default();
    if terminal {
        rewind::record_message_ids(&inner, agent_id, session).await;
        // Dispatch can activate a new watch and keep the agent running.
        let in_turn = matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
        settled = messaging::settle_turn(&inner, agent_id, &event, in_turn).await;
        if matches!(event, AgentStreamEvent::TurnCompleted { .. }) {
            // Settle the in-flight queued delivery before the flush so the successor
            // it releases is dispatched before the lifecycle can publish idle.
            complete_in_flight_queued_dispatch(&inner, agent_id, &settled.completed_waiters).await;
        }
        if provider_switch::next_in_queue(&inner, agent_id)
            .await
            .is_some()
        {
            // The end of the turn belongs to the provider the switch leaves.
            let turn = settled.turn.as_deref();
            publish_session_event(inner.clone(), agent_id, event, in_turn, turn).await;
            flush_agent_queue(inner, agent_id, session, &mut None).await;
            return SessionEventOutcome::Continue;
        }
        flush_agent_queue(inner.clone(), agent_id, session, &mut None).await;
    }
    let terminal_provider_in_turn =
        terminal && matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
    publish_session_event(
        inner,
        agent_id,
        event,
        terminal_provider_in_turn,
        settled.turn.as_deref(),
    )
    .await;
    SessionEventOutcome::Continue
}

/// Applies the events already received when a command was chosen, bounded to that count so
/// events arriving during the drain wait for the normal loop.
async fn apply_received_events(
    inner: &Weak<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    gate: &mut plugin_policy::PermissionGate,
    commands: &mut mpsc::Receiver<SessionCommand>,
) -> SessionEventOutcome {
    let received = session.received_event_count();
    for _ in 0..received {
        let Some(event) = session.try_next_event() else {
            break;
        };
        gate.receive(event);
        if apply_gated_events(inner, agent_id, session, gate, commands).await
            == SessionEventOutcome::Exit
        {
            return SessionEventOutcome::Exit;
        }
    }
    SessionEventOutcome::Continue
}

/// Applies the received events that no permission request holds back.
async fn apply_gated_events(
    inner: &Weak<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    gate: &mut plugin_policy::PermissionGate,
    commands: &mut mpsc::Receiver<SessionCommand>,
) -> SessionEventOutcome {
    while let Some(event) = gate.next(inner, agent_id).await {
        if process_session_event(inner, agent_id, session, event, gate, commands).await
            == SessionEventOutcome::Exit
        {
            return SessionEventOutcome::Exit;
        }
    }
    SessionEventOutcome::Continue
}

async fn monitor_session(
    inner: Weak<AgentServiceInner>,
    agent_id: String,
    mut session: ProviderSession,
    mut commands: mpsc::Receiver<SessionCommand>,
    policy: Option<paseo_core::agent_storage::SerializableToolPolicy>,
    idle: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut gate = plugin_policy::PermissionGate::new(policy);
    let mut observations = None;
    let mut account_usage = None;
    let mut slash_commands = None;
    let mut child_history = None;
    let mut accepting_commands = true;
    if let Some(inner) = inner.upgrade() {
        note_session(&inner, &agent_id, &session).await;
    }
    loop {
        // A relaunch replaces the session and its channel.
        if let Some(receiver) = session.take_command_updates() {
            slash_commands = Some(receiver);
        }
        if let Some(receiver) = session.take_account_usage() {
            account_usage = Some(receiver);
        }
        if let Some(receiver) = session.take_child_history() {
            child_history = Some(receiver);
        }
        // A prompt after rewind can replace the CLI and its usage channel.
        if let Some(receiver) = session.take_usage_observations() {
            observations = session.uses_daemon_login().then_some(receiver);
        }
        idle.store(
            session.can_stop_runtime() && !gate.holding(),
            Ordering::Release,
        );
        let io = {
            let next_event = session.next_event();
            tokio::select! {
                command = commands.recv(), if accepting_commands => SessionIo::Command(command),
                event = next_event => SessionIo::Event(event),
                Some((event, decision)) = gate.decided() => SessionIo::Decided(event, decision),
                Some(windows) = async { observations.as_mut()?.recv().await } => {
                    provider_work::forward_usage(&inner, &windows).await;
                    continue;
                }
                Some(usage) = async { account_usage.as_mut()?.recv().await } => {
                    provider_work::forward_account_usage(&inner, &agent_id, usage);
                    continue;
                }
                Some(history) = async { child_history.as_mut()?.recv().await } => {
                    provider_work::restore_children(&inner, &agent_id, history).await;
                    continue;
                }
                Some(_) = async { slash_commands.as_mut()?.recv().await } => {
                    if let Some(inner) = inner.upgrade() {
                        note_session(&inner, &agent_id, &session).await;
                    }
                    continue;
                }
                _ = peer_window::elapsed(&inner, &agent_id), if accepting_commands => {
                    SessionIo::Command(Some(SessionCommand::FlushPersistedQueue))
                }
            }
        };
        idle.store(false, Ordering::Release);
        let flush_queue = match io {
            SessionIo::Command(Some(command)) => {
                if matches!(
                    command,
                    SessionCommand::Retire(None) | SessionCommand::Refresh { .. }
                ) {
                    // The process that asked goes away, but what it did before still counts.
                    gate.release();
                    if apply_gated_events(&inner, &agent_id, &mut session, &mut gate, &mut commands)
                        .await
                        == SessionEventOutcome::Exit
                    {
                        return;
                    }
                }
                if matches!(command, SessionCommand::SendPrompt { .. }) {
                    // Events already received (like a run start) decide the command, so apply
                    // them before handling it.
                    if apply_received_events(
                        &inner,
                        &agent_id,
                        &mut session,
                        &mut gate,
                        &mut commands,
                    )
                    .await
                        == SessionEventOutcome::Exit
                    {
                        return;
                    }
                }
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let retiring = matches!(command, SessionCommand::Retire(_));
                let flush =
                    handle_session_command(inner, &agent_id, &mut session, command, &mut commands)
                        .await;
                if commands.is_closed() {
                    if retiring {
                        // Both archive and idle cleanup own their final status.
                        return;
                    }
                    break;
                }
                flush
            }
            SessionIo::Command(None) => break,
            SessionIo::Event(Some(event)) => {
                gate.receive(event);
                None
            }
            SessionIo::Event(None) => {
                gate.release();
                let _ =
                    apply_gated_events(&inner, &agent_id, &mut session, &mut gate, &mut commands)
                        .await;
                break;
            }
            SessionIo::Decided(event, decision) => {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                plugin_policy::settle_permission(
                    inner,
                    &agent_id,
                    &mut session,
                    &mut gate,
                    event,
                    decision,
                )
                .await;
                None
            }
        };
        if apply_gated_events(&inner, &agent_id, &mut session, &mut gate, &mut commands).await
            == SessionEventOutcome::Exit
        {
            return;
        }
        if let Some(done) = flush_queue {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let mut ack = Some(done);
            let outcome = flush_agent_queue(inner, &agent_id, &mut session, &mut ack).await;
            if let Some(done) = ack {
                if matches!(outcome, QueueFlushOutcome::DispatchFailed(_))
                    && !provider_session_live(&session)
                {
                    // The provider is gone: stop taking commands and leave this flush untaken,
                    // so its sender loads the agent again once this session is torn down.
                    commands.close();
                    accepting_commands = false;
                    drop(done);
                } else {
                    let _ = done.send(outcome);
                }
            }
        }
    }

    // Stop taking commands before the teardown: a flush still waiting in the channel is
    // answered as not taken, so its sender reloads the agent instead of trusting this actor.
    drop(commands);
    let Some(inner) = inner.upgrade() else {
        return;
    };
    let final_state = session.process_state();
    let (terminal_status, terminal_error) = match final_state {
        ClaudeProcessState::ProtocolFailed { error } => {
            (paseo_core::agent_storage::AgentStatus::Error, Some(error))
        }
        ClaudeProcessState::Exited { code, .. } if code != Some(0) => (
            paseo_core::agent_storage::AgentStatus::Error,
            Some(format!("Claude process exited unsuccessfully ({code:?})")),
        ),
        _ => (paseo_core::agent_storage::AgentStatus::Closed, None),
    };
    publish_terminal_status(inner.clone(), &agent_id, terminal_status, terminal_error).await;
    if terminal_status == paseo_core::agent_storage::AgentStatus::Closed {
        plugin_events::closed(&inner, &agent_id).await;
    }
}

async fn publish_terminal_status(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    terminal_status: paseo_core::agent_storage::AgentStatus,
    terminal_error: Option<String>,
) -> bool {
    if let Some((record, notify)) = update_agent_status(
        inner.clone(),
        agent_id,
        Some(terminal_status),
        None,
        terminal_error,
    )
    .await
    {
        if notify {
            Box::pin(attention::broadcast(&inner, &record, None)).await;
        }
        let notice = if terminal_status == paseo_core::agent_storage::AgentStatus::Closed {
            messaging::Notice::Closed
        } else {
            messaging::Notice::Failed(None)
        };
        messaging::notify(&inner, agent_id, notice).await;
        broadcast_agent_status(inner, agent_id, record).await;
        true
    } else {
        false
    }
}

fn provider_session_live(session: &ProviderSession) -> bool {
    !matches!(
        session.process_state(),
        ClaudeProcessState::Closing
            | ClaudeProcessState::Exited { .. }
            | ClaudeProcessState::ProtocolFailed { .. }
    )
}

async fn handle_session_command(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    command: SessionCommand,
    commands: &mut mpsc::Receiver<SessionCommand>,
) -> Option<oneshot::Sender<QueueFlushOutcome>> {
    match command {
        SessionCommand::Rewind {
            message_id,
            mode,
            respond,
        } => {
            let result = Box::pin(rewind::apply(inner, agent_id, session, message_id, mode)).await;
            let _ = respond.send(result);
            None
        }
        SessionCommand::Retire(request) => {
            if let Some(request) = request {
                if session.confirm_can_stop_runtime().await
                    && request
                        .try_close(&inner, agent_id, commands, || session.can_stop_runtime())
                        .await
                {
                    config::retire_provider(inner.clone(), agent_id, session).await;
                    idle_runtime_cleanup::publish_closed(inner.clone(), agent_id).await;
                    plugin_events::closed(&inner, agent_id).await;
                }
            } else {
                config::retire_provider(inner, agent_id, session).await;
                commands.close();
            }
            None
        }
        SessionCommand::SendPrompt {
            mut prompt,
            delivery,
            session_mode,
            queue_stop_generation,
            before_dispatch,
            caller,
            respond,
        } => {
            let in_turn = matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
            let opens_turn = match delivery {
                DirectDelivery::Client(AgentActiveTurnBehavior::Steer) => !in_turn,
                DirectDelivery::Client(AgentActiveTurnBehavior::Interrupt)
                | DirectDelivery::Background
                | DirectDelivery::RestartRecovery => true,
                DirectDelivery::Client(AgentActiveTurnBehavior::Queue) => false,
            };
            let reopens_held_queue = !matches!(delivery, DirectDelivery::RestartRecovery)
                && !is_command_prompt(&prompt.text);
            let caller = caller.map(|caller| *caller);
            let dispatched = dispatch_direct_prompt(
                inner.clone(),
                agent_id,
                session,
                &mut prompt,
                delivery,
                session_mode.as_deref(),
                before_dispatch,
            );
            // A provider that opens for the prompt opens for its sender.
            let result = Box::pin(caller::carry_for(caller.clone(), dispatched)).await;
            let response = match result {
                Ok(dispatched) => {
                    let joins = matches!(dispatched.disposition, DirectPromptDisposition::Steered);
                    let message_id = dispatched.message_id;
                    plugin_events::note_turn_caller(&inner, agent_id, &message_id, caller, joins)
                        .await;
                    record_submitted_prompt(
                        inner.clone(),
                        agent_id,
                        &prompt,
                        &message_id,
                        dispatched.steered_turn.as_deref(),
                    )
                    .await;
                    let current_stop_generation =
                        current_queue_stop_generation(inner.clone(), agent_id).await;
                    let stop_intervened = current_stop_generation != queue_stop_generation;
                    if reopens_held_queue && !stop_intervened {
                        if opens_turn {
                            mark_queue_reopen_on_turn_started(inner.clone(), agent_id).await;
                        } else {
                            let _ = clear_agent_queue_held(inner.clone(), agent_id).await;
                        }
                    }
                    // Register before the actor takes any event or answers, so the TurnStarted
                    // this dispatch triggers cannot be missed.
                    let started = if awaits_run_start(delivery, dispatched.disposition) {
                        let mut state = inner.state.lock().await;
                        let live = state.live.entry(agent_id.to_owned()).or_default();
                        Some(live.run_start_waiters.register(message_id))
                    } else {
                        None
                    };
                    let user_text = matches!(delivery, DirectDelivery::Client(_))
                        .then_some(prompt.text.as_str());
                    record_user_message(inner, agent_id, user_text).await;
                    Ok(started)
                }
                Err(error) => Err(error),
            };
            let _ = respond.send(response);
            None
        }
        SessionCommand::FlushPersistedQueue => {
            // Recovery and quiet-window expiry have no waiting sender to settle a failure.
            flush_agent_queue(inner, agent_id, session, &mut None).await;
            None
        }
        SessionCommand::FlushQueue { done } => Some(done),
        SessionCommand::Refresh { respond } => {
            // The actor processes no other commands or turn-end queue flushes while the
            // old turn settles. Unlike cancel, refresh leaves durable hold flags intact.
            let result = resume::refresh_provider(inner, agent_id, session).await;
            let result = if provider_session_live(session) {
                result
            } else {
                // Make the failed actor unavailable before publishing the failure.
                commands.close();
                result.and(Err("Claude session stopped during refresh".into()))
            };
            let _ = respond.send(result);
            None
        }
        SessionCommand::StopTask {
            item_id,
            stop_token,
            respond,
        } => {
            background::stop_task(&inner, agent_id, session, &item_id, &stop_token, respond).await;
            None
        }
        SessionCommand::Interrupt { respond } => {
            // A completion the actor has not processed yet still leaves its run in the live
            // state, so Stop sees the run the provider already finished and holds the queue.
            let live_running = inner
                .state
                .lock()
                .await
                .live
                .get(agent_id)
                .is_some_and(|live| {
                    live.active_turn.is_some() || !live.pending_turn_ids.is_empty()
                });
            let running = live_running
                || matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
            if running {
                hold_agent_queue(inner.clone(), agent_id).await;
            }
            let withdrawn = withdraw_unstarted_prompts(&inner, agent_id, session).await;
            if !withdrawn.is_empty() {
                {
                    let mut state = inner.state.lock().await;
                    if let Some(live) = state.live.get_mut(agent_id) {
                        drop_withdrawn_turns(live, &withdrawn);
                        live.run_start_waiters.cancel_turns(&withdrawn);
                    }
                    // The withdrawn queued rows are handed back for a later dispatch; keep their
                    // finish subscriptions pending so the cancellation below does not consume them.
                    // Only the in-flight batch rows are handed back: a steer that joined the
                    // withdrawn turn has no queue row left to re-dispatch, so its watch is
                    // reported canceled below instead.
                    let handed_back: HashSet<String> = state
                        .queued_dispatches_in_flight
                        .get(agent_id)
                        .filter(|in_flight| withdrawn.iter().any(|id| id == &in_flight.turn_id))
                        .map(|in_flight| in_flight.message_ids.iter().cloned().collect())
                        .unwrap_or_default();
                    state.finish_subscriptions.suspend_withdrawn_turns(
                        agent_id,
                        &withdrawn,
                        &handed_back,
                    );
                }
            }
            let result = interrupt_active_turn(&inner, agent_id, session).await;
            if !withdrawn.is_empty() {
                // A withdrawn prompt never starts, so its remaining watches need the
                // cancellation report a terminal event would otherwise produce. Report them
                // after the interrupt, as upstream does: waiting on their persistence first
                // could let the running turn finish naturally and skip the interrupt.
                messaging::cancel_withdrawn_turns(&inner, agent_id, &withdrawn).await;
            }
            if matches!(result, Ok(None))
                && !withdrawn.is_empty()
                && matches!(session.process_state(), ClaudeProcessState::Ready { .. })
            {
                let idle = inner
                    .state
                    .lock()
                    .await
                    .live
                    .get(agent_id)
                    .is_none_or(|live| {
                        live.active_turn.is_none()
                            && live.pending_turn_ids.is_empty()
                            && live.queued_successor_turns.is_empty()
                    });
                if idle {
                    // A withdrawn prompt never starts and has no terminal event of its own
                    // (upstream `startPendingForegroundTurn` cancels the pending run with a
                    // `turn_canceled` stream event). Publish one so the terminal handling
                    // runs: idle status, finish notifications, and auto-archive of the agent.
                    handle_session_event(
                        inner.clone(),
                        agent_id,
                        AgentStreamEvent::TurnCanceled {
                            provider: "claude".to_owned(),
                            turn_id: None,
                            reason: "interrupted".to_owned(),
                        },
                        false,
                    )
                    .await;
                }
            }
            let _ = respond.send(result.map(|_| running));
            None
        }
        SessionCommand::Permission {
            request_id,
            response,
            caller,
            respond,
        } => {
            if let Some(live) = inner.state.lock().await.live.get_mut(agent_id)
                && live.pending_permissions.contains_key(&request_id)
            {
                live.permission_callers.insert(
                    request_id.clone(),
                    caller.map_or_else(Caller::system, |caller| *caller),
                );
            }
            let approves_plan = matches!(response, AgentPermissionResponsePayload::Allow { .. })
                && inner
                    .state
                    .lock()
                    .await
                    .live
                    .get(agent_id)
                    .and_then(|live| live.pending_permissions.get(&request_id))
                    .is_some_and(|request| {
                        request.kind == paseo_protocol::PermissionRequestKind::Plan
                    });
            let result =
                match approvals::answer(&inner, agent_id, session, &request_id, response).await {
                    Ok(()) if approves_plan => config::sync_observed_mode(
                        inner,
                        agent_id,
                        session.current_permission_mode_id(),
                    )
                    .await
                    .map(|_| ()),
                    Ok(()) => Ok(()),
                    Err(ClaudeError::Control(ClaudeControlError::Remote {
                        error_code: Some(code),
                        error,
                        ..
                    })) if code == "question_answer_required" => Err(error),
                    Err(error) => Err(error.to_string()),
                };
            let _ = respond.send(result);
            None
        }
        SessionCommand::Configure {
            actions,
            change,
            respond,
        } => {
            let result =
                config::configure_live_session(inner, agent_id, session, actions, change).await;
            let _ = respond.send(result);
            None
        }
    }
}

async fn submit_turn(
    inner: &AgentServiceInner,
    agent_id: &str,
    session: &mut ProviderSession,
    content: paseo_agent::ClaudePromptInput,
) -> Result<String, String> {
    let id = session
        .send_prompt(content)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
        live.pending_turn_ids.push_back(id.clone());
    }
    Ok(id)
}

async fn steering_turn(inner: &AgentServiceInner, agent_id: &str) -> Option<String> {
    let state = inner.state.lock().await;
    let live = state.live.get(agent_id)?;
    // The provider can accept a steer before TurnStarted reaches the actor.
    live.active_turn
        .as_ref()
        .map(|turn| turn.turn_id.clone())
        .or_else(|| live.pending_turn_ids.front().cloned())
}

/// The run a steer joins. A submitted prompt still awaiting its start owns the next run:
/// the active turn can already be interrupted or canceled on the provider side while its
/// terminal event is still queued for the actor.
async fn steered_run_turn(inner: &AgentServiceInner, agent_id: &str) -> Option<String> {
    let state = inner.state.lock().await;
    let live = state.live.get(agent_id)?;
    live.pending_turn_ids
        .front()
        .cloned()
        .or_else(|| live.active_turn.as_ref().map(|turn| turn.turn_id.clone()))
}

/// Withdraws the prompts Claude has not started yet before an interrupt. Only a prompt the
/// provider confirms with `cancel_async_message` (`true`) counts as withdrawn; `false` or an
/// error leaves it to settle by its own start or terminal event (upstream
/// `withdrawUnstartedMessages`). Withdrawing every pending prompt returns the session to
/// Ready, so a following `interrupt_active_turn` sends no interrupt.
async fn withdraw_unstarted_prompts(
    inner: &AgentServiceInner,
    agent_id: &str,
    session: &mut ProviderSession,
) -> Vec<String> {
    let candidates = {
        let state = inner.state.lock().await;
        state
            .live
            .get(agent_id)
            .map(|live| live.pending_turn_ids.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let mut withdrawn = Vec::new();
    for turn_id in candidates {
        match session.cancel_message(turn_id.clone()).await {
            Ok(true) => withdrawn.push(turn_id),
            Ok(false) => {}
            Err(error) => eprintln!(
                "withdrawing unstarted prompt failed: agent_id={agent_id} turn_id={turn_id} error={error}"
            ),
        }
    }
    withdrawn
}

/// Removes prompts the provider confirmed withdrawn from the live run queues. A withdrawn
/// prompt never starts and has no terminal event of its own, so it must not keep owning a
/// pending run or keep the agent running as a queued successor.
fn drop_withdrawn_turns(live: &mut LiveAgentState, withdrawn: &[String]) {
    live.pending_turn_ids.retain(|id| !withdrawn.contains(id));
    live.queued_successor_turns
        .retain(|id| !withdrawn.contains(id));
}

/// Records the prompts an interrupting send replaces before submitting the replacement.
/// Their start waits fail before starting: the provider will not run them, and the
/// replacement must not have to wait for their start timeout.
async fn note_interrupting_send(inner: &AgentServiceInner, agent_id: &str, withdrawn: Vec<String>) {
    if withdrawn.is_empty() {
        return;
    }
    if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
        drop_withdrawn_turns(live, &withdrawn);
        for turn_id in withdrawn {
            live.run_start_waiters.rejected(
                &turn_id,
                format!("Agent {agent_id} run finished before starting"),
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectPromptDisposition {
    /// The provider accepted the prompt as a new turn.
    TurnStarted,
    /// The provider accepted the prompt into its running turn.
    Steered,
}

struct DispatchedDirectPrompt {
    message_id: String,
    steered_turn: Option<String>,
    disposition: DirectPromptDisposition,
}

/// Upstream `startAgentRun` waits for the provider run start only when the dispatch opened a
/// new turn (`disposition === "turn_started"`); restart recovery runs are not awaited.
fn awaits_run_start(delivery: DirectDelivery, disposition: DirectPromptDisposition) -> bool {
    disposition == DirectPromptDisposition::TurnStarted
        && !matches!(delivery, DirectDelivery::RestartRecovery)
}

async fn dispatch_direct_prompt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    prompt: &mut prompt::AgentPrompt,
    delivery: DirectDelivery,
    session_mode: Option<&str>,
    mut before_dispatch: Option<DispatchBoundary>,
) -> Result<DispatchedDirectPrompt, String> {
    let DirectDelivery::Client(mut behavior) = delivery else {
        // Check again inside the actor. Another send may have won admission.
        if matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
            return Err(format!("Agent {agent_id} already has an active run"));
        }
        // This daemon-authored envelope must not be escaped as a user message.
        relaunch_session(&inner, agent_id, session, None).await?;
        let content = paseo_agent::ClaudePromptInput::Text(prompt.text.clone());
        return submit_turn(&inner, agent_id, session, content)
            .await
            .map(|message_id| DispatchedDirectPrompt {
                message_id,
                steered_turn: None,
                disposition: DirectPromptDisposition::TurnStarted,
            });
    };
    if behavior == AgentActiveTurnBehavior::Queue {
        return Err("queue behavior must be admitted through the durable message queue".to_owned());
    }
    if let Some(switch) = prompt.provider_switch.take() {
        let id = prompt.client_message_id.as_deref().unwrap_or_default();
        let applied = provider_switch::apply(&inner, agent_id, session, &switch, id, false);
        if Box::pin(applied).await? == provider_switch::Applied::AlreadyOn {
            return Err(provider_switch::already_on(agent_id, &switch.provider));
        }
    }
    config::apply_message_mode(&inner, agent_id, session, session_mode).await?;
    wait_for_dispatch_boundary(&mut before_dispatch).await?;
    let in_turn = matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
    let beside = in_turn && session.runs_beside_turn(&prompt.to_claude());
    if beside || (in_turn && behavior == AgentActiveTurnBehavior::Steer) {
        let turn = steered_run_turn(&inner, agent_id).await;
        match session.steer(prompt.to_claude()).await {
            Ok(message_id) => {
                // A command beside the turn says nothing about what the turn waits for.
                if !beside && prompt.is_from_user() {
                    approvals::supersede(&inner, agent_id, session).await;
                }
                return Ok(DispatchedDirectPrompt {
                    message_id,
                    steered_turn: turn,
                    disposition: DirectPromptDisposition::Steered,
                });
            }
            // The prompt replaces the turn that it cannot join.
            Err(ClaudeError::CannotSteer { .. }) => behavior = AgentActiveTurnBehavior::Interrupt,
            Err(error) => return Err(error.to_string()),
        }
    }
    provider_switch::attach_handoff(&inner, agent_id, prompt).await;
    let content = prompt.to_claude();
    let id = match behavior {
        AgentActiveTurnBehavior::Steer => {
            relaunch_session(&inner, agent_id, session, None).await?;
            submit_turn(&inner, agent_id, session, content).await
        }
        AgentActiveTurnBehavior::Interrupt => {
            let withdrawn = withdraw_unstarted_prompts(&inner, agent_id, session).await;
            note_interrupting_send(&inner, agent_id, withdrawn).await;
            if in_turn {
                let _ = interrupt_active_turn(&inner, agent_id, session).await?;
                relaunch_after_interrupt(inner.clone(), agent_id, session).await?;
            } else {
                relaunch_session(&inner, agent_id, session, None).await?;
            }
            submit_turn(&inner, agent_id, session, content).await
        }
        AgentActiveTurnBehavior::Queue => unreachable!("queue behavior returned before dispatch"),
    }?;
    Ok(DispatchedDirectPrompt {
        message_id: id,
        steered_turn: None,
        disposition: DirectPromptDisposition::TurnStarted,
    })
}

/// How long an interrupt-and-replace waits for the interrupted turn to end before it relaunches
/// a process a config change marked (upstream `INTERRUPT_SETTLEMENT_TIMEOUT_MS`).
const INTERRUPT_SETTLEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a cancel waits for Claude to answer its interrupt control request before it
/// continues without the receipt (upstream `INTERRUPT_SESSION_TIMEOUT_MS`, overridable by
/// `rescueTimeouts.interruptSessionMs`).
const INTERRUPT_SESSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// After an interrupt, relaunches a session whose config change needs it before the replacing
/// prompt, as upstream does: `cancelRun` waits for the interrupted run to settle (force-settling
/// it as canceled after `INTERRUPT_SETTLEMENT_TIMEOUT_MS`) and the replacement's `ensureQuery`
/// then retires the marked query. The interrupted turn's events are handled while it ends, so
/// the relaunch drops none of them; a turn that outlasts the wait (Claude kept earlier steers
/// queued, which upstream withdraws before interrupting) dies with the old process and is
/// settled as canceled.
async fn relaunch_after_interrupt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) -> Result<(), String> {
    approvals::drop_unanswered(&inner, agent_id, session).await;
    if !config::restart_needed(&inner, agent_id).await {
        return Ok(());
    }
    settle_and_relaunch(inner, agent_id, session).await
}

async fn settle_and_relaunch(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) -> Result<(), String> {
    let missing = settle_interrupted_turn(&inner, agent_id, session).await;
    relaunch_session(&inner, agent_id, session, Some(missing)).await
}

/// Handles the interrupted turn's events until it ends or the settlement timeout passes.
/// Returns whether the provider lost the conversation.
async fn settle_interrupted_turn(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) -> bool {
    let deadline = tokio::time::Instant::now() + INTERRUPT_SETTLEMENT_TIMEOUT;
    while matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
        match tokio::time::timeout_at(deadline, session.next_event()).await {
            Ok(Some(event)) => {
                let missing =
                    invalidate_missing_resumed_conversation(inner.clone(), agent_id, &event).await;
                let terminal = is_terminal_turn_event(&event);
                let terminal_provider_in_turn = terminal
                    && matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
                handle_session_event(inner.clone(), agent_id, event, terminal_provider_in_turn)
                    .await;
                if missing {
                    return true;
                }
            }
            // The process is gone or the turn outlasted the wait: the relaunch replaces it.
            Ok(None) | Err(_) => break,
        }
    }
    false
}

async fn wait_for_dispatch_boundary(boundary: &mut Option<DispatchBoundary>) -> Result<(), String> {
    let Some(boundary) = boundary.take() else {
        return Ok(());
    };
    if boundary.ready.send(()).is_err() {
        return Err("Agent request receipt writer stopped before dispatch".to_owned());
    }
    match boundary.proceed.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("Agent request receipt writer stopped before dispatch".to_owned()),
    }
}

async fn interrupt_active_turn(
    inner: &AgentServiceInner,
    agent_id: &str,
    session: &mut ProviderSession,
) -> Result<Option<ClaudeInterruptReceipt>, String> {
    if !matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
        return Ok(None);
    }
    let timeout = inner.interrupt_session_timeout();
    let outcome = tokio::time::timeout(timeout, session.interrupt(false)).await;
    match outcome {
        Ok(Ok(receipt)) => Ok(Some(receipt)),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            session.expire_pending_interrupts();
            tracing::warn!(
                agent_id,
                timeout_ms = %timeout.as_millis(),
                "Timed out interrupting session during cancel"
            );
            Err(format!(
                "Timed out interrupting session during cancel after {} ms",
                timeout.as_millis()
            ))
        }
    }
}

fn needs_provisional_title(record: &StoredAgentRecord) -> bool {
    record.last_user_message_at.as_option().is_none()
        && record
            .title
            .as_option()
            .is_none_or(|title| title.trim().is_empty())
}

fn set_provisional_title(record: &mut StoredAgentRecord, title: Option<String>) -> bool {
    if needs_provisional_title(record)
        && let Some(title) = title
    {
        record.title = StoredOptionalNullable::Value(title);
        return true;
    }
    false
}

async fn record_user_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    user_text: Option<&str>,
) {
    let title = user_text.and_then(derive_initial_agent_title);
    let from_user = user_text.is_some();
    let now = iso8601_utc_now();
    let updated = update_activity(&inner, agent_id, move |record| {
        record.last_status = paseo_core::agent_storage::AgentStatus::Running;
        if record.attention_reason.as_option()
            != Some(&paseo_core::agent_storage::AttentionReason::Permission)
        {
            set_attention(record, None, &now);
        }
        if from_user {
            set_provisional_title(record, title);
            record.last_user_message_at = StoredOptionalNullable::Value(now.clone());
        }
        record.last_activity_at = Some(now.clone());
        record.updated_at = now;
    })
    .await;
    if let Some((record, ())) = updated {
        broadcast_agent_status(inner, agent_id, record).await;
    }
}

async fn note_queued_successor_dispatch(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    turn_id: String,
) {
    let mut state = inner.state.lock().await;
    state
        .live
        .entry(agent_id.to_owned())
        .or_default()
        .queued_successor_turns
        .insert(turn_id);
}

async fn mark_queue_reopen_on_turn_started(inner: Arc<AgentServiceInner>, agent_id: &str) {
    let mut state = inner.state.lock().await;
    if let Some(live) = state.live.get_mut(agent_id) {
        live.reopen_queue_on_turn_started = true;
    }
}

async fn current_queue_stop_generation(inner: Arc<AgentServiceInner>, agent_id: &str) -> u64 {
    inner
        .state
        .lock()
        .await
        .queue_stop_generations
        .get(agent_id)
        .copied()
        .unwrap_or(0)
}

/// Upstream `hold` (delivery.ts:1130): counts a stop of the agent's queue, which outlives the
/// provider session it happened in.
async fn note_queue_stop(inner: Arc<AgentServiceInner>, agent_id: &str) {
    let mut state = inner.state.lock().await;
    *state
        .queue_stop_generations
        .entry(agent_id.to_owned())
        .or_default() += 1;
    if let Some(live) = state.live.get_mut(agent_id) {
        live.reopen_queue_on_turn_started = false;
    }
}

async fn take_queue_reopen_on_turn_started(inner: Arc<AgentServiceInner>, agent_id: &str) -> bool {
    let mut state = inner.state.lock().await;
    state
        .live
        .get_mut(agent_id)
        .is_some_and(|live| std::mem::take(&mut live.reopen_queue_on_turn_started))
}

async fn handle_session_event(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    event: AgentStreamEvent,
    terminal_provider_in_turn: bool,
) {
    let settled = messaging::settle_turn(&inner, agent_id, &event, terminal_provider_in_turn).await;
    publish_session_event(
        inner,
        agent_id,
        event,
        terminal_provider_in_turn,
        settled.turn.as_deref(),
    )
    .await;
}

async fn publish_session_event(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    mut event: AgentStreamEvent,
    terminal_provider_in_turn: bool,
    resolved_turn: Option<&str>,
) {
    if event.is_internal_provider_event() {
        provider_work::consume(inner, agent_id, event).await;
        return;
    }
    // Marked submissions already have a local timeline row. Claude may echo
    // their text in a user frame alongside independent tool results.
    if let AgentStreamEvent::Timeline { item, .. } = &event
        && let AgentTimelineItem::UserMessage { text, .. } = item.as_ref()
        && prompt::is_marked_echo(text)
    {
        return;
    }
    if matches!(&event, AgentStreamEvent::TurnStarted { .. })
        && take_queue_reopen_on_turn_started(inner.clone(), agent_id).await
    {
        let _ = clear_agent_queue_held(inner.clone(), agent_id).await;
    }

    let timestamp = iso8601_utc_now();
    let first_permission = update_live_agent_state(
        inner.clone(),
        agent_id,
        &mut event,
        &timestamp,
        resolved_turn,
    )
    .await;
    let footer = turn_metrics::stamp(&inner, agent_id, &mut event).await;
    let queued_successor_pending = inner
        .state
        .lock()
        .await
        .live
        .get(agent_id)
        .is_some_and(|live| !live.queued_successor_turns.is_empty());

    let permission_attention = match &event {
        AgentStreamEvent::PermissionRequested { .. } => first_permission.then_some(true),
        AgentStreamEvent::PermissionResolved { .. } => {
            let pending = inner
                .state
                .lock()
                .await
                .live
                .get(agent_id)
                .is_some_and(|live| !live.pending_permissions.is_empty());
            (!pending).then_some(false)
        }
        _ => None,
    };
    if let Some(requires_attention) = permission_attention {
        let now = timestamp.clone();
        let updated = update_activity(&inner, agent_id, move |record| {
            if record.internal == Some(true) || record.background == Some(true) {
                return;
            }
            if requires_attention
                || record.attention_reason.as_option()
                    == Some(&paseo_core::agent_storage::AttentionReason::Permission)
            {
                set_attention(
                    record,
                    requires_attention
                        .then_some(paseo_core::agent_storage::AttentionReason::Permission),
                    &now,
                );
                record.updated_at = now;
            }
        })
        .await;
        if requires_attention && let Some((record, ())) = updated {
            Box::pin(attention::broadcast(&inner, &record, Some(&event))).await;
        }
    }

    let mut updated_record = None;
    if let Some((status, persistence_session_id, error)) = stream_event_projection(&event) {
        // A dispatched queued successor keeps the lifecycle running past the
        // predecessor's terminal event. A recoverable failure still records
        // its error diagnostic and stream event, but must not report `error`
        // while the successor turn is pending.
        let status = match status {
            Some(paseo_core::agent_storage::AgentStatus::Idle)
                if terminal_provider_in_turn || queued_successor_pending =>
            {
                Some(paseo_core::agent_storage::AgentStatus::Running)
            }
            Some(paseo_core::agent_storage::AgentStatus::Error) if queued_successor_pending => {
                Some(paseo_core::agent_storage::AgentStatus::Running)
            }
            status => status,
        };
        if let Some((record, notify)) = update_agent_status(
            inner.clone(),
            agent_id,
            status,
            persistence_session_id.map(|id| {
                let provider = match &event {
                    AgentStreamEvent::ThreadStarted { provider, .. } => provider.as_str(),
                    _ => "claude",
                };
                StoredHandle::new(provider, id)
            }),
            error,
        )
        .await
        {
            if notify {
                Box::pin(attention::broadcast(&inner, &record, Some(&event))).await;
            }
            updated_record = Some(record);
        }
    }

    let (seq, epoch, retirement_count) = match &event {
        AgentStreamEvent::Timeline {
            provider,
            item,
            turn_id,
            turn_metrics,
        } => persist_timeline_event(
            inner.clone(),
            agent_id,
            provider,
            item,
            turn_id.as_deref(),
            turn_metrics.as_ref(),
            None,
        )
        .await
        .map_or((None, None, 0), |(seq, epoch, count)| {
            (Some(seq), Some(epoch), count)
        }),
        _ => (None, None, 0),
    };
    deliver_agent_stream(
        inner.clone(),
        agent_id,
        AgentStreamPayload {
            subscription_id: None,
            agent_id: agent_id.to_owned(),
            event: event.clone(),
            timestamp,
            seq,
            epoch,
        },
        retirement_count,
    )
    .await;

    if let Some((footer, count)) = footer {
        deliver_agent_stream(inner.clone(), agent_id, footer, count).await;
    }
    plugin_events::streamed(&inner, agent_id, &event).await;
    let terminal = is_terminal_turn_event(&event);
    if terminal
        && let Some(live) = inner.state.lock().await.live.get_mut(agent_id)
        && live.active_turn.is_none()
        && live.pending_turn_ids.is_empty()
    {
        live.turn_caller = None;
    }
    if matches!(event, AgentStreamEvent::PermissionRequested { .. }) {
        messaging::notify(&inner, agent_id, messaging::Notice::Permission).await;
    }
    match event {
        AgentStreamEvent::PermissionRequested { request, .. } => {
            let internal = inner
                .state
                .lock()
                .await
                .live
                .get(agent_id)
                .is_some_and(|live| live.internal);
            if !internal {
                deliver_agent_permission_event(
                    inner.clone(),
                    agent_id,
                    SessionOutboundMessage::AgentPermissionRequest {
                        payload: Box::new(AgentPermissionRequestPayload {
                            subscription_id: None,
                            agent_id: agent_id.to_owned(),
                            request: (*request).clone(),
                        }),
                    },
                )
                .await;
            }
        }
        AgentStreamEvent::PermissionResolved {
            request_id,
            resolution,
            ..
        } => {
            deliver_agent_permission_event(
                inner.clone(),
                agent_id,
                SessionOutboundMessage::AgentPermissionResolved {
                    payload: Box::new(AgentPermissionResolvedPayload {
                        subscription_id: None,
                        agent_id: agent_id.to_owned(),
                        request_id,
                        resolution,
                    }),
                },
            )
            .await;
        }
        _ => {}
    }

    if let Some(record) = updated_record {
        broadcast_agent_status(inner.clone(), agent_id, record).await;
    }
    if !terminal {
        return;
    }
    let target = inner.state.lock().await.auto_archive.remove(agent_id);
    if let Some(target) = target {
        // The archive path sends a command to this monitor and waits for its
        // teardown. Run it separately, with no reply to the creating socket.
        let service = AgentService {
            inner: inner.clone(),
        };
        let id = agent_id.to_owned();
        tokio::spawn(async move {
            if let AutoArchiveTarget::Worktree(workspace) = target {
                inner
                    .workspace_updates
                    .auto_archive_workspace(service, workspace, Some(id))
                    .await;
                return;
            }
            let (_cancel, disconnect) = watch::channel(false);
            let (outbound, _reply) = crate::router::outbound_channel(1, disconnect.clone());
            let ctx = SessionContext::new(0, outbound, disconnect);
            service.archive_agent(&ctx, String::new(), id).await;
        });
    }
}

async fn update_live_agent_state(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    event: &mut AgentStreamEvent,
    timestamp: &str,
    resolved_turn: Option<&str>,
) -> bool {
    let mut state = inner.state.lock().await;
    state.finish_subscriptions.observe(agent_id, event);
    if let AgentStreamEvent::TurnCompleted {
        usage: Some(usage), ..
    } = &*event
    {
        let previous = state.last_usage.remove(agent_id);
        state
            .last_usage
            .insert(agent_id.to_owned(), merge_usage(previous, usage));
    }
    let live = state.live.entry(agent_id.to_owned()).or_default();
    // attachManagedTurnIdentity: Claude's text and reasoning deltas often
    // have no id of their own. Bind them before either persistence or fan-out.
    let active = || live.active_turn.as_ref().map(|turn| turn.turn_id.clone());
    match event {
        AgentStreamEvent::Timeline { turn_id, .. }
        | AgentStreamEvent::TurnCompleted { turn_id, .. }
        | AgentStreamEvent::TurnFailed { turn_id, .. }
        | AgentStreamEvent::TurnCanceled { turn_id, .. }
            if turn_id.is_none() =>
        {
            *turn_id = active();
        }
        _ => {}
    }
    match event {
        AgentStreamEvent::TurnStarted { turn_id, .. } => {
            let id = match turn_id.as_ref() {
                Some(id) => id.clone(),
                None => live
                    .pending_turn_ids
                    .pop_front()
                    .or_else(active)
                    .unwrap_or_else(|| format!("autonomous-{}", uuid::Uuid::new_v4())),
            };
            *turn_id = Some(id.clone());
            let started_turns = live.run_start_turns(&id);
            live.pending_turn_ids
                .retain(|pending| !started_turns.contains(pending));
            live.active_turn = Some(AgentActiveTurn {
                turn_id: id,
                started_at: RequiredNullable::value(timestamp.to_owned()),
            });
            for started_turn in &started_turns {
                live.run_start_waiters.started(Some(started_turn.as_str()));
            }
        }
        AgentStreamEvent::Timeline {
            turn_id: Some(id),
            item,
            ..
        } if matches!(item.as_ref(), AgentTimelineItem::AssistantMessage { .. }) => {
            live.reply_turns.retain(|turn| turn != id);
            live.reply_turns.push(id.clone());
        }
        AgentStreamEvent::TurnFailed { turn_id, error, .. } => {
            live.first_turn_canceled.get_or_insert(false);
            if let Some(id) = turn_id.as_deref() {
                live.run_start_waiters.rejected(id, error.clone());
            }
            live.active_turn = None;
        }
        AgentStreamEvent::TurnCanceled { turn_id, .. } => {
            live.first_turn_canceled.get_or_insert(true);
            if let Some(id) = turn_id.as_deref() {
                live.run_start_waiters
                    .rejected(id, format!("Agent {agent_id} run finished before starting"));
            }
            live.active_turn = None;
        }
        AgentStreamEvent::TurnCompleted { turn_id, .. } => {
            live.first_turn_canceled.get_or_insert(false);
            // A completed turn proves the provider accepted and ran the prompt even
            // when it never sent TurnStarted (a success `result` without init).
            live.run_start_waiters
                .completed(resolved_turn.or(turn_id.as_deref()));
            live.active_turn = None;
        }
        AgentStreamEvent::PermissionRequested { request, .. } => {
            let first = live.pending_permissions.is_empty();
            live.pending_permissions
                .insert(request.id.clone(), (**request).clone());
            return first;
        }
        AgentStreamEvent::PermissionResolved { request_id, .. } => {
            live.pending_permissions.remove(request_id);
            live.held_permission.take_if(|id| id == request_id);
        }
        _ => {}
    }
    false
}

fn merge_usage(
    previous: Option<paseo_protocol::AgentUsage>,
    next: &paseo_protocol::AgentUsage,
) -> paseo_protocol::AgentUsage {
    let Some(previous) = previous else {
        return next.clone();
    };
    paseo_protocol::AgentUsage {
        input_tokens: next.input_tokens.or(previous.input_tokens),
        cached_input_tokens: next.cached_input_tokens.or(previous.cached_input_tokens),
        output_tokens: next.output_tokens.or(previous.output_tokens),
        total_cost_usd: next.total_cost_usd.or(previous.total_cost_usd),
        context_window_max_tokens: next
            .context_window_max_tokens
            .or(previous.context_window_max_tokens),
        context_window_used_tokens: next
            .context_window_used_tokens
            .or(previous.context_window_used_tokens),
    }
}

/// The agent's last usage as its snapshot reports it: a context window Claude did not report
/// comes from the model catalogue (upstream `ClaudeContextUsageState`, seeded with
/// `getClaudeContextWindowMaxTokens`).
fn snapshot_usage(
    record: &StoredAgentRecord,
    claude: bool,
    usage: paseo_protocol::AgentUsage,
) -> paseo_protocol::AgentUsage {
    let mut usage = usage;
    if usage.context_window_max_tokens.is_none() && claude {
        let model = record
            .config
            .as_option()
            .and_then(|config| config.model.as_option())
            .map(String::as_str);
        usage.context_window_max_tokens =
            paseo_agent::claude_context_window_max_tokens(model).map(|tokens| tokens as f64);
    }
    usage
}

async fn update_agent_status(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    status: Option<paseo_core::agent_storage::AgentStatus>,
    persistence: Option<StoredHandle>,
    error: Option<String>,
) -> Option<(StoredAgentRecord, bool)> {
    let now = iso8601_utc_now();
    update_activity(&inner, agent_id, move |record| {
        let notify = status.is_some_and(|status| apply_status(record, status, &now));
        record.updated_at = now.clone();
        record.last_activity_at = Some(now.clone());
        if let Some(handle) = persistence {
            let session_id = handle.session_id.clone();
            let provider = handle.provider.clone();
            record.persistence = StoredOptionalNullable::Value(handle);
            record.runtime_info = Some(paseo_core::agent_storage::AgentRuntimeInfo {
                provider,
                session_id: StoredRequiredNullable::value(session_id),
                model: StoredOptionalNullable::Missing,
                thinking_option_id: StoredOptionalNullable::Missing,
                mode_id: StoredOptionalNullable::Missing,
                extra: None,
            });
        }
        if let Some(error) = error.clone() {
            record.last_error = StoredOptionalNullable::Value(error);
        }
        notify
    })
    .await
}

tokio::task_local! {
    // Scope the provider copy to the prompt write, including its SQLite append.
    static PROVIDER_PROMPT_TEXT: String;
}

async fn record_submitted_prompt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    prompt: &prompt::AgentPrompt,
    provider_message_id: &str,
    steered_turn: Option<&str>,
) {
    if let Some(origin) = steered_turn
        && let Some(live) = inner.state.lock().await.live.get_mut(agent_id)
    {
        live.steer_origins
            .insert(provider_message_id.to_owned(), origin.to_owned());
    }
    let write =
        prompt::record_submitted_prompt(inner, agent_id, prompt, provider_message_id, steered_turn);
    match prompt.provider_text() {
        Some(text) => PROVIDER_PROMPT_TEXT.scope(text, write).await,
        None => write.await,
    }
}

async fn persist_timeline_event(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    provider: &str,
    item: &AgentTimelineItem,
    turn_id: Option<&str>,
    turn_metrics: Option<&Vec<paseo_protocol::AgentMetric>>,
    provider_message_id: Option<&str>,
) -> Option<(u64, String, i64)> {
    let provider_prompt_text = match item {
        AgentTimelineItem::UserMessage { text, .. } => PROVIDER_PROMPT_TEXT
            .try_with(|rendered| (rendered != text).then(|| rendered.clone()))
            .ok()
            .flatten(),
        _ => None,
    };
    let item = serde_json::to_value(item).ok()?;
    let turn_metrics = turn_metrics.map(serde_json::to_value).transpose().ok()?;
    let mut entry = TimelineEntry::new(item);
    entry.provider = Some(provider.to_owned());
    entry.timestamp = Some(iso8601_utc_now());
    entry.turn_id = turn_id.map(ToOwned::to_owned);
    entry.turn_metrics = turn_metrics;
    entry.provider_message_id = provider_message_id.map(str::to_owned);
    entry.provider_prompt_text = provider_prompt_text;
    let scope = TimelineScope::root(agent_id.to_owned());
    let result = with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        if backend
            .head(&scope)
            .map_err(|error| error.to_string())?
            .is_none()
        {
            backend
                .import_if_absent(&scope, Vec::new())
                .map_err(|error| error.to_string())?;
        }
        backend
            .append(&scope, &[entry])
            .map_err(|error| error.to_string())
    })
    .await
    .ok()?;
    let row = result.rows.first()?;
    let seq = u64::try_from(row.seq).ok()?;
    Some((seq, result.head.epoch, result.head.retirement_count))
}

fn encode_session_message(message: SessionOutboundMessage) -> String {
    paseo_protocol::encode_ws_outbound(&paseo_protocol::WSOutboundMessage::Session { message })
        .expect("protocol outbound values serialize")
}

/// Sends `agent_status` (which upstream never emits) to the legacy sources that still receive
/// implicit agent delivery.
async fn broadcast_session_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message: SessionOutboundMessage,
) {
    let recipients = {
        let state = inner.state.lock().await;
        implicit_agent_stream_recipients(&state, agent_id, &HashSet::new(), false)
    };
    if recipients.is_empty() {
        return;
    }
    let text = encode_session_message(message);
    for recipient in recipients {
        recipient.outbound.send_text(text.clone()).await;
    }
}

struct TimelineRecipient {
    outbound: OutboundSender,
    subscription_id: Option<String>,
    applies_rewinds: bool,
    capabilities: crate::router::DeliveryCapabilities,
}

/// Upstream `forwardAgentStream`: one frame per matching subscription, plus an
/// implicit untagged frame for legacy sources that did not subscribe to the agent.
async fn timeline_recipients(
    inner: &AgentServiceInner,
    agent_id: &str,
    attention: bool,
) -> Vec<TimelineRecipient> {
    let state = inner.state.lock().await;
    let mut delivered = HashSet::new();
    let mut recipients = Vec::new();
    for (connection_id, ctx) in &state.delivery_connections {
        let subscriptions = ctx.timeline_subscriptions_for(agent_id);
        if subscriptions.is_empty() {
            continue;
        }
        delivered.insert(*connection_id);
        if attention && !ctx.receives_attention_stream_events() {
            continue;
        }
        for (outbound, response_id) in subscriptions {
            recipients.push(TimelineRecipient {
                outbound,
                subscription_id: ctx.owned_frame_tag(&response_id),
                applies_rewinds: ctx.applies_timeline_rewinds(),
                capabilities: ctx.delivery_capabilities(),
            });
        }
    }
    recipients.extend(implicit_agent_stream_recipients(
        &state, agent_id, &delivered, true,
    ));
    recipients
}

fn supports_live_item(caps: crate::router::DeliveryCapabilities, item: &AgentTimelineItem) -> bool {
    caps.supports_timeline_item(match item {
        AgentTimelineItem::Notification { .. } => "notification",
        AgentTimelineItem::Plugin { .. } => "plugin",
        AgentTimelineItem::ProviderSwitch { .. } => "provider_switch",
        _ => return true,
    })
}

async fn deliver_agent_stream(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    payload: AgentStreamPayload,
    retirement_count: i64,
) {
    if payload.event.is_internal_provider_event() {
        return;
    }
    executions::publish_stream(&inner, agent_id, &payload.event).await;
    let attention = matches!(payload.event, AgentStreamEvent::AttentionRequired { .. });
    for recipient in timeline_recipients(&inner, agent_id, attention).await {
        if let AgentStreamEvent::Timeline { item, .. } = &payload.event
            && !supports_live_item(recipient.capabilities, item)
        {
            continue;
        }
        let mut payload = payload.clone();
        payload.subscription_id = recipient.subscription_id;
        if let Some(epoch) = &mut payload.epoch
            && retirement_count > 0
            && !recipient.applies_rewinds
        {
            *epoch = history::wire_epoch(epoch, retirement_count, false);
        }
        recipient
            .outbound
            .send_text(encode_session_message(
                SessionOutboundMessage::AgentStream {
                    payload: Box::new(payload),
                },
            ))
            .await;
    }
}

/// Upstream `emitSubscribedEvent` for the agent permission events: one copy per event
/// subscription selecting the event's category (tagged for modern sources), then the implicit
/// broadcast to legacy sources none of whose subscriptions delivered it.
async fn deliver_agent_permission_event(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    message: SessionOutboundMessage,
) {
    let category = match &message {
        SessionOutboundMessage::AgentPermissionRequest { .. } => {
            SessionEventSubscription::AgentPermissionRequest
        }
        SessionOutboundMessage::AgentPermissionResolved { .. } => {
            SessionEventSubscription::AgentPermissionResolved
        }
        _ => return,
    };
    let hidden = hidden_from_older_clients(&inner, agent_id).await;
    let (owned, implicit) = {
        let state = inner.state.lock().await;
        let mut delivered = HashSet::new();
        let mut owned = Vec::new();
        for (connection_id, ctx) in &state.delivery_connections {
            if !agent_permission_event_allowed(agent_permission_event_access(ctx), &message)
                || (hidden && ctx.hides_projectless())
            {
                continue;
            }
            let subscriptions = ctx.event_deliveries(category);
            if subscriptions.is_empty() {
                continue;
            }
            delivered.insert(*connection_id);
            for (sender, response_id) in subscriptions {
                owned.push((sender, ctx.owned_frame_tag(&response_id)));
            }
        }
        let mut implicit =
            agent_permission_event_recipients(&state, agent_id, &message, &delivered);
        implicit.retain(|outbound| !(hidden && outbound.hides_projectless()));
        (owned, implicit)
    };
    for (outbound, subscription_id) in owned {
        outbound
            .send_text(encode_session_message(with_event_subscription_id(
                &message,
                subscription_id,
            )))
            .await;
    }
    if implicit.is_empty() {
        return;
    }
    let text = encode_session_message(message);
    for outbound in implicit {
        outbound.send_text(text.clone()).await;
    }
}

fn with_event_subscription_id(
    message: &SessionOutboundMessage,
    subscription_id: Option<String>,
) -> SessionOutboundMessage {
    match message {
        SessionOutboundMessage::AgentPermissionRequest { payload } => {
            let mut payload = payload.clone();
            payload.subscription_id = subscription_id;
            SessionOutboundMessage::AgentPermissionRequest { payload }
        }
        SessionOutboundMessage::AgentPermissionResolved { payload } => {
            let mut payload = payload.clone();
            payload.subscription_id = subscription_id;
            SessionOutboundMessage::AgentPermissionResolved { payload }
        }
        other => other.clone(),
    }
}

fn agent_permission_event_allowed(
    access: AgentPermissionEventAccess,
    message: &SessionOutboundMessage,
) -> bool {
    match message {
        SessionOutboundMessage::AgentPermissionRequest { .. } => access.request,
        SessionOutboundMessage::AgentPermissionResolved { .. } => access.resolution,
        _ => false,
    }
}

/// Legacy implicit permission recipients, excluding sources an event subscription already
/// served (upstream `legacyWantsEvent`).
fn agent_permission_event_recipients(
    state: &AgentServiceState,
    agent_id: &str,
    message: &SessionOutboundMessage,
    delivered: &HashSet<u64>,
) -> Vec<OutboundSender> {
    let mut by_connection: HashMap<u64, OutboundSender> = HashMap::new();
    for (connection_id, connection) in &state.agent_event_connections {
        if connection.implicit.events
            && agent_permission_event_allowed(connection.permission_access, message)
        {
            by_connection.insert(*connection_id, connection.outbound.clone());
        }
    }
    for (connection_id, observer) in &state.observers {
        if observer.implicit.events
            && observer.agent_ids.contains(agent_id)
            && agent_permission_event_allowed(observer.permission_access, message)
        {
            by_connection
                .entry(*connection_id)
                .or_insert_with(|| observer.outbound.clone());
        }
    }
    for subscriber in state.subscribers.values() {
        if subscriber.implicit.events
            && agent_permission_event_allowed(subscriber.permission_access, message)
        {
            by_connection
                .entry(subscriber.connection_id)
                .or_insert_with(|| subscriber.outbound.clone());
        }
    }
    by_connection
        .into_iter()
        .filter(|(connection_id, _)| !delivered.contains(connection_id))
        .map(|(_, outbound)| outbound)
        .collect()
}

/// Legacy implicit stream recipients, excluding sources whose timeline subscriptions contain
/// the agent (upstream `alreadyDelivered`).
fn implicit_agent_stream_recipients(
    state: &AgentServiceState,
    agent_id: &str,
    delivered: &HashSet<u64>,
    include_idle_sources: bool,
) -> Vec<TimelineRecipient> {
    let internal = state.live.get(agent_id).is_some_and(|live| live.internal);
    let mut by_connection: HashMap<u64, TimelineRecipient> = HashMap::new();
    for (connection_id, observer) in &state.observers {
        if observer.implicit.streams
            && observer.agent_ids.contains(agent_id)
            && observer.permission_access.request
        {
            by_connection.insert(
                *connection_id,
                TimelineRecipient {
                    outbound: observer.outbound.clone(),
                    subscription_id: None,
                    applies_rewinds: observer.implicit.capabilities.timeline_rewind_operations,
                    capabilities: observer.implicit.capabilities,
                },
            );
        }
    }
    if !internal {
        // Only agent_stream reaches idle sources. Keep agent_status observer-scoped.
        if include_idle_sources {
            for (id, source) in &state.agent_event_connections {
                if source.implicit.streams && source.permission_access.request {
                    by_connection
                        .entry(*id)
                        .or_insert_with(|| TimelineRecipient {
                            outbound: source.outbound.clone(),
                            subscription_id: None,
                            applies_rewinds: source
                                .implicit
                                .capabilities
                                .timeline_rewind_operations,
                            capabilities: source.implicit.capabilities,
                        });
                }
            }
        }
        for subscriber in state.subscribers.values() {
            if subscriber.implicit.streams && subscriber.permission_access.request {
                by_connection
                    .entry(subscriber.connection_id)
                    .or_insert_with(|| TimelineRecipient {
                        outbound: subscriber.outbound.clone(),
                        subscription_id: None,
                        applies_rewinds: subscriber
                            .implicit
                            .capabilities
                            .timeline_rewind_operations,
                        capabilities: subscriber.implicit.capabilities,
                    });
            }
        }
    }
    by_connection
        .into_iter()
        .filter(|(connection_id, _)| !delivered.contains(connection_id))
        .map(|(_, outbound)| outbound)
        .collect()
}

async fn broadcast_agent_status(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    record: StoredAgentRecord,
) {
    let snapshot = snapshot_from_record_live(inner.clone(), &record).await;
    broadcast_session_message(
        inner,
        agent_id,
        SessionOutboundMessage::AgentStatus {
            payload: Box::new(AgentStatusPayload {
                agent_id: agent_id.to_owned(),
                status: wire_status_name(wire_status(record.last_status)).to_owned(),
                info: Box::new(snapshot),
            }),
        },
    )
    .await;
}

fn wire_status_name(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Initializing => "initializing",
        AgentStatus::Idle => "idle",
        AgentStatus::Running => "running",
        AgentStatus::Error => "error",
        AgentStatus::Closed => "closed",
    }
}

/// The first queued command that need not wait for the turn to end (upstream delivery.ts
/// `offerOutOfBand`).
fn first_beside_turn(
    items: &[PersistedQueuedMessage],
    session: &ProviderSession,
) -> Option<PersistedQueuedMessage> {
    let waiting = items
        .iter()
        .filter(|item| item.state == QueuedMessageState::Queued && !item.held);
    waiting
        .take_while(|item| item.provider_switch.is_none())
        .filter(|item| item.attachments.is_empty())
        .find(|item| {
            let text = paseo_agent::ClaudePromptInput::Text(item.text.lossy().to_owned());
            session.runs_beside_turn(&text)
        })
        .cloned()
}

/// Leaves out what follows a command of the provider, or the command itself when something else
/// goes first: in one prompt, the command would take the other messages as its arguments.
/// Returns the IDs of the urgent messages left out.
fn split_provider_command(
    items: &mut Vec<PersistedQueuedMessage>,
    session: &ProviderSession,
) -> Vec<Utf16Text> {
    let command = |item: &PersistedQueuedMessage| {
        let text = paseo_agent::ClaudePromptInput::Text(item.text.lossy().to_owned());
        session.is_own_command(&text)
    };
    let end = match items.iter().position(command) {
        Some(0) => 1,
        Some(index) => index,
        None => return Vec::new(),
    };
    items
        .drain(end..)
        .filter(|item| item.urgency.is_some())
        .map(|item| item.id)
        .collect()
}

/// Upstream delivery.ts release: peers sweep through the last urgent row,
/// leaving human-queued messages for idle delivery.
fn queue_release(
    mut items: Vec<PersistedQueuedMessage>,
    running: bool,
) -> (
    Vec<PersistedQueuedMessage>,
    Option<QueuedMessageUrgency>,
    Vec<Utf16Text>,
) {
    items.retain(|item| item.state == QueuedMessageState::Queued && !item.held);
    // A provider switch travels alone, and what is queued behind it runs on the new provider.
    let switch = items.iter().position(|item| item.provider_switch.is_some());
    let mut promoted = Vec::new();
    if let Some(index) = switch {
        let urgent = items[index].urgency.is_some();
        if index == 0 {
            items.truncate(1);
            return if !running {
                (items, None, Vec::new())
            } else if urgent {
                (items, Some(QueuedMessageUrgency::Interrupt), Vec::new())
            } else {
                (Vec::new(), None, Vec::new())
            };
        }
        if running && urgent {
            // What was queued first still goes first, now instead of at the turn's end.
            promoted.push(items[index].id.clone());
            for item in &mut items[..index] {
                item.urgency.get_or_insert(QueuedMessageUrgency::Interrupt);
            }
        }
        items.truncate(index);
    }
    let urgency = if running {
        let Some(last) = items.iter().rposition(|item| item.urgency.is_some()) else {
            return (Vec::new(), None, Vec::new());
        };
        items.truncate(last + 1);
        items.retain(|item| item.source.is_some() || item.urgency.is_some());
        Some(
            if items
                .iter()
                .any(|item| item.urgency == Some(QueuedMessageUrgency::Interrupt))
            {
                QueuedMessageUrgency::Interrupt
            } else {
                QueuedMessageUrgency::Steer
            },
        )
    } else {
        None
    };
    // Human commands must start their own provider input and travel alone.
    let command = |item: &PersistedQueuedMessage| {
        item.source.is_none() && is_command_prompt(item.text.lossy())
    };
    let split = if items.first().is_some_and(command) {
        Some(1)
    } else {
        // An unset mode inherits the group mode. An explicit switch starts the next group.
        (1..items.len()).find(|&index| {
            let item = &items[index];
            command(item)
                || (item.session_mode.is_some() && item.session_mode != items[0].session_mode)
        })
    };
    if !running {
        items.truncate(split.unwrap_or(items.len()));
        return (items, None, Vec::new());
    }
    // Consume the entire prefix's urgency so later flushes wait for turn completion.
    let deferred = items
        .drain(split.unwrap_or(items.len())..)
        .filter(|item| item.urgency.is_some())
        .map(|item| item.id)
        .chain(promoted)
        .collect();
    (items, urgency, deferred)
}

async fn defer_queue_urgency(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    ids: Vec<Utf16Text>,
) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    queue_sync::mutate(inner, agent_id, move |store, recipient| {
        store.clear_urgency(recipient, ids)
    })
    .await
}

/// A background flush has no hand-off caller to settle a storage failure. If the
/// initial read failed, the hold itself returns the affected rows.
async fn queue_storage_failure(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    mut ids: Vec<Utf16Text>,
    error: String,
) -> QueueFlushOutcome {
    eprintln!("queued message storage failure: agent_id={agent_id} error={error}");
    let held = hold_agent_queue(inner.clone(), agent_id).await;
    if ids.is_empty() {
        ids.extend(held.into_iter().map(|row| row.id));
    }
    for id in ids {
        inner
            .dispatch_failed(
                agent_id,
                id.lossy(),
                "Unable to access the agent message queue",
            )
            .await;
    }
    QueueFlushOutcome::Owned
}

async fn queue_publication(
    inner: &AgentServiceInner,
    agent_id: &str,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let publication = {
        let state = inner.state.lock().await;
        state.live.get(agent_id)?.queue_publication.clone()
    };
    Some(publication.lock_owned().await)
}

/// Dispatches the next queued message. `ack` answers a send waiting for the actor to take the
/// queue: it is answered here, before waiting on the provider, when the dispatch must first
/// interrupt the running turn; otherwise the caller answers it with the returned outcome. A
/// dispatch that fails once no send waits on it is settled here (see
/// [`settle_unanswered_queue_dispatch_failure`]).
async fn flush_agent_queue(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    ack: &mut Option<oneshot::Sender<QueueFlushOutcome>>,
) -> QueueFlushOutcome {
    'prepare: loop {
        let running = matches!(session.process_state(), ClaudeProcessState::InTurn { .. });
        let items = match peer_window::ready_rows(&inner, agent_id, running).await {
            Ok(items) => items,
            Err(error) if ack.is_some() => return QueueFlushOutcome::DispatchFailed(error),
            Err(error) => return queue_storage_failure(inner, agent_id, Vec::new(), error).await,
        };
        let beside = running
            .then(|| first_beside_turn(&items, session))
            .flatten();
        let is_beside = beside.is_some();
        let (mut items, mut urgency, mut deferred) = match beside {
            Some(item) => (vec![item], Some(QueuedMessageUrgency::Steer), Vec::new()),
            None => queue_release(items, running),
        };
        deferred.extend(split_provider_command(&mut items, session));
        if items.is_empty() {
            return QueueFlushOutcome::Owned;
        }
        // A queued batch that was submitted still owns the recipient's dispatch until the
        // provider admits or rejects its run start (upstream delivery.ts serializes per
        // recipient). A steer or interrupt may join the run that start wait is watching -
        // and can be what starts it - so it still releases now.
        if urgency.is_none()
            && inner
                .state
                .lock()
                .await
                .queued_dispatches_in_flight
                .contains_key(agent_id)
        {
            return QueueFlushOutcome::Owned;
        }
        let mut submitted = Vec::with_capacity(items.len());
        for item in &items {
            match prompt::queued_prompt(inner.paseo_home.clone(), item).await {
                Ok(prompt) => submitted.push(prompt),
                Err(error) => {
                    discard_queued_message(&inner, agent_id, item, vec![item.id.clone()], &error)
                        .await;
                    continue 'prepare;
                }
            }
        }
        let ids = items.iter().map(|item| item.id.clone()).collect::<Vec<_>>();
        if let Err(error) = defer_queue_urgency(&inner, agent_id, deferred).await {
            return queue_storage_failure(inner, agent_id, ids, error).await;
        }
        match mark_agent_queue_dispatching(inner.clone(), agent_id, ids.clone()).await {
            Ok(marked)
                if marked.len() != ids.len()
                    // An edit may withdraw and reuse the id while we read its
                    // attachments. Never submit the old text for a new row.
                    || marked.iter().zip(&items).any(|(row, selected)| row.held || row.seq != selected.seq)
                    || running
                        != matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) =>
            {
                // Withdrawal or turn change invalidated the selected prefix. The session
                // actor owns this retry. Re-select for the new turn, including idle ordering.
                let marked_ids = marked.into_iter().map(|item| item.id).collect();
                if let Err(error) =
                    revert_agent_queue_dispatching(inner.clone(), agent_id, marked_ids).await
                {
                    return queue_storage_failure(inner, agent_id, ids, error).await;
                }
                continue;
            }
            Ok(_) => {
                let mode = items[0].session_mode.as_ref().map(Utf16Text::lossy);
                if let Err(error) =
                    config::apply_message_mode(&inner, agent_id, session, mode).await
                {
                    eprintln!("queued mode change failed: agent_id={agent_id} error={error}");
                    settle_unanswered_queue_dispatch_failure(inner, agent_id, ids).await;
                    return QueueFlushOutcome::Owned;
                }
            }
            Err(error) => return queue_storage_failure(inner, agent_id, ids, error).await,
        }
        let sender = plugin_events::queued_caller(&inner, &items);
        if let Some(switch) = submitted[0].provider_switch.take() {
            // Opening the provider can outlast the sender's wait.
            if let Some(done) = ack.take() {
                let _ = done.send(QueueFlushOutcome::Owned);
            }
            let id = items[0].id.lossy();
            let switched = dispatch_queued_switch(&inner, agent_id, session, &switch, id, running);
            let switched = Box::pin(caller::scope(sender.clone(), switched)).await;
            if let Err(error) = switched {
                eprintln!("queued provider switch failed: agent_id={agent_id} error={error}");
                hand_back_queued_dispatch(inner, agent_id, ids, SWITCH_FAILED).await;
                return QueueFlushOutcome::Owned;
            }
            urgency = None;
        }
        let sent_now = {
            let mut state = inner.state.lock().await;
            state.peer_windows.take_sent_now(agent_id, &ids)
        };
        let mut publication = None;
        let mut steered_turn = None;
        let mut steered = None;
        if let Some(wanted) = urgency {
            let content = prompt::combine(&mut submitted);
            if wanted == QueuedMessageUrgency::Steer || session.runs_beside_turn(&content) {
                publication = queue_publication(&inner, agent_id).await;
                steered_turn = steered_run_turn(&inner, agent_id).await;
                urgency = Some(QueuedMessageUrgency::Steer);
                match session.steer(content).await {
                    // Only the user stops a turn for a message that cannot join it. Those of
                    // agents wait for its end.
                    Err(ClaudeError::CannotSteer { .. })
                        if !sent_now && items.iter().all(|item| item.source.is_some()) =>
                    {
                        drop(publication);
                        let waiting = async {
                            defer_queue_urgency(&inner, agent_id, ids.clone()).await?;
                            revert_agent_queue_dispatching(inner.clone(), agent_id, ids.clone())
                                .await
                        };
                        if let Err(error) = waiting.await {
                            return queue_storage_failure(inner, agent_id, ids, error).await;
                        }
                        return QueueFlushOutcome::Owned;
                    }
                    Err(ClaudeError::CannotSteer { .. }) => {
                        urgency = Some(QueuedMessageUrgency::Interrupt);
                        (publication, steered_turn) = (None, None);
                    }
                    sent => steered = Some(sent.map_err(|error| error.to_string())),
                }
            }
        }
        if steered.is_none() {
            provider_switch::attach_handoff(&inner, agent_id, &mut submitted[0]).await;
        }
        let text = prompt::combine(&mut submitted);
        let ready = match urgency {
            Some(QueuedMessageUrgency::Steer) => Ok(()),
            Some(QueuedMessageUrgency::Interrupt) => {
                // The dispatching row is this actor's now; the interrupt waits on the provider.
                if let Some(done) = ack.take() {
                    let _ = done.send(QueueFlushOutcome::Owned);
                }
                let withdrawn = withdraw_unstarted_prompts(&inner, agent_id, session).await;
                note_interrupting_send(&inner, agent_id, withdrawn).await;
                let interrupted =
                    if matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
                        session.interrupt(false).await.map(|_| ())
                    } else {
                        Ok(())
                    };
                match interrupted {
                    Ok(()) => {
                        let relaunched = relaunch_after_interrupt(inner.clone(), agent_id, session);
                        Box::pin(caller::scope(sender.clone(), relaunched)).await
                    }
                    Err(ClaudeError::Control(ClaudeControlError::Cancelled { .. })) => {
                        // Cancellation is a stop checkpoint, not a failed dispatch.
                        if let Err(error) =
                            revert_agent_queue_dispatching(inner.clone(), agent_id, ids).await
                        {
                            eprintln!(
                                "queued message hand-back failed: agent_id={agent_id} error={error}"
                            );
                        }
                        hold_agent_queue(inner, agent_id).await;
                        return QueueFlushOutcome::Owned;
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
            None => {
                let relaunched = relaunch_session(&inner, agent_id, session, None);
                Box::pin(caller::scope(sender.clone(), relaunched)).await
            }
        };
        // Keep history reads behind submission and persistence, but never behind
        // an interrupt or process restart.
        let stop_generation = current_queue_stop_generation(inner.clone(), agent_id).await;
        let result = if let Err(error) = ready {
            Err(error)
        } else {
            let _publication = match publication {
                Some(publication) => Some(publication),
                None => queue_publication(&inner, agent_id).await,
            };
            let result = match steered {
                Some(sent) => sent,
                None => submit_turn(&inner, agent_id, session, text).await,
            };
            if let Ok(turn_id) = &result {
                for prompt in &submitted {
                    record_submitted_prompt(
                        inner.clone(),
                        agent_id,
                        prompt,
                        turn_id,
                        steered_turn.as_deref(),
                    )
                    .await;
                }
            }
            result
        };
        return match result {
            Ok(turn_id) => {
                note_queued_successor_dispatch(inner.clone(), agent_id, turn_id.clone()).await;
                let joins = urgency == Some(QueuedMessageUrgency::Steer);
                plugin_events::note_turn_caller(&inner, agent_id, &turn_id, Some(sender), joins)
                    .await;
                let disposition = if urgency == Some(QueuedMessageUrgency::Steer) {
                    PromptDisposition::Steered
                } else {
                    PromptDisposition::TurnStarted
                };
                let started = if matches!(disposition, PromptDisposition::TurnStarted) {
                    let mut state = inner.state.lock().await;
                    state.live.get_mut(agent_id).map(|live| {
                        live.run_start_waiters
                            .register_queued(turn_id.clone(), stop_generation)
                    })
                } else {
                    None
                };
                // Activate finish watches at submit, as upstream publishes the prompt before
                // the run start: a result-only turn settles before the start wait resolves.
                let watch_turn = steered_turn.as_deref().unwrap_or(&turn_id);
                for item in &items {
                    activate_queued_subscription(&inner, agent_id, item.id.lossy(), watch_turn)
                        .await;
                }
                // Mark running before a wait can observe the dispatch as settled, even if
                // receipt persistence or removal failed. Never revert a submitted row.
                let user_text = items
                    .iter()
                    .zip(&submitted)
                    .find(|(item, _)| item.source.is_none())
                    .map(|(_, prompt)| prompt.text.as_str());
                record_user_message(inner.clone(), agent_id, user_text).await;
                let batch = QueuedDispatchDelivery {
                    items,
                    disposition,
                    stop_generation,
                };
                match started {
                    Some(started) => {
                        // The actor must keep processing events for the start wait to settle;
                        // delivery is recorded only when the provider admits the turn.
                        let message_ids = batch
                            .items
                            .iter()
                            .map(|item| item.id.lossy().to_owned())
                            .collect();
                        let batch = Arc::new(Mutex::new(Some(batch)));
                        inner.state.lock().await.queued_dispatches_in_flight.insert(
                            agent_id.to_owned(),
                            QueuedDispatchInFlight {
                                turn_id: turn_id.clone(),
                                message_ids,
                                batch: batch.clone(),
                            },
                        );
                        let agent_id = agent_id.to_owned();
                        let inner = Arc::downgrade(&inner);
                        tokio::spawn(async move {
                            settle_queued_dispatch_start(inner, &agent_id, turn_id, batch, started)
                                .await;
                        });
                    }
                    None => {
                        complete_queued_dispatch(inner.clone(), agent_id, batch).await;
                        if is_beside {
                            // The turn goes on, and so do the messages for it.
                            continue 'prepare;
                        }
                    }
                }
                QueueFlushOutcome::Owned
            }
            Err(error) if ack.is_some() && !provider_session_live(session) => {
                // The monitor drops the acknowledgement. The owner retries on a new session.
                if let Err(reason) = revert_agent_queue_dispatching(inner, agent_id, ids).await {
                    eprintln!(
                        "queued message hand-back failed: agent_id={agent_id} error={reason}"
                    );
                }
                QueueFlushOutcome::DispatchFailed(error)
            }
            Err(_) => {
                settle_unanswered_queue_dispatch_failure(inner, agent_id, ids).await;
                QueueFlushOutcome::Owned
            }
        };
    }
}

const SWITCH_FAILED: &str = "The agent could not switch to the queued message's provider";

async fn dispatch_queued_switch(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    switch: &paseo_protocol::QueuedProviderSwitch,
    message_id: &str,
    running: bool,
) -> Result<(), String> {
    if running {
        provider_switch::stop_run(inner, agent_id, session, switch).await?;
    }
    let applied = provider_switch::apply(inner, agent_id, session, switch, message_id, running);
    if Box::pin(applied).await? == provider_switch::Applied::AlreadyOn {
        provider_switch::use_settings(inner, agent_id, switch).await?;
    }
    Ok(())
}

/// A submitted queue batch awaiting the provider's run start before delivery is recorded.
struct QueuedDispatchDelivery {
    items: Vec<PersistedQueuedMessage>,
    disposition: PromptDisposition,
    /// Queue stop generation captured before the batch was submitted, so an explicit
    /// Stop that canceled the start is handed back without reporting a delivery failure.
    stop_generation: u64,
}

/// A queued batch awaiting its run start. The session actor and the spawned start
/// watcher share the batch so whoever settles the delivery first records it once.
struct QueuedDispatchInFlight {
    turn_id: String,
    /// Message ids of the batch rows, readable while Stop withdraws the turn without
    /// locking the batch the start watcher may already hold.
    message_ids: Vec<String>,
    batch: Arc<Mutex<Option<QueuedDispatchDelivery>>>,
}

/// Settles the in-flight queued delivery whose run start this terminal event resolved.
/// Completion runs before the turn-end flush so a successor the queue holds is dispatched
/// before the lifecycle can publish idle.
async fn complete_in_flight_queued_dispatch(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    completed_waiters: &[String],
) {
    let Some((turn_id, batch)) = inner
        .state
        .lock()
        .await
        .queued_dispatches_in_flight
        .get(agent_id)
        .filter(|in_flight| completed_waiters.contains(&in_flight.turn_id))
        .map(|in_flight| (in_flight.turn_id.clone(), in_flight.batch.clone()))
    else {
        return;
    };
    // A watcher that already claimed the batch finishes recording it while holding
    // this lock; waiting for it here keeps the flush behind its settlement.
    let mut guard = batch.lock().await;
    let Some(delivery) = guard.take() else {
        return;
    };
    complete_queued_dispatch(inner.clone(), agent_id, delivery).await;
    remove_queued_dispatch_in_flight(inner, agent_id, &turn_id, &batch).await;
    drop(guard);
}

async fn remove_queued_dispatch_in_flight(
    inner: &AgentServiceInner,
    agent_id: &str,
    turn_id: &str,
    batch: &Arc<Mutex<Option<QueuedDispatchDelivery>>>,
) {
    let mut state = inner.state.lock().await;
    let current = state
        .queued_dispatches_in_flight
        .get(agent_id)
        .is_some_and(|in_flight| {
            in_flight.turn_id == turn_id && Arc::ptr_eq(&in_flight.batch, batch)
        });
    if current {
        state.queued_dispatches_in_flight.remove(agent_id);
    }
}

/// Activates the queued finish watch when the provider accepts the prompt (upstream
/// `publishPromptBeforeTurnStart`). A turn that completes before the run start wait settles
/// must still find its watch active.
async fn activate_queued_subscription(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
    turn_id: &str,
) {
    let key = direct_message_receipt_key(agent_id, message_id);
    let mut state = inner.state.lock().await;
    let (accepted, removed) = state.finish_subscriptions.accept(&key, turn_id);
    let permission = accepted
        && state
            .live
            .get(agent_id)
            .is_some_and(|live| !live.pending_permissions.is_empty());
    drop(state);
    inner.forget_subscriptions(removed).await;
    if permission {
        messaging::notify(inner, agent_id, messaging::Notice::Permission).await;
    }
}

/// Records a submitted queue batch as delivered once the provider admits it. Kept in the
/// same order as before the start wait moved here: delivery receipt, message receipt, then
/// queue cleanup.
async fn complete_queued_dispatch(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    batch: QueuedDispatchDelivery,
) {
    let QueuedDispatchDelivery {
        items, disposition, ..
    } = batch;
    let mut receipt_failed = false;
    for item in &items {
        note_queued_message_delivered(&inner, agent_id, item.id.lossy(), disposition).await;
        if let Some(fingerprint) = &item.fingerprint {
            receipt_failed |= complete_agent_message_receipt(
                inner.clone(),
                agent_id,
                item.id.lossy(),
                fingerprint.lossy(),
            )
            .await
            .is_err();
        }
    }
    let ids = items.iter().map(|item| item.id.clone()).collect();
    finish_queue_rows(&inner, agent_id, ids, receipt_failed).await;
}

/// Upstream delivery.ts `complete` / `handleDispatchError`: a queued batch is delivered
/// only when the provider admits the turn; a refused or timed-out start hands the rows back
/// and holds the queue as a delivery failure.
async fn settle_queued_dispatch_start(
    inner: Weak<AgentServiceInner>,
    agent_id: &str,
    turn_id: String,
    batch: Arc<Mutex<Option<QueuedDispatchDelivery>>>,
    started: run_start::RunStart,
) {
    let failure = run_start::wait_for_run_start_detailed(
        started,
        "claude",
        agent_id,
        run_start::AGENT_RUN_START_TIMEOUT,
    )
    .await;
    // The wait must not keep the service alive after shutdown drops it.
    let Some(inner) = inner.upgrade() else {
        return;
    };
    // Keep the batch lock until the delivery is recorded and the in-flight marker is
    // released: a turn-end flush waits on this lock before dispatching its successor.
    let mut guard = batch.lock().await;
    let Some(delivery) = guard.take() else {
        // The session actor settled this delivery at the turn's terminal event.
        return;
    };
    let canceled_by_stop = matches!(failure, Err(run_start::RunStartFailure::Canceled))
        && current_queue_stop_generation(inner.clone(), agent_id).await != delivery.stop_generation;
    match failure {
        Ok(()) => complete_queued_dispatch(inner.clone(), agent_id, delivery).await,
        Err(run_start::RunStartFailure::Canceled) if canceled_by_stop => {
            // Upstream `handleDispatchError` when a Stop reached the recipient first: the
            // Stop already held the queue, so only hand the rows back to queued.
            let ids = delivery.items.iter().map(|item| item.id.clone()).collect();
            if let Err(error) = revert_agent_queue_dispatching(inner.clone(), agent_id, ids).await {
                eprintln!("queued message hand-back failed: agent_id={agent_id} error={error}");
            }
        }
        Err(run_start::RunStartFailure::Canceled) => {
            eprintln!("Agent message delivery canceled: agent_id={agent_id}");
            let ids = delivery.items.iter().map(|item| item.id.clone()).collect();
            settle_unanswered_queue_dispatch_failure(inner.clone(), agent_id, ids).await;
        }
        Err(run_start::RunStartFailure::Rejected(error))
        | Err(run_start::RunStartFailure::TimedOut(error)) => {
            eprintln!("Agent message delivery failed: agent_id={agent_id} error={error}");
            let ids = delivery.items.iter().map(|item| item.id.clone()).collect();
            settle_unanswered_queue_dispatch_failure(inner.clone(), agent_id, ids).await;
        }
    }
    // The outcome is settled: release the recipient's dispatch and let a waiting batch
    // proceed now that a failure has already held the queue (upstream clears `releasing`).
    remove_queued_dispatch_in_flight(&inner, agent_id, &turn_id, &batch).await;
    drop(guard);
    if let Some(commands) = session_command_sender(inner, agent_id).await {
        let _ = commands.send(SessionCommand::FlushPersistedQueue).await;
    }
}

/// When cleanup fails, keep the durable dispatch marker for restart reconciliation.
/// Exclude the row from live flushes and waits, including an undeliverable queued row
/// whose removal would otherwise make preparation loop forever.
async fn finish_queue_rows(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    ids: Vec<Utf16Text>,
    receipt_failed: bool,
) {
    if receipt_failed {
        eprintln!("queued message receipt write failed: agent_id={agent_id}");
    } else {
        match remove_agent_queue_items(inner.clone(), agent_id, ids.clone()).await {
            Ok(()) => return,
            Err(error) => {
                eprintln!("queued message cleanup failed: agent_id={agent_id} error={error}")
            }
        }
    }
    let partition = inner.queue_sync.partition(agent_id);
    let mut collection = partition.lock().await;
    inner
        .state
        .lock()
        .await
        .settled_queue_rows
        .extend(ids.into_iter().map(|id| (agent_id.to_owned(), id)));
    collection.changed(inner, agent_id).await;
    note_agent_change(inner);
}

/// Removes a queued message that can never be delivered (upstream `discard`,
/// delivery.ts:661-668): its row leaves the queue so later messages are not stuck behind it, a
/// hand-off still waiting on it is told why, and the failure is reported.
async fn discard_queued_message(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    item: &PersistedQueuedMessage,
    ids: Vec<Utf16Text>,
    error: &str,
) {
    let key = direct_message_receipt_key(agent_id, item.id.lossy());
    {
        let mut state = inner.state.lock().await;
        if let Some(handoff) = state.queued_handoffs.get_mut(&key) {
            handoff.discarded = Some(error.to_owned());
        }
    }
    inner
        .dispatch_failed(
            agent_id,
            item.id.lossy(),
            "Unable to prepare the queued prompt",
        )
        .await;
    finish_queue_rows(inner, agent_id, ids, false).await;
    eprintln!("queued message discarded: agent_id={agent_id} error={error}");
}

/// Ordinary failures are held until the next prompt, including a turn-end flush
/// or a queued interrupt whose caller has already received its acceptance.
async fn settle_unanswered_queue_dispatch_failure(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    ids: Vec<Utf16Text>,
) {
    let reason = "Claude could not start the queued turn";
    hand_back_queued_dispatch(inner, agent_id, ids, reason).await;
}

async fn hand_back_queued_dispatch(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    ids: Vec<Utf16Text>,
    reason: &'static str,
) {
    if let Err(error) = revert_agent_queue_dispatching(inner.clone(), agent_id, ids.clone()).await {
        eprintln!("queued message hand-back failed: agent_id={agent_id} error={error}");
    }
    hold_agent_queue(inner.clone(), agent_id).await;
    for id in ids {
        inner.dispatch_failed(agent_id, id.lossy(), reason).await;
    }
}

/// A hand-off of an agent's queue to a session, counted in
/// `AgentServiceInner::claimed_queues` while it is held. Dropping the last claim of an agent
/// wakes the waits on it, which then find whether a session or load still dispatches its rows.
struct QueueClaim {
    inner: Arc<AgentServiceInner>,
    agent_id: String,
}

impl Drop for QueueClaim {
    fn drop(&mut self) {
        let released = {
            let mut claims = self
                .inner
                .claimed_queues
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match claims.get_mut(&self.agent_id) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    claims.remove(&self.agent_id);
                    true
                }
                None => false,
            }
        };
        if released {
            note_agent_change(&self.inner);
        }
    }
}

/// Starts a hand-off of the agent's queue to a session (see
/// `AgentServiceInner::claimed_queues`); it lasts until the returned claim is dropped.
fn claim_agent_queue(inner: &Arc<AgentServiceInner>, agent_id: &str) -> QueueClaim {
    *inner
        .claimed_queues
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(agent_id.to_owned())
        .or_default() += 1;
    QueueClaim {
        inner: inner.clone(),
        agent_id: agent_id.to_owned(),
    }
}

/// Whether a dispatch of the agent's queue can be under way or still to come: it has a
/// session, a load in flight, or an admission, retry or startup claim.
async fn agent_queue_can_dispatch(inner: &AgentServiceInner, agent_id: &str) -> bool {
    // Read before the load and the session: a hand-off ends only after the load it awaited
    // retired, and a load retires only after it registered its session.
    if inner
        .claimed_queues
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(agent_id)
    {
        return true;
    }
    if inner
        .state
        .lock()
        .await
        .pending_loads
        .contains_key(agent_id)
    {
        return true;
    }
    !matches!(live_session(inner, agent_id).await, LiveSession::Absent)
}

/// Holds the agent's queue after a dispatch failed with no sender to take its row back
/// (upstream `hold`, delivery.ts:759): the next prompt reopens it.
async fn hold_agent_queue(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Vec<PersistedQueuedMessage> {
    note_queue_stop(inner.clone(), agent_id).await;
    mark_agent_queue_held(inner, agent_id)
        .await
        .unwrap_or_else(|error| {
            eprintln!("failed to hold agent queue: agent_id={agent_id} error={error}");
            Vec::new()
        })
}

/// The provider admitted `message_id`: a hand-off still waiting on it is accepted.
async fn note_queued_message_delivered(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    message_id: &str,
    disposition: PromptDisposition,
) {
    let key = direct_message_receipt_key(agent_id, message_id);
    let mut state = inner.state.lock().await;
    state.queue_listeners.remove(&key);
    if let Some(handoff) = state.queued_handoffs.get_mut(&key) {
        handoff.disposition = Some(disposition);
    }
}

async fn persisted_agent_queue(
    inner: &AgentServiceInner,
    agent_id: &str,
) -> Result<Vec<PersistedQueuedMessage>, String> {
    let recipient_id = agent_id.to_owned();
    with_agent_database(inner.paseo_home.clone(), move |database| {
        create_sqlite_agent_message_queue_store(database)
            .list_by_recipient(&recipient_id)
            .map_err(|error| error.to_string())
    })
    .await
}

async fn list_agent_queue(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Result<Vec<PersistedQueuedMessage>, String> {
    let mut items = persisted_agent_queue(&inner, agent_id).await?;
    let state = inner.state.lock().await;
    if state.unpersisted_holds.contains(agent_id) {
        for row in &mut items {
            row.held = true;
            row.urgency = None;
        }
    }
    if !state.settled_queue_rows.is_empty() {
        items.retain(|row| {
            !state
                .settled_queue_rows
                .contains(&(row.recipient_id.clone(), row.id.clone()))
        });
    }
    Ok(items)
}

async fn mark_agent_queue_held(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Result<Vec<PersistedQueuedMessage>, String> {
    let partition = inner.queue_sync.partition(agent_id);
    let mut collection = partition.lock().await;
    inner.state.lock().await.peer_windows.cancel(agent_id);
    let recipient_id = agent_id.to_owned();
    let result = with_agent_database(inner.paseo_home.clone(), move |database| {
        create_sqlite_agent_message_queue_store(database)
            .mark_held(&recipient_id)
            .map_err(|error| error.to_string())
    })
    .await;
    if result.is_err() {
        inner
            .state
            .lock()
            .await
            .unpersisted_holds
            .insert(agent_id.to_owned());
    }
    collection.changed(&inner, agent_id).await;
    note_agent_change(&inner);
    result
}

async fn clear_agent_queue_held(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Result<(), String> {
    let partition = inner.queue_sync.partition(agent_id);
    let mut collection = partition.lock().await;
    let recipient_id = agent_id.to_owned();
    with_agent_database(inner.paseo_home.clone(), move |database| {
        create_sqlite_agent_message_queue_store(database)
            .clear_held(&recipient_id)
            .map_err(|error| error.to_string())
    })
    .await?;
    inner.state.lock().await.unpersisted_holds.remove(agent_id);
    collection.changed(&inner, agent_id).await;
    note_agent_change(&inner);
    Ok(())
}

async fn mark_agent_queue_dispatching(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    ids: Vec<Utf16Text>,
) -> Result<Vec<PersistedQueuedMessage>, String> {
    queue_sync::mutate(&inner, agent_id, move |store, recipient| {
        store.mark_dispatching(recipient, ids, &iso8601_utc_now())
    })
    .await
}

async fn remove_agent_queue_items(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    ids: Vec<Utf16Text>,
) -> Result<(), String> {
    let result = queue_sync::mutate(&inner, agent_id, move |store, recipient| {
        store.remove(recipient, ids)
    })
    .await;
    note_agent_change(&inner);
    result
}

async fn revert_agent_queue_dispatching(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    ids: Vec<Utf16Text>,
) -> Result<(), String> {
    queue_sync::mutate(&inner, agent_id, move |store, recipient| {
        store.revert_dispatching(recipient, ids)
    })
    .await
}

/// Persisted projection of a provider stream event: `(status, persistence session id, error)`.
/// A `None` status keeps the current lifecycle status.
fn stream_event_projection(
    event: &AgentStreamEvent,
) -> Option<(
    Option<paseo_core::agent_storage::AgentStatus>,
    Option<String>,
    Option<String>,
)> {
    match event {
        // Upstream `onStreamThreadStarted` only refreshes session persistence; the session init
        // frame can arrive after a prompt was already dispatched, so it must not mark the agent idle.
        AgentStreamEvent::ThreadStarted { session_id, .. } => {
            Some((None, Some(session_id.clone()), None))
        }
        AgentStreamEvent::TurnStarted { .. } => Some((
            Some(paseo_core::agent_storage::AgentStatus::Running),
            None,
            None,
        )),
        AgentStreamEvent::TurnCompleted { .. } | AgentStreamEvent::TurnCanceled { .. } => Some((
            Some(paseo_core::agent_storage::AgentStatus::Idle),
            None,
            None,
        )),
        AgentStreamEvent::TurnFailed { error, .. } => Some((
            Some(paseo_core::agent_storage::AgentStatus::Error),
            None,
            Some(error.clone()),
        )),
        _ => None,
    }
}

/// Wakes the waits on an agent's state (`wait_for_finish_request`) to re-check it: an agent
/// record or its message queue changed.
fn note_agent_change(inner: &AgentServiceInner) {
    inner
        .agent_changes
        .send_modify(|generation| *generation = generation.wrapping_add(1));
}

async fn broadcast_agent_upsert(
    inner: Arc<AgentServiceInner>,
    record: StoredAgentRecord,
    only_subscription: Option<String>,
) {
    note_agent_change(&inner);
    work::sync(&inner).await;
    let placement = placement_for_record(inner.clone(), &record)
        .await
        .unwrap_or_default();
    let snapshot = snapshot_from_record_live(inner.clone(), &record).await;
    if only_subscription.is_none() {
        executions::publish_update(&inner, &record, &snapshot).await;
    }
    broadcast_directory_update(
        &inner,
        &record.id,
        only_subscription,
        Some(&snapshot),
        placement.as_ref(),
    )
    .await;
}

async fn broadcast_directory_update(
    inner: &AgentServiceInner,
    agent_id: &str,
    only_subscription: Option<String>,
    current: Option<&AgentSnapshot>,
    placement: Option<&AgentPlacement>,
) {
    let _publication = inner.directory_publication.lock().await;
    let deliveries: Vec<(OutboundSender, String)> = {
        let mut agents = inner.workspace_updates.directory_sync().agents.lock().await;
        let mut state = inner.state.lock().await;
        let active = current.is_some_and(|agent| {
            agent.internal != Some(true) && agent.archived_at.as_value().is_none()
        }) && placement.is_some_and(|(_, active)| *active);
        let placement = placement.map(|(placement, _)| placement);
        let sequence = match (current, placement) {
            (Some(agent), Some(WorkspacePlacement { project, .. })) if active => {
                agents.replace(&AgentDirectoryResponseEntry {
                    agent: agent.clone(),
                    project: project.clone().into(),
                    search_score: None,
                    search_matches: None,
                    sync_seq: None,
                })
            }
            _ => agents.published_removal(agent_id),
        };
        // A directory read can version a row ahead of its broadcast. If another
        // frame overtook it, assign a fresh cursor in the journal as well.
        let sequence = if state.subscribers.values().any(|subscriber| {
            subscriber.last_sequence > sequence
                || (current.is_none() && subscriber.last_sequence == sequence)
        }) {
            agents.republish(agent_id)
        } else {
            sequence
        };
        let mut deliveries = Vec::new();
        for (subscription_id, subscriber) in state.subscribers.iter_mut() {
            if only_subscription
                .as_ref()
                .is_some_and(|only| only.as_str() != subscription_id.as_str())
            {
                continue;
            }
            let generation = subscriber.sync_generation.clone();
            if generation.is_some() {
                if subscriber.last_sequence == sequence {
                    continue;
                }
                subscriber.last_sequence = sequence;
            }
            let seq = generation.as_ref().map(|_| sequence);
            let payload = if let Some(snapshot) = current
                && (generation.is_none() || active)
                && subscriber_accepts(&subscriber.filter, snapshot, placement)
            {
                AgentUpdatePayload::Upsert {
                    subscription_id: Some(subscriber.response_id.clone()),
                    agent: Box::new(snapshot.clone()),
                    project: match placement.and_then(|placement| placement.project.as_ref()) {
                        Some(project) => OptionalNullable::Value(project.clone()),
                        None => OptionalNullable::Null,
                    },
                    generation,
                    seq,
                }
            } else {
                AgentUpdatePayload::Remove {
                    subscription_id: Some(subscriber.response_id.clone()),
                    agent_id: agent_id.to_owned(),
                    generation,
                    seq,
                }
            };
            let update = PendingAgentUpdate {
                seq,
                agent_id: agent_id.to_owned(),
                deleted: current.is_none(),
                updated_at: match &payload {
                    AgentUpdatePayload::Upsert { agent, .. } => Some(agent.updated_at.clone()),
                    _ => None,
                },
                frame: agent_update_frame(payload),
            };
            match subscriber.bootstrap.as_mut() {
                Some(pending) => {
                    // Latest per agent, in first-buffered order (upstream `Map.set`).
                    match pending
                        .iter_mut()
                        .find(|pending| pending.agent_id == update.agent_id)
                    {
                        Some(existing) => *existing = update,
                        None => pending.push(update),
                    }
                }
                None if update.track(&mut subscriber.delivered) => {
                    deliveries.push((subscriber.updates.clone(), update.frame))
                }
                None => {}
            }
        }
        deliveries
    };
    for (outbound, frame) in deliveries {
        outbound.send_text(frame).await;
    }
}

fn agent_update_frame(payload: AgentUpdatePayload) -> String {
    paseo_protocol::encode_ws_outbound(&paseo_protocol::WSOutboundMessage::Session {
        message: SessionOutboundMessage::AgentUpdate {
            payload: Box::new(payload),
        },
    })
    .expect("protocol outbound values serialize")
}

/// Ends a directory subscription's bootstrap once its `fetch_agents_response` is sent: the
/// updates held back meanwhile follow the response, except upserts older than the agent's
/// snapshot entry (upstream `flushBootstrapped`, agent-updates-service.ts). Updates arriving
/// while a batch is sent are held back too, and the subscription goes live only once nothing is
/// pending, so a later update never overtakes a held-back one.
async fn flush_agent_subscriber_bootstrap(
    inner: &AgentServiceInner,
    subscription_id: &str,
    snapshot_updated_at: &HashMap<String, String>,
    complete: bool,
) {
    let mut delivered = complete.then(|| snapshot_updated_at.keys().cloned().collect());
    loop {
        let (outbound, mut pending) = {
            let mut state = inner.state.lock().await;
            let Some(subscriber) = state.subscribers.get_mut(subscription_id) else {
                return;
            };
            let Some(pending) = subscriber.bootstrap.as_mut() else {
                return;
            };
            if pending.is_empty() {
                subscriber.bootstrap = None;
                subscriber.delivered = delivered;
                return;
            }
            (subscriber.updates.clone(), std::mem::take(pending))
        };
        // Stable sort preserves insertion order for unsequenced subscriptions.
        pending.sort_by_key(|update| update.seq);
        for update in pending {
            // Upstream compares `Date.parse` values; both sides are the agent record's own
            // ISO-8601 `updatedAt`, which orders the same as text (as the directory sort does).
            if let Some(at) = &update.updated_at
                && snapshot_updated_at
                    .get(&update.agent_id)
                    .is_some_and(|snapshot| at < snapshot)
            {
                continue;
            }
            if update.track(&mut delivered) {
                outbound.send_text(update.frame).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION_ID: &str = "00000000-0000-4000-8000-000000000001";

    fn record_with_persistence(session_id: Option<&str>) -> StoredAgentRecord {
        let mut record = StoredAgentRecord::minimal(
            "agent-resume-test".to_owned(),
            "claude",
            "/tmp".to_owned(),
            "2026-01-01T00:00:00.000Z".to_owned(),
        );
        if let Some(session_id) = session_id {
            record.persistence = StoredOptionalNullable::Value(
                paseo_core::agent_storage::AgentPersistenceHandle::new("claude", session_id),
            );
        }
        record
    }

    #[test]
    fn focused_agent_selection_requires_matching_cwd_and_prefers_runtime() {
        let mut record = StoredAgentRecord::minimal(
            "agent-selection-test".to_owned(),
            "claude",
            "/tmp/repo".to_owned(),
            "2026-01-01T00:00:00.000Z".to_owned(),
        );
        record.config = StoredOptionalNullable::Value(SerializableAgentConfig {
            model: StoredOptionalNullable::Value("claude-sonnet-5-5".into()),
            thinking_option_id: StoredOptionalNullable::Value("low".into()),
            ..Default::default()
        });
        record.runtime_info = Some(paseo_core::agent_storage::AgentRuntimeInfo {
            provider: "claude".into(),
            session_id: StoredRequiredNullable::value("session-1".into()),
            model: StoredOptionalNullable::Value("claude-opus-5-5".into()),
            thinking_option_id: StoredOptionalNullable::Missing,
            mode_id: StoredOptionalNullable::Missing,
            extra: None,
        });

        assert_eq!(
            focused_agent_selection(Some(&record), "/tmp/repo"),
            Some(super::super::structured_generation::GenerationSelection {
                provider: "claude".into(),
                model: Some("claude-opus-5-5".into()),
                thinking_option_id: Some("low".into()),
            })
        );
        assert!(focused_agent_selection(Some(&record), "/tmp/other").is_none());
        assert!(focused_agent_selection(None, "/tmp/repo").is_none());
    }

    #[tokio::test]
    async fn agent_worktree_naming_receives_the_connection_focused_selection() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let service = AgentService {
            inner: inner.clone(),
        };
        let cwd = home.path().join("worktree");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_owned();
        let mut record =
            placed_agent_record(&inner, "focused-agent", &cwd, "2026-01-01T00:00:00.000Z");
        let workspace_id = record.workspace_id.clone().unwrap();
        record.config = StoredOptionalNullable::Value(SerializableAgentConfig {
            model: StoredOptionalNullable::Value("claude-sonnet-5-5".into()),
            thinking_option_id: StoredOptionalNullable::Value("low".into()),
            ..Default::default()
        });
        record.runtime_info = Some(paseo_core::agent_storage::AgentRuntimeInfo {
            provider: "claude".into(),
            session_id: StoredRequiredNullable::value("session-1".into()),
            model: StoredOptionalNullable::Value("claude-opus-5-5".into()),
            thinking_option_id: StoredOptionalNullable::Missing,
            mode_id: StoredOptionalNullable::Missing,
            extra: None,
        });
        inner.storage.upsert(record).unwrap();

        let (selection_tx, mut selection_rx) = mpsc::unbounded_channel();
        inner
            .workspace_updates
            .set_naming_launch(Box::new(move |_cwd, _env, selection| {
                let tx = selection_tx.clone();
                Box::pin(async move {
                    let _ = tx.send(selection);
                    Err("captured selection".to_owned())
                })
            }));

        let connection = test_connection(1);
        connection.ctx.set_heartbeat_for_test(
            serde_json::from_value(json!({
                "deviceType":"web", "focusedAgentId":"focused-agent",
                "lastActivityAt":"2026-01-01T00:00:00.000Z", "appVisible":true
            }))
            .unwrap(),
        );
        let fields: paseo_protocol::AgentCreateFields = serde_json::from_value(json!({
            "config":{"provider":"claude","cwd":cwd},
            "initialPrompt":"Fix the settings panel"
        }))
        .unwrap();
        let seed = super::super::workspace::naming::Seed::agent(&fields, &[], None);
        service
            .schedule_agent_worktree_naming(Some(&connection.ctx), &workspace_id, &cwd, seed)
            .await;
        let selection =
            tokio::time::timeout(std::time::Duration::from_secs(5), selection_rx.recv())
                .await
                .expect("naming launch resolves within the timeout")
                .flatten();
        assert_eq!(
            selection,
            Some(super::super::structured_generation::GenerationSelection {
                provider: "claude".into(),
                model: Some("claude-opus-5-5".into()),
                thinking_option_id: Some("low".into()),
            })
        );
    }

    #[test]
    fn steer_awaits_run_start_only_when_dispatch_opens_a_turn() {
        let steer = DirectDelivery::Client(AgentActiveTurnBehavior::Steer);
        assert!(awaits_run_start(
            steer,
            DirectPromptDisposition::TurnStarted
        ));
        assert!(!awaits_run_start(steer, DirectPromptDisposition::Steered));
        assert!(!awaits_run_start(
            DirectDelivery::RestartRecovery,
            DirectPromptDisposition::TurnStarted
        ));
        assert!(awaits_run_start(
            DirectDelivery::Background,
            DirectPromptDisposition::TurnStarted
        ));
    }

    #[tokio::test]
    async fn merged_steer_run_start_resolves_pending_prompt_waiter() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let agent_id = LIFECYCLE_AGENT;
        {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(agent_id.to_owned()).or_default();
            live.active_turn = Some(AgentActiveTurn {
                turn_id: "interrupted-turn".to_owned(),
                started_at: RequiredNullable::value("2026-01-01T00:00:00.000Z".to_owned()),
            });
            live.pending_turn_ids.push_back("prompt-a".to_owned());
        }
        assert_eq!(
            steered_run_turn(&inner, agent_id).await.as_deref(),
            Some("prompt-a"),
            "a steer must join the pending replacement prompt, not the stale active turn"
        );
        let waiter = {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(agent_id.to_owned()).or_default();
            live.steer_origins
                .insert("steer-b".to_owned(), "prompt-a".to_owned());
            live.run_start_waiters.register("prompt-a".to_owned())
        };
        let mut event = AgentStreamEvent::TurnStarted {
            provider: "claude".to_owned(),
            turn_id: Some("steer-b".to_owned()),
        };
        update_live_agent_state(
            inner.clone(),
            agent_id,
            &mut event,
            "2026-01-01T00:00:00.000Z",
            None,
        )
        .await;
        assert_eq!(
            run_start::wait_for_run_start(
                waiter,
                "claude",
                agent_id,
                std::time::Duration::from_secs(1)
            )
            .await,
            Ok(())
        );
        {
            let state = inner.state.lock().await;
            assert!(
                state
                    .live
                    .get(agent_id)
                    .is_some_and(|live| live.pending_turn_ids.is_empty())
            );
        }

        // A merged run that completes without TurnStarted still settles the prompt it consumed.
        let waiter = {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(agent_id.to_owned()).or_default();
            live.pending_turn_ids.clear();
            live.steer_origins.clear();
            live.pending_turn_ids.push_back("prompt-a2".to_owned());
            live.steer_origins
                .insert("steer-b2".to_owned(), "prompt-a2".to_owned());
            live.run_start_waiters.register("prompt-a2".to_owned())
        };
        let event = AgentStreamEvent::TurnCompleted {
            provider: "claude".to_owned(),
            turn_id: Some("steer-b2".to_owned()),
            usage: None,
            metrics: None,
        };
        messaging::settle_turn(&inner, agent_id, &event, false).await;
        assert_eq!(
            run_start::wait_for_run_start(
                waiter,
                "claude",
                agent_id,
                std::time::Duration::from_secs(1)
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn terminal_completion_settles_in_flight_queue_delivery_once() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        enqueue_test_message(&inner, "queued-successor").await;
        let ids = vec![Utf16Text::from("queued-successor")];
        let rows = mark_agent_queue_dispatching(inner.clone(), LIFECYCLE_AGENT, ids)
            .await
            .expect("mark the queued row dispatching");
        let started = {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(LIFECYCLE_AGENT.to_owned()).or_default();
            live.run_start_waiters
                .register_queued("turn-a".to_owned(), 0)
        };
        let message_ids = rows.iter().map(|item| item.id.lossy().to_owned()).collect();
        let batch = Arc::new(Mutex::new(Some(QueuedDispatchDelivery {
            items: rows,
            disposition: PromptDisposition::TurnStarted,
            stop_generation: 0,
        })));
        {
            let mut state = inner.state.lock().await;
            state.queued_dispatches_in_flight.insert(
                LIFECYCLE_AGENT.to_owned(),
                QueuedDispatchInFlight {
                    turn_id: "turn-a".to_owned(),
                    message_ids,
                    batch: batch.clone(),
                },
            );
            state
                .live
                .get_mut(LIFECYCLE_AGENT)
                .expect("live agent")
                .run_start_waiters
                .completed(Some("turn-a"));
        }

        complete_in_flight_queued_dispatch(&inner, LIFECYCLE_AGENT, &["turn-a".to_owned()]).await;
        assert!(
            batch.lock().await.is_none(),
            "the actor takes the delivery on the terminal event"
        );
        assert!(
            inner
                .state
                .lock()
                .await
                .queued_dispatches_in_flight
                .is_empty(),
            "the terminal event releases the recipient's dispatch"
        );
        assert!(
            queued_message_ids(&inner).await.is_empty(),
            "the delivered row leaves the queue before the turn-end flush"
        );

        // The spawned start watcher waking after the actor settled the delivery must not
        // record it or release the dispatch again.
        settle_queued_dispatch_start(
            Arc::downgrade(&inner),
            LIFECYCLE_AGENT,
            "turn-a".to_owned(),
            batch,
            started,
        )
        .await;
        assert!(queued_message_ids(&inner).await.is_empty());
        assert!(
            inner
                .state
                .lock()
                .await
                .queued_dispatches_in_flight
                .is_empty()
        );
    }

    fn test_fake_claude_binary() -> Option<PathBuf> {
        let name = format!("paseo-agent-fake-claude{}", std::env::consts::EXE_SUFFIX);
        let profile = std::env::current_exe().ok().and_then(|path| {
            path.ancestors()
                .find(|dir| dir.ends_with("debug") || dir.ends_with("release"))
                .map(|dir| dir.join(&name))
        });
        let target = std::env::var_os("CARGO_MANIFEST_DIR")
            .map(|dir| PathBuf::from(dir).join("../../target/debug").join(&name));
        let found = profile
            .into_iter()
            .chain(target)
            .find(|path| path.is_file());
        assert!(
            found.is_some(),
            "missing {name}; build it with: mbx build -p paseo-agent --bins"
        );
        found
    }

    fn recorded_stdin_frames(record_dir: &std::path::Path) -> Vec<Value> {
        let Ok(text) = std::fs::read_to_string(record_dir.join("stdin.jsonl")) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    /// A Stop acts on the run state the actor sees instead of pre-reading received events:
    /// with a follow-up queued behind the running turn, it holds the queue so the follow-up
    /// stays queued instead of being dispatched (#672).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_holds_queued_follow_up_without_pre_reading_received_completion() {
        let Some(fake_claude) = test_fake_claude_binary() else {
            eprintln!(
                "skipping stop_holds_queued_follow_up_without_pre_reading_received_completion: missing paseo-agent-fake-claude; build it with: mbx build -p paseo-agent --bin paseo-agent-fake-claude --locked"
            );
            return;
        };
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        store_idle_agent_with_a_previous_reply(&inner).await;
        enqueue_test_message(&inner, "queued-follow-up").await;
        let record_dir = home.path().join("fake-record");
        let mut env = BTreeMap::new();
        env.insert("PASEO_FAKE_CLAUDE_SCRIPT".to_owned(), "stream".to_owned());
        env.insert(
            "PASEO_FAKE_CLAUDE_RECORD_DIR".to_owned(),
            record_dir.to_string_lossy().into_owned(),
        );
        env.insert(
            "CLAUDE_CONFIG_DIR".to_owned(),
            home.path()
                .join("fake-claude")
                .to_string_lossy()
                .into_owned(),
        );
        let options = paseo_agent::ClaudeSessionOptions {
            cwd: home.path().to_path_buf(),
            env,
            ..Default::default()
        };
        let spec = ClaudeCliLauncher::new(fake_claude)
            .build_spec(&options)
            .expect("build the fake Claude command");
        let mut session = bounded(ClaudeAgentSession::start(spec))
            .await
            .expect("start fake claude");
        let turn_id = bounded(session.send_prompt("turn a"))
            .await
            .expect("send the turn");
        {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(LIFECYCLE_AGENT.to_owned()).or_default();
            live.pending_turn_ids.push_back(turn_id.clone());
            live.active_turn = Some(paseo_protocol::AgentActiveTurn {
                turn_id: turn_id.clone(),
                started_at: RequiredNullable::value("2026-01-01T00:00:00.000Z".to_owned()),
            });
        }
        bounded(async {
            loop {
                if matches!(session.process_state(), ClaudeProcessState::Ready { .. })
                    && session.received_event_count() > 0
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            session.received_event_count() > 0,
            "the completed turn's events are already received"
        );

        let (_command_sender, mut commands) = mpsc::channel(4);
        let (respond, response) = oneshot::channel();
        let mut session = ProviderSession::wrap_claude("claude", session);
        handle_session_command(
            inner.clone(),
            LIFECYCLE_AGENT,
            &mut session,
            SessionCommand::Interrupt { respond },
            &mut commands,
        )
        .await;
        bounded(response)
            .await
            .expect("interrupt response")
            .expect("interrupt result");
        while let Some(event) = session.try_next_event() {
            let outcome = process_session_event(
                &Arc::downgrade(&inner),
                LIFECYCLE_AGENT,
                &mut session,
                event,
                &mut plugin_policy::PermissionGate::default(),
                &mut commands,
            )
            .await;
            assert_eq!(outcome, SessionEventOutcome::Continue);
        }
        let rows = list_agent_queue(inner.clone(), LIFECYCLE_AGENT)
            .await
            .expect("list the queue");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].id.lossy(), "queued-follow-up");
        assert_eq!(rows[0].state, QueuedMessageState::Queued);
        assert!(rows[0].held, "the Stop must hold the queued follow-up");
        let user_frames = recorded_stdin_frames(&record_dir)
            .into_iter()
            .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("user"))
            .collect::<Vec<_>>();
        assert_eq!(
            user_frames.len(),
            1,
            "the queued follow-up must not reach Claude: {user_frames:?}"
        );
        let _ = session.close().await;
    }

    #[tokio::test]
    async fn unnamed_turn_completion_resolves_only_its_own_start_waiter() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let agent_id = LIFECYCLE_AGENT;
        let (first, second) = {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(agent_id.to_owned()).or_default();
            live.pending_turn_ids.push_back("turn-a".to_owned());
            live.pending_turn_ids.push_back("turn-b".to_owned());
            (
                live.run_start_waiters.register("turn-a".to_owned()),
                live.run_start_waiters.register("turn-b".to_owned()),
            )
        };
        handle_session_event(
            inner.clone(),
            agent_id,
            AgentStreamEvent::TurnCompleted {
                provider: "claude".to_owned(),
                turn_id: None,
                usage: None,
                metrics: None,
            },
            false,
        )
        .await;
        assert_eq!(
            run_start::wait_for_run_start(
                first,
                "claude",
                agent_id,
                std::time::Duration::from_secs(1)
            )
            .await,
            Ok(())
        );
        {
            let state = inner.state.lock().await;
            let live = state.live.get(agent_id).expect("live agent");
            assert_eq!(
                live.run_start_waiters.pending_turns(),
                ["turn-b"],
                "a second waiter must stay unresolved for the same completed event"
            );
        }
        drop(second);
    }

    #[tokio::test]
    async fn interrupted_pending_prompt_does_not_take_steer_or_start_replacement_run() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let agent_id = LIFECYCLE_AGENT;
        let replaced = {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(agent_id.to_owned()).or_default();
            live.pending_turn_ids.push_back("prompt-a".to_owned());
            live.run_start_waiters.register("prompt-a".to_owned())
        };
        note_interrupting_send(&inner, agent_id, vec!["prompt-a".to_owned()]).await;
        {
            let state = inner.state.lock().await;
            let live = state.live.get(agent_id).expect("live agent");
            assert!(
                live.pending_turn_ids.is_empty(),
                "the withdrawn prompt must leave the pending queue"
            );
        }
        let replacement = {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(agent_id.to_owned()).or_default();
            live.pending_turn_ids.push_back("prompt-c".to_owned());
            live.run_start_waiters.register("prompt-c".to_owned())
        };
        assert_eq!(
            run_start::wait_for_run_start(
                replaced,
                "claude",
                agent_id,
                std::time::Duration::from_secs(1)
            )
            .await,
            Err(format!("Agent {agent_id} run finished before starting"))
        );
        assert_eq!(
            steered_run_turn(&inner, agent_id).await.as_deref(),
            Some("prompt-c"),
            "a steer must join the interrupting replacement, not the prompt it replaced"
        );
        {
            let mut state = inner.state.lock().await;
            let live = state.live.entry(agent_id.to_owned()).or_default();
            live.steer_origins
                .insert("steer-b".to_owned(), "prompt-c".to_owned());
        }

        // A late cancellation naming the withdrawn prompt must leave the replacement pending
        // and its waiter open.
        handle_session_event(
            inner.clone(),
            agent_id,
            AgentStreamEvent::TurnCanceled {
                provider: "claude".to_owned(),
                turn_id: Some("prompt-a".to_owned()),
                reason: "Turn interrupted".to_owned(),
            },
            false,
        )
        .await;
        {
            let state = inner.state.lock().await;
            let live = state.live.get(agent_id).expect("live agent");
            assert_eq!(live.pending_turn_ids, ["prompt-c"]);
        }

        let mut event = AgentStreamEvent::TurnStarted {
            provider: "claude".to_owned(),
            turn_id: Some("steer-b".to_owned()),
        };
        update_live_agent_state(
            inner.clone(),
            agent_id,
            &mut event,
            "2026-01-01T00:00:00.000Z",
            None,
        )
        .await;
        assert_eq!(
            run_start::wait_for_run_start(
                replacement,
                "claude",
                agent_id,
                std::time::Duration::from_secs(1)
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn initial_prompt_started_only_when_run_start_wait_succeeds() {
        let mut waiters = run_start::RunStartWaiters::default();
        let started = waiters.register("turn-1".to_owned());
        let mut prompt_started = true;
        waiters.started(Some("turn-1"));
        assert_eq!(
            wait_for_initial_prompt_start(&mut prompt_started, Some(started), "agent-1").await,
            Ok(())
        );
        assert!(prompt_started);

        let started = waiters.register("turn-2".to_owned());
        let mut prompt_started = true;
        waiters.rejected("turn-2", "provider rejected the turn".to_owned());
        assert_eq!(
            wait_for_initial_prompt_start(&mut prompt_started, Some(started), "agent-1").await,
            Err("provider rejected the turn".to_owned())
        );
        assert!(
            !prompt_started,
            "a failed start wait must not publish PromptStarted"
        );

        let mut prompt_started = true;
        assert_eq!(
            wait_for_initial_prompt_start(&mut prompt_started, None, "agent-1").await,
            Ok(())
        );
        assert!(prompt_started);
    }

    #[tokio::test]
    async fn missing_conversation_ends_submitted_successors_and_wakes_finish_waiters() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let id = "agent-resume-test";
        inner
            .storage
            .upsert(record_with_persistence(Some(SESSION_ID)))
            .unwrap();
        let (_, actor) = register_fake_session(&inner, id).await;
        note_queued_successor_dispatch(inner.clone(), id, "next".to_owned()).await;
        let event = AgentStreamEvent::TurnFailed {
            provider: "claude".to_owned(),
            turn_id: Some("first".to_owned()),
            error: format!("No conversation found with session ID: {SESSION_ID}"),
            code: Some("error_during_execution".to_owned()),
            diagnostic: None,
        };
        assert!(invalidate_missing_resumed_conversation(inner.clone(), id, &event).await);
        handle_session_event(inner.clone(), id, event, false).await;
        assert_eq!(
            inner.storage.get(id).unwrap().unwrap().last_status,
            paseo_core::agent_storage::AgentStatus::Error
        );

        let changes = inner.agent_changes.subscribe();
        actor.stop(&inner, id).await;
        assert!(changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn missing_conversation_fails_run_start_waiter_with_provider_error() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let id = "agent-resume-test";
        inner
            .storage
            .upsert(record_with_persistence(Some(SESSION_ID)))
            .unwrap();
        let (_, actor) = register_fake_session(&inner, id).await;
        let started = {
            let mut state = inner.state.lock().await;
            state
                .live
                .get_mut(id)
                .unwrap()
                .run_start_waiters
                .register("first".to_owned())
        };
        let error = format!("No conversation found with session ID: {SESSION_ID}");
        let event = AgentStreamEvent::TurnFailed {
            provider: "claude".to_owned(),
            turn_id: Some("first".to_owned()),
            error: error.clone(),
            code: Some("error_during_execution".to_owned()),
            diagnostic: None,
        };
        assert!(invalidate_missing_resumed_conversation(inner.clone(), id, &event).await);
        assert_eq!(
            run_start::wait_for_run_start(started, "claude", id, std::time::Duration::from_secs(1))
                .await,
            Err(error)
        );
        actor.stop(&inner, id).await;
    }

    #[test]
    fn missing_resumed_conversation_matches_only_the_resumed_session() {
        let error = format!("No conversation found with session ID: {SESSION_ID}");
        assert_eq!(
            missing_resumed_conversation_error(&error, SESSION_ID),
            Some(error.as_str())
        );
        let joined = format!("rate limit exceeded\n  {error}  ");
        assert_eq!(
            missing_resumed_conversation_error(&joined, SESSION_ID),
            Some(error.as_str())
        );
        assert_eq!(
            missing_resumed_conversation_error(&error, "another-session"),
            None
        );
        assert_eq!(
            missing_resumed_conversation_error("permission denied", SESSION_ID),
            None
        );
    }

    #[test]
    fn stored_resume_session_id_requires_a_claude_handle() {
        assert_eq!(
            stored_resume_session_id(&record_with_persistence(Some(SESSION_ID))).as_deref(),
            Some(SESSION_ID)
        );
        assert_eq!(
            stored_resume_session_id(&record_with_persistence(None)),
            None
        );
        assert_eq!(
            stored_resume_session_id(&record_with_persistence(Some("  "))),
            None
        );
        let mut other_provider = record_with_persistence(None);
        other_provider.persistence = StoredOptionalNullable::Value(
            paseo_core::agent_storage::AgentPersistenceHandle::new("codex", SESSION_ID),
        );
        assert_eq!(stored_resume_session_id(&other_provider), None);
    }

    #[test]
    fn resume_failure_reason_classifies_start_errors() {
        let exited = ClaudeError::UnexpectedExit {
            code: Some(1),
            signal: None,
            stderr_tail: String::new(),
            message: "Claude exited".to_owned(),
        };
        assert_eq!(
            AgentResumeFailureReason::from_start_error(&exited),
            AgentResumeFailureReason::ClaudeExited
        );
        let closed = ClaudeError::Control(ClaudeControlError::ChannelClosed {
            request_id: "req-init".to_owned(),
            reason: "Claude exited before initialize completed (code: 7, signal: none)".to_owned(),
        });
        assert_eq!(
            AgentResumeFailureReason::from_start_error(&closed),
            AgentResumeFailureReason::ClaudeExited
        );
        let missing = ClaudeError::ExecutableNotFound {
            program: "claude".to_owned(),
        };
        assert_eq!(
            AgentResumeFailureReason::from_start_error(&missing),
            AgentResumeFailureReason::ClaudeCliUnavailable
        );
        let error = AgentResumeError::new(AgentResumeFailureReason::ClaudeExited, "boom");
        assert_eq!(error.client_message(), "Failed to resume agent: boom");
    }

    pub(super) const LIFECYCLE_AGENT: &str = "agent-lifecycle-test";
    const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    pub(super) async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(TEST_TIMEOUT, future)
            .await
            .expect("test operation timed out")
    }

    pub(super) fn test_inner(home: &Path, resume: AgentResumer) -> Arc<AgentServiceInner> {
        let registries = SharedRegistries::new(home);
        let git = crate::services::git::GitRuntimeService::new(
            home.to_path_buf(),
            std::path::PathBuf::from("gh"),
            std::time::Duration::from_secs(5),
            Arc::default(),
        );
        let workspace_updates =
            crate::services::workspace::WorkspaceService::new(home.to_path_buf(), &registries, git)
                .update_publisher();
        Arc::new(AgentServiceInner {
            daemon_config: None,
            usage: None,
            attention: Default::default(),
            storage: workspace_updates.agent_storage(),
            projects: registries.projects.clone(),
            workspaces: registries.workspaces.clone(),
            workspace_updates,
            paseo_home: home.to_path_buf(),
            claude_executable: None,
            directory_publication: Mutex::new(()),
            state: Mutex::new(AgentServiceState::default()),
            sessions: Mutex::new(HashMap::new()),
            resume,
            next_session_generation: AtomicU64::new(1),
            idle_cleanup: Default::default(),
            agent_changes: watch::channel(0).0,
            paseo_mcp: Default::default(),
            account_usage: Default::default(),
            finish_store: Default::default(),
            work_changes: Default::default(),
            schedules: Default::default(),
            claimed_queues: std::sync::Mutex::default(),
            queue_sync: Default::default(),
            claude_discovery: Default::default(),
            claude_versions: Default::default(),
            availability: Default::default(),
            snapshots: Default::default(),
            instances: provider_instances::ProviderInstances::new(home),
            executions: Default::default(),
            plugin: std::sync::OnceLock::new(),
            creations: std::sync::Mutex::default(),
            interrupt_session_timeout_ms: AtomicU64::new(
                u64::try_from(INTERRUPT_SESSION_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
            ),
            before_cancel_withdrawn_turns: std::sync::Mutex::default(),
            subscription_hooks: SubscriptionTestHooks::default(),
        })
    }

    #[test]
    fn claude_launch_options_policy_round_trip_and_fallback() {
        let config = serde_json::from_value(json!({
            "provider":"claude", "cwd":"/tmp",
            "toolPolicy":{"preapproved":[{"kind":"tool","name":"Read"},{"kind":"mcp","server":"docs","tool":"search"}],
                          "unmatched":"deny","denyMessage":"   "}
        })).unwrap();
        let stored = serializable_config(&config).unwrap();
        let mut policy = stored.tool_policy.as_option().unwrap().clone();
        for name in ["Read", "mcp__docs__search"] {
            assert!(matches!(
                tool_policy_response(&policy, name, None),
                Some(AgentPermissionResponsePayload::Allow { .. })
            ));
        }
        assert!(
            matches!(tool_policy_response(&policy,"mcp__other__search", None), Some(AgentPermissionResponsePayload::Deny {message:Some(m), ..}) if m.starts_with("This request was refused automatically"))
        );
        assert_eq!(
            provider_tool_policy(&policy),
            Some(json!({
                "preapproved": [{"kind": "mcp", "server": "docs", "tool": "search"}],
                "unmatched": "deny",
            }))
        );
        // A provider that names the MCP tool itself is not matched by name.
        let mcp = |server: &str| paseo_protocol::McpToolIdentity {
            server: server.into(),
            tool: "search".into(),
        };
        for (name, server, allowed) in [
            ("Search docs", "docs", true),
            ("mcp__docs__search", "other", false),
            ("Read", "other", false),
        ] {
            let response = tool_policy_response(&policy, name, Some(&mcp(server)));
            assert_eq!(
                matches!(response, Some(AgentPermissionResponsePayload::Allow { .. })),
                allowed,
                "{name}"
            );
        }
        policy.unmatched = None;
        assert!(tool_policy_response(&policy, "Write", None).is_none());
        policy.unmatched = Some(paseo_core::agent_storage::UnmatchedToolPolicy::Ask);
        assert!(tool_policy_response(&policy, "Write", None).is_none());
    }

    #[tokio::test]
    async fn claude_launch_options_reject_empty_command() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        for command in [
            vec![],
            vec![String::new()],
            vec!["wrapper".into(), String::new()],
        ] {
            let provider = paseo_core::config::ProviderOverride {
                command: Some(command),
                ..Default::default()
            };
            assert!(resolve_claude_launch(&inner, &provider, None).is_err());
        }
    }

    #[tokio::test]
    async fn teardown_aborts_creations_past_the_grace_and_refuses_new_ones() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let service = AgentService {
            inner: test_inner(home.path(), default_agent_resumer()),
        };
        let (alive, aborted) = oneshot::channel::<()>();
        service
            .inner
            .creations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tasks
            .spawn(async move {
                let _alive = alive;
                std::future::pending::<()>().await;
            });

        bounded(service.finish_creations(std::time::Duration::from_millis(20))).await;

        // The stuck creation was aborted (its sender dropped) before teardown went on.
        assert!(aborted.await.is_err());
        let creations = service
            .inner
            .creations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(creations.closed);
        assert!(creations.tasks.is_empty());
    }

    /// A session registered the way `spawn_session_monitor` registers one, whose actor the
    /// test drives by hand.
    pub(super) struct FakeSession {
        pub(super) commands: mpsc::Receiver<SessionCommand>,
        generation: u64,
        torn_down: watch::Sender<bool>,
    }

    impl FakeSession {
        /// The actor stops taking commands, then finishes its teardown.
        pub(super) async fn stop(self, inner: &AgentServiceInner, agent_id: &str) {
            drop(self.commands);
            remove_session_handle(inner, agent_id, self.generation).await;
            let _ = self.torn_down.send(true);
        }
    }

    pub(super) async fn register_fake_session(
        inner: &AgentServiceInner,
        agent_id: &str,
    ) -> (mpsc::Sender<SessionCommand>, FakeSession) {
        let (commands, receiver) = mpsc::channel(8);
        let generation = inner
            .next_session_generation
            .fetch_add(1, Ordering::Relaxed);
        let (torn_down, torn_down_receiver) = watch::channel(false);
        inner.state.lock().await.live.insert(
            agent_id.to_owned(),
            LiveAgentState {
                session_generation: generation,
                ..LiveAgentState::default()
            },
        );
        inner.sessions.lock().await.insert(
            agent_id.to_owned(),
            AgentSessionHandle {
                idle: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                uses_daemon_login: false,
                commands: commands.clone(),
                join: tokio::spawn(async {}),
                generation,
                torn_down: torn_down_receiver,
            },
        );
        (
            commands,
            FakeSession {
                commands: receiver,
                generation,
                torn_down,
            },
        )
    }

    /// A resumer whose every launch is counted and waits for the test to finish it.
    fn gated_resumer(
        launches: Arc<std::sync::atomic::AtomicUsize>,
        launched: mpsc::UnboundedSender<oneshot::Sender<AgentLoadOutcome>>,
    ) -> AgentResumer {
        Arc::new(move |_inner, _agent_id| {
            let launches = launches.clone();
            let launched = launched.clone();
            Box::pin(async move {
                launches.fetch_add(1, Ordering::SeqCst);
                let (finish, finished) = oneshot::channel();
                launched.send(finish).expect("test receives launches");
                finished.await.expect("test finishes every launch")
            })
        })
    }

    fn spawn_ensure(
        inner: &Arc<AgentServiceInner>,
    ) -> JoinHandle<Result<mpsc::Sender<SessionCommand>, AgentResumeError>> {
        let inner = inner.clone();
        tokio::spawn(async move { ensure_agent_session(inner, LIFECYCLE_AGENT).await })
    }

    /// Waits until the agent's load in flight has `receivers` callers waiting on it.
    async fn wait_for_load_waiters(inner: &AgentServiceInner, receivers: usize) {
        bounded(async {
            loop {
                if inner
                    .state
                    .lock()
                    .await
                    .pending_loads
                    .get(LIFECYCLE_AGENT)
                    .is_some_and(|pending| pending.receiver_count() == receivers)
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn sends_and_refreshes_share_the_live_actors_pending_restart() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let (commands, mut actor) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        let first = join_agent_load(
            inner.clone(),
            LIFECYCLE_AGENT,
            LoadIntent::Refresh(commands.clone()),
        )
        .await;
        let Some(SessionCommand::Refresh { respond }) = bounded(actor.commands.recv()).await else {
            panic!("expected the live actor to receive refresh");
        };
        let send = spawn_ensure(&inner);
        let second = join_agent_load(
            inner.clone(),
            LIFECYCLE_AGENT,
            LoadIntent::Refresh(commands.clone()),
        )
        .await;
        wait_for_load_waiters(&inner, 3).await;
        respond.send(Ok(false)).unwrap();
        for outcome in [first, second] {
            let loaded = bounded(wait_for_agent_load(outcome)).await.unwrap();
            assert!(loaded.same_channel(&commands));
        }
        assert!(
            bounded(send)
                .await
                .unwrap()
                .unwrap()
                .same_channel(&commands)
        );
        assert!(actor.commands.is_empty());
    }

    fn failed_launch() -> AgentLoadOutcome {
        Err(AgentResumeError::new(
            AgentResumeFailureReason::ClaudeExited,
            "Failed to start Claude session: exited",
        ))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sends_waiting_on_a_relaunch_share_its_failure_and_a_later_send_retries() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (launched, mut launch_requests) = mpsc::unbounded_channel();
        let inner = test_inner(home.path(), gated_resumer(launches.clone(), launched));

        let first = spawn_ensure(&inner);
        let finish_first = bounded(launch_requests.recv())
            .await
            .expect("the first send relaunches the agent");
        let second = spawn_ensure(&inner);
        wait_for_load_waiters(&inner, 2).await;
        finish_first
            .send(failed_launch())
            .expect("the relaunch is still waited on");

        for waiter in [first, second] {
            let error = bounded(waiter)
                .await
                .expect("send task")
                .expect_err("the shared relaunch failed");
            assert_eq!(error.reason, AgentResumeFailureReason::ClaudeExited);
            assert_eq!(
                error.client_message(),
                "Failed to resume agent: Failed to start Claude session: exited"
            );
        }
        assert_eq!(
            launches.load(Ordering::SeqCst),
            1,
            "a send waiting on a failed relaunch must not start another Claude child"
        );

        // The failed load is settled: an independent send tries again.
        let third = spawn_ensure(&inner);
        let finish_third = bounded(launch_requests.recv())
            .await
            .expect("a later send relaunches the agent again");
        finish_third
            .send(failed_launch())
            .expect("the retry is waited on");
        assert!(bounded(third).await.expect("send task").is_err());
        assert_eq!(launches.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_send_during_agent_creation_uses_the_created_session_instead_of_resuming() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (launched, _launch_requests) = mpsc::unbounded_channel();
        let inner = test_inner(home.path(), gated_resumer(launches.clone(), launched));

        // `create_agent` holds the agent's lifecycle lock from before its record is stored
        // until its session is registered.
        let lifecycle = agent_lifecycle_lock(inner.clone(), LIFECYCLE_AGENT).await;
        let creating = lifecycle.lock().await;
        let send = spawn_ensure(&inner);
        // The send found no live session and is loading the agent.
        wait_for_load_waiters(&inner, 1).await;
        let (created, _session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        drop(creating);
        release_agent_lifecycle_lock(inner.clone(), LIFECYCLE_AGENT, &lifecycle).await;

        let commands = bounded(send)
            .await
            .expect("send task")
            .expect("the send uses the created session");
        assert!(commands.same_channel(&created));
        assert_eq!(
            launches.load(Ordering::SeqCst),
            0,
            "a send racing agent creation must not start a second Claude child"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_displaced_session_teardown_keeps_its_replacements_handle() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let (launched, _launch_requests) = mpsc::unbounded_channel();
        let inner = test_inner(
            home.path(),
            gated_resumer(Arc::new(std::sync::atomic::AtomicUsize::new(0)), launched),
        );

        let (_displaced_commands, displaced) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        let (replacement, replacement_session) =
            register_fake_session(&inner, LIFECYCLE_AGENT).await;
        displaced.stop(&inner, LIFECYCLE_AGENT).await;

        match live_session(&inner, LIFECYCLE_AGENT).await {
            LiveSession::Open(commands) => assert!(commands.same_channel(&replacement)),
            LiveSession::Closing { .. } | LiveSession::Absent => {
                panic!("the displaced session removed its replacement's handle")
            }
        }
        assert_eq!(
            inner
                .state
                .lock()
                .await
                .live
                .get(LIFECYCLE_AGENT)
                .map(|live| live.session_generation),
            Some(replacement_session.generation),
            "the displaced session removed its replacement's live state"
        );
    }

    fn queued_request(message_id: &str) -> SendAgentMessageRequestPayload {
        serde_json::from_value(json!({
            "requestId": "queued-request",
            "agentId": LIFECYCLE_AGENT,
            "text": "queued prompt",
            "messageId": message_id,
            "activeTurnBehavior": "queue",
        }))
        .expect("queued send request")
    }

    pub(super) async fn enqueue_test_message(inner: &Arc<AgentServiceInner>, message_id: &str) {
        let result = enqueue_agent_message(
            inner.clone(),
            LIFECYCLE_AGENT,
            &queued_request(message_id),
            message_id,
            &QueuedDelivery {
                behavior: AgentActiveTurnBehavior::Queue,
                requested: AgentActiveTurnBehavior::Queue,
                title: None,
                requester: None,
                provider_switch: None,
                insert_before: None,
                immediate_when_idle: false,
            },
        )
        .await
        .expect("enqueue the test message");
        // The claim ends here: no hand-off of the row is under way.
        assert!(matches!(result, (EnqueueStoreResult::Inserted { .. }, _)));
    }

    #[tokio::test]
    async fn human_commands_travel_alone_in_idle_and_interrupt_releases() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Arc::default()));
        for id in ["before", "command", "after"] {
            enqueue_test_message(&inner, id).await;
        }
        let mut rows = list_agent_queue(inner, LIFECYCLE_AGENT).await.unwrap();
        rows[1].text = Utf16Text::from("/compact");
        for row in &mut rows {
            row.urgency = Some(QueuedMessageUrgency::Interrupt);
        }
        for running in [false, true] {
            assert_eq!(queue_release(rows.clone(), running).0, rows[..1]);
            assert_eq!(queue_release(rows[1..].to_vec(), running).0, rows[1..2]);
        }
        rows[1].source = Some(LosslessJson::from_value(
            json!({"kind":"agent-message","agentId":"peer"}),
        ));
        assert_eq!(queue_release(rows.clone(), true).0, rows);
    }

    #[tokio::test]
    async fn a_provider_switch_travels_alone_after_what_was_queued_first() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Arc::default()));
        for id in ["before", "switch", "after"] {
            enqueue_test_message(&inner, id).await;
        }
        let mut rows = list_agent_queue(inner, LIFECYCLE_AGENT).await.unwrap();
        rows[1].provider_switch = Some(LosslessJson::from_value(json!({"provider":"second"})));
        assert_eq!(queue_release(rows.clone(), false).0, rows[..1]);
        assert_eq!(queue_release(rows[1..].to_vec(), false).0, rows[1..2]);
        // It waits for the running turn unless it was promoted.
        assert!(queue_release(rows[1..].to_vec(), true).0.is_empty());
        rows[1].urgency = Some(QueuedMessageUrgency::Steer);
        let (batch, urgency, _) = queue_release(rows[1..].to_vec(), true);
        assert_eq!(batch, rows[1..2]);
        assert_eq!(urgency, Some(QueuedMessageUrgency::Interrupt));
        let (batch, _, deferred) = queue_release(rows.clone(), true);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].id, rows[0].id);
        assert_eq!(deferred, [rows[1].id.clone()]);
    }

    #[tokio::test]
    async fn urgent_peer_releases_earlier_peers_only() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(
            home.path(),
            counting_failed_resumer(Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        );
        for id in ["human", "legacy", "urgent", "later"] {
            enqueue_test_message(&inner, id).await;
        }
        let mut rows = list_agent_queue(inner, LIFECYCLE_AGENT).await.unwrap();
        for row in &mut rows[1..] {
            row.source = Some(LosslessJson::from_value(
                json!({"kind":"agent-message","agentId":"peer"}),
            ));
        }
        assert!(queue_release(rows.clone(), true).0.is_empty());
        for urgency in [QueuedMessageUrgency::Steer, QueuedMessageUrgency::Interrupt] {
            rows[2].urgency = Some(urgency);
            let (batch, selected, _) = queue_release(rows.clone(), true);
            assert_eq!(selected, Some(urgency));
            assert_eq!(batch, rows[1..=2]);
        }
        rows[2].session_mode = Some(Utf16Text::from("plan"));
        let (batch, urgency, deferred) = queue_release(rows.clone(), true);
        assert_eq!(batch, rows[1..2]);
        assert_eq!(urgency, Some(QueuedMessageUrgency::Interrupt));
        assert_eq!(deferred, [rows[2].id.clone()]);
        rows[1].session_mode = Some(Utf16Text::from("default"));
        assert_eq!(queue_release(rows.clone(), true).0, rows[1..2]);
        rows[2].session_mode = None;
        assert_eq!(queue_release(rows.clone(), true).0, rows[1..=2]);
    }

    #[tokio::test]
    async fn conflicting_interrupt_replaces_with_first_group_and_defers_mode_until_idle() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(
            home.path(),
            counting_failed_resumer(Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        );
        enqueue_test_message(&inner, "first").await;
        let mut request = queued_request("second");
        request.session_mode = Some("plan".into());
        enqueue_agent_message(
            inner.clone(),
            LIFECYCLE_AGENT,
            &request,
            "second",
            &QueuedDelivery {
                behavior: AgentActiveTurnBehavior::Interrupt,
                requested: AgentActiveTurnBehavior::Interrupt,
                title: None,
                requester: None,
                provider_switch: None,
                insert_before: None,
                immediate_when_idle: false,
            },
        )
        .await
        .unwrap();
        let mut rows = list_agent_queue(inner.clone(), LIFECYCLE_AGENT)
            .await
            .unwrap();
        rows[0].source = Some(LosslessJson::from_value(
            json!({"kind":"agent-message","agentId":"peer"}),
        ));
        let (batch, urgency, deferred) = queue_release(rows, true);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].id.lossy(), "first");
        assert_eq!(urgency, Some(QueuedMessageUrgency::Interrupt));
        defer_queue_urgency(&inner, LIFECYCLE_AGENT, deferred)
            .await
            .unwrap();
        remove_agent_queue_items(inner.clone(), LIFECYCLE_AGENT, vec![batch[0].id.clone()])
            .await
            .unwrap();
        let remaining = list_agent_queue(inner, LIFECYCLE_AGENT).await.unwrap();
        assert!(queue_release(remaining.clone(), true).0.is_empty());
        let mut remaining = remaining;
        for (id, mode) in [
            ("third", Some("plan")),
            ("fourth", None),
            ("fifth", Some("default")),
        ] {
            let mut row = remaining[0].clone();
            row.id = Utf16Text::from(id);
            row.session_mode = mode.map(Utf16Text::from);
            remaining.push(row);
        }
        let (next, urgency, _) = queue_release(remaining.clone(), false);
        assert_eq!(next, remaining[..3]);
        assert_eq!(next[0].id.lossy(), "second");
        assert_eq!(next[0].session_mode, Some(Utf16Text::from("plan")));
        assert_eq!(urgency, None);
    }

    async fn queued_message_ids(inner: &Arc<AgentServiceInner>) -> Vec<String> {
        list_agent_queue(inner.clone(), LIFECYCLE_AGENT)
            .await
            .expect("list the queue")
            .into_iter()
            .map(|item| item.id.lossy().to_owned())
            .collect()
    }

    /// The first session receives the flush and stops before taking the queue.
    async fn stop_session_before_it_takes_the_queue(
        inner: &AgentServiceInner,
        mut session: FakeSession,
    ) {
        let command = bounded(session.commands.recv())
            .await
            .expect("the send asks the session to flush its queue");
        let SessionCommand::FlushQueue { done } = command else {
            panic!("expected a queue flush");
        };
        let FakeSession {
            commands,
            generation,
            torn_down,
        } = session;
        drop(commands);
        drop(done);
        remove_session_handle(inner, LIFECYCLE_AGENT, generation).await;
        let _ = torn_down.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_work_is_handed_to_a_reloaded_session_when_the_first_stops_before_taking_it() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (flushed, flushes) = oneshot::channel::<()>();
        let flushed = Arc::new(std::sync::Mutex::new(Some(flushed)));
        let resume_launches = launches.clone();
        let resume: AgentResumer = Arc::new(move |inner, agent_id| {
            let launches = resume_launches.clone();
            let flushed = flushed.clone();
            Box::pin(async move {
                launches.fetch_add(1, Ordering::SeqCst);
                let (commands, mut session) = register_fake_session(&inner, &agent_id).await;
                tokio::spawn(async move {
                    while let Some(command) = session.commands.recv().await {
                        if let SessionCommand::FlushQueue { done } = command {
                            let _ = done.send(QueueFlushOutcome::Owned);
                            if let Some(flushed) = flushed.lock().expect("flush signal lock").take()
                            {
                                let _ = flushed.send(());
                            }
                        }
                    }
                });
                Ok(commands)
            })
        });
        let inner = test_inner(home.path(), resume);
        enqueue_test_message(&inner, "queued-message").await;
        let (_commands, first) = register_fake_session(&inner, LIFECYCLE_AGENT).await;

        let handoff_inner = inner.clone();
        let handoff = tokio::spawn(async move {
            hand_queue_to_session(handoff_inner, LIFECYCLE_AGENT, "queued-message").await
        });
        stop_session_before_it_takes_the_queue(&inner, first).await;

        bounded(handoff)
            .await
            .expect("hand-off task")
            .expect("the reloaded session takes the queue");
        bounded(flushes)
            .await
            .expect("the reloaded session was asked to flush the queue");
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert_eq!(
            queued_message_ids(&inner).await,
            vec!["queued-message".to_owned()],
            "the queue keeps the message for the session that took it"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_work_no_session_takes_is_withdrawn_and_the_send_rejected() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resume_launches = launches.clone();
        let resume: AgentResumer = Arc::new(move |_inner, _agent_id| {
            let launches = resume_launches.clone();
            Box::pin(async move {
                launches.fetch_add(1, Ordering::SeqCst);
                failed_launch()
            })
        });
        let inner = test_inner(home.path(), resume);
        enqueue_test_message(&inner, "queued-message").await;
        let (_commands, first) = register_fake_session(&inner, LIFECYCLE_AGENT).await;

        let handoff_inner = inner.clone();
        let handoff = tokio::spawn(async move {
            hand_queue_to_session(handoff_inner, LIFECYCLE_AGENT, "queued-message").await
        });
        stop_session_before_it_takes_the_queue(&inner, first).await;

        let error = bounded(handoff)
            .await
            .expect("hand-off task")
            .expect_err("no session took the queue");
        assert!(
            matches!(&error, SendAgentError::Resume(error) if error.reason == AgentResumeFailureReason::ClaudeExited),
            "{error:?}"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert!(
            queued_message_ids(&inner).await.is_empty(),
            "a rejected send must not leave its message queued"
        );
    }

    async fn block_queue_removal(inner: &AgentServiceInner, block: bool) {
        with_agent_database(inner.paseo_home.clone(), move |database| {
            database
                .write(|connection| {
                    connection.execute_batch(if block {
                    "CREATE TRIGGER prevent_queue_delete BEFORE DELETE ON agent_message_queue_items
                     BEGIN SELECT RAISE(ABORT, 'simulate failed deletion'); END;"
                } else {
                    "DROP TRIGGER prevent_queue_delete;"
                })?;
                    Ok(())
                })
                .map_err(|error| error.to_string())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn failed_withdrawal_keeps_an_accepted_row_for_the_next_flush() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Arc::default()));
        block_queue_removal(&inner, true).await;
        let receipt = send_queued_test_message(&inner, "survives")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.message_id, "survives");
        assert_eq!(queued_message_ids(&inner).await, ["survives"]);
        assert!(!agent_queue_can_dispatch(&inner, LIFECYCLE_AGENT).await);
        block_queue_removal(&inner, false).await;

        let (_sender, mut session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        let owner = inner.clone();
        let actor = tokio::spawn(async move {
            let Some(SessionCommand::FlushQueue { done }) = session.commands.recv().await else {
                panic!("expected flush");
            };
            let rows = list_agent_queue(owner.clone(), LIFECYCLE_AGENT)
                .await
                .unwrap();
            let (batch, _, _) = queue_release(rows, false);
            assert_eq!(batch[0].id.lossy(), "survives");
            let ids = vec![batch[0].id.clone()];
            mark_agent_queue_dispatching(owner.clone(), LIFECYCLE_AGENT, ids.clone())
                .await
                .unwrap();
            note_queued_message_delivered(
                &owner,
                LIFECYCLE_AGENT,
                "survives",
                PromptDisposition::TurnStarted,
            )
            .await;
            finish_queue_rows(&owner, LIFECYCLE_AGENT, ids, false).await;
            done.send(QueueFlushOutcome::Owned).unwrap();
        });
        send_queued_test_message(&inner, "next").await.unwrap();
        bounded(actor).await.unwrap();
        assert_eq!(queued_message_ids(&inner).await, ["next"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejected_queued_start_is_recorded_as_delivery_failure_not_delivered() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), counting_failed_resumer(Arc::default()));
        store_idle_agent_with_a_previous_reply(&inner).await;
        let (_commands, _session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        enqueue_test_message(&inner, "rejected-queued").await;
        let ids = vec![Utf16Text::from("rejected-queued")];
        let items = mark_agent_queue_dispatching(inner.clone(), LIFECYCLE_AGENT, ids)
            .await
            .expect("mark the row dispatching");
        let key = direct_message_receipt_key(LIFECYCLE_AGENT, "rejected-queued");
        let outcome = Arc::new(watch::channel(None).0);
        let (failure_tx, failure_rx) = oneshot::channel();
        {
            let mut state = inner.state.lock().await;
            state.queued_handoffs.insert(
                key.clone(),
                QueuedHandoff {
                    fingerprint: "fingerprint".to_owned(),
                    outcome: Arc::downgrade(&outcome),
                    disposition: None,
                    discarded: None,
                    dispatch_failure: None,
                },
            );
            state
                .queue_listeners
                .insert(key.clone(), HashMap::from([(1, failure_tx)]));
        }
        let record =
            finish_store::Subscription::new(LIFECYCLE_AGENT, "caller", Some("rejected-queued"));
        inner.save_subscription(record.clone()).await.unwrap();
        inner
            .state
            .lock()
            .await
            .finish_subscriptions
            .register(record);
        let started = inner
            .state
            .lock()
            .await
            .live
            .get_mut(LIFECYCLE_AGENT)
            .expect("live agent")
            .run_start_waiters
            .register("turn-rejected".to_owned());
        activate_queued_subscription(&inner, LIFECYCLE_AGENT, "rejected-queued", "turn-rejected")
            .await;
        {
            let state = inner.state.lock().await;
            assert!(!state.finish_subscriptions.has_pending());
            assert!(
                state
                    .finish_subscriptions
                    .has_active_watch(LIFECYCLE_AGENT, "caller"),
                "the queued finish watch activates when the prompt is submitted"
            );
        }
        inner
            .state
            .lock()
            .await
            .live
            .get_mut(LIFECYCLE_AGENT)
            .expect("live agent")
            .run_start_waiters
            .rejected("turn-rejected", "provider rejected the turn".to_owned());

        settle_queued_dispatch_start(
            Arc::downgrade(&inner),
            LIFECYCLE_AGENT,
            "turn-rejected".to_owned(),
            Arc::new(Mutex::new(Some(QueuedDispatchDelivery {
                items,
                disposition: PromptDisposition::TurnStarted,
                stop_generation: 0,
            }))),
            started,
        )
        .await;

        assert_eq!(
            bounded(failure_rx).await.expect("delivery failure"),
            "Claude could not start the queued turn"
        );
        {
            let state = inner.state.lock().await;
            let handoff = state.queued_handoffs.get(&key).expect("hand-off remains");
            assert!(
                handoff.disposition.is_none(),
                "a refused start must not be recorded as delivered"
            );
            assert_eq!(
                handoff.dispatch_failure,
                Some("Claude could not start the queued turn")
            );
            assert!(!state.finish_subscriptions.has_pending());
            assert!(
                !state
                    .finish_subscriptions
                    .has_active_watch(LIFECYCLE_AGENT, "caller"),
                "a refused start cancels the finish watch activated at submit"
            );
        }
        assert!(
            inner.load_subscriptions().await.unwrap().is_empty(),
            "the rejected queued finish subscription is forgotten"
        );
        let rows = list_agent_queue(inner.clone(), LIFECYCLE_AGENT)
            .await
            .expect("list the queue");
        assert_eq!(rows.len(), 1, "the refused row stays queued");
        assert_eq!(rows[0].state, QueuedMessageState::Queued);
        assert!(
            rows[0].held,
            "the refused row waits, held, for the next prompt"
        );
    }

    #[tokio::test]
    async fn failed_cleanup_neither_blocks_wait_nor_repeats_a_delivered_message_on_restart() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        store_idle_agent_with_a_previous_reply(&inner).await;
        enqueue_test_message(&inner, "completed").await;
        let ids = vec![Utf16Text::from("completed")];
        let rows = mark_agent_queue_dispatching(inner.clone(), LIFECYCLE_AGENT, ids.clone())
            .await
            .unwrap();
        complete_agent_message_receipt(
            inner.clone(),
            LIFECYCLE_AGENT,
            "completed",
            rows[0].fingerprint.as_ref().unwrap().lossy(),
        )
        .await
        .unwrap();
        block_queue_removal(&inner, true).await;
        finish_queue_rows(&inner, LIFECYCLE_AGENT, ids, false).await;
        assert!(queued_message_ids(&inner).await.is_empty());
        let _claim = claim_agent_queue(&inner, LIFECYCLE_AGENT);
        assert_eq!(
            bounded(spawn_wait_for_finish(&inner)).await.unwrap().status,
            paseo_protocol::WaitForFinishStatus::Idle
        );
        block_queue_removal(&inner, false).await;
        let restarted = test_inner(home.path(), counting_failed_resumer(Arc::default()));
        let service = AgentService {
            inner: restarted.clone(),
        };
        service.prepare_queue_recovery().await.unwrap().start();
        assert!(queued_message_ids(&restarted).await.is_empty());
        assert!(!agent_queue_can_dispatch(&restarted, LIFECYCLE_AGENT).await);
    }

    #[tokio::test]
    async fn retried_queue_resume_failure_only_notifies_the_requesting_session() {
        let home = tempfile::tempdir().unwrap();
        let (launched, mut launches) = mpsc::unbounded_channel();
        let inner = test_inner(home.path(), gated_resumer(Arc::default(), launched));
        store_idle_agent_with_a_previous_reply(&inner).await;
        enqueue_test_message(&inner, "retry").await;
        let service = AgentService {
            inner: inner.clone(),
        };
        let mut client = test_connection(1);
        let mut other = test_connection(2);
        register_agent_observer(inner.clone(), &other.ctx, LIFECYCLE_AGENT.into()).await;
        service
            .handle_send(&client.ctx, queued_request("retry"))
            .await;
        let response = drain_session_messages(&mut client.frames);
        assert_eq!(response[0]["payload"]["accepted"], true);
        assert_eq!(response[0]["payload"]["deliveryStatus"], "queued");
        let finish = bounded(launches.recv()).await.unwrap();
        finish
            .send(Err(AgentResumeError::new(
                AgentResumeFailureReason::ClaudeExited,
                "private stderr dump",
            )))
            .unwrap();
        let Some(crate::router::OutboundFrame::Text(text)) = bounded(client.frames.recv()).await
        else {
            panic!("expected an activity log");
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        let log = &frame["message"];
        assert_eq!(log["type"], "activity_log");
        assert_eq!(log["payload"]["type"], "error");
        assert_eq!(
            log["payload"]["content"],
            "Failed to dispatch queued agent message: Claude exited while resuming the agent"
        );
        assert!(uuid::Uuid::parse_str(log["payload"]["id"].as_str().unwrap()).is_ok());
        assert!(log["payload"]["timestamp"].as_str().unwrap().ends_with('Z'));
        assert!(drain_session_messages(&mut other.frames).is_empty());
        assert!(
            list_agent_queue(inner.clone(), LIFECYCLE_AGENT)
                .await
                .unwrap()[0]
                .held
        );
        assert!(!agent_queue_can_dispatch(&inner, LIFECYCLE_AGENT).await);
    }

    pub(super) fn counting_failed_resumer(
        launches: Arc<std::sync::atomic::AtomicUsize>,
    ) -> AgentResumer {
        Arc::new(move |_inner, _agent_id| {
            let launches = launches.clone();
            Box::pin(async move {
                launches.fetch_add(1, Ordering::SeqCst);
                failed_launch()
            })
        })
    }

    #[tokio::test]
    async fn rejected_first_queued_send_leaves_title_available() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Arc::default()));
        store_idle_agent_with_a_previous_reply(&inner).await;
        let error = bounded(send_queued_test_message(&inner, "rejected"))
            .await
            .expect_err("no session took the queue");
        assert!(matches!(error, SendAgentError::Resume(_)));
        assert!(queued_message_ids(&inner).await.is_empty());
        let record = load_agent_record(&inner, LIFECYCLE_AGENT).await.unwrap();
        assert!(needs_provisional_title(&record));

        record_user_message(inner.clone(), LIFECYCLE_AGENT, Some("accepted prompt")).await;
        let record = load_agent_record(&inner, LIFECYCLE_AGENT).await.unwrap();
        assert_eq!(
            record.title.as_option().map(String::as_str),
            Some("accepted prompt")
        );
    }

    async fn send_queued_test_message(
        inner: &Arc<AgentServiceInner>,
        message_id: &str,
    ) -> Result<Option<QueuedSendReceipt>, SendAgentError> {
        send_queued_message(
            inner.clone(),
            LIFECYCLE_AGENT,
            &queued_request(message_id),
            QueuedDelivery {
                behavior: AgentActiveTurnBehavior::Queue,
                requested: AgentActiveTurnBehavior::Queue,
                title: None,
                requester: None,
                provider_switch: None,
                insert_before: None,
                immediate_when_idle: false,
            },
        )
        .await
    }

    /// The session stops taking commands, leaves `done` unanswered, and is torn down.
    async fn stop_without_taking_the_queue(
        inner: &AgentServiceInner,
        session: FakeSession,
        done: oneshot::Sender<QueueFlushOutcome>,
    ) {
        let FakeSession {
            commands,
            generation,
            torn_down,
        } = session;
        drop(commands);
        drop(done);
        remove_session_handle(inner, LIFECYCLE_AGENT, generation).await;
        let _ = torn_down.send(true);
    }

    /// Waits until `sharers` sends wait on the message's hand-off in flight.
    async fn wait_for_handoff_sharers(inner: &AgentServiceInner, message_id: &str, sharers: usize) {
        let key = direct_message_receipt_key(LIFECYCLE_AGENT, message_id);
        bounded(async {
            loop {
                if inner
                    .state
                    .lock()
                    .await
                    .queued_handoffs
                    .get(&key)
                    .and_then(|handoff| handoff.outcome.upgrade())
                    .is_some_and(|outcome| outcome.receiver_count() == sharers)
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retried_queued_send_returns_the_accepted_row_without_withdrawing_it() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inner = test_inner(home.path(), counting_failed_resumer(launches.clone()));
        let (_commands, mut session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        // The session takes the first hand-off; a second one finds it stopping, and the agent
        // cannot be loaded again.
        let actor_inner = inner.clone();
        let actor = tokio::spawn(async move {
            let Some(SessionCommand::FlushQueue { done }) = session.commands.recv().await else {
                panic!("expected a queue flush");
            };
            let _ = done.send(QueueFlushOutcome::Owned);
            if let Some(SessionCommand::FlushQueue { done }) = session.commands.recv().await {
                stop_without_taking_the_queue(&actor_inner, session, done).await;
            }
        });

        let first = bounded(send_queued_test_message(&inner, "retried-message"))
            .await
            .expect("the session takes the queue");
        assert_eq!(
            first.map(|receipt| receipt.message_id).as_deref(),
            Some("retried-message")
        );
        let retry = bounded(send_queued_test_message(&inner, "retried-message"))
            .await
            .expect("a retry of an accepted send is accepted");
        assert_eq!(
            retry.map(|receipt| receipt.message_id).as_deref(),
            Some("retried-message"),
            "the retry answers with the queue's existing receipt"
        );
        assert_eq!(
            queued_message_ids(&inner).await,
            vec!["retried-message".to_owned()],
            "a retry must not withdraw the row an earlier send had accepted"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 0);
        drop(inner);
        actor.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_queued_sends_of_one_message_share_a_failed_hand_off() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (launched, mut launch_requests) = mpsc::unbounded_channel();
        let inner = test_inner(home.path(), gated_resumer(launches.clone(), launched));

        let first_inner = inner.clone();
        let first =
            tokio::spawn(async move { send_queued_test_message(&first_inner, "shared").await });
        let finish = bounded(launch_requests.recv())
            .await
            .expect("the first send loads the agent");
        let second_inner = inner.clone();
        let second =
            tokio::spawn(async move { send_queued_test_message(&second_inner, "shared").await });
        wait_for_handoff_sharers(&inner, "shared", 1).await;
        finish
            .send(failed_launch())
            .expect("the load is still waited on");

        for send in [first, second] {
            let error = bounded(send)
                .await
                .expect("send task")
                .expect_err("no session took the queue");
            assert!(
                matches!(&error, SendAgentError::Resume(error) if error.reason == AgentResumeFailureReason::ClaudeExited),
                "{error:?}"
            );
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert!(queued_message_ids(&inner).await.is_empty());
        assert!(inner.state.lock().await.queued_handoffs.is_empty());
    }

    /// Runs a queued send against a session that takes the row out of the queue, recording a
    /// delivery or not, and then stops before it answers; the agent cannot be loaded again.
    async fn send_to_a_session_that_removes_the_row(
        message_id: &'static str,
        delivered: bool,
    ) -> Result<Option<QueuedSendReceipt>, SendAgentError> {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inner = test_inner(home.path(), counting_failed_resumer(launches));
        let (_commands, mut session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        let actor_inner = inner.clone();
        tokio::spawn(async move {
            let Some(SessionCommand::FlushQueue { done }) = session.commands.recv().await else {
                panic!("expected a queue flush");
            };
            if delivered {
                note_queued_message_delivered(
                    &actor_inner,
                    LIFECYCLE_AGENT,
                    message_id,
                    PromptDisposition::TurnStarted,
                )
                .await;
            }
            remove_agent_queue_items(
                actor_inner.clone(),
                LIFECYCLE_AGENT,
                vec![Utf16Text::from(message_id)],
            )
            .await
            .expect("remove the row");
            stop_without_taking_the_queue(&actor_inner, session, done).await;
        });
        let result = bounded(send_queued_test_message(&inner, message_id)).await;
        assert!(queued_message_ids(&inner).await.is_empty());
        result
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_row_gone_without_a_delivery_receipt_is_not_reported_delivered() {
        let undelivered = send_to_a_session_that_removes_the_row("undelivered", false).await;
        assert!(
            matches!(&undelivered, Err(SendAgentError::Resume(_))),
            "a missing row without a delivery receipt was reported accepted"
        );
        let delivered = send_to_a_session_that_removes_the_row("delivered", true)
            .await
            .expect("a row the session delivered is accepted");
        assert!(delivered.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_send_whose_sender_goes_away_still_hands_its_row_to_the_loaded_session() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (launched, mut launch_requests) = mpsc::unbounded_channel();
        let inner = test_inner(home.path(), gated_resumer(launches, launched));

        let request_inner = inner.clone();
        let request = tokio::spawn(async move {
            send_queued_test_message(&request_inner, "orphaned-message").await
        });
        let finish = bounded(launch_requests.recv())
            .await
            .expect("the send loads the agent");
        wait_for_load_waiters(&inner, 1).await;
        // The connection closes: the transport aborts the request future.
        request.abort();
        assert!(
            bounded(request)
                .await
                .is_err_and(|error| error.is_cancelled())
        );

        let (commands, mut session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        finish
            .send(Ok(commands))
            .expect("the load is still waited on");
        let Some(SessionCommand::FlushQueue { done }) = bounded(session.commands.recv()).await
        else {
            panic!("the loaded session was never asked to take the queue");
        };
        let _ = done.send(QueueFlushOutcome::Owned);
        assert_eq!(
            queued_message_ids(&inner).await,
            vec!["orphaned-message".to_owned()]
        );
    }

    /// Settling a queued dispatch that failed after its send was answered cannot be driven
    /// end to end: it needs Claude to exit during the interrupt, and the frozen fake Claude CLI
    /// has no script for that. This covers the settlement `flush_agent_queue` applies.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unanswered_failed_queue_dispatch_hands_the_row_back_and_holds_the_queue() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(
            home.path(),
            counting_failed_resumer(Arc::new(std::sync::atomic::AtomicUsize::new(0))),
        );
        store_idle_agent_with_a_previous_reply(&inner).await;
        let (_commands, mut session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        let service = AgentService {
            inner: inner.clone(),
        };
        let mut requester = test_connection(71);
        let mut observer = test_connection(72);
        register_agent_observer(inner.clone(), &observer.ctx, LIFECYCLE_AGENT.into()).await;
        let send = service.handle_send(&requester.ctx, queued_request("interrupting"));
        let accept = async {
            let Some(SessionCommand::FlushQueue { done }) = session.commands.recv().await else {
                panic!("expected flush");
            };
            done.send(QueueFlushOutcome::Owned).unwrap();
        };
        bounded(async { tokio::join!(send, accept) }).await;
        let response = drain_session_messages(&mut requester.frames);
        assert_eq!(response[0]["payload"]["accepted"], true);
        let ids = vec![Utf16Text::from("interrupting")];
        let marked = mark_agent_queue_dispatching(inner.clone(), LIFECYCLE_AGENT, ids.clone())
            .await
            .expect("mark the row dispatching");
        assert_eq!(marked.len(), 1);

        settle_unanswered_queue_dispatch_failure(inner.clone(), LIFECYCLE_AGENT, ids).await;
        let Some(crate::router::OutboundFrame::Text(text)) = bounded(requester.frames.recv()).await
        else {
            panic!("expected dispatch failure");
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(frame["message"]["type"], "activity_log");
        assert_eq!(
            frame["message"]["payload"]["content"],
            "Failed to dispatch queued agent message: Claude could not start the queued turn"
        );
        assert!(drain_session_messages(&mut observer.frames).is_empty());

        let items = list_agent_queue(inner.clone(), LIFECYCLE_AGENT)
            .await
            .expect("list the queue");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, QueuedMessageState::Queued);
        assert!(
            items[0].held,
            "the row waits, held, for the next prompt to reopen the queue"
        );
        assert_eq!(
            current_queue_stop_generation(inner.clone(), LIFECYCLE_AGENT).await,
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_queue_stop_generation_outlives_the_session_it_was_counted_in() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let (launched, _launch_requests) = mpsc::unbounded_channel();
        let inner = test_inner(
            home.path(),
            gated_resumer(Arc::new(std::sync::atomic::AtomicUsize::new(0)), launched),
        );
        let (_stopped_commands, stopped) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        note_queue_stop(inner.clone(), LIFECYCLE_AGENT).await;
        // A direct send reads the generation, then the interrupted session is replaced.
        let seen = current_queue_stop_generation(inner.clone(), LIFECYCLE_AGENT).await;
        assert_eq!(seen, 1);
        stopped.stop(&inner, LIFECYCLE_AGENT).await;
        let (_commands, _replacement) = register_fake_session(&inner, LIFECYCLE_AGENT).await;

        assert_eq!(
            current_queue_stop_generation(inner.clone(), LIFECYCLE_AGENT).await,
            seen,
            "a replacement session must not look like a new stop to a send that read the count"
        );
    }

    /// A live, idle agent whose previous turn answered `previous reply`, with `message_id`
    /// admitted into its queue but not dispatched yet (as a retried send leaves it while the
    /// agent loads after a daemon restart). Each time a wait finds the agent unsettled, the
    /// returned receiver gets a signal.
    pub(super) async fn agent_with_an_undispatched_queued_message(
        inner: &Arc<AgentServiceInner>,
        message_id: &str,
    ) -> (FakeSession, mpsc::UnboundedReceiver<()>) {
        store_idle_agent_with_a_previous_reply(inner).await;
        let (_commands, session) = register_fake_session(inner, LIFECYCLE_AGENT).await;
        enqueue_test_message(inner, message_id).await;
        (session, signal_unsettled_waits(inner))
    }

    #[tokio::test]
    async fn provider_pushes_require_visible_targets_and_workspace_read() {
        use paseo_protocol::DaemonPermission;
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Default::default()));
        let reader = test_connection(1);
        let executor = test_connection(2);
        for (connection, permission) in [
            (&reader, DaemonPermission::WorkspaceRead),
            (&executor, DaemonPermission::HubExecute),
        ] {
            let ctx = &connection.ctx;
            ctx.set_effective_permissions(vec![permission]);
            let ids = ctx.begin_subscription("work", None).unwrap();
            let release = ctx.event_subscription_release(ids.id.clone());
            ctx.add_event_subscription(
                &ids,
                HashSet::from([
                    SessionEventSubscription::AgentBackgroundWorkUpdate,
                    SessionEventSubscription::AgentProviderSubagentsUpdate,
                ]),
                false,
            );
            assert!(ctx.register_subscription("events", ids, release).is_empty());
            register_delivery_connection(inner.clone(), ctx).await;
        }
        for (id, internal) in [("hidden", true), ("visible", false)] {
            let mut record = StoredAgentRecord::minimal(id, "claude", "/tmp", iso8601_utc_now());
            record.internal = Some(internal);
            inner.storage.upsert(record).unwrap();
            for event in [
                AgentStreamEvent::BackgroundWorkChanged {
                    provider: "claude".into(),
                    items: vec![],
                },
                AgentStreamEvent::ProviderSubagentTimeline {
                    provider: "claude".into(),
                    subagent_id: "child".into(),
                    item: paseo_protocol::AgentTimelineItem::AssistantMessage {
                        text: "child reply".into(),
                        message_id: None,
                    },
                },
            ] {
                provider_work::consume(inner.clone(), id, event).await;
            }
            // The first child item also generates a descriptor upsert.
            assert_eq!(reader.frames.len(), if internal { 0 } else { 3 });
            assert!(executor.frames.is_empty());
        }
    }

    #[tokio::test]
    async fn provider_events_replace_usage_and_keep_it_across_teardown() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Default::default()));
        let id = LIFECYCLE_AGENT;
        let mut record = StoredAgentRecord::minimal(id, "claude", "/tmp", iso8601_utc_now());
        record.config =
            StoredOptionalNullable::Value(paseo_core::agent_storage::SerializableAgentConfig {
                model: StoredOptionalNullable::Value("sonnet[1m]".into()),
                ..Default::default()
            });
        inner.storage.upsert(record.clone()).unwrap();
        let (_, actor) = register_fake_session(&inner, id).await;
        for raw in [r#"{"inputTokens":22}"#, r#"{"contextWindowUsedTokens":9}"#] {
            handle_session_event(
                inner.clone(),
                id,
                AgentStreamEvent::UsageUpdated {
                    provider: "claude".into(),
                    usage: serde_json::from_str(raw).unwrap(),
                    turn_id: None,
                },
                false,
            )
            .await;
        }
        let mode = serde_json::from_str(r#"{"id":"plan","label":"Plan"}"#).unwrap();
        for modes in [vec![mode], vec![]] {
            handle_session_event(
                inner.clone(),
                id,
                AgentStreamEvent::ModeChanged {
                    provider: "claude".into(),
                    current_mode_id: Some("plan".into()),
                    available_modes: modes,
                },
                false,
            )
            .await;
        }
        handle_session_event(
            inner.clone(),
            id,
            AgentStreamEvent::BackgroundWorkChanged {
                provider: "claude".into(),
                items: vec![],
            },
            false,
        )
        .await;
        let saved = load_agent_record(&inner, id).await.unwrap();
        assert_eq!(saved.last_mode_id.as_option().unwrap(), "plan");
        assert_eq!(
            saved
                .config
                .as_option()
                .unwrap()
                .mode_id
                .as_option()
                .unwrap(),
            "plan"
        );
        let snapshot = snapshot_from_record_live(inner.clone(), &saved).await;
        assert_eq!(snapshot.background_work.unwrap().count, 0);
        assert_eq!(
            snapshot.current_mode_id,
            RequiredNullable::value("plan".to_owned())
        );
        assert_eq!(snapshot.available_modes.len(), 1);
        let usage = snapshot.last_usage.unwrap();
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.context_window_max_tokens, Some(1_000_000.0));
        handle_session_event(
            inner.clone(),
            id,
            AgentStreamEvent::TurnCompleted {
                provider: "claude".into(),
                turn_id: None,
                metrics: None,
                usage: Some(serde_json::from_str(r#"{"contextWindowMaxTokens":12345}"#).unwrap()),
            },
            false,
        )
        .await;
        actor.stop(&inner, id).await;
        assert!(!inner.state.lock().await.live.contains_key(id));
        let usage = snapshot_from_record_live(inner, &record)
            .await
            .last_usage
            .unwrap();
        assert_eq!(usage.context_window_used_tokens, Some(9.0));
        assert_eq!(usage.context_window_max_tokens, Some(12345.0));
    }

    #[tokio::test]
    async fn detach_stored_agent_only_removes_parent_and_tab_labels() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), counting_failed_resumer(Default::default()));
        let service = AgentService {
            inner: inner.clone(),
        };
        let id = LIFECYCLE_AGENT;
        let mut record = StoredAgentRecord::minimal(id, "claude", "/tmp", iso8601_utc_now());
        for key in [
            "paseo.parent-agent-id",
            "paseo.open-agent-tab.a",
            "paseo.open-agent-tab.b",
            "paseo.parent-server-id",
        ] {
            record.labels.insert(key.into(), "value".into());
        }
        inner.storage.upsert(record).unwrap();
        for (target, accepted) in [(id, true), (id, true), ("unknown", false)] {
            let SessionOutboundMessage::AgentDetachResponse { payload } =
                service.detach("request".into(), target.into()).await
            else {
                panic!()
            };
            assert_eq!(payload.accepted, accepted);
        }
        let labels = inner.storage.get(id).unwrap().unwrap().labels;
        assert_eq!(
            labels,
            BTreeMap::from([("paseo.parent-server-id".into(), "value".into())])
        );
    }

    async fn store_idle_agent_with_a_previous_reply(inner: &Arc<AgentServiceInner>) {
        let mut record = StoredAgentRecord::minimal(
            LIFECYCLE_AGENT,
            "claude",
            "/tmp",
            "2026-01-01T00:00:00.000Z",
        );
        record.last_status = paseo_core::agent_storage::AgentStatus::Idle;
        inner.storage.upsert(record).expect("store the agent");
        persist_timeline_event(
            inner.clone(),
            LIFECYCLE_AGENT,
            "claude",
            &AgentTimelineItem::AssistantMessage {
                text: "previous reply".to_owned(),
                message_id: None,
            },
            Some("previous-turn"),
            None,
            None,
        )
        .await
        .expect("store the previous turn's reply");
    }

    /// Each time a wait finds the agent unsettled, the returned receiver gets a signal.
    fn signal_unsettled_waits(inner: &Arc<AgentServiceInner>) -> mpsc::UnboundedReceiver<()> {
        let (unsettled, unsettled_waits) = mpsc::unbounded_channel();
        *inner
            .subscription_hooks
            .wait_for_finish_unsettled
            .lock()
            .expect("test hook mutex") = Some(Arc::new(move || {
            let _ = unsettled.send(());
            Box::pin(async {})
        }));
        unsettled_waits
    }

    fn spawn_wait_for_finish(
        inner: &Arc<AgentServiceInner>,
    ) -> JoinHandle<paseo_protocol::WaitForFinishResponsePayload> {
        let inner = inner.clone();
        tokio::spawn(async move {
            let request = WaitForFinishRequestPayload {
                request_id: "wait-1".to_owned(),
                agent_id: LIFECYCLE_AGENT.to_owned(),
                timeout_ms: None,
            };
            history::wait_for_finish(inner, &request).await
        })
    }

    /// Waits for the wait to find the agent unsettled; a wait that answers first fails.
    async fn expect_unsettled(
        unsettled_waits: &mut mpsc::UnboundedReceiver<()>,
        wait: &mut JoinHandle<paseo_protocol::WaitForFinishResponsePayload>,
        moment: &str,
    ) {
        bounded(async {
            tokio::select! {
                signal = unsettled_waits.recv() => signal.expect("the hook stays installed"),
                answered = &mut *wait => {
                    let answered = answered.expect("wait task");
                    panic!(
                        "the wait answered {:?} with {:?} {moment}",
                        answered.status,
                        answered.last_message.as_option(),
                    );
                }
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wait_for_finish_waits_for_an_admitted_message_to_dispatch_and_finish() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let (_session, mut unsettled_waits) =
            agent_with_an_undispatched_queued_message(&inner, "admitted-message").await;

        let mut wait = spawn_wait_for_finish(&inner);
        expect_unsettled(
            &mut unsettled_waits,
            &mut wait,
            "before the admitted message was dispatched",
        )
        .await;

        // The session dispatches the row, as `flush_agent_queue` records it.
        record_user_message(inner.clone(), LIFECYCLE_AGENT, Some("test")).await;
        remove_agent_queue_items(
            inner.clone(),
            LIFECYCLE_AGENT,
            vec![Utf16Text::from("admitted-message")],
        )
        .await
        .expect("the dispatched row leaves the queue");
        expect_unsettled(
            &mut unsettled_waits,
            &mut wait,
            "while the dispatched message's turn runs",
        )
        .await;

        run_admitted_turn(&inner).await;
        let answered = bounded(wait).await.expect("wait task");
        assert_eq!(answered.status, paseo_protocol::WaitForFinishStatus::Idle);
        assert_eq!(
            answered.last_message.as_option().map(String::as_str),
            Some("admitted reply"),
            "the wait answers with the admitted message's turn, not the previous one"
        );
    }

    /// The dispatched message's turn starts, answers `admitted reply`, and completes.
    async fn run_admitted_turn(inner: &Arc<AgentServiceInner>) {
        for event in [
            AgentStreamEvent::TurnStarted {
                provider: "claude".to_owned(),
                turn_id: Some("admitted-turn".to_owned()),
            },
            AgentStreamEvent::Timeline {
                provider: "claude".to_owned(),
                item: Box::new(AgentTimelineItem::AssistantMessage {
                    text: "admitted reply".to_owned(),
                    message_id: None,
                }),
                turn_id: Some("admitted-turn".to_owned()),
                turn_metrics: None,
            },
            AgentStreamEvent::TurnCompleted {
                provider: "claude".to_owned(),
                turn_id: Some("admitted-turn".to_owned()),
                usage: None,
                metrics: None,
            },
        ] {
            handle_session_event(inner.clone(), LIFECYCLE_AGENT, event, false).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wait_for_finish_reads_the_agent_after_its_admitted_message_left_the_queue() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let (_session, mut unsettled_waits) =
            agent_with_an_undispatched_queued_message(&inner, "racing-message").await;
        let (reached, mut pauses) = mpsc::unbounded_channel();
        *inner
            .subscription_hooks
            .wait_for_finish_before_queue_read
            .lock()
            .expect("test hook mutex") = Some(gated_subscription_hook(reached));

        let mut wait = spawn_wait_for_finish(&inner);
        // The wait has read the idle agent; the session dispatches the row (as
        // `flush_agent_queue` records it) before the wait lists the queue.
        let proceed = bounded(pauses.recv())
            .await
            .expect("the wait pauses before it lists the queue");
        record_user_message(inner.clone(), LIFECYCLE_AGENT, Some("test")).await;
        remove_agent_queue_items(
            inner.clone(),
            LIFECYCLE_AGENT,
            vec![Utf16Text::from("racing-message")],
        )
        .await
        .expect("the dispatched row leaves the queue");
        proceed.send(()).expect("the wait waits at the pause point");
        expect_unsettled(
            &mut unsettled_waits,
            &mut wait,
            "with the agent state it read before the dispatch",
        )
        .await;

        run_admitted_turn(&inner).await;
        let answered = bounded(wait).await.expect("wait task");
        assert_eq!(answered.status, paseo_protocol::WaitForFinishStatus::Idle);
        assert_eq!(
            answered.last_message.as_option().map(String::as_str),
            Some("admitted reply")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wait_for_finish_reports_a_turn_whose_session_failed_between_its_reads_as_failed() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let mut record = StoredAgentRecord::minimal(
            LIFECYCLE_AGENT,
            "claude",
            "/tmp",
            "2026-01-01T00:00:00.000Z",
        );
        record.last_status = paseo_core::agent_storage::AgentStatus::Running;
        inner
            .storage
            .upsert(record)
            .expect("store the running agent");
        let (_commands, session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        let (reached, mut pauses) = mpsc::unbounded_channel();
        *inner
            .subscription_hooks
            .wait_for_finish_between_reads
            .lock()
            .expect("test hook mutex") = Some(gated_subscription_hook(reached));

        let wait = spawn_wait_for_finish(&inner);
        let proceed = bounded(pauses.recv())
            .await
            .expect("the wait pauses between its reads of the agent");
        // Claude exits nonzero: the session's teardown stores the failure, then removes its
        // handle, all between the wait's two reads.
        update_agent_status(
            inner.clone(),
            LIFECYCLE_AGENT,
            Some(paseo_core::agent_storage::AgentStatus::Error),
            None,
            Some("Claude process exited unsuccessfully (Some(1))".to_owned()),
        )
        .await
        .expect("the teardown stores the failure");
        note_agent_change(&inner);
        session.stop(&inner, LIFECYCLE_AGENT).await;
        *inner
            .subscription_hooks
            .wait_for_finish_between_reads
            .lock()
            .expect("test hook mutex") = None;
        proceed.send(()).expect("the wait waits at the pause point");

        let answered = bounded(wait).await.expect("wait task");
        assert_eq!(
            answered.status,
            paseo_protocol::WaitForFinishStatus::Error,
            "a failed turn must not settle as idle from a snapshot read before its teardown"
        );
        assert_eq!(
            answered.error.as_option().map(String::as_str),
            Some("Claude process exited unsuccessfully (Some(1))")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wait_for_finish_waits_for_recovery_and_the_restored_turn() {
        let home = tempfile::tempdir().unwrap();
        {
            let earlier = test_inner(home.path(), default_agent_resumer());
            store_idle_agent_with_a_previous_reply(&earlier).await;
            enqueue_test_message(&earlier, "restored").await;
            mark_agent_queue_dispatching(earlier, LIFECYCLE_AGENT, vec!["restored".into()])
                .await
                .unwrap();
        }
        let (launched, mut launches) = mpsc::unbounded_channel();
        let inner = test_inner(home.path(), gated_resumer(Arc::default(), launched));
        let service = AgentService {
            inner: inner.clone(),
        };
        let recovery = service.prepare_queue_recovery().await.unwrap();
        assert_eq!(
            list_agent_queue(inner.clone(), LIFECYCLE_AGENT)
                .await
                .unwrap()[0]
                .state,
            QueuedMessageState::Queued
        );
        let mut signals = signal_unsettled_waits(&inner);
        let mut wait = spawn_wait_for_finish(&inner);
        expect_unsettled(&mut signals, &mut wait, "before the recovery task started").await;
        recovery.start();
        let finish = bounded(launches.recv()).await.unwrap();
        let (commands, mut session) = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        finish.send(Ok(commands)).unwrap();
        let Some(SessionCommand::FlushQueue { done }) = bounded(session.commands.recv()).await
        else {
            panic!("recovery did not flush the queue");
        };
        record_user_message(inner.clone(), LIFECYCLE_AGENT, Some("test")).await;
        remove_agent_queue_items(inner.clone(), LIFECYCLE_AGENT, vec!["restored".into()])
            .await
            .unwrap();
        done.send(QueueFlushOutcome::Owned).unwrap();
        expect_unsettled(&mut signals, &mut wait, "during the restored turn").await;
        run_admitted_turn(&inner).await;
        let answered = bounded(wait).await.unwrap();
        assert_eq!(answered.status, paseo_protocol::WaitForFinishStatus::Idle);
        assert_eq!(
            answered.last_message.as_option().map(String::as_str),
            Some("admitted reply")
        );
        assert!(inner.claimed_queues.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn recovery_keeps_pending_closed_agents_and_repairs_initializing_without_resuming() {
        use paseo_core::agent_storage::AgentStatus as Status;

        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        store_idle_agent_with_a_previous_reply(&inner).await;
        for (status, flag, enabled, expected) in [
            (Status::Running, false, true, true),
            (Status::Closed, true, true, true),
            (Status::Initializing, false, true, false),
            (Status::Running, true, false, false),
        ] {
            inner
                .storage
                .update_with(LIFECYCLE_AGENT, |record| {
                    record.workspace_id = Some("missing".to_owned());
                    record.last_status = status;
                    record.resume_on_startup = Some(flag);
                })
                .unwrap();
            let ids = workspace_actions::reconcile_startup_status(&inner, enabled);
            assert_eq!(ids.iter().any(|id| id == LIFECYCLE_AGENT), expected);
            let record = inner.storage.get(LIFECYCLE_AGENT).unwrap().unwrap();
            assert_eq!(record.last_status, Status::Closed);
            assert_eq!(record.resume_on_startup, Some(expected));
        }
    }

    #[tokio::test]
    async fn recovery_purges_deleted_and_archived_recipients() {
        for archived in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let inner = test_inner(home.path(), counting_failed_resumer(Arc::default()));
            if archived {
                store_idle_agent_with_a_previous_reply(&inner).await;
                inner
                    .storage
                    .update_with(LIFECYCLE_AGENT, |record| {
                        record.archived_at = StoredOptionalNullable::Value(iso8601_utc_now());
                    })
                    .unwrap();
            }
            enqueue_test_message(&inner, "obsolete").await;
            // The message of a person brings an archived agent back. This is not one.
            let query = "UPDATE agent_message_queue_items SET unarchive = 0";
            with_agent_database(inner.paseo_home.clone(), move |database| {
                database
                    .write(|connection| Ok(connection.execute(query, [])?))
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap();
            let service = AgentService {
                inner: inner.clone(),
            };
            let recovery = service.prepare_queue_recovery().await.unwrap();
            assert!(!agent_queue_can_dispatch(&inner, LIFECYCLE_AGENT).await);
            assert!(queued_message_ids(&inner).await.is_empty());
            recovery.start();
        }
    }

    #[tokio::test]
    async fn recovery_replays_an_older_identical_prompt() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        store_idle_agent_with_a_previous_reply(&inner).await;
        enqueue_test_message(&inner, "unsent").await;
        persist_timeline_event(
            inner.clone(),
            LIFECYCLE_AGENT,
            "claude",
            &AgentTimelineItem::UserMessage {
                client_message_id: None,
                message_id: None,
                text: "queued prompt".into(),
                images: None,
                author: None,
            },
            None,
            None,
            None,
        )
        .await
        .unwrap();
        // Separate the two events deterministically even on a millisecond clock.
        with_agent_database(inner.paseo_home.clone(), |database| {
            create_sqlite_agent_message_queue_store(database)
                .mark_dispatching(LIFECYCLE_AGENT, ["unsent"], "2099-01-01T00:00:00.000Z")
                .map_err(|error| error.to_string())
        })
        .await
        .unwrap();
        let service = AgentService {
            inner: inner.clone(),
        };
        let _recovery = service.prepare_queue_recovery().await.unwrap();
        let rows = list_agent_queue(inner, LIFECYCLE_AGENT).await.unwrap();
        assert_eq!(rows[0].state, QueuedMessageState::Queued);
    }

    #[tokio::test]
    async fn recovery_completes_submitted_receipts_and_leaves_held_work_paused() {
        let home = tempfile::tempdir().unwrap();
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inner = test_inner(home.path(), counting_failed_resumer(launches.clone()));
        store_idle_agent_with_a_previous_reply(&inner).await;
        enqueue_test_message(&inner, "submitted").await;
        persist_timeline_event(
            inner.clone(),
            LIFECYCLE_AGENT,
            "claude",
            &AgentTimelineItem::UserMessage {
                client_message_id: Some("submitted".into()),
                message_id: None,
                text: "queued prompt".into(),
                images: None,
                author: None,
            },
            None,
            None,
            None,
        )
        .await
        .unwrap();
        mark_agent_queue_dispatching(inner.clone(), LIFECYCLE_AGENT, vec!["submitted".into()])
            .await
            .unwrap();
        let service = AgentService {
            inner: inner.clone(),
        };
        // A directory at the receipt path prevents atomic replacement even as root.
        let key = direct_message_receipt_key(LIFECYCLE_AGENT, "submitted");
        let path = direct_message_receipt_path(home.path(), &key);
        std::fs::create_dir_all(&path).unwrap();
        service.prepare_queue_recovery().await.unwrap().start();
        let rows = persisted_agent_queue(&inner, LIFECYCLE_AGENT)
            .await
            .unwrap();
        assert_eq!(rows[0].state, QueuedMessageState::Dispatching);
        assert!(!rows[0].held);
        assert!(!agent_queue_can_dispatch(&inner, LIFECYCLE_AGENT).await);
        let _session = register_fake_session(&inner, LIFECYCLE_AGENT).await;
        assert!(agent_queue_can_dispatch(&inner, LIFECYCLE_AGENT).await);
        assert_eq!(
            bounded(spawn_wait_for_finish(&inner)).await.unwrap().status,
            paseo_protocol::WaitForFinishStatus::Idle
        );

        enqueue_test_message(&inner, "held").await;
        mark_agent_queue_held(inner.clone(), LIFECYCLE_AGENT)
            .await
            .unwrap();
        std::fs::remove_dir(path).unwrap();
        service.prepare_queue_recovery().await.unwrap().start();
        assert_eq!(queued_message_ids(&inner).await, ["held"]);
        assert!(
            send_queued_test_message(&inner, "submitted")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            bounded(spawn_wait_for_finish(&inner)).await.unwrap().status,
            paseo_protocol::WaitForFinishStatus::Idle
        );
        assert_eq!(launches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_queued_send_ends_its_claim_on_a_queue_an_earlier_daemon_left() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        {
            // The earlier daemon admitted the row, then stopped before a session took it.
            let earlier = test_inner(home.path(), default_agent_resumer());
            store_idle_agent_with_a_previous_reply(&earlier).await;
            enqueue_test_message(&earlier, "stranded-message").await;
        }
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inner = test_inner(home.path(), counting_failed_resumer(launches.clone()));

        // A new queued send cannot resume Claude: only its own row is withdrawn.
        let error = bounded(send_queued_test_message(&inner, "new-message"))
            .await
            .expect_err("no session took the queue");
        assert!(matches!(error, SendAgentError::Resume(_)), "{error:?}");
        assert!(launches.load(Ordering::SeqCst) >= 1);
        assert_eq!(queued_message_ids(&inner).await, ["stranded-message"]);
        assert!(
            !agent_queue_can_dispatch(&inner, LIFECYCLE_AGENT).await,
            "the failed hand-off must not leave the queue claimed"
        );

        // Nothing dispatches the stranded row, so a wait with no timeout answers the stored
        // agent instead of waiting for it.
        let answered = bounded(spawn_wait_for_finish(&inner))
            .await
            .expect("wait task");
        assert_eq!(answered.status, paseo_protocol::WaitForFinishStatus::Idle);
        assert_eq!(
            answered.last_message.as_option().map(String::as_str),
            Some("previous reply")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wait_for_finish_on_an_admitted_message_returns_once_the_queue_is_held() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let (_session, mut unsettled_waits) =
            agent_with_an_undispatched_queued_message(&inner, "held-message").await;

        let mut wait = spawn_wait_for_finish(&inner);
        expect_unsettled(
            &mut unsettled_waits,
            &mut wait,
            "before the admitted message was dispatched",
        )
        .await;

        // The dispatch failed with no sender left to take the row back: the queue is held
        // until the next prompt, so nothing more runs.
        hold_agent_queue(inner.clone(), LIFECYCLE_AGENT).await;
        let answered = bounded(wait).await.expect("wait task");
        assert_eq!(answered.status, paseo_protocol::WaitForFinishStatus::Idle);
        assert_eq!(
            answered.last_message.as_option().map(String::as_str),
            Some("previous reply")
        );
    }

    /// A pause point whose every call hands the test a sender that lets the request go on.
    fn gated_subscription_hook(
        reached: mpsc::UnboundedSender<oneshot::Sender<()>>,
    ) -> SubscriptionTestHook {
        Arc::new(move || {
            let reached = reached.clone();
            Box::pin(async move {
                let (proceed, proceeding) = oneshot::channel();
                reached
                    .send(proceed)
                    .expect("test observes the pause point");
                let _ = proceeding.await;
            })
        })
    }

    #[test]
    fn clients_hello_notification_delivery_requires_opt_in() {
        let item = serde_json::from_value(json!({
            "type": "notification", "level": "error", "message": "stop hook failed"
        }))
        .unwrap();
        for enabled in [false, true] {
            let client = test_connection(1);
            client
                .ctx
                .set_delivery_capabilities(crate::router::DeliveryCapabilities {
                    timeline_notifications: enabled,
                    ..Default::default()
                });
            let implicit = implicit_agent_delivery(&client.ctx);
            assert!(implicit.streams);
            assert_eq!(supports_live_item(implicit.capabilities, &item), enabled);
        }
    }

    struct TestConnection {
        ctx: SessionContext,
        frames: mpsc::Receiver<crate::router::OutboundFrame>,
        disconnect: watch::Sender<bool>,
    }

    fn test_connection(connection_id: u64) -> TestConnection {
        let (disconnect, disconnect_watch) = watch::channel(false);
        let (outbound, frames) = crate::router::outbound_channel(64, disconnect_watch.clone());
        TestConnection {
            ctx: SessionContext::new(connection_id, outbound, disconnect_watch),
            frames,
            disconnect,
        }
    }

    fn subscribe_request(
        request_id: &str,
        subscription_id: Option<&str>,
    ) -> FetchAgentsRequestPayload {
        let subscribe = match subscription_id {
            Some(id) => json!({ "subscriptionId": id }),
            None => json!({}),
        };
        serde_json::from_value(json!({ "requestId": request_id, "subscribe": subscribe }))
            .expect("valid fetch_agents_request")
    }

    /// An agent record placed in a workspace for `cwd`, so the directory lists it.
    fn placed_agent_record(
        inner: &AgentServiceInner,
        agent_id: &str,
        cwd: &str,
        updated_at: &str,
    ) -> StoredAgentRecord {
        let project = get_or_create_active_project(
            &inner.projects,
            paseo_core::registry::ProjectAllocationInput {
                root_path: cwd.to_owned(),
                kind: paseo_core::registry::ProjectKind::NonGit,
                display_name: "project".to_owned(),
                project_key: None,
                timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
            },
        )
        .expect("create the project");
        let workspace_id = match inner
            .workspaces
            .list_all()
            .expect("list workspaces")
            .into_iter()
            .find(|workspace| workspace.project_id.as_ref() == Some(&project.project_id))
        {
            Some(workspace) => workspace.workspace_id,
            None => {
                let workspace = create_workspace_record(
                    project.project_id,
                    cwd.to_owned(),
                    paseo_core::registry::WorkspaceKind::Directory,
                    "workspace".to_owned(),
                    "2026-01-01T00:00:00.000Z".to_owned(),
                );
                inner
                    .workspaces
                    .upsert(workspace.clone())
                    .expect("store the workspace");
                workspace.workspace_id
            }
        };
        let mut record = StoredAgentRecord::minimal(agent_id, "claude", cwd, updated_at);
        record.workspace_id = Some(workspace_id);
        record
    }

    fn drain_session_messages(
        frames: &mut mpsc::Receiver<crate::router::OutboundFrame>,
    ) -> Vec<Value> {
        let mut messages = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            let crate::router::OutboundFrame::Text(text) = frame else {
                panic!("unexpected close frame");
            };
            let frame: Value = serde_json::from_str(&text).expect("outbound frames are JSON");
            messages.push(frame["message"].clone());
        }
        messages
    }

    #[tokio::test]
    async fn invalid_agent_cursor_releases_subscription_and_returns_rpc_code() {
        let home = tempfile::tempdir().unwrap();
        let service = AgentService {
            inner: test_inner(home.path(), default_agent_resumer()),
        };
        let mut connection = test_connection(1);
        let request = serde_json::from_value(json!({
            "requestId":"r", "subscribe":{}, "page":{"limit":1,"cursor":"!"}
        }))
        .unwrap();
        service.handle_fetch_list(&connection.ctx, request).await;
        let messages = drain_session_messages(&mut connection.frames);
        assert_eq!(messages[0]["type"], "rpc_error");
        assert_eq!(messages[0]["payload"]["code"], "invalid_cursor");
        assert!(service.inner.state.lock().await.subscribers.is_empty());
    }

    #[tokio::test]
    async fn agent_listing_prioritizes_live_permissions_then_unread_errors() {
        use paseo_core::agent_storage::{AgentStatus, AttentionReason};
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let cwd = home.path().to_str().unwrap();
        for (id, status) in [
            ("a", AgentStatus::Running),
            ("b", AgentStatus::Error),
            ("c", AgentStatus::Idle),
        ] {
            let mut record = placed_agent_record(&inner, id, cwd, "2026-01-02T00:00:00.000Z");
            record.last_status = status;
            if id == "b" {
                record.requires_attention = Some(true);
                record.attention_reason = StoredOptionalNullable::Value(AttentionReason::Error);
            }
            inner.storage.upsert(record).unwrap();
        }
        let permission = serde_json::from_value(json!({
            "id":"p", "name":"Read", "kind":"tool", "provider":"claude"
        }))
        .unwrap();
        inner
            .state
            .lock()
            .await
            .live
            .entry("c".into())
            .or_default()
            .pending_permissions
            .insert("p".into(), permission);
        let service = AgentService { inner };
        let request = serde_json::from_value(json!({
            "requestId":"r", "sort":[{"key":"status_priority","direction":"asc"}],
            "page":{"limit":2}
        }))
        .unwrap();
        let filter = DirectoryFilter::new(&request, false);
        let directory::Listing { entries, info, .. } = service
            .fetch_agent_entries(&request, &filter)
            .await
            .unwrap();
        assert_eq!(entries[0].agent.id, "c");
        assert_eq!(entries[0].agent.pending_permissions.len(), 1);
        assert_eq!(entries[1].agent.id, "b");
        assert!(info.has_more);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sequenced_agent_updates_follow_cursor_order() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let service = AgentService {
            inner: inner.clone(),
        };
        let mut connection = test_connection(1);
        connection.ctx.set_owned_subscriptions(true);
        let ids = connection.ctx.begin_subscription("fetch", None).unwrap();
        let key = ids.id.clone();
        let filter = DirectoryFilter::new(&subscribe_request("fetch", None), true);
        service
            .register_agent_subscriber(
                &connection.ctx,
                ids,
                Arc::new(filter),
                Some("generation".into()),
            )
            .await;
        let cwd = home.path().to_string_lossy();
        let mut a = placed_agent_record(&inner, "a", &cwd, "2026-01-01T00:00:00.000Z");
        let b = placed_agent_record(&inner, "b", &cwd, "2026-01-02T00:00:00.000Z");
        broadcast_agent_upsert(inner.clone(), a.clone(), None).await;
        broadcast_agent_upsert(inner.clone(), b.clone(), None).await;
        a.updated_at = "2026-01-03T00:00:00.000Z".into();
        broadcast_agent_upsert(inner.clone(), a, None).await;
        flush_agent_subscriber_bootstrap(&inner, &key, &HashMap::new(), true).await;
        // A previously versioned B must not move the cursor backwards once live.
        broadcast_agent_upsert(inner.clone(), b, None).await;
        broadcast_directory_update(&inner, "a", None, None, None).await;
        let frames = drain_session_messages(&mut connection.frames);
        assert_eq!(frames[0]["payload"]["agent"]["id"], "b");
        assert_eq!(frames[1]["payload"]["agent"]["id"], "a");
        assert_eq!(frames.last().unwrap()["payload"]["kind"], "remove");
        let seq: Vec<_> = frames
            .iter()
            .map(|frame| frame["payload"]["seq"].as_u64().unwrap())
            .collect();
        assert!(seq.windows(2).all(|pair| pair[0] < pair[1]), "{seq:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agent_updates_during_a_subscription_bootstrap_follow_its_response() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let cwd = home.path().to_string_lossy().into_owned();
        let listed = placed_agent_record(&inner, "agent-listed", &cwd, "2026-01-02T00:00:00.000Z");
        inner
            .storage
            .upsert(listed.clone())
            .expect("store the listed agent");

        let (reached, mut pauses) = mpsc::unbounded_channel();
        *inner
            .subscription_hooks
            .before_bootstrap_response
            .lock()
            .expect("test hook mutex") = Some(gated_subscription_hook(reached));
        let service = Arc::new(AgentService {
            inner: inner.clone(),
        });
        let mut connection = test_connection(1);
        connection.ctx.set_owned_subscriptions(true);
        let ctx = connection.ctx.clone();
        let request_service = service.clone();
        let request = tokio::spawn(async move {
            request_service
                .handle_fetch_list(&ctx, subscribe_request("fetch-1", None))
                .await;
        });

        // The snapshot is read; before its response goes out an agent is created, and an older
        // copy of the listed agent is published.
        let proceed = bounded(pauses.recv())
            .await
            .expect("the bootstrap pauses before its response");
        let created =
            placed_agent_record(&inner, "agent-created", &cwd, "2026-01-03T00:00:00.000Z");
        inner
            .storage
            .upsert(created.clone())
            .expect("store the created agent");
        broadcast_agent_upsert(inner.clone(), created, None).await;
        let mut stale = listed.clone();
        stale.updated_at = "2026-01-01T00:00:00.000Z".to_owned();
        broadcast_agent_upsert(inner.clone(), stale, None).await;
        proceed
            .send(())
            .expect("the request waits at the pause point");
        bounded(request).await.expect("the fetch request finishes");

        let messages = drain_session_messages(&mut connection.frames);
        let types: Vec<&str> = messages
            .iter()
            .map(|message| message["type"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            types,
            ["fetch_agents_response", "agent_update"],
            "the response comes first, then only the update its snapshot lacks: {messages:?}"
        );
        let response = &messages[0]["payload"];
        let listed_ids: Vec<&str> = response["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry["agent"]["id"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(listed_ids, ["agent-listed"]);
        let update = &messages[1]["payload"];
        assert_eq!(update["kind"], "upsert");
        assert_eq!(update["agent"]["id"], "agent-created");
        assert_eq!(update["subscriptionId"], response["subscriptionId"]);

        // Once bootstrapped, updates go straight to the subscriber.
        let mut later = listed.clone();
        later.updated_at = "2026-01-04T00:00:00.000Z".to_owned();
        broadcast_agent_upsert(inner.clone(), later, None).await;
        let messages = drain_session_messages(&mut connection.frames);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0]["payload"]["agent"]["id"], "agent-listed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_legacy_resubscription_leaves_no_subscriber_after_disconnect() {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        let inner = test_inner(home.path(), default_agent_resumer());
        let service = Arc::new(AgentService {
            inner: inner.clone(),
        });
        // A legacy source: its second agents subscription displaces the first.
        let connection = test_connection(1);
        service
            .handle_fetch_list(
                &connection.ctx,
                subscribe_request("fetch-1", Some("agents")),
            )
            .await;
        assert_eq!(inner.state.lock().await.subscribers.len(), 1);

        let (reached, mut pauses) = mpsc::unbounded_channel();
        *inner
            .subscription_hooks
            .before_displaced_release
            .lock()
            .expect("test hook mutex") = Some(gated_subscription_hook(reached));
        let ctx = connection.ctx.clone();
        let request_service = service.clone();
        let request = tokio::spawn(async move {
            request_service
                .handle_fetch_list(&ctx, subscribe_request("fetch-2", Some("agents")))
                .await;
        });
        let _proceed = bounded(pauses.recv())
            .await
            .expect("the resubscription waits for the displaced teardown");
        assert_eq!(inner.state.lock().await.subscribers.len(), 2);

        // Connection shutdown aborts the request at that await, then disconnects.
        request.abort();
        assert!(
            bounded(request)
                .await
                .expect_err("the request is aborted")
                .is_cancelled()
        );
        connection.disconnect.send_replace(true);

        bounded(async {
            while !inner.state.lock().await.subscribers.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }
}
