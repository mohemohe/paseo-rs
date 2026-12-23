use crate::control::{
    ClaudeControlClient, ClaudeInitializeResponse, ClaudeInterruptReceipt, CompletedHostControl,
    ControlLifecycleEvent, ControlState, DEFAULT_CONTROL_REQUEST_TIMEOUT, PendingControlKind,
    PendingPermission, PermissionResponseCompletion, PermissionResponseCompletionSender,
    PermissionResponseStart, SharedStdin, StdinState, lock_control,
};
use crate::error::{ClaudeControlError, ClaudeError, ClaudeProtocolError};
use crate::launch::{ClaudeCommandSpec, ClaudeFlagSettings, ClaudePermissionMode};
use crate::process::spawn_child_serialized;
use crate::prompt::ClaudePromptInput;
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome, Fork};
use crate::stderr::BoundedStderrTail;
use crate::translator::{
    ClaudeEventTranslator, InterruptionTarget, ObservedUsageWindow, PROVIDER,
    ReleasedDeferredSettlement, permission_request_from_wire, rate_limit_usage,
};
use crate::wire::{
    ClaudeControlRequest, ClaudeControlRequestInner, ClaudeControlResponse,
    ClaudeControlResponseSuccess, ClaudeInboundFrame, ClaudeOutboundFrame, ClaudeUserMessage,
    ClaudeWireCodec, btree_to_json_map,
};
use paseo_protocol::{
    AgentPermissionResponse, AgentRewindMode, AgentStreamEvent, AgentTimelineItem,
    NotificationLevel, PermissionRequestKind,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const CLOSE_GRACE: Duration = Duration::from_secs(2);
pub const DEFAULT_INITIALIZE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const END_NOTIFICATION_WAIT: Duration = Duration::from_millis(250);
const STDERR_FLUSH_WAIT: Duration = Duration::from_millis(150);
const STDERR_FLUSH_POLL: Duration = Duration::from_millis(10);
const PERMISSION_CANCELED_MESSAGE: &str = "Permission request canceled";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeProcessState {
    Starting,
    Ready {
        session_id: Option<String>,
    },
    InTurn {
        session_id: Option<String>,
    },
    Closing,
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    ProtocolFailed {
        error: String,
    },
}

impl std::fmt::Display for ClaudeProcessState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Starting => write!(formatter, "starting"),
            Self::Ready { .. } => write!(formatter, "ready"),
            Self::InTurn { .. } => write!(formatter, "in_turn"),
            Self::Closing => write!(formatter, "closing"),
            Self::Exited { .. } => write!(formatter, "exited"),
            Self::ProtocolFailed { .. } => write!(formatter, "protocol_failed"),
        }
    }
}

/// Session-local JSON-RPC endpoint. Notifications return None.
pub trait SdkMcpHandler: Send + Sync {
    fn server_name(&self) -> &str;
    fn handle(
        &self,
        message: Value,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<Value>> + Send + '_>>;
}

#[derive(Default)]
struct WakeupRoster {
    unconfirmed: bool,
    one_shots: usize,
}

struct SharedSession {
    wakeups: Mutex<WakeupRoster>,
    sdk_mcp: Option<Arc<dyn SdkMcpHandler>>,
    mcp_server_names: Vec<String>,
    control: Arc<Mutex<ControlState>>,
    process_state: Mutex<ClaudeProcessState>,
    stdin: SharedStdin,
    stderr_tail: Mutex<BoundedStderrTail>,
    session_id: Mutex<Option<String>>,
    user_turns: Mutex<VecDeque<String>>,
    interrupt_turn_boundaries: Mutex<BTreeMap<String, BTreeSet<String>>>,
    capabilities: Mutex<Vec<String>>,
    initialize_response: Mutex<Option<ClaudeInitializeResponse>>,
    closing: AtomicBool,
}

impl SharedSession {
    fn has_pending_work(&self) -> bool {
        let roster = self.wakeups.lock().unwrap_or_else(|e| e.into_inner());
        roster.unconfirmed || roster.one_shots > 0 || lock_control(&self.control).has_pending_work()
    }

    fn observe_stop(&self, input: &Value) {
        let mut roster = self.wakeups.lock().unwrap_or_else(|e| e.into_inner());
        roster.unconfirmed = false;
        // Older CLIs omit the roster. Preserve the last known counts in that case.
        if let Some(crons) = input["session_crons"].as_array() {
            roster.one_shots = crons
                .iter()
                .filter(|cron| cron["recurring"] != true)
                .count();
            lock_control(&self.control).session_crons = crons.len() - roster.one_shots;
        }
    }

    fn state(&self) -> ClaudeProcessState {
        self.process_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_state(&self, state: ClaudeProcessState) {
        *self
            .process_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
    }

    fn commit_ready_if_starting(&self) -> bool {
        let session_id = self.session_id();
        let mut state = self
            .process_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(*state, ClaudeProcessState::Starting) {
            *state = ClaudeProcessState::Ready { session_id };
            true
        } else {
            false
        }
    }

    fn begin_user_turn(&self, turn_id: String) {
        let session_id = self.session_id();
        let mut user_turns = self
            .user_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut state = self
            .process_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        user_turns.push_back(turn_id);
        if matches!(
            *state,
            ClaudeProcessState::Ready { .. } | ClaudeProcessState::InTurn { .. }
        ) {
            *state = ClaudeProcessState::InTurn { session_id };
        }
    }

    fn cancel_user_turn_submission(&self, turn_id: &str) {
        self.cancel_user_turns(&[turn_id.to_string()]);
    }

    fn cancel_user_turns(&self, turn_ids: &[String]) -> usize {
        let session_id = self.session_id();
        let mut user_turns = self
            .user_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut state = self
            .process_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed = 0;
        for turn_id in turn_ids {
            if let Some(position) = user_turns.iter().position(|active| active == turn_id) {
                user_turns.remove(position);
                removed += 1;
            }
        }
        if user_turns.is_empty() && matches!(*state, ClaudeProcessState::InTurn { .. }) {
            *state = ClaudeProcessState::Ready { session_id };
        }
        removed
    }

    fn record_interrupt_boundary(&self, request_id: &str) {
        let turns = self
            .user_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        self.interrupt_turn_boundaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(request_id.to_string(), turns);
    }

    fn interrupt_boundary(&self, request_id: &str) -> Option<BTreeSet<String>> {
        self.interrupt_turn_boundaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(request_id)
            .cloned()
    }

    fn clear_interrupt_boundary(&self, request_id: &str) {
        self.interrupt_turn_boundaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(request_id);
    }

    fn clear_interrupt_boundaries(&self) {
        self.interrupt_turn_boundaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn finish_user_turn(&self, turn_id: Option<&str>) {
        let session_id = self.session_id();
        let mut user_turns = self
            .user_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut state = self
            .process_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match turn_id {
            None => {
                user_turns.pop_front();
            }
            Some(finished) => {
                if let Some(position) = user_turns.iter().position(|active| active == finished) {
                    user_turns.remove(position);
                }
            }
        }
        if user_turns.is_empty() && matches!(*state, ClaudeProcessState::InTurn { .. }) {
            *state = ClaudeProcessState::Ready { session_id };
        }
    }

    fn user_turn_ids(&self) -> Vec<String> {
        self.user_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn session_id(&self) -> Option<String> {
        self.session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_session_id(&self, session_id: &str) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session_id.to_string());
    }

    fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_str()
            .to_string()
    }

    fn close_stdin(&self) {
        self.stdin.begin_close();
        self.clear_interrupt_boundaries();
    }
}

enum ActorInput {
    Frame(ClaudeInboundFrame),
    WorkflowOutputRead(ClaudeInboundFrame, Option<String>),
    LocalEvent(AgentStreamEvent),
    PlanApproved {
        id: String,
        input: BTreeMap<String, Value>,
        action: String,
    },
    ModelConfigured(Option<String>),
    ImageStore(crate::ProviderImageStore),
    InterruptStarted(String),
    InterruptFailed(String),
    ProtocolError(ClaudeProtocolError),
    StdoutEof,
    Exited(Option<i32>, Option<i32>),
    WaitFailed(String),
    Close,
}

fn control_lifecycle_listener(
    lifecycle_shared: Arc<SharedSession>,
    actor_input: UnboundedSender<ActorInput>,
) -> impl Fn(ControlLifecycleEvent) + Send + Sync + 'static {
    move |event| match event {
        ControlLifecycleEvent::UserSubmitted(turn_id) => {
            lifecycle_shared.begin_user_turn(turn_id);
        }
        ControlLifecycleEvent::ModelConfigured(model) => {
            let _ = actor_input.send(ActorInput::ModelConfigured(model));
        }
        ControlLifecycleEvent::InterruptStarted(request_id) => {
            lifecycle_shared.record_interrupt_boundary(&request_id);
            let _ = actor_input.send(ActorInput::InterruptStarted(request_id));
        }
        ControlLifecycleEvent::InterruptFailed(request_id) => {
            let _ = actor_input.send(ActorInput::InterruptFailed(request_id));
        }
    }
}

enum ProcessCommand {
    Kill,
}

enum FrameControlEffect {
    None,
    InterruptAccepted(Box<CompletedHostControl>),
    InterruptResponseRejected(Box<CompletedHostControl>),
    InterruptRejected(String),
}

/// Whether the command is Claude Code itself, with its own settings, rather than a wrapper.
pub fn stock_claude_launch(command: &str, args: &[String]) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return true;
    }
    let base = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "claude" | "claude.exe" | "claude.cmd" | "claude.bat" | "claude.ps1"
    ) && !args.iter().take_while(|arg| *arg != "--").any(|arg| {
        matches!(
            arg.split('=').next(),
            Some("--settings" | "--setting-sources" | "--bare")
        )
    })
}

// Command inherits the daemon environment before applying the launch overrides.
// Keep only the routing decision, never a copy of the credentials.
fn uses_daemon_login(
    overrides: &BTreeMap<String, String>,
    inherited: impl Fn(&str) -> Option<String>,
) -> bool {
    if ["HOME", "CLAUDE_CONFIG_DIR"].iter().any(|&key| {
        overrides
            .get(key)
            .is_some_and(|value| inherited(key).as_ref() != Some(value))
    }) {
        return false;
    }
    let effective = |key: &str| {
        overrides
            .get(key)
            .cloned()
            .or_else(|| inherited(key))
            .unwrap_or_default()
    };
    if [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ]
    .iter()
    .any(|key| !effective(key).trim().is_empty())
    {
        return false;
    }
    let base = effective("ANTHROPIC_BASE_URL");
    if !base.trim().is_empty()
        && !base
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case("https://api.anthropic.com")
    {
        return false;
    }
    ![
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|key| {
        matches!(
            effective(key).to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

struct Relaunch {
    // Runtime credentials stay out of the command spec and stored session options.
    http_mcp: Option<Value>,
    image_store: Option<crate::ProviderImageStore>,
    spec: ClaudeCommandSpec,
    initialize_timeout: Duration,
    flags: ClaudeFlagSettings,
    pending: bool,
    notice: Option<AgentStreamEvent>,
}

/// Owned native Claude CLI session. Public methods expose typed provider
/// operations and `AgentStreamEvent`; raw child-process handles remain private.
pub struct ClaudeAgentSession {
    launch: Box<Relaunch>,
    control: ClaudeControlClient,
    shared: Arc<SharedSession>,
    events: UnboundedReceiver<AgentStreamEvent>,
    usage_observations: Option<UnboundedReceiver<Vec<ObservedUsageWindow>>>,
    uses_daemon_login: bool,
    actor_input: UnboundedSender<ActorInput>,
    process_command: UnboundedSender<ProcessCommand>,
    tasks: Vec<JoinHandle<()>>,
    closed: bool,
    control_request_timeout: Duration,
}

impl ClaudeAgentSession {
    /// Spawn the child and complete the verified initialize control handshake.
    pub async fn start(spec: ClaudeCommandSpec) -> Result<Self, ClaudeError> {
        Self::start_with_initialize_timeout(spec, DEFAULT_INITIALIZE_HANDSHAKE_TIMEOUT).await
    }

    /// Spawn the child and complete the initialize handshake with a caller-supplied deadline.
    pub async fn start_with_initialize_timeout(
        spec: ClaudeCommandSpec,
        initialize_timeout: Duration,
    ) -> Result<Self, ClaudeError> {
        Self::start_inner(spec, initialize_timeout, None, None).await
    }

    pub async fn start_with_sdk_mcp(
        spec: ClaudeCommandSpec,
        handler: Option<Arc<dyn SdkMcpHandler>>,
    ) -> Result<Self, ClaudeError> {
        Self::start_inner(spec, DEFAULT_INITIALIZE_HANDSHAKE_TIMEOUT, handler, None).await
    }

    /// `servers` are the MCP servers Claude connects to itself; `handler` answers for one that
    /// lives in this process.
    pub async fn start_with_mcp(
        spec: ClaudeCommandSpec,
        handler: Option<Arc<dyn SdkMcpHandler>>,
        servers: Option<Value>,
    ) -> Result<Self, ClaudeError> {
        Self::start_inner(spec, DEFAULT_INITIALIZE_HANDSHAKE_TIMEOUT, handler, servers).await
    }

    async fn start_inner(
        spec: ClaudeCommandSpec,
        initialize_timeout: Duration,
        handler: Option<Arc<dyn SdkMcpHandler>>,
        http_mcp: Option<Value>,
    ) -> Result<Self, ClaudeError> {
        let program = spec.program.display().to_string();
        let mut session =
            Self::spawn_uninitialized(handler, http_mcp, spec, initialize_timeout).await?;
        let server = session.shared.sdk_mcp.as_ref().map(|h| h.server_name());
        match timeout(
            initialize_timeout,
            session
                .control
                .initialize_with_mcp(server, session.launch.http_mcp.as_ref()),
        )
        .await
        {
            Ok(Ok(response)) => {
                *session
                    .shared
                    .initialize_response
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(response);
                Ok(session)
            }
            Ok(Err(error)) => {
                session.force_close().await;
                Err(error)
            }
            Err(_) => {
                session.force_close().await;
                Err(ClaudeError::InitializeTimeout {
                    program,
                    timeout_ms: initialize_timeout.as_millis() as u64,
                    stderr_tail: session.stderr_tail(),
                })
            }
        }
    }

    async fn spawn_uninitialized(
        sdk_mcp: Option<Arc<dyn SdkMcpHandler>>,
        http_mcp: Option<Value>,
        spec: ClaudeCommandSpec,
        initialize_timeout: Duration,
    ) -> Result<Self, ClaudeError> {
        let (program, args) = crate::providers::session::wrapped_command(
            &spec.wrap,
            spec.program.clone(),
            &spec.args,
        );
        let mut command = Command::new(&program);
        command
            .args(&args)
            .current_dir(&spec.cwd)
            .envs(crate::login_shell::child_env())
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child =
            spawn_child_serialized(&mut command).map_err(|error| ClaudeError::SpawnFailed {
                program: program.display().to_string(),
                kind: error.kind(),
                message: error.to_string(),
            })?;
        let stdin = child.stdin.take().ok_or_else(|| ClaudeError::Io {
            operation: "capture Claude stdin",
            kind: std::io::ErrorKind::BrokenPipe,
            message: "stdin pipe was not available".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| ClaudeError::Io {
            operation: "capture Claude stdout",
            kind: std::io::ErrorKind::BrokenPipe,
            message: "stdout pipe was not available".to_string(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| ClaudeError::Io {
            operation: "capture Claude stderr",
            kind: std::io::ErrorKind::BrokenPipe,
            message: "stderr pipe was not available".to_string(),
        })?;

        let control_state = Arc::new(Mutex::new(ControlState::default()));
        for (index, arg) in spec.args.iter().enumerate() {
            if let Some(mode) = arg.strip_prefix("--permission-mode=") {
                lock_control(&control_state).observe_mode(mode);
            } else if arg == "--permission-mode"
                && let Some(mode) = spec.args.get(index + 1)
            {
                lock_control(&control_state).observe_mode(mode);
            }
        }
        let stdin_writer: Box<dyn tokio::io::AsyncWrite + Send + Unpin> = Box::new(stdin);
        let stdin: SharedStdin = Arc::new(StdinState::new(stdin_writer));
        let mut mcp_server_names = spec.mcp_server_names.clone();
        if let Some(handler) = &sdk_mcp {
            let name = handler.server_name().to_owned();
            if !mcp_server_names.contains(&name) {
                mcp_server_names.push(name);
            }
        }
        if let Some(Value::Object(servers)) = &http_mcp {
            for name in servers.keys() {
                if !mcp_server_names.contains(name) {
                    mcp_server_names.push(name.clone());
                }
            }
        }
        let shared = Arc::new(SharedSession {
            wakeups: Mutex::default(),
            sdk_mcp,
            mcp_server_names,
            control: control_state.clone(),
            process_state: Mutex::new(ClaudeProcessState::Starting),
            stdin: stdin.clone(),
            stderr_tail: Mutex::new(BoundedStderrTail::default()),
            session_id: Mutex::new(spec.selected_session()),
            user_turns: Mutex::new(VecDeque::new()),
            interrupt_turn_boundaries: Mutex::new(BTreeMap::new()),
            capabilities: Mutex::new(Vec::new()),
            initialize_response: Mutex::new(None),
            closing: AtomicBool::new(false),
        });

        let (actor_input, actor_receiver) = unbounded_channel::<ActorInput>();
        // Seed the fallback before the stdout reader can enqueue any frames.
        if let Some(model) = spec
            .args
            .iter()
            .find_map(|arg| arg.strip_prefix("--model="))
        {
            let _ = actor_input.send(ActorInput::ModelConfigured(Some(model.to_owned())));
        }
        let (usage_sender, usage_receiver) = unbounded_channel();
        let (event_sender, event_receiver) = unbounded_channel::<AgentStreamEvent>();
        let (process_command, process_command_receiver) = unbounded_channel::<ProcessCommand>();

        let control = ClaudeControlClient::new(control_state, stdin).with_lifecycle_listener(
            control_lifecycle_listener(shared.clone(), actor_input.clone()),
        );
        let tasks = vec![
            tokio::spawn(read_stdout(stdout, actor_input.clone())),
            tokio::spawn(read_stderr(stderr, shared.clone())),
            tokio::spawn(wait_for_child(
                child,
                process_command_receiver,
                actor_input.clone(),
            )),
            tokio::spawn(run_actor(
                actor_receiver,
                actor_input.downgrade(),
                shared.clone(),
                control.clone(),
                event_sender,
                usage_sender,
                process_command.clone(),
            )),
        ];

        Ok(Self {
            uses_daemon_login: stock_claude_launch(&spec.program.to_string_lossy(), &spec.args)
                && uses_daemon_login(&spec.env, |key| {
                    crate::login_shell::var(key).and_then(|v| v.into_string().ok())
                }),
            launch: Box::new(Relaunch {
                http_mcp,
                image_store: None,
                spec,
                initialize_timeout,
                flags: ClaudeFlagSettings::default(),
                pending: false,
                notice: None,
            }),
            control,
            shared,
            events: event_receiver,
            usage_observations: Some(usage_receiver),
            actor_input,
            process_command,
            tasks,
            closed: false,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
        })
    }

    pub fn control(&self) -> &ClaudeControlClient {
        &self.control
    }

    pub fn initialize_response(&self) -> Option<ClaudeInitializeResponse> {
        self.shared
            .initialize_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Return Claude's supported commands from the completed initialize handshake.
    pub fn list_commands(&self) -> Vec<paseo_protocol::AgentSlashCommand> {
        let response = self
            .shared
            .initialize_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        response
            .as_ref()
            .and_then(|init| init.raw.get("commands"))
            .and_then(|value| value.as_array())
            .map(|rows| crate::discovery::slash_commands(rows))
            .unwrap_or_default()
    }

    pub fn process_state(&self) -> ClaudeProcessState {
        if self.launch.pending {
            return ClaudeProcessState::Ready {
                session_id: self.session_id(),
            };
        }
        self.shared.state()
    }

    pub fn session_id(&self) -> Option<String> {
        self.shared.session_id()
    }

    /// A permission remains reserved through its response write. Also allow the
    /// daemon to consume buffered events before it decides to retire this session.
    pub fn can_stop_runtime(&self) -> bool {
        matches!(self.process_state(), ClaudeProcessState::Ready { .. })
            && self.received_event_count() == 0
            && self.shared.user_turn_ids().is_empty()
            && !self.shared.has_pending_work()
    }

    pub fn stderr_tail(&self) -> String {
        self.shared.stderr_tail()
    }

    pub fn ignored_unknown_control_responses(&self) -> usize {
        lock_control(&self.shared.control).ignored_unknown_responses
    }

    pub fn uses_daemon_login(&self) -> bool {
        self.uses_daemon_login
    }

    /// Account observations stay off the public timeline and agent event stream.
    pub fn take_usage_observations(
        &mut self,
    ) -> Option<UnboundedReceiver<Vec<ObservedUsageWindow>>> {
        self.usage_observations.take()
    }

    pub async fn next_event(&mut self) -> Option<AgentStreamEvent> {
        // The daemon selects between events and incoming commands. EOF here
        // would retire the monitor before it could dispatch the next prompt.
        if self.launch.pending {
            return std::future::pending().await;
        }
        if let Some(notice) = self.launch.notice.take() {
            return Some(notice);
        }
        self.events.recv().await
    }

    /// The next event already received, without waiting for one.
    pub fn try_next_event(&mut self) -> Option<AgentStreamEvent> {
        self.launch
            .notice
            .take()
            .or_else(|| self.events.try_recv().ok())
    }

    /// Show a warning in the agent's timeline ahead of what the CLI sends.
    pub fn warn(&mut self, message: String) {
        self.launch.notice = Some(AgentStreamEvent::Timeline {
            provider: PROVIDER.to_owned(),
            item: Box::new(AgentTimelineItem::Notification {
                level: NotificationLevel::Warning,
                message,
            }),
            turn_id: None,
            turn_metrics: None,
        });
    }

    /// How many provider events are already received and waiting to be drained.
    pub fn received_event_count(&self) -> usize {
        self.events.len() + usize::from(self.launch.notice.is_some())
    }

    /// Send a prompt. Text, base64 images and rendered attachments are sent
    /// as `message.content` blocks like upstream's `toSdkUserMessage`.
    /// Store the returned provider user UUID with the submitted prompt for rewind.
    /// This is the UUID sent on stdin even when the CLI does not echo a user event.
    pub async fn send_prompt(
        &mut self,
        prompt: impl Into<ClaudePromptInput>,
    ) -> Result<String, ClaudeError> {
        self.send_user_message(prompt.into(), None).await
    }

    /// Send a next-turn steering prompt using the verified `priority:"next"` input form.
    /// The returned UUID can also appear as a queued command's `source_uuid`.
    pub async fn steer(
        &mut self,
        prompt: impl Into<ClaudePromptInput>,
    ) -> Result<String, ClaudeError> {
        self.send_user_message(prompt.into(), Some("next")).await
    }

    /// Deadline for `set_permission_mode`, `set_model` and
    /// `apply_flag_settings` (default [`DEFAULT_CONTROL_REQUEST_TIMEOUT`]).
    pub fn set_control_request_timeout(&mut self, deadline: Duration) {
        self.control_request_timeout = deadline;
    }

    /// Last launched, reported or acknowledged mode, including plan approvals.
    pub fn current_permission_mode_id(&self) -> Option<String> {
        lock_control(&self.shared.control).current_mode.clone()
    }

    /// Switch the live permission mode (`set_permission_mode`).
    pub async fn set_permission_mode(
        &mut self,
        mode: ClaudePermissionMode,
    ) -> Result<(), ClaudeError> {
        self.ensure_running().await?;
        self.control
            .set_permission_mode(mode, self.control_request_timeout)
            .await
    }

    /// Switch the live model (`set_model`); `None` restores Claude Code's default.
    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        self.ensure_running().await?;
        self.control
            .set_model(model, self.control_request_timeout)
            .await?;
        self.launch
            .spec
            .replace_flag("--model", model.map(str::trim).filter(|id| !id.is_empty()));
        Ok(())
    }

    /// Merge flag settings into the live session (`apply_flag_settings`).
    pub async fn apply_flag_settings(
        &mut self,
        settings: &ClaudeFlagSettings,
    ) -> Result<(), ClaudeError> {
        self.ensure_running().await?;
        self.control
            .apply_flag_settings(settings, self.control_request_timeout)
            .await?;
        let flags = &mut self.launch.flags;
        flags.effort_level = settings.effort_level.or(flags.effort_level);
        flags.fast_mode = settings.fast_mode.or(flags.fast_mode);
        flags.ultracode = settings.ultracode.or(flags.ultracode);
        Ok(())
    }

    /// Configure before the first prompt, and preserve the store across rewinds.
    pub fn set_image_store(&mut self, store: crate::ProviderImageStore) {
        self.launch.image_store = Some(store.clone());
        let _ = self.actor_input.send(ActorInput::ImageStore(store));
    }

    async fn ensure_running(&mut self) -> Result<(), ClaudeError> {
        if self.launch.pending {
            let mut next = Box::pin(Self::start_inner(
                self.launch.spec.clone(),
                self.launch.initialize_timeout,
                self.shared.sdk_mcp.clone(),
                self.launch.http_mcp.clone(),
            ))
            .await?;
            next.control.inherit_plan_resume_mode(&self.control);
            next.control_request_timeout = self.control_request_timeout;
            if let Some(store) = self.launch.image_store.clone() {
                next.set_image_store(store);
            }
            if !self.launch.flags.is_empty() {
                next.control
                    .apply_flag_settings(&self.launch.flags, self.control_request_timeout)
                    .await?;
                next.launch.flags = self.launch.flags;
            }
            *self = next;
        }
        self.ensure_live()
    }

    /// Rewind an idle session before the user UUID returned by send_prompt or steer.
    /// Cancel and settle any active turn first. On a conversation cut the old actor
    /// is stopped; the next prompt or live configuration change starts a new one.
    pub async fn rewind(&mut self, message_id: &str, mode: AgentRewindMode) -> ClaudeRewindOutcome {
        use ClaudeRewindOutcome::{Applied, NotApplied, Unknown};

        if !matches!(self.process_state(), ClaudeProcessState::Ready { .. }) {
            return NotApplied("Claude session is not idle".into());
        }
        let Some(session_id) = self.session_id() else {
            return NotApplied("Claude session is not ready for rewind".into());
        };
        let spec = self.launch.spec.clone();
        let source = session_id.clone();
        let target = message_id.to_owned();
        let (target_uuid, fork) = match tokio::task::spawn_blocking(move || {
            Fork::prepare(&spec, &source, &target, mode == AgentRewindMode::Files)
        })
        .await
        {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(error)) => return NotApplied(error.to_string()),
            Err(error) => return NotApplied(error.to_string()),
        };
        if mode != AgentRewindMode::Conversation {
            if let Err(error) = self.ensure_running().await {
                return NotApplied(error.to_string());
            }
            let response = match self
                .control
                .rewind_files(&target_uuid, self.control_request_timeout)
                .await
            {
                Ok(response) => Value::Object(response.response.unwrap_or_default()),
                Err(ClaudeError::Control(ClaudeControlError::Remote { error, .. })) => {
                    return NotApplied(error);
                }
                Err(error) => return Unknown(error.to_string()),
            };
            match response["canRewind"].as_bool() {
                Some(true) => {}
                Some(false) => {
                    return NotApplied(
                        response["error"]
                            .as_str()
                            .unwrap_or("No file checkpoint found")
                            .to_owned(),
                    );
                }
                None => return Unknown("Claude rewind_files response omitted canRewind".into()),
            }
        }
        let Some(fork) = fork else {
            return Applied {
                cut: ClaudeRewindCut::AtTarget,
                new_session_id: session_id,
            };
        };
        let (fresh, new_session_id, cut) = match fork.persist().await {
            Ok(result) => result,
            Err(error) if mode == AgentRewindMode::Both => {
                return NotApplied(format!("Files rewound, conversation unchanged: {error}"));
            }
            Err(error) => return NotApplied(error.to_string()),
        };
        // Only rebinding commits the conversation rewind. Retire the old actor
        // and its queued events before exposing the new provider handle.
        if !self.launch.pending {
            self.force_close().await;
            while self.events.try_recv().is_ok() {}
        }
        if let Some(mode) = self
            .current_permission_mode_id()
            .and_then(|s| ClaudePermissionMode::parse(&s).ok())
        {
            self.launch
                .spec
                .replace_flag("--permission-mode", Some(mode.as_str()));
        }
        self.launch
            .spec
            .replace_flag("--resume", (!fresh).then_some(&new_session_id));
        self.launch
            .spec
            .replace_flag("--session-id", fresh.then_some(&new_session_id));
        self.shared.set_session_id(&new_session_id);
        self.launch.pending = true;
        Applied {
            cut,
            new_session_id,
        }
    }

    async fn send_user_message(
        &mut self,
        prompt: ClaudePromptInput,
        priority: Option<&str>,
    ) -> Result<String, ClaudeError> {
        self.ensure_running().await?;
        let uuid = Uuid::new_v4().to_string();
        let mut message = ClaudeUserMessage::with_content(prompt.to_content(), uuid.clone());
        message.priority = priority.map(ToOwned::to_owned);
        let write_result = self
            .control
            .write_frame(&ClaudeOutboundFrame::User(message))
            .await;
        if let Err(error) = write_result {
            self.shared.cancel_user_turn_submission(&uuid);
            return Err(error);
        }
        Ok(uuid)
    }

    pub async fn interrupt(
        &mut self,
        cancel_queued: bool,
    ) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        self.ensure_live()?;
        if cancel_queued {
            let supported = self
                .shared
                .capabilities
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|capability| capability == "interrupt_cancel_queued_v1");
            if !supported {
                return Err(ClaudeError::Unsupported {
                    feature: "interrupt.cancel_queued",
                    reason: "Claude has not advertised interrupt_cancel_queued_v1".to_string(),
                });
            }
        }
        self.control.interrupt(cancel_queued).await
    }

    /// Called by the daemon after its interrupt wait times out, so a Claude that
    /// never answers the interrupt cannot keep the turn's result deferred or the
    /// runtime busy.
    pub fn expire_pending_interrupts(&mut self) {
        self.control.expire_pending_interrupts();
    }

    pub async fn cancel_message(
        &mut self,
        message_uuid: impl Into<String>,
    ) -> Result<bool, ClaudeError> {
        self.ensure_live()?;
        self.control.cancel_message(message_uuid).await
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        self.ensure_live()?;
        let start = {
            let mut state = lock_control(&self.shared.control);
            state.begin_permission_response(request_id, &response)
        };
        match start {
            PermissionResponseStart::Invalid(error) => Err(error),
            PermissionResponseStart::Unknown => Err(ClaudeError::UnknownPermission {
                id: request_id.to_string(),
            }),
            PermissionResponseStart::InFlight {
                control_request_id,
                response_matches,
                completion,
            } => {
                if !response_matches {
                    return Err(ClaudeError::InvalidState {
                        expected: "an idempotent permission response retry",
                        actual: format!(
                            "permission request `{request_id}` already has a different response in flight"
                        ),
                    });
                }
                wait_permission_response(completion, &control_request_id).await
            }
            PermissionResponseStart::Write {
                pending,
                target_mode,
                completion,
                completion_sender,
            } => {
                let control_request_id = pending.control_request_id.clone();
                let wire_response = permission_response_wire(&pending, &response);
                let frame = ClaudeOutboundFrame::ControlResponse(ClaudeControlResponse::success(
                    control_request_id.clone(),
                    btree_to_json_map(&wire_response),
                ));
                // Keep mode switching and delivery alive across cancellation of the caller.
                let control = self.control.clone();
                let state = self.shared.control.clone();
                let deadline = self.control_request_timeout;
                let id = control_request_id.clone();
                let plan_event = target_mode.map(|_| ActorInput::PlanApproved {
                    id: pending.tool_use_id.clone(),
                    input: pending.input.clone(),
                    action: match &response {
                        AgentPermissionResponse::Allow {
                            selected_action_id: Some(action),
                            ..
                        } => action.clone(),
                        _ => "implement".into(),
                    },
                });
                let actor = self.actor_input.clone();
                let write = async move {
                    if let Some(mode) = target_mode {
                        control.set_live_mode(mode, deadline).await?;
                        if !lock_control(&state).is_responding(&id) {
                            return Err(ClaudeError::Control(ClaudeControlError::Cancelled {
                                request_id: id,
                            }));
                        }
                    }
                    if let Some(event) = plan_event {
                        let _ = actor.send(event);
                    }
                    control.write_frame(&frame).await
                };
                spawn_permission_response_write(
                    self.shared.control.clone(),
                    self.actor_input.clone(),
                    pending,
                    request_id.to_string(),
                    response,
                    completion_sender,
                    write,
                );
                wait_permission_response(completion, &control_request_id).await
            }
        }
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        self.launch.pending = false;
        if self.closed {
            return Ok(());
        }
        self.shared.closing.store(true, Ordering::SeqCst);
        if !matches!(
            self.shared.state(),
            ClaudeProcessState::Exited { .. } | ClaudeProcessState::ProtocolFailed { .. }
        ) {
            self.shared.set_state(ClaudeProcessState::Closing);
        }
        let cancelled_permissions = {
            let mut state = lock_control(&self.shared.control);
            state.fail_all("Claude session is closing")
        };
        for permission in cancelled_permissions {
            self.emit_local_event(AgentStreamEvent::PermissionResolved {
                provider: PROVIDER.to_string(),
                request_id: permission.public_id,
                resolution: AgentPermissionResponse::Deny {
                    selected_action_id: None,
                    message: Some(PERMISSION_CANCELED_MESSAGE.to_string()),
                    interrupt: None,
                },
            });
        }
        let _ = self.actor_input.send(ActorInput::Close);
        self.shared.close_stdin();
        let deadline = std::time::Instant::now() + CLOSE_GRACE;
        while std::time::Instant::now() < deadline {
            if matches!(
                self.shared.state(),
                ClaudeProcessState::Exited { .. } | ClaudeProcessState::ProtocolFailed { .. }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !matches!(
            self.shared.state(),
            ClaudeProcessState::Exited { .. } | ClaudeProcessState::ProtocolFailed { .. }
        ) {
            let _ = self.process_command.send(ProcessCommand::Kill);
        }
        self.join_tasks(Duration::from_secs(2)).await;
        self.closed = true;
        Ok(())
    }

    async fn force_close(&mut self) {
        self.shared.closing.store(true, Ordering::SeqCst);
        let _ = self.process_command.send(ProcessCommand::Kill);
        let _ = self.actor_input.send(ActorInput::Close);
        self.shared.close_stdin();
        self.join_tasks(Duration::from_secs(1)).await;
        self.closed = true;
    }

    async fn join_tasks(&mut self, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        let mut expired = false;
        while !self.tasks.is_empty() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                expired = true;
                break;
            }
            let joined = {
                let task = self
                    .tasks
                    .first_mut()
                    .expect("a task must exist while the task list is non-empty");
                tokio::time::timeout(remaining, task).await
            };
            if joined.is_ok() {
                self.tasks.remove(0);
            } else {
                expired = true;
                break;
            }
        }
        if expired {
            for task in &self.tasks {
                task.abort();
            }
        }
        while !self.tasks.is_empty() {
            let joined = {
                let task = self
                    .tasks
                    .first_mut()
                    .expect("a task must exist while the task list is non-empty");
                task.await
            };
            let _ = joined;
            self.tasks.remove(0);
        }
    }

    fn ensure_live(&self) -> Result<(), ClaudeError> {
        match self.shared.state() {
            ClaudeProcessState::Exited { .. } | ClaudeProcessState::Closing => {
                Err(ClaudeError::Closed)
            }
            ClaudeProcessState::ProtocolFailed { error } => Err(ClaudeError::InvalidState {
                expected: "a live Claude protocol session",
                actual: format!("protocol_failed ({error})"),
            }),
            _ => Ok(()),
        }
    }

    fn emit_local_event(&self, event: AgentStreamEvent) {
        // Local provider events use the same stream as CLI-translated events.
        // Permission resolution is emitted only after its wire write succeeds.
        let _ = self.actor_input.send(ActorInput::LocalEvent(event));
    }
}

impl Drop for ClaudeAgentSession {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::SeqCst);
        let _cancelled_permissions = {
            let mut state = lock_control(&self.shared.control);
            state.fail_all("Claude session was dropped")
        };
        self.shared.close_stdin();
        let _ = self.process_command.send(ProcessCommand::Kill);
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

fn permission_response_wire(
    pending: &PendingPermission,
    response: &AgentPermissionResponse,
) -> BTreeMap<String, Value> {
    let mut output = BTreeMap::new();
    match response {
        AgentPermissionResponse::Allow {
            updated_input,
            updated_permissions,
            ..
        } => {
            output.insert("behavior".to_string(), Value::String("allow".to_string()));
            output.insert(
                "updatedInput".to_string(),
                Value::Object(btree_to_json_map(
                    if pending.kind == PermissionRequestKind::Question {
                        &pending.input
                    } else {
                        updated_input.as_ref().unwrap_or(&pending.input)
                    },
                )),
            );
            let updates: Vec<_> = updated_permissions
                .iter()
                .flatten()
                .filter(|item| {
                    matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("addRules" | "replaceRules" | "removeRules")
                    ) && item.get("rules").is_some_and(Value::is_array)
                        && item.get("behavior").is_some_and(Value::is_string)
                        && item.get("destination").is_some_and(Value::is_string)
                })
                .map(|item| Value::Object(btree_to_json_map(item)))
                .collect();
            if !updates.is_empty() {
                output.insert("updatedPermissions".into(), Value::Array(updates));
            }
        }
        AgentPermissionResponse::Deny {
            message, interrupt, ..
        } => {
            output.insert("behavior".to_string(), Value::String("deny".to_string()));
            output.insert(
                "message".to_string(),
                Value::String(
                    message
                        .clone()
                        .unwrap_or_else(|| "Permission request denied".to_string()),
                ),
            );
            if let Some(interrupt) = interrupt {
                output.insert("interrupt".to_string(), Value::Bool(*interrupt));
            }
        }
    }
    output.insert(
        "toolUseID".to_string(),
        Value::String(pending.tool_use_id.clone()),
    );
    output
}

fn spawn_permission_response_write(
    control_state: Arc<Mutex<ControlState>>,
    actor_input: UnboundedSender<ActorInput>,
    pending: PendingPermission,
    public_id: String,
    response: AgentPermissionResponse,
    completion_sender: PermissionResponseCompletionSender,
    write: impl std::future::Future<Output = Result<(), ClaudeError>> + Send + 'static,
) {
    let _write_task = tokio::spawn(async move {
        let control_request_id = pending.control_request_id.clone();
        let write_result = write.await;
        let should_resolve = if write_result.is_ok() {
            let mut state = lock_control(&control_state);
            state
                .finish_permission_response_success(&control_request_id)
                .is_some()
        } else {
            lock_control(&control_state).restore_permission_response(&control_request_id);
            false
        };
        if should_resolve {
            let _ = actor_input.send(ActorInput::LocalEvent(
                AgentStreamEvent::PermissionResolved {
                    provider: PROVIDER.to_string(),
                    request_id: public_id,
                    resolution: response,
                },
            ));
        }
        let _ = completion_sender.send_replace(Some(write_result));
    });
}

async fn wait_permission_response(
    mut completion: PermissionResponseCompletion,
    control_request_id: &str,
) -> Result<(), ClaudeError> {
    loop {
        if let Some(result) = completion.borrow().clone() {
            return result;
        }
        if completion.changed().await.is_err() {
            if let Some(result) = completion.borrow().clone() {
                return result;
            }
            return Err(ClaudeError::Control(ClaudeControlError::ChannelClosed {
                request_id: control_request_id.to_string(),
                reason: "permission response writer was dropped before reporting completion"
                    .to_string(),
            }));
        }
    }
}

fn spawn_control_response_write(control: &ClaudeControlClient, frame: ClaudeOutboundFrame) {
    let Ok(completion) = control.enqueue_frame(&frame) else {
        return;
    };
    let _write_task = tokio::spawn(async move {
        let _ = completion.await;
    });
}

// One padded base64 image plus room for the surrounding Claude JSON.
const CLAUDE_STDOUT_MAX_LINE_BYTES: usize =
    crate::provider_image::MAX_BYTES.div_ceil(3) * 4 + 4 * 1024 * 1024;

async fn read_stdout(mut stdout: ChildStdout, sender: UnboundedSender<ActorInput>) {
    let mut codec = ClaudeWireCodec::with_max_line_bytes(CLAUDE_STDOUT_MAX_LINE_BYTES);
    let mut buffer = [0_u8; 8192];
    loop {
        match stdout.read(&mut buffer).await {
            Ok(0) => {
                match codec.finish_eof() {
                    Ok(frames) => {
                        for frame in frames {
                            if sender.send(ActorInput::Frame(frame)).is_err() {
                                return;
                            }
                        }
                        let _ = sender.send(ActorInput::StdoutEof);
                    }
                    Err(error) => {
                        let _ = sender.send(ActorInput::ProtocolError(error));
                        let _ = sender.send(ActorInput::StdoutEof);
                    }
                }
                return;
            }
            Ok(read) => {
                let (frames, error) = codec.feed_chunk_batch(&buffer[..read]);
                for frame in frames {
                    if sender.send(ActorInput::Frame(frame)).is_err() {
                        return;
                    }
                }
                if let Some(error) = error {
                    let _ = sender.send(ActorInput::ProtocolError(error));
                    let _ = sender.send(ActorInput::StdoutEof);
                    return;
                }
            }
            Err(error) => {
                let _ = sender.send(ActorInput::ProtocolError(
                    ClaudeProtocolError::invalid_field("stdout", "<read>", error.to_string()),
                ));
                let _ = sender.send(ActorInput::StdoutEof);
                return;
            }
        }
    }
}

async fn read_stderr(mut stderr: ChildStderr, shared: Arc<SharedSession>) {
    let mut buffer = [0_u8; 4096];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) => return,
            Ok(read) => shared
                .stderr_tail
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_bytes(&buffer[..read]),
            Err(_) => return,
        }
    }
}

async fn wait_for_child(
    mut child: Child,
    mut commands: UnboundedReceiver<ProcessCommand>,
    sender: UnboundedSender<ActorInput>,
) {
    let mut commands_open = true;
    loop {
        tokio::select! {
            status = child.wait() => {
                match status {
                    Ok(status) => {
                        let _ = sender.send(ActorInput::Exited(status.code(), exit_signal(&status)));
                    }
                    Err(error) => {
                        let _ = sender.send(ActorInput::WaitFailed(error.to_string()));
                    }
                }
                return;
            }
            command = commands.recv(), if commands_open => {
                match command {
                    Some(ProcessCommand::Kill) => {
                        let _ = child.start_kill();
                    }
                    None => {
                        commands_open = false;
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

struct InterruptBoundaryCleanup {
    shared: Arc<SharedSession>,
}

impl Drop for InterruptBoundaryCleanup {
    fn drop(&mut self) {
        self.shared.clear_interrupt_boundaries();
    }
}

async fn run_actor(
    mut input: UnboundedReceiver<ActorInput>,
    sender: tokio::sync::mpsc::WeakUnboundedSender<ActorInput>,
    shared: Arc<SharedSession>,
    control: ClaudeControlClient,
    events: UnboundedSender<AgentStreamEvent>,
    usage_observations: UnboundedSender<Vec<ObservedUsageWindow>>,
    process_command: UnboundedSender<ProcessCommand>,
) {
    let _interrupt_boundary_cleanup = InterruptBoundaryCleanup {
        shared: shared.clone(),
    };
    let mut translator = ClaudeEventTranslator::new();
    translator.set_mcp_server_names(shared.mcp_server_names.clone());
    let mut stdout_eof = false;
    let mut exit_status: Option<(Option<i32>, Option<i32>)> = None;
    let mut wait_failed = false;
    let mut failed = false;
    let mut second_notification_deadline: Option<tokio::time::Instant> = None;

    let mut queued = VecDeque::new();
    let mut reading = false;
    loop {
        let replaying = !reading && !queued.is_empty();
        let message = if replaying {
            queued.pop_front()
        } else if let Some(deadline) = second_notification_deadline {
            match tokio::time::timeout_at(deadline, input.recv()).await {
                Ok(message) => message,
                Err(_) => {
                    if !shared.closing.load(Ordering::SeqCst) && !failed {
                        await_stderr_flush(&shared).await;
                        let (code, signal) = exit_status.unwrap_or((None, None));
                        let error = unexpected_end_error(&shared, code, signal);
                        fail_protocol(
                            &shared,
                            &events,
                            &process_command,
                            &mut translator,
                            error,
                            exit_status,
                        )
                        .await;
                    }
                    break;
                }
            }
        } else {
            input.recv().await
        };
        let Some(message) = message else {
            break;
        };

        // Notify once on receipt, before queuing or starting a workflow read.
        if !replaying
            && !failed
            && let ActorInput::Frame(ClaudeInboundFrame::Task(
                crate::wire::ClaudeTaskEvent::TaskNotification {
                    task_id,
                    status: Some(status),
                    ..
                },
            )) = &message
        {
            lock_control(&shared.control).notify_stop(task_id, status);
        }

        // Control replies must not wait behind ordered stdout events.
        if reading
            && match &message {
                ActorInput::Frame(frame) => {
                    !matches!(frame, ClaudeInboundFrame::ControlResponse(_))
                }
                ActorInput::ProtocolError(_) | ActorInput::StdoutEof => true,
                _ => false,
            }
        {
            if matches!(message, ActorInput::StdoutEof) {
                second_notification_deadline = None;
            }
            queued.push_back(message);
            continue;
        }
        let mut output = None;
        let message = match message {
            ActorInput::WorkflowOutputRead(frame, result) => {
                reading = false;
                output = result;
                ActorInput::Frame(frame)
            }
            ActorInput::Frame(frame) if !failed => {
                if let ClaudeInboundFrame::Task(task) = &frame
                    && let Some(path) = translator.workflow_path(task)
                    && let Some(sender) = sender.upgrade()
                {
                    reading = true;
                    let path = path.to_owned();
                    tokio::task::spawn_blocking(move || {
                        let output = crate::subagents::workflow_result(&path);
                        let _ = sender.send(ActorInput::WorkflowOutputRead(frame, output));
                    });
                    continue;
                }
                ActorInput::Frame(frame)
            }
            other => other,
        };

        match message {
            ActorInput::WorkflowOutputRead(..) => unreachable!(),
            ActorInput::Frame(ClaudeInboundFrame::RateLimitEvent(info)) => {
                if !failed && !usage_observations.is_closed() {
                    let windows = rate_limit_usage(&info);
                    if !windows.is_empty() {
                        let _ = usage_observations.send(windows);
                    }
                }
            }
            ActorInput::Frame(frame) => {
                if !failed {
                    let control_effect =
                        handle_frame(&frame, &shared, &control, &events, &mut translator);
                    match control_effect {
                        FrameControlEffect::InterruptAccepted(completion) => {
                            let request_id = completion.request_id.clone();
                            let still_queued = control_response_optional_strings(
                                &completion.result,
                                "still_queued",
                            );
                            let cancelled =
                                control_response_strings(&completion.result, "cancelled");
                            apply_interruption(
                                &shared,
                                &events,
                                &mut translator,
                                &request_id,
                                still_queued.as_deref(),
                                &cancelled,
                            )
                            .await;
                            let CompletedHostControl { sender, result, .. } = *completion;
                            let _ = sender.send(result);
                        }
                        FrameControlEffect::InterruptResponseRejected(completion) => {
                            let request_id = completion.request_id.clone();
                            shared.clear_interrupt_boundary(&request_id);
                            let (settlement, cleanup_tool_ids, emitted) =
                                note_interrupt_failed_resolution(&mut translator, &request_id);
                            resolve_permissions_for_tool_use_ids(
                                &shared,
                                &events,
                                &cleanup_tool_ids,
                            );
                            emit_interruption_resolution_events(
                                &shared, &events, settlement, emitted,
                            );
                            translator.set_prompt_turn_ids(shared.user_turn_ids());
                            let CompletedHostControl { sender, result, .. } = *completion;
                            let _ = sender.send(result);
                        }
                        FrameControlEffect::InterruptRejected(request_id) => {
                            shared.clear_interrupt_boundary(&request_id);
                            let (settlement, cleanup_tool_ids, emitted) =
                                note_interrupt_failed_resolution(&mut translator, &request_id);
                            resolve_permissions_for_tool_use_ids(
                                &shared,
                                &events,
                                &cleanup_tool_ids,
                            );
                            emit_interruption_resolution_events(
                                &shared, &events, settlement, emitted,
                            );
                            translator.set_prompt_turn_ids(shared.user_turn_ids());
                        }
                        FrameControlEffect::None => {}
                    }
                    if let ClaudeInboundFrame::SystemInit(init) = &frame {
                        lock_control(&shared.control).observe_mode(&init.permission_mode);
                        shared.set_session_id(&init.session_id);
                        *shared
                            .capabilities
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            init.capabilities.clone();
                    }
                    translator.set_prompt_turn_ids(shared.user_turn_ids());
                    let mut explicitly_settled_result = false;
                    let mut explicit_empty_plural_result = false;
                    if let ClaudeInboundFrame::Result(result) = &frame
                        && !translator.defers_result_completion(result)
                    {
                        explicit_empty_plural_result = result.user_message_uuids_present
                            && result.user_message_uuids.is_empty();
                        explicitly_settled_result =
                            settle_result_turns(&shared, &result.consumed_user_message_uuids());
                    }
                    if let ClaudeInboundFrame::SystemStatus {
                        permission_mode: Some(mode),
                        ..
                    } = &frame
                        && crate::ClaudePermissionMode::parse(mode).is_ok()
                    {
                        // Include host-initiated switches in the baseline before observing Claude's status.
                        let mut state = lock_control(&shared.control);
                        translator.set_current_mode(state.current_mode.clone());
                        state.observe_mode(mode);
                    }
                    let translated = match &frame {
                        ClaudeInboundFrame::Task(task) => {
                            translator.translate_task_with_output(task, output)
                        }
                        _ => translator.translate_frame(&frame),
                    };
                    let result_cleanup_tool_ids = translator.take_result_cleanup_tool_ids();
                    resolve_permissions_for_tool_use_ids(
                        &shared,
                        &events,
                        &result_cleanup_tool_ids,
                    );
                    let released_deferred_settlement =
                        translator.take_released_deferred_result_settlement();
                    settle_result_turns(&shared, released_deferred_settlement.turns());
                    if !released_deferred_settlement.allows_event_settlement()
                        || explicitly_settled_result
                        || explicit_empty_plural_result
                    {
                        emit_translator_events_with_settlement(&shared, &events, translated, false);
                    } else {
                        emit_translator_events(&shared, &events, translated);
                    }
                    translator.set_prompt_turn_ids(shared.user_turn_ids());
                }
            }
            ActorInput::PlanApproved { id, input, action } => {
                if let Some(event) = translator.approve_plan(id, input, action) {
                    let _ = events.send(event);
                }
            }
            ActorInput::LocalEvent(event) => {
                let _ = events.send(event);
            }
            ActorInput::ModelConfigured(model) => translator.set_configured_model(model),
            ActorInput::ImageStore(store) => translator.image_store = Some(store),
            ActorInput::InterruptStarted(request_id) => {
                if let Some(boundary) = shared.interrupt_boundary(&request_id) {
                    translator.note_interrupt_started_with_boundary(request_id, boundary);
                } else {
                    translator.note_interrupt_started(request_id);
                }
            }
            ActorInput::InterruptFailed(request_id) => {
                shared.clear_interrupt_boundary(&request_id);
                let (settlement, cleanup_tool_ids, emitted) =
                    note_interrupt_failed_resolution(&mut translator, &request_id);
                resolve_permissions_for_tool_use_ids(&shared, &events, &cleanup_tool_ids);
                emit_interruption_resolution_events(&shared, &events, settlement, emitted);
                translator.set_prompt_turn_ids(shared.user_turn_ids());
            }
            ActorInput::Close => {
                translator.release_tool_state_for_close();
            }
            ActorInput::ProtocolError(error) => {
                if !failed {
                    failed = true;
                    fail_protocol(
                        &shared,
                        &events,
                        &process_command,
                        &mut translator,
                        ClaudeError::Protocol(error),
                        None,
                    )
                    .await;
                }
            }
            ActorInput::StdoutEof => stdout_eof = true,
            ActorInput::Exited(code, signal) => {
                exit_status = Some((code, signal));
                if !matches!(shared.state(), ClaudeProcessState::ProtocolFailed { .. }) {
                    shared.set_state(ClaudeProcessState::Exited { code, signal });
                }
            }
            ActorInput::WaitFailed(message) => {
                wait_failed = true;
                if !failed {
                    failed = true;
                    let error = ClaudeError::UnexpectedExit {
                        code: None,
                        signal: None,
                        stderr_tail: shared.stderr_tail(),
                        message: format!("failed to wait for Claude process: {message}"),
                    };
                    fail_protocol(
                        &shared,
                        &events,
                        &process_command,
                        &mut translator,
                        error,
                        None,
                    )
                    .await;
                }
                if stdout_eof {
                    break;
                }
            }
        }

        // The waiter can report exit before the reader delivers a buffered
        // final result. Only classify the exit once both notifications arrive.
        if stdout_eof && let Some((code, signal)) = exit_status {
            if !shared.closing.load(Ordering::SeqCst) && !failed {
                if code == Some(0)
                    && signal.is_none()
                    && translator.has_settled_result()
                    && shared.user_turn_ids().is_empty()
                {
                    cancel_pending_controls(&shared, &events, "Claude session ended");
                    shared.close_stdin();
                } else {
                    await_stderr_flush(&shared).await;
                    let error = unexpected_end_error(&shared, code, signal);
                    fail_protocol(
                        &shared,
                        &events,
                        &process_command,
                        &mut translator,
                        error,
                        exit_status,
                    )
                    .await;
                }
            }
            break;
        }
        if !matches!(queued.back(), Some(ActorInput::StdoutEof))
            && second_notification_deadline.is_none()
            && (stdout_eof || exit_status.is_some() || wait_failed)
        {
            second_notification_deadline =
                Some(tokio::time::Instant::now() + END_NOTIFICATION_WAIT);
        }
    }
    emit_translator_events(&shared, &events, translator.finish_subagents());
}

fn settle_result_turns(shared: &Arc<SharedSession>, consumed_turns: &[String]) -> bool {
    if consumed_turns.is_empty() {
        return false;
    }
    for turn_id in consumed_turns {
        shared.finish_user_turn(Some(turn_id));
    }
    true
}

fn emit_translator_events(
    shared: &Arc<SharedSession>,
    events: &UnboundedSender<AgentStreamEvent>,
    emitted: Vec<AgentStreamEvent>,
) {
    emit_translator_events_with_settlement(shared, events, emitted, true);
}

fn note_interrupt_failed_resolution(
    translator: &mut ClaudeEventTranslator,
    request_id: &str,
) -> (
    ReleasedDeferredSettlement,
    Vec<String>,
    Vec<AgentStreamEvent>,
) {
    let emitted = translator.note_interrupt_failed(request_id);
    let settlement = translator.take_released_deferred_result_settlement();
    let cleanup_tool_ids = translator.take_result_cleanup_tool_ids();
    (settlement, cleanup_tool_ids, emitted)
}

fn emit_interruption_resolution_events(
    shared: &Arc<SharedSession>,
    events: &UnboundedSender<AgentStreamEvent>,
    settlement: ReleasedDeferredSettlement,
    emitted: Vec<AgentStreamEvent>,
) {
    settle_result_turns(shared, settlement.turns());
    if settlement.allows_event_settlement() {
        emit_translator_events(shared, events, emitted);
    } else {
        emit_translator_events_with_settlement(shared, events, emitted, false);
    }
}

fn emit_translator_events_with_settlement(
    shared: &Arc<SharedSession>,
    events: &UnboundedSender<AgentStreamEvent>,
    emitted: Vec<AgentStreamEvent>,
    settle_turns: bool,
) {
    for event in emitted {
        if settle_turns {
            match &event {
                AgentStreamEvent::TurnCompleted { turn_id, .. }
                | AgentStreamEvent::TurnFailed { turn_id, .. }
                | AgentStreamEvent::TurnCanceled { turn_id, .. } => {
                    shared.finish_user_turn(turn_id.as_deref());
                }
                _ => {}
            }
        }
        let _ = events.send(event);
    }
}

fn control_response_optional_strings(
    result: &Result<ClaudeControlResponseSuccess, ClaudeControlError>,
    field: &str,
) -> Option<Vec<String>> {
    result
        .as_ref()
        .ok()
        .and_then(|success| success.response.as_ref())
        .and_then(|response| response.get(field))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
}

fn control_response_strings(
    result: &Result<ClaudeControlResponseSuccess, ClaudeControlError>,
    field: &str,
) -> Vec<String> {
    control_response_optional_strings(result, field).unwrap_or_default()
}

fn control_response_cancelled(
    result: &Result<ClaudeControlResponseSuccess, ClaudeControlError>,
) -> bool {
    result
        .as_ref()
        .ok()
        .and_then(|success| success.response.as_ref())
        .and_then(|response| response.get("cancelled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn turn_list_contains(turns: &[String], turn_id: &str) -> bool {
    turns.iter().any(|listed| listed == turn_id)
}

fn turn_within_interrupt_boundary(
    interrupt_boundary: Option<&BTreeSet<String>>,
    turn_id: &str,
) -> bool {
    interrupt_boundary.is_none_or(|boundary| boundary.contains(turn_id))
}

fn interruption_target_turn_for_queue(
    user_turn_ids: &[String],
    translator: &ClaudeEventTranslator,
    request_id: &str,
    still_queued: Option<&[String]>,
    interrupt_boundary: Option<&BTreeSet<String>>,
) -> InterruptionTarget {
    let survivors = still_queued.unwrap_or(&[]);
    if let Some(turn_id) = translator
        .deferred_result_turns()
        .into_iter()
        .filter(|turn_id| {
            !turn_list_contains(survivors, turn_id)
                && turn_within_interrupt_boundary(interrupt_boundary, turn_id)
        })
        .find(|turn_id| {
            !translator
                .deferred_result_turns_for_target_and_request(
                    &InterruptionTarget::Explicit(turn_id.as_str().to_string()),
                    request_id,
                )
                .is_empty()
        })
    {
        return InterruptionTarget::Explicit(turn_id);
    }
    if still_queued.is_some() || translator.has_open_turn() || translator.has_deferred_result() {
        let ineligible_deferred_turns =
            translator.ineligible_deferred_result_turns_for_request(request_id);
        if let Some(turn_id) = translator.active_turn_id()
            && !turn_list_contains(survivors, turn_id)
            && !turn_list_contains(&ineligible_deferred_turns, turn_id)
            && turn_within_interrupt_boundary(interrupt_boundary, turn_id)
            && translator.prompt_generation_compatible_with_live(turn_id)
        {
            return InterruptionTarget::Explicit(turn_id.to_string());
        }
        let mut fallback_excluded = survivors.to_vec();
        for turn_id in ineligible_deferred_turns {
            if !turn_list_contains(&fallback_excluded, &turn_id) {
                fallback_excluded.push(turn_id);
            }
        }
        if let Some(turn_id) = user_turn_ids.iter().find(|turn_id| {
            !turn_list_contains(&fallback_excluded, turn_id.as_str())
                && turn_within_interrupt_boundary(interrupt_boundary, turn_id.as_str())
                && translator.prompt_generation_compatible_with_live(turn_id.as_str())
        }) {
            return InterruptionTarget::Explicit(turn_id.clone());
        }
        let has_eligible_deferred_result = translator.has_deferred_result_for_request(request_id);
        if translator.has_open_turn() || has_eligible_deferred_result {
            return match interrupt_boundary {
                None => InterruptionTarget::Unspecified,
                Some(boundary) if boundary.is_empty() && user_turn_ids.is_empty() => {
                    InterruptionTarget::Anonymous
                }
                Some(_) => InterruptionTarget::BoundaryMiss,
            };
        }
    }
    InterruptionTarget::BoundaryMiss
}

#[cfg(test)]
fn interruption_target_turn(
    shared: &Arc<SharedSession>,
    translator: &ClaudeEventTranslator,
    request_id: &str,
    still_queued: Option<&[String]>,
    interrupt_boundary: Option<&BTreeSet<String>>,
) -> InterruptionTarget {
    let user_turn_ids = shared.user_turn_ids();
    interruption_target_turn_for_queue(
        &user_turn_ids,
        translator,
        request_id,
        still_queued,
        interrupt_boundary,
    )
}

async fn apply_interruption(
    shared: &Arc<SharedSession>,
    events: &UnboundedSender<AgentStreamEvent>,
    translator: &mut ClaudeEventTranslator,
    request_id: &str,
    still_queued: Option<&[String]>,
    cancelled: &[String],
) {
    let mut survivors = translator.deferred_survivor_turns_for_request(request_id);
    for survivor_turn in still_queued.unwrap_or(&[]) {
        if !turn_list_contains(&survivors, survivor_turn) {
            survivors.push(survivor_turn.clone());
        }
    }
    survivors.sort();
    survivors.dedup();
    let survivor_evidence = if still_queued.is_some() || !survivors.is_empty() {
        Some(survivors.as_slice())
    } else {
        None
    };
    let initial_user_turns = shared.user_turn_ids();
    translator.set_prompt_turn_ids(initial_user_turns.clone());
    let interrupt_boundary = shared.interrupt_boundary(request_id);
    let interrupt_boundary = interrupt_boundary.as_ref();
    let cancelled_turns = cancelled
        .iter()
        .filter(|turn_id| !turn_list_contains(&survivors, turn_id))
        .cloned()
        .collect::<Vec<_>>();
    let targeting_user_turns = initial_user_turns
        .iter()
        .filter(|turn_id| !turn_list_contains(&cancelled_turns, turn_id.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    translator.set_prompt_turn_ids(targeting_user_turns.clone());
    let target = interruption_target_turn_for_queue(
        &targeting_user_turns,
        translator,
        request_id,
        survivor_evidence,
        interrupt_boundary,
    );
    // Resolve local permission prompts before emitting the interruption; the CLI
    // commonly emits the interrupted turn's trailing error result immediately after the receipt.
    let consumed_turns = if matches!(target, InterruptionTarget::BoundaryMiss) {
        Vec::new()
    } else {
        translator.deferred_result_turns_for_target_and_request(&target, request_id)
    };
    let deferred_result_applied = !matches!(target, InterruptionTarget::BoundaryMiss)
        && translator.has_deferred_result_for_target_and_request(&target, request_id);
    let protected_turns = if deferred_result_applied {
        translator.deferred_unsettled_identity_turns_for_target_and_request(&target, request_id)
    } else {
        Vec::new()
    };
    let permission_scope = translator.interruption_tool_scope_for_request(&target, request_id);
    let ineligible_deferred_tool_ids =
        translator.ineligible_deferred_tool_ids_for_request(request_id);
    let mut interruption_events = translator.note_interrupted_with_target_and_survivors(
        request_id,
        target.clone(),
        &survivors,
    );
    let released_deferred_settlement = translator.take_released_deferred_result_settlement();
    let terminal_cleanup_tool_ids = translator.take_result_cleanup_tool_ids();
    let permissions = {
        let mut state = lock_control(&shared.control);
        let mut permissions = match permission_scope {
            None => {
                if ineligible_deferred_tool_ids.is_empty() {
                    state.take_all_permissions()
                } else {
                    state.take_permissions_excluding_tool_use_ids(&ineligible_deferred_tool_ids)
                }
            }
            Some(tool_use_ids) => state.take_permissions_by_tool_use_ids(&tool_use_ids),
        };
        permissions.extend(state.take_permissions_by_tool_use_ids(&terminal_cleanup_tool_ids));
        permissions
    };
    emit_permission_resolutions(events, permissions);
    for event in interruption_events.drain(..) {
        events.send(event).ok();
    }
    let cancelled_turns = cancelled_turns
        .iter()
        .filter(|turn_id| !turn_list_contains(&protected_turns, turn_id.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    shared.cancel_user_turns(&cancelled_turns);
    let consumed_turns = consumed_turns
        .iter()
        .filter(|turn_id| !turn_list_contains(&survivors, turn_id))
        .cloned()
        .collect::<Vec<_>>();
    let released_deferred_turns = released_deferred_settlement
        .turns()
        .iter()
        .filter(|turn_id| !turn_list_contains(&survivors, turn_id))
        .cloned()
        .collect::<Vec<_>>();
    settle_result_turns(shared, &consumed_turns);
    settle_result_turns(shared, &released_deferred_turns);
    if let InterruptionTarget::Explicit(target_turn_id) = target
        && !turn_list_contains(&survivors, &target_turn_id)
        && !turn_list_contains(&protected_turns, &target_turn_id)
    {
        shared.finish_user_turn(Some(&target_turn_id));
    }
    translator.set_prompt_turn_ids(shared.user_turn_ids());
    shared.clear_interrupt_boundary(request_id);
}

fn emit_permission_resolutions(
    events: &UnboundedSender<AgentStreamEvent>,
    permissions: Vec<PendingPermission>,
) {
    for permission in permissions {
        events
            .send(AgentStreamEvent::PermissionResolved {
                provider: PROVIDER.to_string(),
                request_id: permission.public_id,
                resolution: AgentPermissionResponse::Deny {
                    selected_action_id: None,
                    message: Some(PERMISSION_CANCELED_MESSAGE.to_string()),
                    interrupt: None,
                },
            })
            .ok();
    }
}

fn resolve_permissions_for_tool_use_ids(
    shared: &Arc<SharedSession>,
    events: &UnboundedSender<AgentStreamEvent>,
    tool_use_ids: &[String],
) {
    if tool_use_ids.is_empty() {
        return;
    }
    let permissions = {
        let mut state = lock_control(&shared.control);
        state.take_permissions_by_tool_use_ids(tool_use_ids)
    };
    emit_permission_resolutions(events, permissions);
}

// Only Claude's own checks are bypassable. Preserve configured asks and unknown reasons.
fn bypass_approves_ask(tool: &str, extra: &crate::wire::JsonMap) -> bool {
    let field = |snake: &str, camel: &str| extra.get(snake).or_else(|| extra.get(camel));
    !matches!(tool, "AskUserQuestion" | "ExitPlanMode")
        && !field("matched_ask_rule", "matchedAskRule").is_some_and(|v| !v.is_null() && v != false)
        && field("requires_user_interaction", "requiresUserInteraction") != Some(&Value::Bool(true))
        && !matches!(
            field("decision_reason_code", "decisionReasonCode").and_then(Value::as_str),
            Some("outside_reads_blocked" | "org_ask_ceiling")
        )
        && matches!(
            field("decision_reason_type", "decisionReasonType").and_then(Value::as_str),
            Some("safetyCheck" | "workingDir" | "mode" | "classifier" | "asyncAgent")
        )
}

fn try_bypass_ask(
    shared: &SharedSession,
    control: &ClaudeControlClient,
    id: &str,
    ask: &crate::wire::ClaudeCanUseToolRequest,
) -> bool {
    if lock_control(&shared.control).current_mode.as_deref() != Some("bypassPermissions")
        || !bypass_approves_ask(&ask.tool_name, &ask.extra)
    {
        return false;
    }
    let response = crate::wire::JsonMap::from_iter([
        ("behavior".into(), Value::String("allow".into())),
        (
            "updatedInput".into(),
            Value::Object(btree_to_json_map(&ask.input)),
        ),
        ("toolUseID".into(), Value::String(ask.tool_use_id.clone())),
    ]);
    spawn_control_response_write(
        control,
        ClaudeOutboundFrame::ControlResponse(ClaudeControlResponse::success(id, response)),
    );
    true
}

fn handle_frame(
    frame: &ClaudeInboundFrame,
    shared: &Arc<SharedSession>,
    control: &ClaudeControlClient,
    events: &UnboundedSender<AgentStreamEvent>,
    translator: &mut ClaudeEventTranslator,
) -> FrameControlEffect {
    let mut control_effect = FrameControlEffect::None;
    match frame {
        ClaudeInboundFrame::Assistant(message) => {
            // Interrupted turns can skip Stop, leaving the last roster stale.
            if message.message["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block["type"] == "tool_use"
                        && matches!(
                            block["name"].as_str(),
                            Some("CronCreate" | "CronDelete" | "ScheduleWakeup")
                        )
                })
            }) {
                shared
                    .wakeups
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unconfirmed = true;
            }
        }
        ClaudeInboundFrame::ControlRequest(request) => match &request.request {
            ClaudeControlRequestInner::CanUseTool(can_use_tool) => {
                if translator.canceled_tool_evidence_contains(&can_use_tool.tool_use_id) {
                    let pending = PendingPermission {
                        kind: crate::translator::permission_kind(
                            &can_use_tool.tool_name,
                            &can_use_tool.input,
                        ),
                        control_request_id: request.request_id.clone(),
                        public_id: format!("perm-{}", Uuid::new_v4()),
                        tool_use_id: can_use_tool.tool_use_id.clone(),
                        input: can_use_tool.input.clone(),
                    };
                    let resolution = AgentPermissionResponse::Deny {
                        selected_action_id: None,
                        message: Some(PERMISSION_CANCELED_MESSAGE.to_string()),
                        interrupt: None,
                    };
                    let response =
                        btree_to_json_map(&permission_response_wire(&pending, &resolution));
                    spawn_control_response_write(
                        control,
                        ClaudeOutboundFrame::ControlResponse(ClaudeControlResponse::success(
                            request.request_id.clone(),
                            response,
                        )),
                    );
                } else if !try_bypass_ask(shared, control, &request.request_id, can_use_tool) {
                    let public_id = format!("perm-{}", Uuid::new_v4());
                    let pending = PendingPermission {
                        kind: crate::translator::permission_kind(
                            &can_use_tool.tool_name,
                            &can_use_tool.input,
                        ),
                        control_request_id: request.request_id.clone(),
                        public_id: public_id.clone(),
                        tool_use_id: can_use_tool.tool_use_id.clone(),
                        input: can_use_tool.input.clone(),
                    };
                    if lock_control(&shared.control).register_permission(pending) {
                        let mut extra = can_use_tool.extra.clone();
                        extra.insert(
                            "tool_use_id".to_string(),
                            Value::String(can_use_tool.tool_use_id.clone()),
                        );
                        let permission = permission_request_from_wire(
                            public_id,
                            &request.request_id,
                            &can_use_tool.tool_name,
                            can_use_tool.input.clone(),
                            &extra,
                            lock_control(&shared.control).plan_resume_mode,
                        );
                        let _ = events.send(AgentStreamEvent::PermissionRequested {
                            provider: PROVIDER.to_string(),
                            request: Box::new(permission),
                        });
                    }
                }
            }
            _ => respond_to_non_tool_request(shared, control, request, events, translator),
        },
        ClaudeInboundFrame::ControlCancelRequest { request_id } => {
            let (cancelled_host_kind, permission) = {
                let mut state = lock_control(&shared.control);
                let cancelled_host_kind = state.cancel_host(request_id);
                let permission = state.take_permission_by_control_id(request_id);
                (cancelled_host_kind, permission)
            };
            if matches!(cancelled_host_kind, Some(PendingControlKind::Interrupt)) {
                control_effect = FrameControlEffect::InterruptRejected(request_id.clone());
            }
            if let Some(permission) = permission {
                let _ = events.send(AgentStreamEvent::PermissionResolved {
                    provider: PROVIDER.to_string(),
                    request_id: permission.public_id,
                    resolution: AgentPermissionResponse::Deny {
                        selected_action_id: None,
                        message: Some(PERMISSION_CANCELED_MESSAGE.to_string()),
                        interrupt: None,
                    },
                });
            }
        }
        ClaudeInboundFrame::ControlResponse(response) => {
            let completed = {
                let mut state = lock_control(&shared.control);
                state.complete_host(&response.response)
            };
            if let Some(mut completed) = completed {
                if completed.kind == PendingControlKind::Initialize
                    && let Ok(success) = &completed.result
                {
                    if shared.commit_ready_if_starting() {
                        redeliver_pending_requests(success, shared, control, events, translator);
                    } else {
                        completed.result = Err(ClaudeControlError::ChannelClosed {
                            request_id: completed.request_id.clone(),
                            reason: late_initialize_reason(shared),
                        });
                    }
                }
                if completed.kind == PendingControlKind::Interrupt {
                    control_effect = if completed.result.is_ok() {
                        FrameControlEffect::InterruptAccepted(Box::new(completed))
                    } else {
                        FrameControlEffect::InterruptResponseRejected(Box::new(completed))
                    };
                } else {
                    if completed.kind == PendingControlKind::CancelAsyncMessage
                        && control_response_cancelled(&completed.result)
                        && let Some(message_uuid) = completed.message_uuid.as_deref()
                    {
                        shared.cancel_user_turns(&[message_uuid.to_string()]);
                    }
                    let _ = completed.sender.send(completed.result);
                }
            } else {
                lock_control(&shared.control).ignore_unknown_response();
            }
        }
        _ => {}
    }
    control_effect
}

fn late_initialize_reason(shared: &Arc<SharedSession>) -> String {
    match shared.state() {
        ClaudeProcessState::Exited { code, signal } => format!(
            "Claude exited before initialize completed (code: {}, signal: {})",
            code.map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_string()),
            signal
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_string())
        ),
        ClaudeProcessState::ProtocolFailed { error } => {
            format!("Claude protocol failed before initialize completed: {error}")
        }
        state => format!("Claude initialize completed after the session left `starting` ({state})"),
    }
}

fn respond_to_non_tool_request(
    shared: &SharedSession,
    control: &ClaudeControlClient,
    request: &ClaudeControlRequest,
    events: &UnboundedSender<AgentStreamEvent>,
    translator: &mut ClaudeEventTranslator,
) {
    let id = &request.request_id;
    let field = |key: &str| match &request.request {
        ClaudeControlRequestInner::Unknown { raw, .. } => {
            raw.get(key).and_then(Value::as_str).unwrap_or("undefined")
        }
        _ => "undefined",
    };
    if let ClaudeControlRequestInner::Unknown { subtype, raw } = &request.request
        && subtype == "mcp_message"
        && let Some(handler) = &shared.sdk_mcp
        && handler.server_name() == field("server_name")
    {
        let handler = handler.clone();
        let control = control.clone();
        let id = id.clone();
        let message = raw.get("message").cloned().unwrap_or_default();
        tokio::spawn(async move {
            // The SDK acknowledges notifications on the outer control channel.
            let rpc = handler
                .handle(message)
                .await
                .unwrap_or_else(|| serde_json::json!({"jsonrpc":"2.0","id":0,"result":{}}));
            let response = ClaudeControlResponse::success(
                id,
                [("mcp_response".into(), rpc)].into_iter().collect(),
            );
            spawn_control_response_write(&control, ClaudeOutboundFrame::ControlResponse(response));
        });
        return;
    }
    let response = match request.request.subtype() {
        "request_user_dialog" => return,
        "elicitation" => ClaudeControlResponse::success(
            id,
            [("action".into(), Value::from("decline"))]
                .into_iter()
                .collect(),
        ),
        "hook_callback" => {
            let callback = field("callback_id");
            if let Some((event, _)) = crate::control::OBSERVATION_HOOKS
                .iter()
                .find(|(_, id)| *id == callback)
                && let ClaudeControlRequestInner::Unknown { raw, .. } = &request.request
            {
                if let Some(input) = raw.get("input") {
                    if *event == "Stop" {
                        if input["hook_event_name"] == "Stop" {
                            shared.observe_stop(input);
                        }
                    } else if let Some(update) = translator.observe_subagent_hook(input) {
                        let _ = events.send(update);
                    }
                }
                ClaudeControlResponse::success(id, Default::default())
            } else {
                ClaudeControlResponse::error(
                    id,
                    format!("No hook callback found for ID: {callback}"),
                )
            }
        }
        "mcp_message" => ClaudeControlResponse::error(
            id,
            format!("SDK MCP server not found: {}", field("server_name")),
        ),
        "oauth_token_refresh" => {
            ClaudeControlResponse::error(id, "getOAuthToken callback is not provided.")
        }
        "host_auth_token_refresh" => {
            ClaudeControlResponse::error(id, "getHostAuthToken callback is not provided.")
        }
        "remote_control_work_secret" => {
            ClaudeControlResponse::error(id, "refreshWorkSecret callback is not provided.")
        }
        subtype => ClaudeControlResponse {
            response: crate::wire::ClaudeControlResponsePayload::Error(
                crate::wire::ClaudeControlResponseError {
                    request_id: id.clone(),
                    error: format!("Unsupported control request subtype: {subtype}"),
                    error_code: Some("unsupported_request".into()),
                    ..Default::default()
                },
            ),
        },
    };
    spawn_control_response_write(control, ClaudeOutboundFrame::ControlResponse(response));
}

fn redeliver_pending_requests(
    success: &ClaudeControlResponseSuccess,
    shared: &Arc<SharedSession>,
    control: &ClaudeControlClient,
    events: &UnboundedSender<AgentStreamEvent>,
    translator: &mut ClaudeEventTranslator,
) {
    for request in success
        .pending_permission_requests
        .iter()
        .chain(&success.pending_user_dialog_requests)
        .chain(&success.pending_elicitation_requests)
    {
        let ClaudeControlRequestInner::CanUseTool(can_use_tool) = &request.request else {
            respond_to_non_tool_request(shared, control, request, events, translator);
            continue;
        };
        if try_bypass_ask(shared, control, &request.request_id, can_use_tool) {
            continue;
        }
        let request_control_id = &request.request_id;
        let public_id = format!("perm-{}", Uuid::new_v4());
        let pending = PendingPermission {
            kind: crate::translator::permission_kind(&can_use_tool.tool_name, &can_use_tool.input),
            control_request_id: request_control_id.clone(),
            public_id: public_id.clone(),
            tool_use_id: can_use_tool.tool_use_id.clone(),
            input: can_use_tool.input.clone(),
        };
        if lock_control(&shared.control).register_permission(pending) {
            let mut extra = can_use_tool.extra.clone();
            extra.insert(
                "tool_use_id".to_string(),
                Value::String(can_use_tool.tool_use_id.clone()),
            );
            let permission = permission_request_from_wire(
                public_id,
                request_control_id,
                &can_use_tool.tool_name,
                can_use_tool.input.clone(),
                &extra,
                lock_control(&shared.control).plan_resume_mode,
            );
            let _ = events.send(AgentStreamEvent::PermissionRequested {
                provider: PROVIDER.to_string(),
                request: Box::new(permission),
            });
        }
    }
}

async fn await_stderr_flush(shared: &Arc<SharedSession>) {
    if !shared.stderr_tail().is_empty() {
        return;
    }
    let started = std::time::Instant::now();
    while started.elapsed() < STDERR_FLUSH_WAIT {
        sleep(STDERR_FLUSH_POLL).await;
        if !shared.stderr_tail().is_empty() {
            return;
        }
    }
}

fn unexpected_end_error(
    shared: &Arc<SharedSession>,
    code: Option<i32>,
    signal: Option<i32>,
) -> ClaudeError {
    let stderr_tail = shared.stderr_tail();
    if signal.is_some() || code.is_some_and(|code| code != 0) {
        ClaudeError::UnexpectedExit {
            code,
            signal,
            stderr_tail,
            message: "Claude exited unexpectedly".to_string(),
        }
    } else {
        ClaudeError::UnexpectedEof {
            message: "Claude stdout closed before the stream-json session ended".to_string(),
            stderr_tail,
        }
    }
}

fn cancel_pending_controls(
    shared: &SharedSession,
    events: &UnboundedSender<AgentStreamEvent>,
    reason: &str,
) {
    let permissions = {
        let mut state = lock_control(&shared.control);
        state.fail_all(reason)
    };
    for permission in permissions {
        let _ = events.send(AgentStreamEvent::PermissionResolved {
            provider: PROVIDER.to_string(),
            request_id: permission.public_id,
            resolution: AgentPermissionResponse::Deny {
                selected_action_id: None,
                message: Some(PERMISSION_CANCELED_MESSAGE.to_string()),
                interrupt: None,
            },
        });
    }
}

async fn fail_protocol(
    shared: &Arc<SharedSession>,
    events: &UnboundedSender<AgentStreamEvent>,
    process_command: &UnboundedSender<ProcessCommand>,
    translator: &mut ClaudeEventTranslator,
    error: ClaudeError,
    exit_status: Option<(Option<i32>, Option<i32>)>,
) {
    emit_translator_events(shared, events, translator.finish_subagents());
    translator.release_tool_state_for_close();
    shared.set_state(ClaudeProcessState::ProtocolFailed {
        error: error.to_string(),
    });
    cancel_pending_controls(shared, events, &error.to_string());
    let diagnostic = match &error {
        ClaudeError::UnexpectedEof { stderr_tail, .. }
        | ClaudeError::UnexpectedExit { stderr_tail, .. } => {
            (!stderr_tail.is_empty()).then(|| stderr_tail.clone())
        }
        _ => None,
    };
    let error_text = error.to_string();
    let code = match &error {
        ClaudeError::Protocol(_) => "protocol",
        ClaudeError::UnexpectedEof { .. } => "unexpected_eof",
        ClaudeError::UnexpectedExit { .. } => "unexpected_exit",
        _ => "process",
    }
    .to_string();
    let _ = events.send(AgentStreamEvent::TurnFailed {
        provider: PROVIDER.to_string(),
        turn_id: None,
        error: error_text,
        code: Some(code),
        diagnostic,
    });
    if exit_status.is_none() {
        let _ = process_command.send(ProcessCommand::Kill);
    }
    shared.close_stdin();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{
        ClaudeAssistantMessage, ClaudeResultMessage, ClaudeResultSubtype, ClaudeStreamEvent,
        ClaudeSystemInit, ClaudeUserOutputMessage,
    };
    use paseo_protocol::{AgentTimelineItem, ToolCallStatus};

    #[test]
    fn bypass_preserves_configured_and_interactive_asks() {
        let mut extra = crate::wire::JsonMap::new();
        assert!(!bypass_approves_ask("Bash", &extra));
        extra.insert("decision_reason_type".into(), "safetyCheck".into());
        assert!(bypass_approves_ask("Bash", &extra));
        for tool in ["ExitPlanMode", "AskUserQuestion"] {
            assert!(!bypass_approves_ask(tool, &extra));
        }
        for (key, value) in [
            ("matched_ask_rule", Value::Bool(true)),
            ("requiresUserInteraction", true.into()),
            ("decisionReasonCode", "org_ask_ceiling".into()),
            ("decision_reason_code", "outside_reads_blocked".into()),
            ("decision_reason_type", "subcommandResults".into()),
        ] {
            extra.insert(key.into(), value);
            assert!(!bypass_approves_ask("Bash", &extra));
            extra.remove(key);
        }
    }

    #[test]
    fn wire_stdout_budget_includes_padded_image_and_json() {
        assert_eq!(CLAUDE_STDOUT_MAX_LINE_BYTES, 178_956_972 + 4 * 1024 * 1024);
        assert_eq!(crate::wire::DEFAULT_MAX_LINE_BYTES, 8 * 1024 * 1024);
    }

    #[test]
    fn usage_launch_scope() {
        assert!(!stock_claude_launch("/bin/wrapper", &[]));
        for flag in ["--settings=x", "--setting-sources", "--bare"] {
            assert!(!stock_claude_launch("claude", &[flag.into()]));
        }
        assert!(stock_claude_launch(
            r"C:\bin\Claude.EXE",
            &["--chrome".into(), "--".into(), "--bare".into()]
        ));
    }

    #[test]
    fn usage_login_checks_inherited_environment_and_overrides() {
        let inherited = |key: &str| match key {
            "HOME" => Some("/home/test".to_owned()),
            "ANTHROPIC_API_KEY" => Some("test".to_owned()),
            _ => None,
        };
        let mut env = BTreeMap::new();
        assert!(!uses_daemon_login(&env, inherited));
        env.insert("ANTHROPIC_API_KEY".into(), String::new());
        env.insert("HOME".into(), "/home/test".into());
        env.insert(
            "ANTHROPIC_BASE_URL".into(),
            "HTTPS://api.anthropic.com/".into(),
        );
        assert!(uses_daemon_login(&env, inherited));
        for (key, value) in [
            ("HOME", "/other"),
            ("CLAUDE_CONFIG_DIR", "/other"),
            ("ANTHROPIC_BASE_URL", "https://example.org"),
            ("ANTHROPIC_AUTH_TOKEN", "test"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "test"),
            ("CLAUDE_CODE_USE_BEDROCK", "Yes"),
            ("CLAUDE_CODE_USE_VERTEX", "1"),
            ("CLAUDE_CODE_USE_FOUNDRY", "TRUE"),
        ] {
            let mut changed = env.clone();
            changed.insert(key.into(), value.into());
            assert!(!uses_daemon_login(&changed, inherited), "{key}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn http_mcp_survives_relaunch() {
        // Only acknowledge initialize if this child received the runtime header.
        let script = r#"
            IFS= read -r request
            case "$request" in
                *'"mcpServers"'*'"Authorization":"Bearer test-only"'*) ;;
                *) exit 1 ;;
            esac
            echo '{"type":"control_response","response":{"subtype":"success","request_id":"req-init-0001","response":{"commands":[],"agents":[],"output_style":"","available_output_styles":[],"models":[],"account":{}}}}'
            read -r next
        "#;
        let spec = ClaudeCommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: std::env::current_dir().unwrap(),
            env: Default::default(),
            mcp_server_names: Vec::new(),
            wrap: Vec::new(),
        };
        let servers = serde_json::json!({
            "paseo": {"type":"http", "headers":{"Authorization":"Bearer test-only"}}
        });
        let mut session = ClaudeAgentSession::start_with_mcp(spec, None, Some(servers))
            .await
            .unwrap();
        session.force_close().await;
        session.launch.pending = true;
        session.ensure_running().await.unwrap();
        session.force_close().await;
    }

    fn test_launch() -> Box<Relaunch> {
        Box::new(Relaunch {
            http_mcp: None,
            image_store: None,
            spec: crate::ClaudeCliLauncher::new("test")
                .build_spec(&Default::default())
                .unwrap(),
            initialize_timeout: DEFAULT_INITIALIZE_HANDSHAKE_TIMEOUT,
            flags: ClaudeFlagSettings::default(),
            pending: false,
            notice: None,
        })
    }

    fn test_shared() -> Arc<SharedSession> {
        let stdin_writer: Box<dyn tokio::io::AsyncWrite + Send + Unpin> =
            Box::new(tokio::io::sink());
        let stdin: SharedStdin = Arc::new(StdinState::new(stdin_writer));
        Arc::new(SharedSession {
            wakeups: Mutex::default(),
            sdk_mcp: None,
            mcp_server_names: Vec::new(),
            control: Arc::new(Mutex::new(ControlState::default())),
            process_state: Mutex::new(ClaudeProcessState::Starting),
            stdin,
            stderr_tail: Mutex::new(BoundedStderrTail::default()),
            session_id: Mutex::new(None),
            user_turns: Mutex::new(VecDeque::new()),
            interrupt_turn_boundaries: Mutex::new(BTreeMap::new()),
            capabilities: Mutex::new(Vec::new()),
            initialize_response: Mutex::new(None),
            closing: AtomicBool::new(false),
        })
    }

    fn test_control(shared: &Arc<SharedSession>) -> ClaudeControlClient {
        ClaudeControlClient::new(shared.control.clone(), shared.stdin.clone())
    }

    fn successful_result_frame(turn_id: &str) -> ClaudeInboundFrame {
        ClaudeInboundFrame::Result(ClaudeResultMessage {
            raw: serde_json::json!({"type":"result"}),
            subtype: ClaudeResultSubtype::Success,
            uuid: "result-test".to_string(),
            session_id: "session-test".to_string(),
            is_error: false,
            result: Some("done".to_string()),
            errors: Vec::new(),
            usage: None,
            total_cost_usd: None,
            user_message_uuid: Some(turn_id.to_string()),
            user_message_uuids: vec![turn_id.to_string()],
            user_message_uuids_present: false,
        })
    }

    fn error_result_frame(turn_id: &str) -> ClaudeInboundFrame {
        ClaudeInboundFrame::Result(ClaudeResultMessage {
            raw: serde_json::json!({"type":"result"}),
            subtype: ClaudeResultSubtype::ErrorDuringExecution,
            uuid: "result-test".to_string(),
            session_id: "session-test".to_string(),
            is_error: true,
            result: None,
            errors: vec!["failure".to_string()],
            usage: None,
            total_cost_usd: None,
            user_message_uuid: Some(turn_id.to_string()),
            user_message_uuids: vec![turn_id.to_string()],
            user_message_uuids_present: false,
        })
    }

    fn assistant_tool_frame(turn_id: &str, tool_id: &str) -> ClaudeInboundFrame {
        assistant_tool_frame_for_optional_turn(Some(turn_id), tool_id)
    }

    fn assistant_tool_frame_for_optional_turn(
        turn_id: Option<&str>,
        tool_id: &str,
    ) -> ClaudeInboundFrame {
        ClaudeInboundFrame::Assistant(ClaudeAssistantMessage {
            raw: serde_json::Value::Null,
            message: serde_json::json!({
                "id": format!("msg-{tool_id}"),
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": tool_id,
                    "name": "Bash",
                    "input": {"command": "echo hi"},
                }],
            }),
            parent_tool_use_id: None,
            uuid: format!("assistant-{tool_id}"),
            session_id: "session-test".to_string(),
            user_message_uuid: turn_id.map(ToOwned::to_owned),
        })
    }

    fn tool_result_frame(tool_id: &str) -> ClaudeInboundFrame {
        ClaudeInboundFrame::User(ClaudeUserOutputMessage {
            raw: serde_json::Value::Null,
            message: serde_json::json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_id,
                    "content": "ok",
                    "is_error": false,
                }],
            }),
            parent_tool_use_id: None,
            uuid: Some(format!("user-tool-result-{tool_id}")),
            session_id: Some("session-test".to_string()),
            tool_use_result: None,
        })
    }

    fn system_init_frame(frame_id: &str) -> ClaudeInboundFrame {
        ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: frame_id.to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        })
    }

    fn can_use_tool_frame(request_id: &str, tool_id: &str) -> ClaudeInboundFrame {
        ClaudeInboundFrame::ControlRequest(ClaudeControlRequest {
            request_id: request_id.to_string(),
            request: ClaudeControlRequestInner::CanUseTool(crate::wire::ClaudeCanUseToolRequest {
                tool_name: "Bash".to_string(),
                input: BTreeMap::new(),
                tool_use_id: tool_id.to_string(),
                extra: serde_json::Map::new(),
            }),
        })
    }

    fn begin_test_turn(shared: &Arc<SharedSession>, turn_id: &str) {
        shared.set_session_id("session-test");
        shared.set_state(ClaudeProcessState::Ready {
            session_id: Some("session-test".to_string()),
        });
        shared.begin_user_turn(turn_id.to_string());
    }

    fn spawn_test_actor_with_events(
        shared: Arc<SharedSession>,
    ) -> (
        UnboundedSender<ActorInput>,
        JoinHandle<()>,
        UnboundedReceiver<AgentStreamEvent>,
    ) {
        let control = test_control(&shared);
        let (input, receiver) = unbounded_channel();
        let (events, event_receiver) = unbounded_channel();
        let (process_command, _process_receiver) = unbounded_channel();
        let actor = tokio::spawn(run_actor(
            receiver,
            input.downgrade(),
            shared,
            control,
            events,
            unbounded_channel().0,
            process_command,
        ));
        (input, actor, event_receiver)
    }

    #[test]
    fn interrupt_and_stop_complete_during_workflow_read() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            // Occupy the only blocking worker until both control waits finish.
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || { let _ = gate.recv(); });
            let shared = test_shared();
            let control = test_control(&shared);
            let (input, actor, _events) = spawn_test_actor_with_events(shared);
            let stop = control.stop_task("job");
            let queued_stop = control.stop_task("next");
            let interrupt = tokio::spawn(async move { control.interrupt(false).await });
            tokio::task::yield_now().await;
            let send = |value: serde_json::Value| {
                let frame = crate::ClaudeWireCodec::decode_line(&value.to_string()).unwrap();
                input.send(ActorInput::Frame(frame)).unwrap();
            };
            let ack = |id: &str| send(serde_json::json!({
                "type":"control_response","response":{"subtype":"success","request_id":id,"response":{}}
            }));
            send(serde_json::json!({"type":"system","subtype":"task_started","task_type":"local_workflow","task_id":"job","tool_use_id":"call"}));
            ack("req-stop-task-0001");
            ack("req-stop-task-0002");
            for id in ["job", "next"] {
                send(serde_json::json!({"type":"system","subtype":"task_notification","task_id":id,"status":"stopped","output_file":"unused"}));
            }
            ack("req-int-0001");
            tokio::time::timeout(Duration::from_secs(3), async {
                interrupt.await.unwrap().unwrap();
                stop.await.unwrap();
                queued_stop.await.unwrap();
            }).await.unwrap();
            drop(release);
            blocker.await.unwrap();
            drop(input);
            actor.await.unwrap();
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn expired_interrupt_releases_deferred_result_and_pending_work() {
        let shared = test_shared();
        shared.set_session_id("session-test");
        shared.set_state(ClaudeProcessState::Ready {
            session_id: Some("session-test".to_string()),
        });
        let (input, actor_receiver) = unbounded_channel();
        let (events_sender, events_receiver) = unbounded_channel();
        let (usage_sender, usage_receiver) = unbounded_channel();
        let (process_command, _process_command_receiver) = unbounded_channel();
        let control = test_control(&shared)
            .with_lifecycle_listener(control_lifecycle_listener(shared.clone(), input.clone()));
        let actor = tokio::spawn(run_actor(
            actor_receiver,
            input.downgrade(),
            shared.clone(),
            control.clone(),
            events_sender,
            usage_sender,
            process_command.clone(),
        ));
        let mut session = ClaudeAgentSession {
            launch: test_launch(),
            control,
            shared: shared.clone(),
            events: events_receiver,
            usage_observations: Some(usage_receiver),
            uses_daemon_login: false,
            actor_input: input.clone(),
            process_command,
            tasks: vec![actor],
            closed: false,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
        };

        let turn_id = session.send_prompt("work").await.expect("prompt");
        assert!(matches!(
            session.process_state(),
            ClaudeProcessState::InTurn { .. }
        ));
        // Claude never answers the interrupt control request.
        let timed_out =
            tokio::time::timeout(Duration::from_millis(50), session.interrupt(false)).await;
        assert!(timed_out.is_err(), "the unanswered interrupt must time out");
        assert!(shared.has_pending_work());

        // The failed result arriving while the interrupt is pending is deferred.
        input
            .send(ActorInput::Frame(error_result_frame(&turn_id)))
            .unwrap();
        let mut deferred_events = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !deferred_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::ThreadStarted { .. }))
            {
                deferred_events.push(session.next_event().await.expect("event stream closed"));
            }
        })
        .await
        .expect("timed out waiting for the deferred result to be translated");
        while let Some(event) = session.try_next_event() {
            deferred_events.push(event);
        }
        assert!(
            !deferred_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted { .. }
                    | AgentStreamEvent::TurnFailed { .. }
                    | AgentStreamEvent::TurnCanceled { .. }
            )),
            "the terminal result must stay deferred while the interrupt is pending: {deferred_events:?}"
        );
        assert_eq!(shared.user_turn_ids(), vec![turn_id.clone()]);
        assert!(shared.has_pending_work());

        // The daemon's interrupt wait timed out: expire the pending interrupt without
        // writing anything, releasing the deferred terminal result.
        session.expire_pending_interrupts();
        let mut released_events = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = session.next_event().await.expect("event stream closed");
                let terminal = matches!(event, AgentStreamEvent::TurnFailed { .. });
                released_events.push(event);
                if terminal {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for the released terminal result");
        assert!(
            released_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnFailed { turn_id: Some(id), .. } if *id == turn_id
            )),
            "the deferred failure must be released for the turn: {released_events:?}"
        );
        assert!(
            !shared.has_pending_work(),
            "the expired interrupt must no longer count as pending control work"
        );
        assert!(shared.user_turn_ids().is_empty());
        assert!(matches!(
            session.process_state(),
            ClaudeProcessState::Ready { .. }
        ));
        drop(input);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workflow_output_precedes_queued_stdout_frames() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), r#"{"result":"done"}"#).unwrap();
        let (input, actor, mut events) = spawn_test_actor_with_events(test_shared());
        for value in [
            serde_json::json!({"type":"system","subtype":"task_started","task_type":"local_workflow","task_id":"job","tool_use_id":"call"}),
            serde_json::json!({"type":"system","subtype":"task_notification","task_id":"job","status":"completed","output_file":file.path()}),
            serde_json::json!({"type":"system","subtype":"task_started","task_type":"local_agent","task_id":"next","tool_use_id":"later"}),
        ] {
            let frame = crate::ClaudeWireCodec::decode_line(&value.to_string()).unwrap();
            input.send(ActorInput::Frame(frame)).unwrap();
        }
        let mut order = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(event) = events.recv().await {
                match event {
                    AgentStreamEvent::ProviderSubagentTimeline {
                        item: paseo_protocol::AgentTimelineItem::AssistantMessage { text, .. },
                        ..
                    } => order.push(text),
                    AgentStreamEvent::ProviderSubagentUpserted { subagent, .. } => {
                        order.push(subagent.id);
                        if order.last().unwrap() == "later" {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        drop(input);
        actor.await.unwrap();
        assert_eq!(order, ["call", "done", "call", "later"]);
    }

    fn spawn_test_actor(
        shared: Arc<SharedSession>,
    ) -> (UnboundedSender<ActorInput>, JoinHandle<()>) {
        let (input, actor, _event_receiver) = spawn_test_actor_with_events(shared);
        (input, actor)
    }

    struct DropProbe(Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn cron_create_interrupted_before_stop_blocks_idle_retirement() {
        let shared = test_shared();
        let control = test_control(&shared);
        let (events, mut receiver) = unbounded_channel();
        let mut translator = ClaudeEventTranslator::new();
        begin_test_turn(&shared, "turn-a");
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-cron"));
        let mut create = assistant_tool_frame("turn-a", "cron");
        if let ClaudeInboundFrame::Assistant(message) = &mut create {
            message.message["content"][0]["name"] = "CronCreate".into();
        }
        for frame in [create, tool_result_frame("cron")] {
            let _ = handle_frame(&frame, &shared, &control, &events, &mut translator);
            let _ = translator.translate_frame(&frame);
        }
        translator.note_interrupt_started("interrupt".into());
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "interrupt",
            Some(&[]),
            &[],
        )
        .await;
        while receiver.try_recv().is_ok() {}
        assert!(matches!(shared.state(), ClaudeProcessState::Ready { .. }));
        assert!(shared.user_turn_ids().is_empty());
        assert!(shared.has_pending_work());

        shared.observe_stop(&serde_json::json!({"session_crons": [
            {"recurring": false}, {"recurring": false}
        ]}));
        assert_eq!(shared.wakeups.lock().unwrap().one_shots, 2);
        shared.observe_stop(&serde_json::json!({"session_crons": [{"recurring": false}]}));
        assert!(shared.has_pending_work());
        shared.observe_stop(&serde_json::json!({"session_crons": []}));
        assert!(!shared.has_pending_work());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn readiness_commit_never_overwrites_terminal_state() {
        let shared = test_shared();
        shared.set_session_id("session-test");
        shared.set_state(ClaudeProcessState::ProtocolFailed {
            error: "failed".to_string(),
        });
        assert!(!shared.commit_ready_if_starting());
        assert!(matches!(
            shared.state(),
            ClaudeProcessState::ProtocolFailed { .. }
        ));
        shared.set_state(ClaudeProcessState::Exited {
            code: Some(7),
            signal: None,
        });
        assert!(!shared.commit_ready_if_starting());
        assert!(matches!(
            shared.state(),
            ClaudeProcessState::Exited {
                code: Some(7),
                signal: None
            }
        ));

        let starting = test_shared();
        starting.set_session_id("session-test");
        assert!(starting.commit_ready_if_starting());
        assert!(matches!(
            starting.state(),
            ClaudeProcessState::Ready {
                session_id: Some(ref session_id)
            } if session_id.as_str() == "session-test"
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn received_event_count_tracks_buffered_events() {
        let shared = test_shared();
        let control = test_control(&shared);
        let (actor_input, actor_receiver) = unbounded_channel();
        drop(actor_receiver);
        let (event_sender, events) = unbounded_channel();
        let (process_command, _process_receiver) = unbounded_channel();
        let mut session = ClaudeAgentSession {
            launch: test_launch(),
            control,
            shared,
            events,
            usage_observations: None,
            uses_daemon_login: false,
            actor_input,
            process_command,
            tasks: Vec::new(),
            closed: false,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
        };
        assert_eq!(session.received_event_count(), 0);
        for turn in ["turn-1", "turn-2"] {
            event_sender
                .send(AgentStreamEvent::TurnStarted {
                    provider: "claude".to_owned(),
                    turn_id: Some(turn.to_owned()),
                })
                .unwrap();
        }
        assert_eq!(session.received_event_count(), 2);
        assert!(session.try_next_event().is_some());
        assert_eq!(session.received_event_count(), 1);
        assert!(session.try_next_event().is_some());
        assert!(session.try_next_event().is_none());
        assert_eq!(session.received_event_count(), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn matching_fast_result_restores_ready_state() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-fast");
        let (input, actor) = spawn_test_actor(shared.clone());
        input
            .send(ActorInput::Frame(successful_result_frame("turn-fast")))
            .expect("send result");
        drop(input);

        tokio::time::timeout(Duration::from_secs(1), actor)
            .await
            .expect("actor timed out")
            .expect("actor task");
        assert!(matches!(
            shared.state(),
            ClaudeProcessState::Ready {
                session_id: Some(ref session_id)
            } if session_id.as_str() == "session-test"
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plural_result_settles_only_consumed_turns() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-first");
        shared.begin_user_turn("turn-second".to_string());
        shared.begin_user_turn("turn-third".to_string());
        let mut frame = successful_result_frame("turn-first");
        let ClaudeInboundFrame::Result(result) = &mut frame else {
            unreachable!();
        };
        result.user_message_uuid = None;
        result.user_message_uuids = vec!["turn-first".to_string(), "turn-second".to_string()];
        let (input, actor) = spawn_test_actor(shared.clone());
        input.send(ActorInput::Frame(frame)).expect("send result");
        drop(input);

        tokio::time::timeout(Duration::from_secs(1), actor)
            .await
            .expect("actor timed out")
            .expect("actor task");
        assert!(
            matches!(shared.state(), ClaudeProcessState::InTurn { .. }),
            "the unconsumed third prompt must remain active: {:?}",
            shared.state()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn clean_exit_requires_a_settled_result_in_either_notification_order() {
        for exit_first in [false, true] {
            for (code, settled) in [(0, true), (1, true), (0, false)] {
                let shared = test_shared();
                begin_test_turn(&shared, "turn-fast");
                if !settled {
                    shared.begin_user_turn("turn-pending".into());
                }
                let (input, actor, mut events) = spawn_test_actor_with_events(shared.clone());
                if exit_first {
                    input.send(ActorInput::Exited(Some(code), None)).unwrap();
                }
                input
                    .send(ActorInput::Frame(successful_result_frame("turn-fast")))
                    .unwrap();
                input.send(ActorInput::StdoutEof).unwrap();
                if !exit_first {
                    input.send(ActorInput::Exited(Some(code), None)).unwrap();
                }
                drop(input);
                actor.await.unwrap();
                let clean = settled && code == 0;
                assert_eq!(
                    matches!(
                        shared.state(),
                        ClaudeProcessState::Exited {
                            code: Some(0),
                            signal: None
                        }
                    ),
                    clean
                );
                assert_eq!(
                    matches!(shared.state(), ClaudeProcessState::ProtocolFailed { .. }),
                    !clean
                );
                let mut failures = 0;
                while let Ok(event) = events.try_recv() {
                    if matches!(event, AgentStreamEvent::TurnFailed { .. }) {
                        failures += 1;
                    }
                }
                assert_eq!(failures, usize::from(!clean));
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exited_state_wins_over_buffered_result() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-fast");
        let (input, actor) = spawn_test_actor(shared.clone());
        input
            .send(ActorInput::Exited(Some(0), None))
            .expect("send exit");
        input
            .send(ActorInput::Frame(successful_result_frame("turn-fast")))
            .expect("send buffered result");
        drop(input);

        tokio::time::timeout(Duration::from_secs(1), actor)
            .await
            .expect("actor timed out")
            .expect("actor task");
        assert!(matches!(
            shared.state(),
            ClaudeProcessState::Exited {
                code: Some(0),
                signal: None
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn closing_state_wins_over_buffered_result() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-fast");
        shared.set_state(ClaudeProcessState::Closing);
        let (input, actor) = spawn_test_actor(shared.clone());
        input
            .send(ActorInput::Frame(successful_result_frame("turn-fast")))
            .expect("send buffered result");
        drop(input);

        tokio::time::timeout(Duration::from_secs(1), actor)
            .await
            .expect("actor timed out")
            .expect("actor task");
        assert!(matches!(shared.state(), ClaudeProcessState::Closing));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_result_does_not_settle_newer_turn() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-new");
        let (input, actor, mut event_receiver) = spawn_test_actor_with_events(shared.clone());
        input
            .send(ActorInput::Frame(assistant_tool_frame(
                "turn-old",
                "toolu-stale-old",
            )))
            .expect("send old tool");
        input
            .send(ActorInput::Frame(assistant_tool_frame(
                "turn-new",
                "toolu-stale-new",
            )))
            .expect("send newer tool");
        input
            .send(ActorInput::Frame(successful_result_frame("turn-old")))
            .expect("send stale result");
        input
            .send(ActorInput::Frame(tool_result_frame("toolu-stale-new")))
            .expect("send newer tool result");
        drop(input);

        tokio::time::timeout(Duration::from_secs(1), actor)
            .await
            .expect("actor timed out")
            .expect("actor task");
        assert!(matches!(shared.state(), ClaudeProcessState::InTurn { .. }));
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            emitted.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Completed,
                            ..
                        } if call_id.as_str() == "toolu-stale-new"
                    )
            )),
            "the newer turn's running tool must complete normally after the stale result: {emitted:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn apply_interruption_retires_resolved_target_without_tagged_output() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-no-tagged-output");
        let (events, _event_receiver) = unbounded_channel();
        let mut translator = ClaudeEventTranslator::new();
        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-no-tagged-output".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let _ = translator.translate_frame(&init);
        translator.note_interrupt_started("req-int-no-tagged-output".to_string());

        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-no-tagged-output",
            None,
            &[],
        )
        .await;

        let late_tagged_delta = ClaudeInboundFrame::StreamEvent(ClaudeStreamEvent {
            raw: Value::Null,
            event: serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "late canceled output"},
            }),
            parent_tool_use_id: None,
            uuid: "stream-no-tagged-output-late".to_string(),
            session_id: "session-test".to_string(),
            user_message_uuid: Some("turn-no-tagged-output".to_string()),
        });
        assert!(
            translator.translate_frame(&late_tagged_delta).is_empty(),
            "the resolved prompt UUID must be retired even if no tagged output arrived before the receipt"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn late_receipt_after_out_of_boundary_successor_starts_is_boundary_miss() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.record_interrupt_boundary("req-int-late-a");
        shared.finish_user_turn(Some("turn-a"));
        shared.begin_user_turn("turn-b".to_string());
        let (events, mut event_receiver) = unbounded_channel();
        let mut translator = ClaudeEventTranslator::new();
        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-out-of-boundary-b".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let _ = translator.translate_frame(&init);
        assert!(translator.has_open_turn());

        let boundary = shared.interrupt_boundary("req-int-late-a");
        let still_queued: &[String] = &[];
        let target = interruption_target_turn(
            &shared,
            &translator,
            "req-int-late-a",
            Some(still_queued),
            boundary.as_ref(),
        );
        assert_eq!(target, InterruptionTarget::BoundaryMiss);
        translator.note_interrupt_started("req-int-late-a".to_string());
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-late-a",
            Some(still_queued),
            &[],
        )
        .await;

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the late receipt must not cancel the out-of-boundary successor: {emitted:?}"
        );
        assert!(translator.has_open_turn());
        assert_eq!(shared.user_turn_ids(), vec!["turn-b".to_string()]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interruption_receipt_prefers_active_merged_owner_over_queue_head() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-merged");
        let boundary = shared.interrupt_boundary("req-int-merged");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-merged-owner".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let _ = translator.translate_frame(&init);
        let _ = translator
            .translate_frame(&assistant_tool_frame("turn-b", "toolu-merged-active-owner"));
        assert_eq!(translator.active_turn_id(), Some("turn-b"));

        let still_queued: &[String] = &[];
        let target = interruption_target_turn(
            &shared,
            &translator,
            "req-int-merged",
            Some(still_queued),
            boundary.as_ref(),
        );
        assert_eq!(
            target,
            InterruptionTarget::Explicit("turn-b".to_string()),
            "the established merged owner B must win over queue-head A"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn boundary_miss_preserves_successor_permission_response() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.record_interrupt_boundary("req-int-permission-a");
        shared.finish_user_turn(Some("turn-a"));
        shared.begin_user_turn("turn-b".to_string());
        let (events, mut event_receiver) = unbounded_channel();
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-b".to_string()]);
        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-permission-b".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let _ = translator.translate_frame(&init);
        let tool_id = "toolu-boundary-permission-b";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-b", tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-permission-b".to_string(),
                public_id: "perm-boundary-b".to_string(),
                tool_use_id: tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }
        translator.note_interrupt_started("req-int-permission-a".to_string());

        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-permission-a",
            Some(&[]),
            &[],
        )
        .await;

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::PermissionResolved { .. })),
            "A's boundary miss must not locally deny B's permission: {emitted:?}"
        );
        assert!(translator.has_open_turn());
        assert_eq!(translator.active_turn_id(), Some("turn-b"));
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-boundary-b", &response)
        };
        assert!(
            matches!(started, PermissionResponseStart::Write { .. }),
            "B's permission must remain registered and respondable"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actor_teardown_releases_interrupt_boundary_snapshots() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-active");
        shared.begin_user_turn("turn-queued".to_string());
        shared.record_interrupt_boundary("req-int-test");
        assert_eq!(
            shared
                .interrupt_turn_boundaries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get("req-int-test")
                .map(|boundary| boundary.len()),
            Some(2),
            "the test must start with copied prompt IDs in the interrupt boundary"
        );
        let (input, actor) = spawn_test_actor(shared.clone());
        let control = test_control(&shared)
            .with_lifecycle_listener(control_lifecycle_listener(shared.clone(), input.clone()));
        let _control_clone = control.clone();
        input
            .send(ActorInput::InterruptStarted("req-int-test".to_string()))
            .expect("send interrupt start");
        shared.closing.store(true, Ordering::SeqCst);
        input
            .send(ActorInput::Exited(Some(0), None))
            .expect("send exit");
        input.send(ActorInput::StdoutEof).expect("send stdout EOF");
        drop(input);

        tokio::time::timeout(Duration::from_secs(1), actor)
            .await
            .expect("actor timed out")
            .expect("actor task");
        assert!(
            shared
                .interrupt_turn_boundaries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "actor teardown must release copied prompt IDs even while a control clone is alive"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stdout_eof_without_child_exit_is_bounded() {
        let shared = test_shared();
        let control = test_control(&shared);
        let (input, receiver) = unbounded_channel();
        let (events, mut event_receiver) = unbounded_channel();
        let (process_command, mut command_receiver) = unbounded_channel();
        let actor = tokio::spawn(run_actor(
            receiver,
            input.downgrade(),
            shared.clone(),
            control,
            events,
            unbounded_channel().0,
            process_command,
        ));
        input.send(ActorInput::StdoutEof).expect("send stdout EOF");

        tokio::time::timeout(Duration::from_secs(2), actor)
            .await
            .expect("actor must bound a missing exit notification")
            .expect("actor task");
        let event = tokio::time::timeout(Duration::from_millis(100), event_receiver.recv())
            .await
            .expect("failure event")
            .expect("event channel");
        assert!(matches!(
            event,
            AgentStreamEvent::TurnFailed {
                code: Some(ref code),
                ..
            } if code.as_str() == "unexpected_eof"
        ));
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(ProcessCommand::Kill)
        ));
        assert!(matches!(
            shared.state(),
            ClaudeProcessState::ProtocolFailed { .. }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_exit_without_stdout_eof_is_bounded_and_preserves_status() {
        let shared = test_shared();
        let control = test_control(&shared);
        let (input, receiver) = unbounded_channel();
        let (events, mut event_receiver) = unbounded_channel();
        let (process_command, mut command_receiver) = unbounded_channel();
        let actor = tokio::spawn(run_actor(
            receiver,
            input.downgrade(),
            shared.clone(),
            control,
            events,
            unbounded_channel().0,
            process_command,
        ));
        input
            .send(ActorInput::Exited(Some(7), None))
            .expect("send exit");

        tokio::time::timeout(Duration::from_secs(2), actor)
            .await
            .expect("actor must bound a missing stdout EOF notification")
            .expect("actor task");
        let event = tokio::time::timeout(Duration::from_millis(100), event_receiver.recv())
            .await
            .expect("failure event")
            .expect("event channel");
        assert!(matches!(
            event,
            AgentStreamEvent::TurnFailed {
                code: Some(ref code),
                ..
            } if code.as_str() == "unexpected_exit"
        ));
        assert!(command_receiver.try_recv().is_err());
        assert!(matches!(
            shared.state(),
            ClaudeProcessState::ProtocolFailed { .. }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn join_tasks_times_out_after_completed_task_without_double_join() {
        let shared = test_shared();
        let control = test_control(&shared);
        let (_actor_input, actor_receiver) = unbounded_channel();
        drop(actor_receiver);
        let (_events, events) = unbounded_channel();
        let (process_command, _process_receiver) = unbounded_channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let finished = tokio::spawn(async move {
            let _ = finished_tx.send(());
        });
        finished_rx.await.expect("finished task marker");
        tokio::task::yield_now().await;

        let aborted = Arc::new(AtomicBool::new(false));
        let (blocked_started_tx, blocked_started_rx) = tokio::sync::oneshot::channel();
        let blocked_aborted = Arc::clone(&aborted);
        let blocked = tokio::spawn(async move {
            let _probe = DropProbe(blocked_aborted);
            let _ = blocked_started_tx.send(());
            std::future::pending::<()>().await;
        });
        blocked_started_rx
            .await
            .expect("blocked task started marker");
        let mut session = ClaudeAgentSession {
            launch: test_launch(),
            control,
            shared,
            events,
            usage_observations: None,
            uses_daemon_login: false,
            actor_input: _actor_input,
            process_command,
            tasks: vec![finished, blocked],
            closed: false,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
        };

        tokio::time::timeout(
            Duration::from_secs(1),
            session.join_tasks(Duration::from_millis(20)),
        )
        .await
        .expect("join must not wait twice or hang after the timeout");
        assert!(session.tasks.is_empty());
        assert!(
            aborted.load(Ordering::SeqCst),
            "the task that missed the join deadline must be aborted"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_join_tasks_keeps_blocked_task_owned_until_session_drop() {
        let shared = test_shared();
        let control = test_control(&shared);
        let (_actor_input, actor_receiver) = unbounded_channel();
        drop(actor_receiver);
        let (_events, events) = unbounded_channel();
        let (process_command, _process_receiver) = unbounded_channel();
        let aborted = Arc::new(AtomicBool::new(false));
        let (blocked_started_tx, blocked_started_rx) = tokio::sync::oneshot::channel();
        let blocked_aborted = Arc::clone(&aborted);
        let blocked = tokio::spawn(async move {
            let _probe = DropProbe(blocked_aborted);
            let _ = blocked_started_tx.send(());
            std::future::pending::<()>().await;
        });
        blocked_started_rx
            .await
            .expect("blocked task started marker");
        let mut session = ClaudeAgentSession {
            launch: test_launch(),
            control,
            shared,
            events,
            usage_observations: None,
            uses_daemon_login: false,
            actor_input: _actor_input,
            process_command,
            tasks: vec![blocked],
            closed: false,
            control_request_timeout: DEFAULT_CONTROL_REQUEST_TIMEOUT,
        };

        let cancelled = tokio::time::timeout(
            Duration::from_millis(20),
            session.join_tasks(Duration::from_secs(1)),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the test must cancel the join while the blocked task is owned by it"
        );
        assert_eq!(
            session.tasks.len(),
            1,
            "cancelling the join future must not detach the blocked task"
        );
        drop(session);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !aborted.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("session drop must abort a task whose join was cancelled");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_merged_result_settles_every_consumed_turn_on_receipt() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.record_interrupt_boundary("req-int-merged-settlement");
        shared.begin_user_turn("turn-b".to_string());
        let boundary = shared
            .interrupt_boundary("req-int-merged-settlement")
            .expect("interrupt boundary");
        let (events, _event_receiver) = unbounded_channel();
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-merged-settlement".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let _ = translator.translate_frame(&init);
        translator.note_interrupt_started_with_boundary(
            "req-int-merged-settlement".to_string(),
            boundary,
        );
        let mut frame = error_result_frame("turn-a");
        let ClaudeInboundFrame::Result(result) = &mut frame else {
            unreachable!();
        };
        result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        let deferred = translator.translate_frame(&frame);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must be deferred for the receipt: {deferred:?}"
        );
        assert!(translator.has_deferred_result());

        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-merged-settlement",
            Some(&[]),
            &[],
        )
        .await;

        assert!(
            shared.user_turn_ids().is_empty(),
            "receipt settlement must include every consumed UUID, not only the canceled target: {:?}",
            shared.user_turn_ids()
        );
        assert!(matches!(shared.state(), ClaudeProcessState::Ready { .. }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn receipt_cancelled_queue_entries_are_excluded_from_active_targeting() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-q".to_string());
        shared.record_interrupt_boundary("req-int-cancelled-queue");
        shared.finish_user_turn(Some("turn-a"));
        shared.begin_user_turn("turn-b".to_string());
        let (events, mut event_receiver) = unbounded_channel();
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(shared.user_turn_ids());
        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-cancelled-queue-b".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let _ = translator.translate_frame(&init);
        let tool_id = "toolu-cancelled-queue-anonymous-b";
        let _ = translator.translate_frame(&assistant_tool_frame_for_optional_turn(None, tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-cancelled-queue-b".to_string(),
                public_id: "perm-cancelled-queue-b".to_string(),
                tool_use_id: tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }
        translator.note_interrupt_started("req-int-cancelled-queue".to_string());
        let still_queued = vec!["turn-b".to_string()];
        let cancelled = vec!["turn-q".to_string()];

        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-cancelled-queue",
            Some(&still_queued),
            &cancelled,
        )
        .await;

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt-cancelled queue entry must not target out-of-boundary B: {emitted:?}"
        );
        assert!(
            !emitted.iter().any(|event| matches!(
                event,
                AgentStreamEvent::PermissionResolved { request_id, .. }
                    if request_id.as_str() == "perm-cancelled-queue-b"
            )),
            "the excluded queue entry must not resolve B's anonymous permission: {emitted:?}"
        );
        assert!(translator.has_open_turn());
        assert_eq!(shared.user_turn_ids(), vec!["turn-b".to_string()]);
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-cancelled-queue-b", &response)
        };
        assert!(
            matches!(started, PermissionResponseStart::Write { .. }),
            "B's anonymous permission must remain registered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn result_first_interruption_resolves_only_owned_deferred_permissions() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-result-first-permissions");
        let boundary = shared
            .interrupt_boundary("req-int-result-first-permissions")
            .expect("interrupt boundary");
        let (events, mut event_receiver) = unbounded_channel();
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-result-first-permissions".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let _ = translator.translate_frame(&init);
        let tool_id = "toolu-result-first-owned-permission";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-a", tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-permission-a".to_string(),
                public_id: "perm-result-first-a".to_string(),
                tool_use_id: tool_id.to_string(),
                input: BTreeMap::new(),
            }));
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-permission-b".to_string(),
                public_id: "perm-result-first-b".to_string(),
                tool_use_id: "toolu-result-first-unowned-b".to_string(),
                input: BTreeMap::new(),
            }));
        }
        translator.note_interrupt_started_with_boundary(
            "req-int-result-first-permissions".to_string(),
            boundary,
        );
        let deferred = translator.translate_frame(&error_result_frame("turn-a"));
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the tagged result-first failure must be deferred: {deferred:?}"
        );

        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-result-first-permissions",
            Some(&[]),
            &[],
        )
        .await;

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            emitted.iter().any(|event| matches!(
                event,
                AgentStreamEvent::PermissionResolved { request_id, .. }
                    if request_id.as_str() == "perm-result-first-a"
            )),
            "A's deferred permission ownership must be resolved by the receipt: {emitted:?}"
        );
        assert!(
            !emitted.iter().any(|event| matches!(
                event,
                AgentStreamEvent::PermissionResolved { request_id, .. }
                    if request_id.as_str() == "perm-result-first-b"
            )),
            "the same receipt must not resolve B's unowned permission: {emitted:?}"
        );
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-result-first-b", &response)
        };
        assert!(
            matches!(started, PermissionResponseStart::Write { .. }),
            "B's permission must remain registered after A's deferred cleanup"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_receipt_does_not_close_or_deny_later_untagged_successor_generation() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-merged-ab"));
        let _ = translator.translate_frame(&assistant_tool_frame(
            "turn-b",
            "toolu-merged-owner-evidence",
        ));
        translator.note_interrupt_started("req-int-retire-b".to_string());
        let _ = translator.note_interrupted("req-int-retire-b", Some("turn-b".to_string()));
        shared.finish_user_turn(Some("turn-b"));

        shared.begin_user_turn("turn-c".to_string());
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-c".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-successor-c"));
        let c_tool_id = "toolu-successor-c-anonymous";
        let _ =
            translator.translate_frame(&assistant_tool_frame_for_optional_turn(None, c_tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-permission-c".to_string(),
                public_id: "perm-successor-c".to_string(),
                tool_use_id: c_tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }

        shared.record_interrupt_boundary("req-int-defer-a");
        let boundary = shared
            .interrupt_boundary("req-int-defer-a")
            .expect("interrupt boundary");
        translator.note_interrupt_started_with_boundary("req-int-defer-a".to_string(), boundary);
        let mut merged_failure = error_result_frame("turn-b");
        if let ClaudeInboundFrame::Result(result) = &mut merged_failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        }
        let deferred = translator.translate_frame(&merged_failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the stale merged failure must defer instead of failing successor C: {deferred:?}"
        );
        assert!(translator.has_open_turn());

        let (events, mut event_receiver) = unbounded_channel();
        let still_queued = vec!["turn-c".to_string()];
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-defer-a",
            Some(&still_queued),
            &[],
        )
        .await;

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the eligible receipt must still cancel deferred A: {emitted:?}"
        );
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the deferred failure must remain suppressed by its cancellation receipt: {emitted:?}"
        );
        assert!(
            !emitted.iter().any(|event| matches!(
                event,
                AgentStreamEvent::PermissionResolved { request_id, .. }
                    if request_id.as_str() == "perm-successor-c"
            )),
            "the old-generation receipt must not resolve C's anonymous permission: {emitted:?}"
        );
        assert!(translator.has_open_turn());
        assert_eq!(translator.active_turn_id(), None);
        assert_eq!(shared.user_turn_ids(), vec!["turn-c".to_string()]);
        let c_tool_completed = translator.translate_frame(&tool_result_frame(c_tool_id));
        assert!(
            c_tool_completed.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Completed,
                            ..
                        } if call_id.as_str() == c_tool_id
                    )
            )),
            "C's anonymous tool must remain running and complete after the old-generation receipt: {c_tool_completed:?}"
        );
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-successor-c", &response)
        };
        assert!(
            matches!(started, PermissionResponseStart::Write { .. }),
            "C's anonymous permission must remain registered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ineligible_interrupt_cannot_select_deferred_prompt_through_queue_fallback() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.record_interrupt_boundary("req-int-i1");
        let boundary_i1 = shared
            .interrupt_boundary("req-int-i1")
            .expect("I1 interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-i1-a"));
        translator.note_interrupt_started_with_boundary("req-int-i1".to_string(), boundary_i1);
        let deferred = translator.translate_frame(&error_result_frame("turn-a"));
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "A's failure must be deferred for I1: {deferred:?}"
        );

        shared.record_interrupt_boundary("req-int-i2");
        let boundary_i2 = shared
            .interrupt_boundary("req-int-i2")
            .expect("I2 interrupt boundary");
        translator.note_interrupt_started_with_boundary("req-int-i2".to_string(), boundary_i2);
        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-i2",
            Some(&[]),
            &[],
        )
        .await;

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "ineligible I2 must not cancel deferred A through the queued fallback: {emitted:?}"
        );
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "ineligible I2 must not release A's deferred failure either: {emitted:?}"
        );
        assert_eq!(shared.user_turn_ids(), vec!["turn-a".to_string()]);

        let released = translator.note_interrupt_failed("req-int-i1");
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "rejecting eligible I1 must release the original failure exactly once: {released:?}"
        );
        let released_settlements = translator.take_released_deferred_result_turns();
        assert_eq!(
            released_settlements,
            vec!["turn-a".to_string()],
            "the released deferred result must settle only A"
        );
        settle_result_turns(&shared, &released_settlements);
        assert!(shared.user_turn_ids().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn merged_deferred_receipt_prefers_established_active_owner_permission() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-merged-owner");
        let boundary = shared
            .interrupt_boundary("req-int-merged-owner")
            .expect("interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-merged-owner"));
        let b_tool_id = "toolu-merged-active-b-permission";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-b", b_tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-permission-merged-b".to_string(),
                public_id: "perm-merged-active-b".to_string(),
                tool_use_id: b_tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }
        translator
            .note_interrupt_started_with_boundary("req-int-merged-owner".to_string(), boundary);
        let mut merged_failure = error_result_frame("turn-b");
        if let ClaudeInboundFrame::Result(result) = &mut merged_failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        }
        let deferred = translator.translate_frame(&merged_failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must defer for the pending interrupt: {deferred:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-merged-owner",
            Some(&[]),
            &[],
        )
        .await;

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            emitted.iter().any(|event| matches!(
                event,
                AgentStreamEvent::PermissionResolved { request_id, .. }
                    if request_id.as_str() == "perm-merged-active-b"
            )),
            "the receipt must resolve the established active owner B's permission: {emitted:?}"
        );
        assert!(
            emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the merged deferred failure must be suppressed by cancellation: {emitted:?}"
        );
        assert!(!translator.has_open_turn());
        assert!(shared.user_turn_ids().is_empty());
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-merged-active-b", &response)
        };
        assert!(
            matches!(started, PermissionResponseStart::Unknown),
            "B's permission must already be canceled after the receipt"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn old_generation_queue_fallback_cannot_cancel_successor() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-old-queue-generation"));
        let _ =
            translator.translate_frame(&assistant_tool_frame("turn-b", "toolu-old-queue-owner-b"));
        translator.note_interrupt_started("req-int-cancel-old-b".to_string());
        let _ = translator.note_interrupted_with_target(
            "req-int-cancel-old-b",
            InterruptionTarget::Explicit("turn-b".to_string()),
        );
        shared.finish_user_turn(Some("turn-b"));

        shared.begin_user_turn("turn-c".to_string());
        translator.set_prompt_turn_ids(shared.user_turn_ids());
        let _ = translator.translate_frame(&system_init_frame("init-successor-c"));
        shared.record_interrupt_boundary("req-int-late-old-a");
        let boundary = shared
            .interrupt_boundary("req-int-late-old-a")
            .expect("late interrupt boundary");
        translator.note_interrupt_started_with_boundary(
            "req-int-late-old-a".to_string(),
            boundary.clone(),
        );
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-permission-successor-c".to_string(),
                public_id: "perm-successor-c".to_string(),
                tool_use_id: "toolu-successor-c".to_string(),
                input: BTreeMap::new(),
            }));
        }

        let target = interruption_target_turn(
            &shared,
            &translator,
            "req-int-late-old-a",
            Some(&["turn-c".to_string()]),
            Some(&boundary),
        );
        assert!(
            matches!(&target, InterruptionTarget::BoundaryMiss),
            "old A must not be selected through the queue fallback once C is live: {target:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-late-old-a",
            Some(&["turn-c".to_string()]),
            &[],
        )
        .await;
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the old queue receipt must not cancel C: {emitted:?}"
        );
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::PermissionResolved { .. })),
            "the boundary miss must not deny successor permissions: {emitted:?}"
        );
        assert!(translator.has_open_turn());
        assert_eq!(
            shared.user_turn_ids(),
            vec!["turn-a".to_string(), "turn-c".to_string()]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plural_consumed_list_settles_without_singular_identity_hint() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.begin_user_turn("turn-c".to_string());
        shared.record_interrupt_boundary("req-int-plural-authoritative");
        let boundary = shared
            .interrupt_boundary("req-int-plural-authoritative")
            .expect("interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(shared.user_turn_ids());
        let _ = translator.translate_frame(&system_init_frame("init-plural-authoritative"));
        translator.note_interrupt_started_with_boundary(
            "req-int-plural-authoritative".to_string(),
            boundary,
        );
        let mut merged_failure = error_result_frame("turn-c");
        if let ClaudeInboundFrame::Result(result) = &mut merged_failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        }
        let deferred = translator.translate_frame(&merged_failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must defer for its interrupt receipt: {deferred:?}"
        );
        assert_eq!(
            translator.deferred_result_turns_for_target_and_request(
                &InterruptionTarget::Explicit("turn-a".to_string()),
                "req-int-plural-authoritative",
            ),
            vec!["turn-a".to_string(), "turn-b".to_string()],
            "deferred settlement must use the plural consumed list and exclude singular hint C"
        );

        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-plural-authoritative",
            Some(&[]),
            &["turn-c".to_string()],
        )
        .await;
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the matching receipt must suppress the deferred failure: {emitted:?}"
        );
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the accepted receipt must not release the deferred failure: {emitted:?}"
        );
        assert_eq!(
            shared.user_turn_ids(),
            vec!["turn-c".to_string()],
            "the singular C tag is only an identity hint; plural A+B settlement and still_queued must preserve C"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ineligible_anonymous_deferred_result_is_boundary_miss_for_later_empty_interrupt() {
        let shared = test_shared();
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(Vec::new());
        let _ = translator.translate_frame(&system_init_frame("init-anonymous-i1"));
        shared.record_interrupt_boundary("req-int-i1");
        let i1_boundary = shared
            .interrupt_boundary("req-int-i1")
            .expect("empty i1 boundary");
        translator.note_interrupt_started_with_boundary("req-int-i1".to_string(), i1_boundary);
        let mut anonymous_failure = error_result_frame("turn-not-in-queue");
        if let ClaudeInboundFrame::Result(result) = &mut anonymous_failure {
            result.user_message_uuid = None;
            result.user_message_uuids = Vec::new();
        }
        let deferred = translator.translate_frame(&anonymous_failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the anonymous failure must defer for I1: {deferred:?}"
        );
        assert!(translator.has_deferred_result());

        shared.record_interrupt_boundary("req-int-i2");
        let i2_boundary = shared
            .interrupt_boundary("req-int-i2")
            .expect("empty i2 boundary");
        translator
            .note_interrupt_started_with_boundary("req-int-i2".to_string(), i2_boundary.clone());
        let target = interruption_target_turn(
            &shared,
            &translator,
            "req-int-i2",
            Some(&[]),
            Some(&i2_boundary),
        );
        assert!(
            matches!(&target, InterruptionTarget::BoundaryMiss),
            "I2 must not claim I1's ineligible anonymous deferred failure: {target:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-i2",
            Some(&[]),
            &[],
        )
        .await;
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            !emitted.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCanceled { .. } | AgentStreamEvent::TurnFailed { .. }
            )),
            "I2 must be a boundary miss rather than canceling or releasing I1: {emitted:?}"
        );
        assert!(translator.has_deferred_result());

        let (_consumed, _cleanup_tool_ids, released) =
            note_interrupt_failed_resolution(&mut translator, "req-int-i1");
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "rejecting I1 must still release the original deferred failure: {released:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn trailing_result_cleanup_resolves_permission_registered_after_receipt_once() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.record_interrupt_boundary("req-int-trailing-cleanup");
        let boundary = shared
            .interrupt_boundary("req-int-trailing-cleanup")
            .expect("interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-trailing-cleanup"));
        let _ = translator.translate_frame(&assistant_tool_frame(
            "turn-a",
            "toolu-establish-generation-a",
        ));
        let _ = translator.translate_frame(&tool_result_frame("toolu-establish-generation-a"));
        translator
            .note_interrupt_started_with_boundary("req-int-trailing-cleanup".to_string(), boundary);
        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-trailing-cleanup",
            Some(&[]),
            &[],
        )
        .await;
        while event_receiver.try_recv().is_ok() {}
        assert!(!translator.has_open_turn());

        let late_tool_id = "toolu-discovered-after-receipt";
        translator.insert_tool_for_test(late_tool_id, None, 1);
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-permission-late-tool".to_string(),
                public_id: "perm-late-tool".to_string(),
                tool_use_id: late_tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }

        let trailing = error_result_frame("turn-a");
        let trailing_events = translator.translate_frame(&trailing);
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the exact trailing result must remain suppressed after cancellation: {trailing_events:?}"
        );
        assert!(
            trailing_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == late_tool_id
                    )
            )),
            "the trailing result must cancel the late old-generation tool: {trailing_events:?}"
        );
        let cleanup_ids = translator.take_result_cleanup_tool_ids();
        assert_eq!(cleanup_ids, vec![late_tool_id.to_string()]);
        resolve_permissions_for_tool_use_ids(&shared, &events, &cleanup_ids);
        resolve_permissions_for_tool_use_ids(&shared, &events, &cleanup_ids);

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        let resolved = emitted
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AgentStreamEvent::PermissionResolved { request_id, .. }
                        if request_id.as_str() == "perm-late-tool"
                )
            })
            .count();
        assert_eq!(
            resolved, 1,
            "the permission must be resolved exactly once: {emitted:?}"
        );
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-late-tool", &response)
        };
        assert!(matches!(started, PermissionResponseStart::Unknown));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_release_refreshes_queue_and_prunes_idle_generation_state() {
        let shared = test_shared();
        let turn_ids = (0..40)
            .map(|index| format!("turn-deferred-{index}"))
            .collect::<Vec<_>>();
        for (index, turn_id) in turn_ids.iter().enumerate() {
            if index == 0 {
                begin_test_turn(&shared, turn_id);
            } else {
                shared.begin_user_turn(turn_id.clone());
            }
        }
        shared.record_interrupt_boundary("req-int-large-deferred");
        let boundary = shared
            .interrupt_boundary("req-int-large-deferred")
            .expect("interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(shared.user_turn_ids());
        let _ = translator.translate_frame(&system_init_frame("init-large-deferred"));
        let owner = turn_ids.last().expect("deferred owner").clone();
        let _ =
            translator.translate_frame(&assistant_tool_frame(&owner, "toolu-large-deferred-owner"));
        translator
            .note_interrupt_started_with_boundary("req-int-large-deferred".to_string(), boundary);
        let mut merged_failure = error_result_frame(&owner);
        if let ClaudeInboundFrame::Result(result) = &mut merged_failure {
            result.user_message_uuids = turn_ids.clone();
        }
        let deferred = translator.translate_frame(&merged_failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the large merged failure must defer for its receipt: {deferred:?}"
        );

        let (events, _event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-large-deferred",
            Some(&[]),
            &[],
        )
        .await;
        assert!(
            shared.user_turn_ids().is_empty(),
            "the authoritative consumed list must settle every merged prompt"
        );
        assert_eq!(
            translator.ownership_consumed_turn_count(),
            0,
            "the post-release queue refresh must prune consumed ownership while idle"
        );
        assert!(
            translator.generation_membership_count() <= 32,
            "generation membership must remain bounded after deferred release"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn merged_deferred_receipt_resolves_permissions_for_every_consumed_owner() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-merged-permissions");
        let boundary = shared
            .interrupt_boundary("req-int-merged-permissions")
            .expect("interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-merged-permissions"));
        let tool_a = "toolu-merged-permission-a";
        let tool_b = "toolu-merged-permission-b";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-a", tool_a));
        let _ = translator.translate_frame(&assistant_tool_frame("turn-b", tool_b));
        {
            let mut control = lock_control(&shared.control);
            for (tool_use_id, public_id) in [(tool_a, "perm-merged-a"), (tool_b, "perm-merged-b")] {
                assert!(control.register_permission(PendingPermission {
                    kind: PermissionRequestKind::Tool,
                    control_request_id: format!("control-{public_id}"),
                    public_id: public_id.to_string(),
                    tool_use_id: tool_use_id.to_string(),
                    input: BTreeMap::new(),
                }));
            }
        }
        translator.note_interrupt_started_with_boundary(
            "req-int-merged-permissions".to_string(),
            boundary,
        );
        let mut failure = error_result_frame("turn-b");
        if let ClaudeInboundFrame::Result(result) = &mut failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        }
        let deferred = translator.translate_frame(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must defer for its receipt: {deferred:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-merged-permissions",
            Some(&[]),
            &[],
        )
        .await;
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        for public_id in ["perm-merged-a", "perm-merged-b"] {
            assert!(
                emitted.iter().any(|event| matches!(
                    event,
                    AgentStreamEvent::PermissionResolved { request_id, .. }
                        if request_id.as_str() == public_id
                )),
                "the selected deferred record must resolve every consumed owner's permission: {emitted:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn still_queued_survivor_keeps_clean_successor_ownership() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-survivor-b");
        let boundary = shared
            .interrupt_boundary("req-int-survivor-b")
            .expect("interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-survivor-b"));
        let _ = translator.translate_frame(&assistant_tool_frame("turn-a", "toolu-survivor-a"));
        translator.note_interrupt_started_with_boundary("req-int-survivor-b".to_string(), boundary);
        let mut failure = error_result_frame("turn-a");
        if let ClaudeInboundFrame::Result(result) = &mut failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        }
        let _ = translator.translate_frame(&failure);
        assert!(translator.has_deferred_result());

        let (events, _event_receiver) = unbounded_channel();
        let survivors = vec!["turn-b".to_string()];
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-survivor-b",
            Some(&survivors),
            &[],
        )
        .await;
        assert_eq!(shared.user_turn_ids(), vec!["turn-b".to_string()]);

        let successor = translator.translate_frame(&assistant_tool_frame(
            "turn-b",
            "toolu-survivor-successor-b",
        ));
        assert!(
            successor.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "surviving B must be able to claim a clean successor generation: {successor:?}"
        );
        assert!(
            successor.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            status: ToolCallStatus::Running,
                            ..
                        }
                    )
            )),
            "B's successor tool must remain live rather than rejected as consumed: {successor:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn late_permission_after_tool_cancellation_is_not_actionable() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-late-permission"));
        let tool_id = "toolu-late-permission-after-cancel";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-a", tool_id));
        translator.note_interrupt_started("req-int-late-permission".to_string());
        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-late-permission",
            Some(&[]),
            &[],
        )
        .await;
        while event_receiver.try_recv().is_ok() {}

        let control = test_control(&shared);
        let late = can_use_tool_frame("control-late-canceled-permission", tool_id);
        let _ = handle_frame(&late, &shared, &control, &events, &mut translator);
        assert!(
            event_receiver.try_recv().is_err(),
            "a permission for the already-canceled tool must not surface as actionable UI"
        );

        let successor =
            can_use_tool_frame("control-successor-permission", "toolu-unrelated-successor");
        let _ = handle_frame(&successor, &shared, &control, &events, &mut translator);
        let event = event_receiver
            .try_recv()
            .expect("unrelated successor permission must remain actionable");
        assert!(matches!(
            event,
            AgentStreamEvent::PermissionRequested { .. }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn conflicted_boundary_miss_preserves_live_c_permission_until_exact_receipt() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-c");
        shared.record_interrupt_boundary("req-int-f82-conflicted");
        let boundary = shared
            .interrupt_boundary("req-int-f82-conflicted")
            .expect("conflicted interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("init-f82-conflict-old"));
        let _ = translator.translate_frame(&assistant_tool_frame(
            "turn-b",
            "toolu-f82-conflict-old-owner",
        ));
        translator.note_interrupt_started("req-int-f82-old-b".to_string());
        let _ = translator.note_interrupted("req-int-f82-old-b", Some("turn-b".to_string()));
        let _ = translator.translate_frame(&system_init_frame("init-f82-conflict-c"));
        let c_tool_id = "toolu-f82-conflict-live-c-permission";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-c", c_tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-f82-conflict-c".to_string(),
                public_id: "perm-f82-conflict-c".to_string(),
                tool_use_id: c_tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }
        translator
            .note_interrupt_started_with_boundary("req-int-f82-conflicted".to_string(), boundary);
        let mut conflicted = error_result_frame("turn-a");
        if let ClaudeInboundFrame::Result(result) = &mut conflicted {
            result.user_message_uuids = vec!["turn-c".to_string()];
            result.user_message_uuids_present = true;
        }
        let deferred = translator.translate_frame(&conflicted);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the conflicted result must be deferred: {deferred:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        let survivors = vec!["turn-c".to_string()];
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f82-conflicted",
            Some(&survivors),
            &[],
        )
        .await;
        let mut boundary_events = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            boundary_events.push(event);
        }
        assert!(
            boundary_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "BoundaryMiss must release the old failure: {boundary_events:?}"
        );
        assert!(
            !boundary_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::PermissionResolved { request_id, .. }
                    if request_id.as_str() == "perm-f82-conflict-c"
            )),
            "BoundaryMiss must not deny live C's pending permission: {boundary_events:?}"
        );
        assert!(
            !boundary_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == c_tool_id
                    )
            )),
            "BoundaryMiss must not provisionally cancel live C's tool: {boundary_events:?}"
        );
        assert_eq!(shared.user_turn_ids(), vec!["turn-c".to_string()]);
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            let started = control.begin_permission_response("perm-f82-conflict-c", &response);
            if matches!(&started, PermissionResponseStart::Write { .. }) {
                assert!(control.restore_permission_response("control-f82-conflict-c"));
            }
            started
        };
        assert!(
            matches!(started, PermissionResponseStart::Write { .. }),
            "C's permission must remain answerable after BoundaryMiss"
        );

        shared.record_interrupt_boundary("req-int-f82-exact-c");
        let exact_boundary = shared
            .interrupt_boundary("req-int-f82-exact-c")
            .expect("exact interrupt boundary");
        translator.note_interrupt_started_with_boundary(
            "req-int-f82-exact-c".to_string(),
            exact_boundary,
        );
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f82-exact-c",
            Some(&[]),
            &[],
        )
        .await;
        let mut exact_events = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            exact_events.push(event);
        }
        let permission_index = exact_events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::PermissionResolved { request_id, .. }
                        if request_id.as_str() == "perm-f82-conflict-c"
                )
            })
            .expect("the exact live-boundary receipt must resolve C's permission");
        let tool_index = exact_events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                call_id,
                                status: ToolCallStatus::Canceled,
                                ..
                            } if call_id.as_str() == c_tool_id
                        )
                )
            })
            .expect("the exact live-boundary receipt must cancel C's tool");
        let cancel_index = exact_events
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
            .expect("the exact receipt must emit cancellation");
        assert!(
            permission_index < tool_index && tool_index < cancel_index,
            "permission resolution must remain before tool cancellation, which must precede turn cancellation: {exact_events:?}"
        );
        assert!(shared.user_turn_ids().is_empty());
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-f82-conflict-c", &response)
        };
        assert!(matches!(started, PermissionResponseStart::Unknown));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn receipt_first_merged_survivor_keeps_queue_and_successor_output() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-f82-receipt-first");
        let boundary = shared
            .interrupt_boundary("req-int-f82-receipt-first")
            .expect("receipt-first boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-f82-receipt-first"));
        let _ = translator
            .translate_frame(&assistant_tool_frame("turn-b", "toolu-f82-receipt-owner-b"));
        translator.note_interrupt_started_with_boundary(
            "req-int-f82-receipt-first".to_string(),
            boundary,
        );

        let (events, mut event_receiver) = unbounded_channel();
        let survivors = vec!["turn-a".to_string()];
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f82-receipt-first",
            Some(&survivors),
            &[],
        )
        .await;
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert!(
            emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "B's receipt must be accepted: {emitted:?}"
        );
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "receipt-first cancellation must not synthesize a failure: {emitted:?}"
        );
        assert_eq!(shared.user_turn_ids(), vec!["turn-a".to_string()]);

        let successor = translator.translate_frame(&assistant_tool_frame(
            "turn-a",
            "toolu-f82-receipt-survivor-a",
        ));
        let started_index = successor
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::TurnStarted {
                        turn_id: Some(turn_id),
                        ..
                    } if turn_id.as_str() == "turn-a"
                )
            })
            .expect("A must open a clean successor turn");
        let tool_index = successor
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                call_id,
                                status: ToolCallStatus::Running,
                                ..
                            } if call_id.as_str() == "toolu-f82-receipt-survivor-a"
                        )
                )
            })
            .expect("A's successor tool must remain live");
        assert!(
            started_index < tool_index,
            "successor startup must precede A's live tool output: {successor:?}"
        );
        assert!(translator.generation_membership_count() <= 32);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn second_interrupt_failure_uses_saved_survivors_without_settling_queue() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-f82-two-first");
        let first_boundary = shared
            .interrupt_boundary("req-int-f82-two-first")
            .expect("first interrupt boundary");
        shared.record_interrupt_boundary("req-int-f82-two-second");
        let second_boundary = shared
            .interrupt_boundary("req-int-f82-two-second")
            .expect("second interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("init-f82-two-interrupts"));
        let tool_id = "toolu-f82-two-interrupt-owner-b";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-b", tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-f82-two-interrupt-b".to_string(),
                public_id: "perm-f82-two-interrupt-b".to_string(),
                tool_use_id: tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }
        translator.note_interrupt_started_with_boundary(
            "req-int-f82-two-first".to_string(),
            first_boundary,
        );
        translator.note_interrupt_started_with_boundary(
            "req-int-f82-two-second".to_string(),
            second_boundary,
        );
        let mut failure = error_result_frame("turn-b");
        if let ClaudeInboundFrame::Result(result) = &mut failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
            result.user_message_uuids_present = true;
        }
        let deferred = translator.translate_frame(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must defer for both eligible interrupts: {deferred:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        let survivors = vec!["turn-a".to_string(), "turn-b".to_string()];
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f82-two-first",
            Some(&survivors),
            &[],
        )
        .await;
        let mut first_events = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            first_events.push(event);
        }
        assert!(
            first_events.is_empty(),
            "the first BoundaryMiss must not release while the second interrupt is eligible: {first_events:?}"
        );
        assert!(translator.has_deferred_result());
        assert_eq!(
            shared.user_turn_ids(),
            vec!["turn-a".to_string(), "turn-b".to_string()]
        );

        let (settlement, cleanup_tool_ids, released) =
            note_interrupt_failed_resolution(&mut translator, "req-int-f82-two-second");
        assert_eq!(cleanup_tool_ids, vec![tool_id.to_string()]);
        resolve_permissions_for_tool_use_ids(&shared, &events, &cleanup_tool_ids);
        emit_interruption_resolution_events(&shared, &events, settlement, released);
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        let permission_index = emitted
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::PermissionResolved { request_id, .. }
                        if request_id.as_str() == "perm-f82-two-interrupt-b"
                )
            })
            .expect("the terminal old-generation tool permission must resolve");
        let failure_index = emitted
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
            .expect("the second interrupt failure must release the deferred failure");
        assert!(
            permission_index < failure_index,
            "permission resolution must precede the released terminal failure: {emitted:?}"
        );
        assert_eq!(
            shared.user_turn_ids(),
            vec!["turn-a".to_string(), "turn-b".to_string()],
            "saved still_queued survivors must not be settled by the second failure"
        );
        assert!(translator.generation_membership_count() <= 32);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn anonymous_trailing_error_cleans_canceled_tool_without_blaming_queued_c() {
        let shared = test_shared();
        shared.set_session_id("session-test");
        shared.set_state(ClaudeProcessState::Ready {
            session_id: Some("session-test".to_string()),
        });
        shared.record_interrupt_boundary("req-int-f82-anonymous");
        let boundary = shared
            .interrupt_boundary("req-int-f82-anonymous")
            .expect("anonymous empty boundary");
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.translate_frame(&system_init_frame("init-f82-anonymous-session"));
        translator
            .note_interrupt_started_with_boundary("req-int-f82-anonymous".to_string(), boundary);
        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f82-anonymous",
            Some(&[]),
            &[],
        )
        .await;
        while event_receiver.try_recv().is_ok() {}
        assert!(!translator.has_open_turn());

        let late_tool_id = "toolu-f82-anonymous-session-late";
        let _ =
            translator.translate_frame(&assistant_tool_frame_for_optional_turn(None, late_tool_id));
        {
            let mut control = lock_control(&shared.control);
            assert!(control.register_permission(PendingPermission {
                kind: PermissionRequestKind::Tool,
                control_request_id: "control-f82-anonymous-late".to_string(),
                public_id: "perm-f82-anonymous-late".to_string(),
                tool_use_id: late_tool_id.to_string(),
                input: BTreeMap::new(),
            }));
        }
        shared.begin_user_turn("turn-c".to_string());
        translator.set_prompt_turn_ids(shared.user_turn_ids());

        let mut trailing = error_result_frame("turn-c");
        if let ClaudeInboundFrame::Result(result) = &mut trailing {
            result.user_message_uuid = None;
            result.user_message_uuids = Vec::new();
            result.user_message_uuids_present = false;
        }
        let trailing_events = translator.translate_frame(&trailing);
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the anonymous cancellation must consume its trailing error before queued-C inference: {trailing_events:?}"
        );
        let cleanup_tool_ids = translator.take_result_cleanup_tool_ids();
        assert_eq!(cleanup_tool_ids, vec![late_tool_id.to_string()]);
        resolve_permissions_for_tool_use_ids(&shared, &events, &cleanup_tool_ids);
        emit_translator_events(&shared, &events, trailing_events);

        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        let permission_index = emitted
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::PermissionResolved { request_id, .. }
                        if request_id.as_str() == "perm-f82-anonymous-late"
                )
            })
            .expect("the late canceled-generation permission must be resolved");
        let tool_index = emitted
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                call_id,
                                status: ToolCallStatus::Canceled,
                                ..
                            } if call_id.as_str() == late_tool_id
                        )
                )
            })
            .expect("the trailing error must cancel the late stored-generation tool");
        assert!(
            permission_index < tool_index,
            "permission resolution must remain ordered before trailing tool cleanup: {emitted:?}"
        );
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "queued C must not be blamed for the anonymous trailing error: {emitted:?}"
        );
        assert_eq!(shared.user_turn_ids(), vec!["turn-c".to_string()]);
        let response = AgentPermissionResponse::Allow {
            selected_action_id: None,
            updated_input: None,
            updated_permissions: None,
        };
        let started = {
            let mut control = lock_control(&shared.control);
            control.begin_permission_response("perm-f82-anonymous-late", &response)
        };
        assert!(matches!(started, PermissionResponseStart::Unknown));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_empty_plural_rejection_does_not_pop_queued_c_or_permission() {
        for request_id in ["req-int-f82-empty-reject", "req-int-f82-empty-timeout"] {
            let shared = test_shared();
            shared.set_session_id("session-test");
            shared.set_state(ClaudeProcessState::Ready {
                session_id: Some("session-test".to_string()),
            });
            shared.record_interrupt_boundary(request_id);
            shared.begin_user_turn("turn-c".to_string());
            let boundary = shared
                .interrupt_boundary(request_id)
                .expect("empty interrupt boundary");
            assert!(boundary.is_empty());
            let mut translator = ClaudeEventTranslator::new();
            translator.set_prompt_turn_ids(vec!["turn-c".to_string()]);
            let _ = translator.translate_frame(&system_init_frame("init-f82-empty-plural"));
            let tool_id = format!("toolu-{request_id}-anonymous");
            let _ =
                translator.translate_frame(&assistant_tool_frame_for_optional_turn(None, &tool_id));
            let public_id = format!("perm-{request_id}");
            {
                let mut control = lock_control(&shared.control);
                assert!(control.register_permission(PendingPermission {
                    kind: PermissionRequestKind::Tool,
                    control_request_id: format!("control-{public_id}"),
                    public_id: public_id.clone(),
                    tool_use_id: tool_id.clone(),
                    input: BTreeMap::new(),
                }));
            }
            translator.note_interrupt_started_with_boundary(request_id.to_string(), boundary);
            let mut failure = error_result_frame("turn-c");
            if let ClaudeInboundFrame::Result(result) = &mut failure {
                result.user_message_uuid = None;
                result.user_message_uuids = Vec::new();
                result.user_message_uuids_present = true;
            }
            let deferred = translator.translate_frame(&failure);
            assert!(
                !deferred
                    .iter()
                    .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
                "the explicit empty failure must defer for the empty-boundary interrupt: {deferred:?}"
            );

            let (settlement, cleanup_tool_ids, released) =
                note_interrupt_failed_resolution(&mut translator, request_id);
            assert!(cleanup_tool_ids.is_empty());
            assert!(
                released.iter().any(|event| matches!(
                    event,
                    AgentStreamEvent::TurnFailed { turn_id: None, .. }
                )),
                "rejection/timeout must release the anonymous failure unchanged: {released:?}"
            );
            let (events, mut event_receiver) = unbounded_channel();
            emit_interruption_resolution_events(&shared, &events, settlement, released);
            let mut emitted = Vec::new();
            while let Ok(event) = event_receiver.try_recv() {
                emitted.push(event);
            }
            assert_eq!(
                emitted.len(),
                1,
                "no permission or cancellation may be synthesized: {emitted:?}"
            );
            assert!(matches!(
                emitted.first(),
                Some(event) if matches!(event, AgentStreamEvent::TurnFailed { turn_id: None, .. })
            ));
            assert_eq!(
                shared.user_turn_ids(),
                vec!["turn-c".to_string()],
                "explicit empty plural settlement must never invoke anonymous queue pop"
            );
            let response = AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            };
            let started = {
                let mut control = lock_control(&shared.control);
                control.begin_permission_response(&public_id, &response)
            };
            assert!(
                matches!(started, PermissionResponseStart::Write { .. }),
                "the uninvented anonymous permission must remain answerable"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_empty_plural_result_does_not_pop_singular_queue_hint() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-c");
        let (input, actor, _event_receiver) = spawn_test_actor_with_events(shared.clone());
        let mut result = successful_result_frame("turn-c");
        if let ClaudeInboundFrame::Result(result) = &mut result {
            result.user_message_uuids = Vec::new();
            result.user_message_uuids_present = true;
        }
        input.send(ActorInput::Frame(result)).expect("send result");
        drop(input);
        tokio::time::timeout(Duration::from_secs(2), actor)
            .await
            .expect("actor completion timed out")
            .expect("actor task");
        assert_eq!(
            shared.user_turn_ids(),
            vec!["turn-c".to_string()],
            "an explicitly empty plural list must not fall back to the singular queue hint"
        );
        assert!(matches!(shared.state(), ClaudeProcessState::InTurn { .. }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cumulative_survivors_filter_second_accepted_receipt_queue_settlement() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        let mut first_boundary = BTreeSet::new();
        first_boundary.insert("turn-b".to_string());
        shared
            .interrupt_turn_boundaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("req-int-f84-first".to_string(), first_boundary.clone());
        let mut second_boundary = BTreeSet::new();
        second_boundary.insert("turn-a".to_string());
        second_boundary.insert("turn-b".to_string());
        shared
            .interrupt_turn_boundaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("req-int-f84-second".to_string(), second_boundary.clone());

        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(shared.user_turn_ids());
        let _ = translator.translate_frame(&system_init_frame("init-f84-cumulative-survivors"));
        translator
            .note_interrupt_started_with_boundary("req-int-f84-first".to_string(), first_boundary);
        translator.note_interrupt_started_with_boundary(
            "req-int-f84-second".to_string(),
            second_boundary,
        );
        let mut failure = error_result_frame("turn-a");
        if let ClaudeInboundFrame::Result(result) = &mut failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
            result.user_message_uuids_present = true;
        }
        let deferred = translator.translate_frame(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must defer for the interrupt receipts: {deferred:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        let first_survivors = vec!["turn-b".to_string()];
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f84-first",
            Some(&first_survivors),
            &[],
        )
        .await;
        assert_eq!(
            shared.user_turn_ids(),
            vec!["turn-a".to_string(), "turn-b".to_string()],
            "the boundary miss must not settle either prompt"
        );
        assert!(translator.has_deferred_result());

        let cancelled = vec!["turn-a".to_string(), "turn-b".to_string()];
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f84-second",
            None,
            &cancelled,
        )
        .await;
        assert_eq!(
            shared.user_turn_ids(),
            vec!["turn-b".to_string()],
            "the survivor saved by the first receipt must survive omission from the second receipt"
        );
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        assert_eq!(
            emitted
                .iter()
                .filter(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
                .count(),
            1,
            "the second receipt must remain exactly-one accepted cancellation evidence: {emitted:?}"
        );
        assert!(
            !emitted
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the accepted cancellation must not release the deferred failure: {emitted:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exact_active_receipt_uses_one_terminal_set_for_merged_live_tagged_owners() {
        let shared = test_shared();
        begin_test_turn(&shared, "turn-a");
        shared.begin_user_turn("turn-b".to_string());
        shared.record_interrupt_boundary("req-int-f84-exact-active-a");
        let boundary = shared
            .interrupt_boundary("req-int-f84-exact-active-a")
            .expect("interrupt boundary");
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-old".to_string(),
            "turn-a".to_string(),
            "turn-b".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("init-f84-exact-old"));
        let _ =
            translator.translate_frame(&assistant_tool_frame("turn-old", "toolu-f84-old-owner"));
        translator.note_interrupt_started("req-int-f84-retire-old".to_string());
        let _ = translator.note_interrupted("req-int-f84-retire-old", Some("turn-old".to_string()));
        let _ = translator.translate_frame(&system_init_frame("init-f84-exact-live"));
        let tool_b = "toolu-f84-live-tagged-b";
        let tool_a = "toolu-f84-live-tagged-a";
        let _ = translator.translate_frame(&assistant_tool_frame("turn-b", tool_b));
        let _ = translator.translate_frame(&assistant_tool_frame("turn-a", tool_a));
        assert_eq!(
            translator.active_turn_id(),
            Some("turn-b"),
            "the test receipt must target the established active owner"
        );
        {
            let mut control = lock_control(&shared.control);
            for (tool_use_id, public_id) in
                [(tool_a, "perm-f84-live-a"), (tool_b, "perm-f84-live-b")]
            {
                assert!(control.register_permission(PendingPermission {
                    kind: PermissionRequestKind::Tool,
                    control_request_id: format!("control-{public_id}"),
                    public_id: public_id.to_string(),
                    tool_use_id: tool_use_id.to_string(),
                    input: BTreeMap::new(),
                }));
            }
        }
        translator.note_interrupt_started_with_boundary(
            "req-int-f84-exact-active-a".to_string(),
            boundary,
        );
        let mut failure = error_result_frame("turn-old");
        if let ClaudeInboundFrame::Result(result) = &mut failure {
            result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
            result.user_message_uuids_present = true;
        }
        let deferred = translator.translate_frame(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the conflicted merged live-generation failure must defer: {deferred:?}"
        );

        let (events, mut event_receiver) = unbounded_channel();
        apply_interruption(
            &shared,
            &events,
            &mut translator,
            "req-int-f84-exact-active-a",
            Some(&[]),
            &[],
        )
        .await;
        let mut emitted = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            emitted.push(event);
        }
        for (tool_id, public_id) in [(tool_a, "perm-f84-live-a"), (tool_b, "perm-f84-live-b")] {
            assert_eq!(
                emitted
                    .iter()
                    .filter(|event| matches!(
                        event,
                        AgentStreamEvent::Timeline { item, .. }
                            if matches!(
                                &**item,
                                AgentTimelineItem::ToolCall {
                                    call_id,
                                    status: ToolCallStatus::Canceled,
                                    ..
                                } if call_id.as_str() == tool_id
                            )
                    ))
                    .count(),
                1,
                "exact active-target terminal resolution must cancel {tool_id} exactly once: {emitted:?}"
            );
            assert_eq!(
                emitted
                    .iter()
                    .filter(|event| matches!(
                        event,
                        AgentStreamEvent::PermissionResolved { request_id, .. }
                            if request_id.as_str() == public_id
                    ))
                    .count(),
                1,
                "permission cleanup must use the same authorized terminal set for {public_id}: {emitted:?}"
            );
        }
        assert!(
            shared.user_turn_ids().is_empty(),
            "the merged plural result may still settle both consumed queue entries"
        );
        assert_eq!(
            emitted
                .iter()
                .filter(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
                .count(),
            1,
            "the exact receipt must emit cancellation exactly once: {emitted:?}"
        );
    }
}

#[cfg(test)]
mod permission_wire_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn permission_updates_filter_shape_and_omit_empty() {
        let pending = PendingPermission {
            kind: PermissionRequestKind::Tool,
            control_request_id: "control".into(),
            public_id: "public".into(),
            tool_use_id: "tool".into(),
            input: BTreeMap::new(),
        };
        let wire = |updates| {
            permission_response_wire(
                &pending,
                &AgentPermissionResponse::Allow {
                    selected_action_id: None,
                    updated_input: None,
                    updated_permissions: Some(serde_json::from_value(updates).unwrap()),
                },
            )
        };
        let valid =
            json!({"type":"replaceRules","rules":[42],"behavior":"custom","destination":"custom"});
        let mut invalid = vec![];
        for field in ["type", "rules", "behavior", "destination"] {
            let mut item = valid.clone();
            item[field] = Value::Null;
            invalid.push(item);
        }
        assert!(!wire(json!(invalid)).contains_key("updatedPermissions"));
        assert!(!wire(json!([])).contains_key("updatedPermissions"));
        invalid.push(valid.clone());
        assert_eq!(wire(json!(invalid))["updatedPermissions"], json!([valid]));
    }
}
