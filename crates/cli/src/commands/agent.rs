use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Arg, ArgAction, Command};
use paseo_core::paths::resolve_path_string;
use paseo_protocol::{
    ActiveScope, AgentCreateFields, AgentCreateRequest, AgentPermissionRequest, AgentSessionConfig,
    AgentSnapshot, AgentStatus, AgentStreamEvent, AgentTimelineItem, AttentionReason,
    FetchAgentsRequestPayload, OptionalNullable, PageLimit, PageRequest,
    SendAgentMessageRequestPayload, SessionInboundMessage, SessionOutboundMessage,
    SubscribeRequest, UuidString, WorkspaceCreateRequestPayload, WorkspaceCreateSource,
    WorkspaceDescriptor,
};

use crate::client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::commands::workspace::{WorktreeFlags, print_table};
use crate::home::{
    GlobalOptions, expand_user_path, resolve_connection_target, select_daemon_target,
};
use crate::output::{CliError, print_json};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const SEND_DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(600);

pub fn command() -> Command {
    Command::new("agent")
        .about("Manage agents")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("ls")
                .about("List agents for the current directory")
                .arg(
                    Arg::new("global")
                        .short('g')
                        .long("global")
                        .help("List agents across all directories")
                        .action(ArgAction::SetTrue),
                ),
        )
        .subcommand(
            Command::new("run")
                .about("Create and start a Claude agent with a task")
                .arg(Arg::new("prompt").index(1).required(true))
                .arg(
                    Arg::new("cwd")
                        .long("cwd")
                        .value_name("path")
                        .help("Working directory (default: current)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("title")
                        .long("title")
                        .value_name("title")
                        .help("Assign a title to the agent")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("mode")
                        .long("mode")
                        .value_name("mode")
                        .help("Provider permission mode (e.g. plan, default)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("provider")
                        .long("provider")
                        .value_name("provider")
                        .help("Agent provider (only claude is supported)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("no-wait")
                        .long("no-wait")
                        .help("Return immediately without waiting for completion")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("timeout")
                        .long("timeout")
                        .value_name("seconds")
                        .help("Maximum time to wait for the agent to finish (default: no limit)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .args(new_workspace_args()),
        )
        .subcommand(
            Command::new("send")
                .about("Send a message to an existing agent")
                .arg(Arg::new("id").index(1).required(true))
                .arg(Arg::new("prompt").index(2).required(false))
                .arg(
                    Arg::new("prompt-file")
                        .long("prompt-file")
                        .value_name("path")
                        .help("Read the message from a UTF-8 text file")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("no-wait")
                        .long("no-wait")
                        .help("Return immediately without waiting for completion")
                        .action(ArgAction::SetTrue),
                )
                .arg(
                    Arg::new("timeout")
                        .long("timeout")
                        .value_name("seconds")
                        .help("Maximum time to wait for the agent to finish (default: 600)")
                        .num_args(1)
                        .action(ArgAction::Set),
                ),
        )
        .subcommand(
            Command::new("stop")
                .about("Cancel the running turn of an agent")
                .arg(Arg::new("id").index(1).required(true)),
        )
        .subcommand(
            Command::new("wait")
                .about("Wait for an agent to become idle")
                .arg(Arg::new("id").index(1).required(true))
                .arg(
                    Arg::new("timeout")
                        .long("timeout")
                        .value_name("seconds")
                        .help("Maximum wait time in seconds (default: no limit)")
                        .num_args(1)
                        .action(ArgAction::Set),
                ),
        )
}

/// Upstream `paseo run` workspace options (packages/cli/src/commands/agent/run.ts:49-63).
fn new_workspace_args() -> Vec<Arg> {
    let value_arg = |id: &'static str, value_name: &'static str, help: &'static str| {
        Arg::new(id)
            .long(id)
            .value_name(value_name)
            .help(help)
            .num_args(1)
            .action(ArgAction::Set)
    };
    vec![
        value_arg(
            "new-workspace",
            "local|worktree",
            "Create a separate local or worktree workspace",
        ),
        value_arg(
            "worktree-mode",
            "mode",
            "Worktree mode: branch-off, checkout-branch, or checkout-pr",
        ),
        value_arg("worktree-slug", "slug", "Managed worktree path slug"),
        value_arg("new-branch", "name", "New branch name for branch-off mode"),
        value_arg(
            "base",
            "ref",
            "Base ref for branch-off mode. A bare branch resolves remote-first; use refs/heads/<name> for local commits",
        ),
        value_arg("branch", "name", "Existing branch for checkout-branch mode"),
        value_arg(
            "pr-number",
            "n",
            "Pull request or change request number for checkout-pr mode",
        ),
        value_arg("forge", "forge", "Forge for checkout-pr mode"),
    ]
}

/// Upstream `validateRunWorkspaceOptions` + `buildRunWorkspaceSource` (run.ts:151, 321): the
/// source of the workspace `agent run` creates first, when `--new-workspace` asks for one.
fn run_workspace_source(
    matches: &clap::ArgMatches,
    cwd: &str,
) -> Result<Option<WorkspaceCreateSource>, CliError> {
    let new_workspace = matches
        .get_one::<String>("new-workspace")
        .map(String::as_str);
    if let Some(kind) = new_workspace
        && kind != "local"
        && kind != "worktree"
    {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            format!("Unsupported new workspace kind: {kind}"),
        ));
    }
    let flags = WorktreeFlags::from_matches(matches, "worktree-mode");
    if flags.any_present() && new_workspace != Some("worktree") {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "Worktree options require --new-workspace worktree",
        ));
    }
    match new_workspace {
        Some("worktree") => flags
            .build_source(Some(cwd.to_owned()), None)
            .map(Some)
            .map_err(|message| CliError::new("INVALID_OPTIONS", message)),
        Some(_) => Ok(Some(WorkspaceCreateSource::Directory {
            path: cwd.to_owned(),
            project_id: None,
        })),
        None => Ok(None),
    }
}

/// Upstream `resolveRunWorkspace` (run.ts:573-597): create the workspace and report it on stderr.
async fn create_run_workspace(
    client: &mut DaemonClient,
    source: WorkspaceCreateSource,
) -> Result<WorkspaceDescriptor, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
        workspace_id: None,
        agent: None,
        subscribe: None,
        request_id: request_id.clone(),
        idempotency_key: None,
        title: None,
        metadata: None,
        first_agent_context: None,
        internal: None,
        background: None,
        caller_agent_id: None,
        source,
    }));
    let response = client
        .request(message, &request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
        return Err(unexpected_response("workspace.create.response"));
    };
    let Some(workspace) = payload.workspace.as_option() else {
        let message = payload
            .error
            .as_option()
            .cloned()
            .unwrap_or_else(|| "Failed to create workspace for this run".to_owned());
        return Err(CliError::new("WORKSPACE_CREATE_FAILED", message));
    };
    eprintln!("Created workspace {} - {}", workspace.id, workspace.name);
    Ok((**workspace).clone())
}

pub async fn run(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("ls", submatches)) => list(submatches, global).await,
        Some(("run", submatches)) => run_agent(submatches, global).await,
        Some(("send", submatches)) => send_message(submatches, global).await,
        Some(("stop", submatches)) => stop_agent(submatches, global).await,
        Some(("wait", submatches)) => wait_agent(submatches, global).await,
        _ => Err(CliError::unknown("unknown agent subcommand")),
    }
}

async fn connect(global: &GlobalOptions) -> Result<DaemonClient, CliError> {
    let target = select_daemon_target(global, false)?;
    let connection = resolve_connection_target(&target)?;
    DaemonClient::connect(
        &connection.listen,
        &connection.client_home,
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await
    .map_err(crate::client::ClientError::into_cli_error)
}

fn unexpected_response(expected: &str) -> CliError {
    CliError::new(
        "DAEMON_PROTOCOL_ERROR",
        format!("expected {expected} from daemon"),
    )
}

fn parse_timeout(matches: &clap::ArgMatches) -> Result<Option<Duration>, CliError> {
    let Some(raw) = matches.get_one::<String>("timeout") else {
        return Ok(None);
    };
    let seconds: u64 = raw.parse().map_err(|_| {
        CliError::new(
            "INVALID_TIMEOUT",
            format!("Invalid timeout value: {raw} (expected positive seconds)"),
        )
    })?;
    if seconds == 0 {
        return Err(CliError::new("INVALID_TIMEOUT", "Timeout must be positive"));
    }
    Ok(Some(Duration::from_secs(seconds)))
}

/// Subscribe the connection to the agent directory so the daemon fans out
/// agent stream and permission frames to us. The subscription precedes any
/// agent creation so no turn event can be missed.
async fn subscribe_agent_directory(client: &mut DaemonClient) -> Result<(), CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
        request_id: request_id.clone(),
        scope: None,
        include_background: None,
        filter: None,
        sort: None,
        page: Some(PageRequest {
            limit: PageLimit::new(1).expect("1 is a valid page limit"),
            cursor: None,
        }),
        subscribe: Some(SubscribeRequest {
            subscription_id: None,
        }),
        sync: None,
    }));
    let response = client
        .request(message, &request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::FetchAgentsResponse { .. } = response else {
        return Err(unexpected_response("fetch_agents_response"));
    };
    Ok(())
}

async fn resolve_agent(
    client: &mut DaemonClient,
    identifier: &str,
) -> Result<AgentSnapshot, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::FetchAgent {
        request_id: request_id.clone(),
        agent_id: identifier.to_owned(),
    };
    let response = client
        .request(message, &request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::FetchAgentResponse { payload } = response else {
        return Err(unexpected_response("fetch_agent_response"));
    };
    if let Some(error) = payload.error.as_option() {
        return Err(CliError::new("AGENT_RESOLUTION_FAILED", error.clone()));
    }
    let Some(agent) = payload.agent.as_option() else {
        return Err(CliError::new(
            "AGENT_NOT_FOUND",
            format!("Agent not found: {identifier}"),
        ));
    };
    Ok((**agent).clone())
}

/// Send a request and wait for its correlated response, stashing unrelated
/// session frames instead of dropping them. Used where stream events arriving
/// during the request window must still be observed afterwards.
async fn rpc_stashing(
    client: &mut DaemonClient,
    message: SessionInboundMessage,
    request_id: &str,
    stash: &mut VecDeque<SessionOutboundMessage>,
) -> Result<SessionOutboundMessage, CliError> {
    client
        .send(message)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let receive = async {
        loop {
            let incoming = client.next_session_message().await?;
            if session_message_request_id(&incoming) == Some(request_id) {
                return Ok::<SessionOutboundMessage, crate::client::ClientError>(incoming);
            }
            stash.push_back(incoming);
        }
    };
    match tokio::time::timeout(RPC_TIMEOUT, receive).await {
        Ok(result) => result.map_err(crate::client::ClientError::into_cli_error),
        Err(_) => Err(CliError::new(
            "DAEMON_REQUEST_TIMEOUT",
            format!("daemon request {request_id} timed out"),
        )),
    }
}

/// Prefix of the daemon's error when a stored agent's Claude session could not be resumed
/// for a message (upstream `Failed to resume agent: ${message}`, session.ts:5505).
const AGENT_RESUME_FAILED_PREFIX: &str = "Failed to resume agent:";

/// A rejected send. A failed resume of a stopped agent is reported apart from other send
/// failures so it can be told from, e.g., a full queue.
fn send_failure(error: &str) -> CliError {
    if error.starts_with(AGENT_RESUME_FAILED_PREFIX) {
        CliError::new("AGENT_RESUME_FAILED", error)
    } else {
        CliError::new("SEND_FAILED", error)
    }
}

fn session_message_request_id(message: &SessionOutboundMessage) -> Option<&str> {
    match message {
        SessionOutboundMessage::AgentCreateResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        SessionOutboundMessage::FetchAgentResponse { payload } => Some(payload.request_id.as_str()),
        SessionOutboundMessage::FetchAgentsResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        SessionOutboundMessage::SendAgentMessageResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        SessionOutboundMessage::CancelAgentResponse { payload } => {
            Some(payload.request_id.as_str())
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// agent ls
// ---------------------------------------------------------------------------

async fn list(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let list_global = matches.get_flag("global");
    let mut client = connect(global).await?;

    let mut agents: Vec<AgentSnapshot> = Vec::new();
    let mut cursor: Option<paseo_protocol::NonEmptyString> = None;
    loop {
        let request_id = new_request_id();
        let message = SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
            request_id: request_id.clone(),
            scope: if list_global {
                None
            } else {
                Some(ActiveScope::Active)
            },
            include_background: None,
            filter: None,
            sort: None,
            page: Some(PageRequest {
                limit: PageLimit::new(200).expect("200 is a valid page limit"),
                cursor: cursor.clone(),
            }),
            subscribe: None,
            sync: None,
        }));
        let response = client
            .request(message, &request_id)
            .await
            .map_err(crate::client::ClientError::into_cli_error);
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                client.close().await;
                return Err(error);
            }
        };
        let SessionOutboundMessage::FetchAgentsResponse { payload } = response else {
            client.close().await;
            return Err(unexpected_response("fetch_agents_response"));
        };
        for entry in &payload.entries {
            agents.push(entry.agent.clone());
        }
        match payload.page_info.next_cursor.as_option() {
            Some(next) => match paseo_protocol::NonEmptyString::new(next.clone()) {
                Ok(next_cursor) => cursor = Some(next_cursor),
                Err(_) => break,
            },
            None => break,
        }
    }
    client.close().await;

    if !list_global {
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        agents.retain(|agent| is_same_or_descendant_path(&cwd, &agent.cwd));
    }

    agents.sort_by(|left, right| {
        let order = |status: AgentStatus| match status {
            AgentStatus::Running => 0,
            AgentStatus::Idle => 1,
            _ => 2,
        };
        order(left.status)
            .cmp(&order(right.status))
            .then_with(|| right.created_at.cmp(&left.created_at))
    });

    let items: Vec<AgentListItem> = agents.iter().map(AgentListItem::from_snapshot).collect();
    if global.json {
        let value = serde_json::Value::Array(items.iter().map(AgentListItem::to_json).collect());
        print_json(&value)
    } else {
        print_agent_table(&items);
        Ok(())
    }
}

struct AgentListItem {
    id: String,
    short_id: String,
    name: String,
    provider: String,
    thinking: String,
    status: String,
    cwd: String,
    created: String,
    created_at: String,
    updated_at: String,
    last_user_message_at: Option<String>,
    archived_at: Option<String>,
    background: bool,
    labels: std::collections::BTreeMap<String, String>,
    workspace_id: Option<String>,
}

impl AgentListItem {
    fn from_snapshot(agent: &AgentSnapshot) -> Self {
        let model = agent.model.as_option().filter(|model| !model.is_empty());
        let provider = match model {
            Some(model) => format!("{}/{}", agent.provider, model),
            None => agent.provider.clone(),
        };
        let thinking = agent
            .effective_thinking_option_id
            .as_value()
            .cloned()
            .unwrap_or_else(|| "auto".to_owned());
        let title = agent
            .title
            .as_option()
            .cloned()
            .unwrap_or_else(|| "-".to_owned());
        Self {
            id: agent.id.clone(),
            short_id: agent.id.chars().take(7).collect(),
            name: title,
            provider,
            thinking,
            status: agent_status_name(agent.status).to_owned(),
            cwd: shorten_home_path(&agent.cwd),
            created: relative_time(&agent.created_at),
            created_at: agent.created_at.clone(),
            updated_at: agent.updated_at.clone(),
            last_user_message_at: agent.last_user_message_at.as_option().cloned(),
            archived_at: agent.archived_at.as_value().cloned(),
            background: agent.background == Some(true),
            labels: agent.labels.clone(),
            workspace_id: agent.workspace_id.clone(),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "shortId": self.short_id,
            "name": self.name,
            "provider": self.provider,
            "thinking": self.thinking,
            "status": self.status,
            "cwd": self.cwd,
            "created": self.created,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
            "lastUserMessageAt": self.last_user_message_at,
            "archivedAt": self.archived_at,
            "background": self.background,
            "labels": self.labels,
            "workspaceId": self.workspace_id,
        })
    }
}

fn print_agent_table(items: &[AgentListItem]) {
    if items.is_empty() {
        return;
    }
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            vec![
                item.short_id.clone(),
                item.name.clone(),
                item.provider.clone(),
                item.thinking.clone(),
                item.status.clone(),
                item.cwd.clone(),
                item.created.clone(),
            ]
        })
        .collect();
    print_table(
        &[
            ("AGENT ID", 12_usize),
            ("NAME", 20),
            ("PROVIDER", 15),
            ("THINKING", 12),
            ("STATUS", 10),
            ("CWD", 30),
            ("CREATED", 15),
        ],
        &rows,
    );
}

fn agent_status_name(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Initializing => "initializing",
        AgentStatus::Idle => "idle",
        AgentStatus::Running => "running",
        AgentStatus::Error => "error",
        AgentStatus::Closed => "closed",
    }
}

/// Port of upstream `isSameOrDescendantPath`: normalize separators, strip the
/// trailing slash, lowercase Windows drive-letter paths, then test equality or
/// a descendant prefix.
fn is_same_or_descendant_path(base_path: &str, candidate_path: &str) -> bool {
    let base = std::path::Path::new(base_path);
    let candidate = std::path::Path::new(candidate_path);
    if let (Ok(base), Ok(candidate)) = (base.canonicalize(), candidate.canonicalize()) {
        return candidate == base || candidate.starts_with(base);
    }
    is_same_or_descendant_path_lexical(base_path, candidate_path)
}

fn is_same_or_descendant_path_lexical(base_path: &str, candidate_path: &str) -> bool {
    let normalize = |value: &str| -> String {
        let replaced = value.replace('\\', "/");
        let trimmed = replaced.strip_suffix('/').unwrap_or(&replaced);
        trimmed.to_owned()
    };
    let mut base = normalize(base_path);
    let mut candidate = normalize(candidate_path);
    let windows_drive = |value: &str| -> bool {
        let bytes = value.as_bytes();
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
    };
    if windows_drive(&base) || windows_drive(&candidate) {
        base = base.to_lowercase();
        candidate = candidate.to_lowercase();
    }
    candidate == base || candidate.starts_with(&format!("{base}/"))
}

fn shorten_home_path(path: &str) -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return path.to_owned();
    };
    let home = home.to_string_lossy();
    let base = home.trim_end_matches('/');
    if path == base {
        return "~".to_owned();
    }
    if let Some(rest) = path.strip_prefix(&format!("{base}/")) {
        return format!("~/{rest}");
    }
    path.to_owned()
}

fn relative_time(iso8601: &str) -> String {
    let now = unix_time_ms();
    let Some(then) = parse_iso8601_ms(iso8601) else {
        return iso8601.to_owned();
    };
    let seconds = (now - then).div_euclid(1000).max(0);
    if seconds < 60 {
        return "just now".to_owned();
    }
    if seconds < 3600 {
        return format!("{} minutes ago", seconds / 60);
    }
    if seconds < 86_400 {
        return format!("{} hours ago", seconds / 3600);
    }
    format!("{} days ago", seconds / 86_400)
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Parse the daemon's fixed `YYYY-MM-DDTHH:MM:SS.mmmZ` timestamp shape into
/// unix epoch milliseconds.
fn parse_iso8601_ms(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let number =
        |start: usize, len: usize| -> Option<i64> { value.get(start..start + len)?.parse().ok() };
    let year = number(0, 4)?;
    let month = number(5, 2)?;
    let day = number(8, 2)?;
    let hour = number(11, 2)?;
    let minute = number(14, 2)?;
    let second = number(17, 2)?;
    let millis = number(20, 3).unwrap_or(0);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let month_prime = (month + 9).rem_euclid(12);
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

// ---------------------------------------------------------------------------
// shared turn watching
// ---------------------------------------------------------------------------

enum TurnOutcome {
    Completed {
        last_text: Option<String>,
    },
    Permission {
        request: Box<AgentPermissionRequest>,
    },
    Failed {
        error: String,
    },
    Timeout,
}

enum PendingResponse {
    Create(String),
    Send(String),
}

impl PendingResponse {
    fn matches(&self, message: &SessionOutboundMessage) -> bool {
        match (self, message) {
            (Self::Create(id), SessionOutboundMessage::AgentCreateResponse { payload }) => {
                payload.request_id == *id
            }
            (Self::Send(id), SessionOutboundMessage::SendAgentMessageResponse { payload }) => {
                payload.request_id == *id
            }
            _ => false,
        }
    }

    fn request_id(&self) -> &str {
        match self {
            Self::Create(id) | Self::Send(id) => id,
        }
    }
}

struct WatchContext {
    agent_id: String,
    pending: PendingResponse,
    /// When true, terminal turn events only count after a `turn_started` event
    /// has been observed, so a canceled earlier turn does not end the wait.
    require_armed: bool,
    /// Print assistant text to stdout as it streams in.
    stream_text: bool,
    /// Whether any streamed assistant text has been written without a
    /// trailing newline yet.
    printed_text: bool,
    stash: VecDeque<SessionOutboundMessage>,
}

fn validate_pending_response(
    message: &SessionOutboundMessage,
) -> Result<Option<TurnOutcome>, CliError> {
    match message {
        SessionOutboundMessage::AgentCreateResponse { payload } => {
            if let Some(error) = payload.error.as_option() {
                return Err(CliError::new("AGENT_CREATE_FAILED", error.clone()));
            }
            let Some(agent) = payload.agent.as_option() else {
                return Err(CliError::new(
                    "AGENT_CREATE_FAILED",
                    "The daemon did not return the created agent",
                ));
            };
            if agent.status == AgentStatus::Error {
                let error = agent
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "Agent finished with error".to_owned());
                return Ok(Some(TurnOutcome::Failed { error }));
            }
            Ok(None)
        }
        SessionOutboundMessage::SendAgentMessageResponse { payload } => {
            if let Some(error) = payload.error.as_option() {
                return Err(send_failure(error));
            }
            if !payload.accepted {
                return Err(CliError::new(
                    "SEND_FAILED",
                    "The daemon did not accept the message",
                ));
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

async fn admit_pending_response(
    ctx: &mut WatchContext,
    client: &mut DaemonClient,
) -> Result<Option<TurnOutcome>, CliError> {
    let receive = async {
        loop {
            let incoming = client.next_session_message().await?;
            if ctx.pending.matches(&incoming) {
                return Ok::<SessionOutboundMessage, crate::client::ClientError>(incoming);
            }
            ctx.stash.push_back(incoming);
        }
    };
    let response = match tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, receive).await {
        Ok(result) => result.map_err(crate::client::ClientError::into_cli_error)?,
        Err(_) => {
            return Err(CliError::new(
                "DAEMON_REQUEST_TIMEOUT",
                format!("daemon request {} timed out", ctx.pending.request_id()),
            ));
        }
    };
    validate_pending_response(&response)
}

/// Watch stream events for one agent until the current turn resolves, a
/// permission request arrives, or a terminal agent status is reported.
/// Timeout is applied by the caller around this future; the client is not
/// reused afterwards, so mid-read cancellation is harmless.
async fn watch_turn(
    ctx: &mut WatchContext,
    client: &mut DaemonClient,
) -> Result<TurnOutcome, CliError> {
    let mut armed = false;
    let mut last_text: Option<String> = None;
    loop {
        let message = match ctx.stash.pop_front() {
            Some(message) => message,
            None => client
                .next_session_message()
                .await
                .map_err(crate::client::ClientError::into_cli_error)?,
        };
        let terminal_ready = !ctx.require_armed || armed;
        match message {
            SessionOutboundMessage::AgentStream { payload } if payload.agent_id == ctx.agent_id => {
                match payload.event {
                    AgentStreamEvent::TurnStarted { .. } => {
                        armed = true;
                    }
                    AgentStreamEvent::Timeline { item, .. } => {
                        if let AgentTimelineItem::AssistantMessage { text, .. } = *item {
                            if ctx.stream_text {
                                print!("{text}");
                                let _ = std::io::stdout().flush();
                                ctx.printed_text = true;
                            }
                            last_text.get_or_insert_with(String::new).push_str(&text);
                        }
                    }
                    AgentStreamEvent::PermissionRequested { request, .. } => {
                        return Ok(TurnOutcome::Permission { request });
                    }
                    AgentStreamEvent::TurnCompleted { .. }
                    | AgentStreamEvent::TurnCanceled { .. }
                        if terminal_ready =>
                    {
                        return Ok(TurnOutcome::Completed { last_text });
                    }
                    AgentStreamEvent::TurnFailed { error, .. } if terminal_ready => {
                        return Ok(TurnOutcome::Failed { error });
                    }
                    _ => {}
                }
            }
            SessionOutboundMessage::AgentPermissionRequest { payload }
                if payload.agent_id == ctx.agent_id =>
            {
                return Ok(TurnOutcome::Permission {
                    request: Box::new(payload.request.clone()),
                });
            }
            SessionOutboundMessage::AgentStatus { payload }
                if payload.agent_id == ctx.agent_id && terminal_ready =>
            {
                match payload.status.as_str() {
                    "error" => {
                        let error = payload
                            .info
                            .last_error
                            .clone()
                            .unwrap_or_else(|| "Agent finished with error".to_owned());
                        return Ok(TurnOutcome::Failed { error });
                    }
                    "closed" => {
                        return Ok(TurnOutcome::Failed {
                            error: "Agent process closed".to_owned(),
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

async fn watch_turn_with_timeout(
    ctx: &mut WatchContext,
    client: &mut DaemonClient,
    timeout: Option<Duration>,
) -> Result<TurnOutcome, CliError> {
    let outcome = match timeout {
        Some(limit) => match tokio::time::timeout(limit, watch_turn(ctx, client)).await {
            Ok(result) => result,
            Err(_) => Ok(TurnOutcome::Timeout),
        },
        None => watch_turn(ctx, client).await,
    };
    if ctx.printed_text {
        println!();
        ctx.printed_text = false;
    }
    outcome
}

async fn watch_turn_with_admission(
    ctx: &mut WatchContext,
    client: &mut DaemonClient,
    timeout: Option<Duration>,
) -> Result<TurnOutcome, CliError> {
    if let Some(outcome) = admit_pending_response(ctx, client).await? {
        return Ok(outcome);
    }
    watch_turn_with_timeout(ctx, client, timeout).await
}

fn permission_stderr(request: &AgentPermissionRequest) {
    let detail = request
        .description
        .clone()
        .or_else(|| request.title.clone())
        .map(|text| format!(": {text}"))
        .unwrap_or_default();
    eprintln!(
        "Permission requested: {}{} (request id: {})",
        request.name, detail, request.id
    );
}

fn finish_with_exit(exit_code: i32) -> ! {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(exit_code);
}

fn wait_status_exit_code(status: &str) -> i32 {
    match status {
        "timeout" | "permission" | "error" => 1,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// agent run
// ---------------------------------------------------------------------------

async fn run_agent(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let prompt = matches
        .get_one::<String>("prompt")
        .map(String::as_str)
        .unwrap_or_default();
    if prompt.trim().is_empty() {
        return Err(CliError::new("MISSING_PROMPT", "A prompt is required"));
    }
    let provider = matches
        .get_one::<String>("provider")
        .map(String::as_str)
        .unwrap_or("claude");
    if provider != "claude" {
        return Err(CliError::new(
            "PROVIDER_UNSUPPORTED",
            format!("Provider not supported by paseo-rs: {provider} (only claude is supported)"),
        ));
    }
    let timeout = parse_timeout(matches)?;
    let no_wait = matches.get_flag("no-wait");
    let cwd_input = matches
        .get_one::<String>("cwd")
        .map(String::as_str)
        .unwrap_or(".");
    let expanded = expand_user_path(cwd_input);
    let cwd = resolve_path_string(&expanded);
    let title = matches.get_one::<String>("title").cloned();
    let mode = matches.get_one::<String>("mode").cloned();
    let workspace_source = run_workspace_source(matches, &cwd)?;

    let mut client = connect(global).await?;
    let (workspace_id, cwd) = match workspace_source {
        Some(source) => match create_run_workspace(&mut client, source).await {
            Ok(workspace) => (Some(workspace.id), workspace.workspace_directory),
            Err(error) => {
                client.close().await;
                return Err(error);
            }
        },
        None => (None, cwd),
    };

    let agent_uuid = uuid::Uuid::new_v4().to_string();
    let agent_id = UuidString::new(agent_uuid.clone())
        .map_err(|error| CliError::unknown(format!("failed to mint an agent id: {error}")))?;
    let request_id = new_request_id();
    let create_message = SessionInboundMessage::AgentCreate(Box::new(AgentCreateRequest {
        idempotency_key: None,
        fields: AgentCreateFields {
            config: AgentSessionConfig {
                provider: "claude".to_owned(),
                cwd: cwd.clone(),
                mode_id: mode,
                model: None,
                thinking_option_id: None,
                feature_values: None,
                title: match title.clone() {
                    Some(title) => OptionalNullable::Value(title),
                    None => OptionalNullable::Missing,
                },
                provider_options: None,
                tool_policy: None,
                system_prompt: None,
                mcp_servers: None,
            },
            env: None,
            caller_agent_id: None,
            initial_prompt: Some(prompt.to_owned()),
            client_message_id: None,
            output_schema: None,
            images: None,
            auto_archive: None,
            internal: None,
            background: None,
            labels: Default::default(),
            metadata: None,
        },
        workspace_id,
        worktree_name: None,
        git: None,
        worktree: None,
        attachments: None,
        agent_id: Some(agent_id),
        subscribe: None,
        request_id: request_id.clone(),
    }));

    if no_wait {
        let response = client
            .request(create_message, &request_id)
            .await
            .map_err(crate::client::ClientError::into_cli_error);
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                client.close().await;
                return Err(error);
            }
        };
        let SessionOutboundMessage::AgentCreateResponse { payload } = response else {
            client.close().await;
            return Err(unexpected_response("agent.create.response"));
        };
        if let Some(error) = payload.error.as_option() {
            client.close().await;
            return Err(CliError::new("AGENT_CREATE_FAILED", error.clone()));
        }
        let Some(agent) = payload.agent.as_option() else {
            client.close().await;
            return Err(CliError::new(
                "AGENT_CREATE_FAILED",
                "The daemon did not return the created agent",
            ));
        };
        let status = if agent.status == AgentStatus::Running {
            "running"
        } else {
            "created"
        };
        let resolved_title = agent.title.as_option().cloned();
        let provider = agent.provider.clone();
        let agent_cwd = agent.cwd.clone();
        client.close().await;
        print_run_result(
            global.json,
            &agent_uuid,
            status,
            &provider,
            &agent_cwd,
            resolved_title.as_deref(),
            None,
        );
        return Ok(());
    }

    if let Err(error) = subscribe_agent_directory(&mut client).await {
        client.close().await;
        return Err(error);
    }
    client
        .send(create_message)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let mut watch = WatchContext {
        agent_id: agent_uuid.clone(),
        pending: PendingResponse::Create(request_id),
        require_armed: false,
        stream_text: !global.json,
        printed_text: false,
        stash: VecDeque::new(),
    };
    let outcome = watch_turn_with_admission(&mut watch, &mut client, timeout).await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };
    client.close().await;

    let resolved_title = title;
    let (status, text) = match &outcome {
        TurnOutcome::Completed { last_text } => ("completed", last_text.clone()),
        TurnOutcome::Permission { request } => {
            permission_stderr(request);
            ("permission", None)
        }
        TurnOutcome::Failed { error } => {
            eprintln!("Agent finished with error: {error}");
            ("error", None)
        }
        TurnOutcome::Timeout => {
            eprintln!("Timed out waiting for agent to finish");
            ("timeout", None)
        }
    };
    print_run_result(
        global.json,
        &agent_uuid,
        status,
        "claude",
        &cwd,
        resolved_title.as_deref(),
        text.as_deref(),
    );
    let exit_code = wait_status_exit_code(status);
    if exit_code != 0 {
        finish_with_exit(exit_code);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn print_run_result(
    json: bool,
    agent_id: &str,
    status: &str,
    provider: &str,
    cwd: &str,
    title: Option<&str>,
    text: Option<&str>,
) {
    if json {
        let value = serde_json::json!({
            "agentId": agent_id,
            "status": status,
            "provider": provider,
            "cwd": cwd,
            "title": title,
            "text": text,
        });
        let _ = print_json(&value);
    } else {
        print_table(
            &[
                ("AGENT ID", 12_usize),
                ("STATUS", 10),
                ("PROVIDER", 10),
                ("CWD", 30),
                ("TITLE", 20),
            ],
            &[vec![
                agent_id.chars().take(7).collect(),
                status.to_owned(),
                provider.to_owned(),
                shorten_home_path(cwd),
                title.unwrap_or("-").to_owned(),
            ]],
        );
    }
}

// ---------------------------------------------------------------------------
// agent send
// ---------------------------------------------------------------------------

fn resolve_send_prompt(matches: &clap::ArgMatches) -> Result<String, CliError> {
    let positional = matches
        .get_one::<String>("prompt")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty());
    let file = matches
        .get_one::<String>("prompt-file")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty());
    if positional.is_some() && file.is_some() {
        return Err(CliError::new(
            "CONFLICTING_PROMPT_INPUT",
            "Provide exactly one of prompt argument or --prompt-file",
        ));
    }
    if let Some(prompt) = positional {
        return Ok(prompt.to_owned());
    }
    if let Some(path) = file {
        let expanded = expand_user_path(path);
        let resolved = resolve_path_string(&expanded);
        let contents = std::fs::read_to_string(&resolved).map_err(|error| {
            CliError::new(
                "PROMPT_FILE_READ_ERROR",
                format!("Failed to read prompt file: {path}: {error}"),
            )
        })?;
        if contents.trim().is_empty() {
            return Err(CliError::new(
                "MISSING_PROMPT",
                format!("Prompt file is empty: {path}"),
            ));
        }
        return Ok(contents);
    }
    Err(CliError::new("MISSING_PROMPT", "A prompt is required"))
}

async fn send_message(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let identifier = matches
        .get_one::<String>("id")
        .map(String::as_str)
        .unwrap_or_default();
    if identifier.trim().is_empty() {
        return Err(CliError::new("MISSING_AGENT_ID", "Agent ID is required"));
    }
    let prompt = resolve_send_prompt(matches)?;
    let no_wait = matches.get_flag("no-wait");
    let timeout = match parse_timeout(matches)? {
        Some(timeout) => Some(timeout),
        None if no_wait => None,
        None => Some(SEND_DEFAULT_WAIT_TIMEOUT),
    };

    let mut client = connect(global).await?;
    let agent = match resolve_agent(&mut client, identifier).await {
        Ok(agent) => agent,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };
    let agent_id = agent.id.clone();
    let source_agent_id = std::env::var("PASEO_AGENT_ID")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .and_then(|value| paseo_protocol::NonEmptyString::new(value).ok());

    let request_id = new_request_id();
    let send = |request_id: &str| {
        SessionInboundMessage::SendAgentMessage(Box::new(SendAgentMessageRequestPayload {
            request_id: request_id.to_owned(),
            agent_id: agent_id.clone(),
            text: prompt.clone(),
            source_agent_id: source_agent_id.clone(),
            source_agent_server_id: None,
            session_mode: None,
            message_id: None,
            active_turn_behavior: None,
            images: None,
            attachments: None,
        }))
    };

    if no_wait {
        let response = client
            .request(send(&request_id), &request_id)
            .await
            .map_err(crate::client::ClientError::into_cli_error);
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                client.close().await;
                return Err(error);
            }
        };
        let SessionOutboundMessage::SendAgentMessageResponse { payload } = response else {
            client.close().await;
            return Err(unexpected_response("send_agent_message_response"));
        };
        if let Some(error) = payload.error.as_option() {
            client.close().await;
            return Err(send_failure(error));
        }
        if !payload.accepted {
            client.close().await;
            return Err(CliError::new(
                "SEND_FAILED",
                "The daemon did not accept the message",
            ));
        }
        let queued = payload.delivery_status.is_some();
        let message = if queued {
            payload.guidance.clone().unwrap_or_else(|| {
                "Message queued for delivery after the current turn ends".to_owned()
            })
        } else {
            "Message sent, not waiting for completion".to_owned()
        };
        let status = if queued { "queued" } else { "sent" };
        client.close().await;
        print_send_result(global.json, &agent_id, status, &message);
        return Ok(());
    }

    client
        .send(send(&request_id))
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let mut watch = WatchContext {
        agent_id: agent_id.clone(),
        pending: PendingResponse::Send(request_id),
        require_armed: true,
        stream_text: false,
        printed_text: false,
        stash: VecDeque::new(),
    };
    let outcome = watch_turn_with_admission(&mut watch, &mut client, timeout).await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };
    client.close().await;

    let (status, message) = match &outcome {
        TurnOutcome::Completed { .. } => (
            "completed",
            "Agent completed processing the message".to_owned(),
        ),
        TurnOutcome::Permission { request } => {
            permission_stderr(request);
            ("permission", "Agent is waiting for permission".to_owned())
        }
        TurnOutcome::Failed { error } => ("error", error.clone()),
        TurnOutcome::Timeout => (
            "timeout",
            "Timed out waiting for agent to finish".to_owned(),
        ),
    };
    print_send_result(global.json, &agent_id, status, &message);
    let exit_code = wait_status_exit_code(status);
    if exit_code != 0 {
        finish_with_exit(exit_code);
    }
    Ok(())
}

fn print_send_result(json: bool, agent_id: &str, status: &str, message: &str) {
    print_status_result(json, agent_id, status, message);
}

fn print_status_result(json: bool, agent_id: &str, status: &str, message: &str) {
    if json {
        let value = serde_json::json!({
            "agentId": agent_id,
            "status": status,
            "message": message,
        });
        let _ = print_json(&value);
    } else {
        print_table(
            &[("AGENT ID", 12_usize), ("STATUS", 12), ("MESSAGE", 40)],
            &[vec![
                agent_id.chars().take(7).collect(),
                status.to_owned(),
                message.to_owned(),
            ]],
        );
    }
}

// ---------------------------------------------------------------------------
// agent stop
// ---------------------------------------------------------------------------

async fn stop_agent(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let identifier = matches
        .get_one::<String>("id")
        .map(String::as_str)
        .unwrap_or_default();
    if identifier.trim().is_empty() {
        return Err(CliError::new("MISSING_AGENT_ID", "Agent ID is required"));
    }
    let mut client = connect(global).await?;
    let agent = match resolve_agent(&mut client, identifier).await {
        Ok(agent) => agent,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };

    let mut stopped: Vec<String> = Vec::new();
    if agent.status == AgentStatus::Running {
        let request_id = new_request_id();
        let message = SessionInboundMessage::CancelAgent {
            request_id: Some(request_id.clone()),
            agent_id: agent.id.clone(),
        };
        let response = client
            .request(message, &request_id)
            .await
            .map_err(crate::client::ClientError::into_cli_error);
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                client.close().await;
                return Err(error);
            }
        };
        let SessionOutboundMessage::CancelAgentResponse { payload } = response else {
            client.close().await;
            return Err(unexpected_response("cancel_agent_response"));
        };
        if let OptionalNullable::Value(error) = &payload.error {
            client.close().await;
            return Err(CliError::new("STOP_AGENT_FAILED", error.clone()));
        }
        stopped.push(agent.id.clone());
    }
    client.close().await;

    if global.json {
        let value = serde_json::json!({
            "stoppedCount": stopped.len(),
            "agentIds": stopped,
        });
        print_json(&value)
    } else {
        let count = stopped.len().to_string();
        print_table(&[("INTERRUPTED", 10_usize)], &[vec![count]]);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// agent wait
// ---------------------------------------------------------------------------

async fn wait_agent(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let identifier = matches
        .get_one::<String>("id")
        .map(String::as_str)
        .unwrap_or_default();
    if identifier.trim().is_empty() {
        return Err(CliError::new("MISSING_AGENT_ID", "Agent ID is required"));
    }
    let timeout = parse_timeout(matches)?;

    let mut client = connect(global).await?;
    let result = wait_agent_inner(&mut client, identifier, timeout).await;
    client.close().await;
    let (agent_id, status, message, permission) = match result {
        Ok(outcome) => outcome,
        Err(error) => return Err(error),
    };
    if let Some(request) = permission {
        permission_stderr(&request);
    }
    print_status_result(global.json, &agent_id, &status, &message);
    let exit_code = wait_status_exit_code(&status);
    if exit_code != 0 {
        finish_with_exit(exit_code);
    }
    Ok(())
}

async fn fetch_agent_stashing(
    client: &mut DaemonClient,
    identifier: &str,
    stash: &mut VecDeque<SessionOutboundMessage>,
) -> Result<AgentSnapshot, CliError> {
    let request_id = new_request_id();
    let fetch = SessionInboundMessage::FetchAgent {
        request_id: request_id.clone(),
        agent_id: identifier.to_owned(),
    };
    let response = rpc_stashing(client, fetch, &request_id, stash).await?;
    let SessionOutboundMessage::FetchAgentResponse { payload } = response else {
        return Err(unexpected_response("fetch_agent_response"));
    };
    if let Some(error) = payload.error.as_option() {
        return Err(CliError::new("AGENT_RESOLUTION_FAILED", error.clone()));
    }
    let Some(agent) = payload.agent.as_option() else {
        return Err(CliError::new(
            "AGENT_NOT_FOUND",
            format!("Agent not found: {identifier}"),
        ));
    };
    Ok((**agent).clone())
}

async fn wait_agent_inner(
    client: &mut DaemonClient,
    identifier: &str,
    timeout: Option<Duration>,
) -> Result<(String, String, String, Option<Box<AgentPermissionRequest>>), CliError> {
    // Subscribe before the snapshot fetch so no turn-terminal event can slip
    // through: events predating the snapshot are reflected in it, later ones
    // are either stashed during the fetch or read live afterwards.
    subscribe_agent_directory(client).await?;
    let mut stash = VecDeque::new();
    let agent = fetch_agent_stashing(client, identifier, &mut stash).await?;

    if agent.active_turn.is_missing() {
        let outcome = wait_outcome_for_stored(&agent);
        return Ok(wait_result_tuple(agent.id.clone(), outcome));
    }

    if let Some(permission) = agent.pending_permissions.first() {
        let outcome = WaitOutcome::Permission {
            request: Some(Box::new(permission.clone())),
        };
        return Ok(wait_result_tuple(agent.id.clone(), outcome));
    }
    match agent.status {
        AgentStatus::Idle => {
            return Ok((
                agent.id.clone(),
                "idle".to_owned(),
                "Agent is idle.".to_owned(),
                None,
            ));
        }
        AgentStatus::Error => {
            let error = agent
                .last_error
                .clone()
                .unwrap_or_else(|| "Agent finished with error".to_owned());
            return Ok((agent.id.clone(), "error".to_owned(), error, None));
        }
        AgentStatus::Closed => {
            return Ok((
                agent.id.clone(),
                "error".to_owned(),
                "Agent is closed".to_owned(),
                None,
            ));
        }
        AgentStatus::Initializing | AgentStatus::Running => {}
    }

    let outcome = {
        let mut watch = WatchContext {
            agent_id: agent.id.clone(),
            pending: PendingResponse::Create(String::new()),
            require_armed: false,
            stream_text: false,
            printed_text: false,
            stash,
        };
        watch_wait_loop(&mut watch, client, timeout).await?
    };
    let resolved_id = agent.id.clone();
    Ok(wait_result_tuple(resolved_id, outcome))
}

enum WaitOutcome {
    Idle,
    Permission {
        request: Option<Box<AgentPermissionRequest>>,
    },
    Error {
        error: String,
    },
    Timeout,
}

enum StoredWaitState {
    Permission(Option<Box<AgentPermissionRequest>>),
    Error(String),
    Idle,
}

fn stored_wait_state(agent: &AgentSnapshot) -> StoredWaitState {
    if let Some(permission) = agent.pending_permissions.first() {
        return StoredWaitState::Permission(Some(Box::new(permission.clone())));
    }
    if matches!(
        agent.attention_reason.as_value(),
        Some(AttentionReason::Permission)
    ) {
        return StoredWaitState::Permission(None);
    }
    if agent.status == AgentStatus::Error {
        let error = agent
            .last_error
            .clone()
            .unwrap_or_else(|| "Agent finished with error".to_owned());
        return StoredWaitState::Error(error);
    }
    StoredWaitState::Idle
}

fn wait_outcome_for_stored(agent: &AgentSnapshot) -> WaitOutcome {
    match stored_wait_state(agent) {
        StoredWaitState::Permission(request) => WaitOutcome::Permission { request },
        StoredWaitState::Error(error) => WaitOutcome::Error { error },
        StoredWaitState::Idle => WaitOutcome::Idle,
    }
}

fn wait_result_tuple(
    agent_id: String,
    outcome: WaitOutcome,
) -> (String, String, String, Option<Box<AgentPermissionRequest>>) {
    match outcome {
        WaitOutcome::Idle => (
            agent_id,
            "idle".to_owned(),
            "Agent is idle.".to_owned(),
            None,
        ),
        WaitOutcome::Permission { request } => {
            let message = match request.as_deref() {
                Some(request) => format!(
                    "Agent is waiting for permission: {}",
                    permission_kind_name(request)
                ),
                None => "Agent is waiting for permission.".to_owned(),
            };
            (agent_id, "permission".to_owned(), message, request)
        }
        WaitOutcome::Error { error } => (agent_id, "error".to_owned(), error, None),
        WaitOutcome::Timeout => {
            let message = format!(
                "Agent did not finish within the timeout. Run `paseo-rs agent wait {}` again to keep waiting.",
                agent_id
            );
            (agent_id, "timeout".to_owned(), message, None)
        }
    }
}

fn permission_kind_name(request: &AgentPermissionRequest) -> String {
    serde_json::to_value(request.kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "other".to_owned())
}

enum TerminalWaitRefresh {
    Continue,
    Settled(WaitOutcome),
}

fn stash_shows_dispatched_work(ctx: &WatchContext) -> bool {
    ctx.stash.iter().any(|message| match message {
        SessionOutboundMessage::AgentStream { payload }
            if payload.agent_id.as_str() == ctx.agent_id.as_str() =>
        {
            matches!(&payload.event, AgentStreamEvent::TurnStarted { .. })
        }
        SessionOutboundMessage::AgentStatus { payload }
            if payload.agent_id.as_str() == ctx.agent_id.as_str() =>
        {
            matches!(payload.status.as_str(), "initializing" | "running")
        }
        SessionOutboundMessage::AgentUpdate { payload } => match payload.as_ref() {
            paseo_protocol::AgentUpdatePayload::Upsert { agent, .. }
                if agent.id.as_str() == ctx.agent_id.as_str() =>
            {
                agent.active_turn.as_value().is_some()
                    || matches!(
                        agent.status,
                        AgentStatus::Initializing | AgentStatus::Running
                    )
            }
            _ => false,
        },
        _ => false,
    })
}

async fn refresh_wait_after_terminal(
    ctx: &mut WatchContext,
    client: &mut DaemonClient,
) -> Result<TerminalWaitRefresh, CliError> {
    let agent = fetch_agent_stashing(client, &ctx.agent_id, &mut ctx.stash).await?;
    if let Some(permission) = agent.pending_permissions.first() {
        return Ok(TerminalWaitRefresh::Settled(WaitOutcome::Permission {
            request: Some(Box::new(permission.clone())),
        }));
    }
    if agent.active_turn.is_missing() {
        let outcome = wait_outcome_for_stored(&agent);
        return Ok(TerminalWaitRefresh::Settled(outcome));
    }
    if agent.active_turn.as_value().is_some()
        || matches!(
            agent.status,
            AgentStatus::Initializing | AgentStatus::Running
        )
        || stash_shows_dispatched_work(ctx)
    {
        return Ok(TerminalWaitRefresh::Continue);
    }
    let outcome = match agent.status {
        AgentStatus::Error => {
            let error = agent
                .last_error
                .clone()
                .unwrap_or_else(|| "Agent finished with error".to_owned());
            WaitOutcome::Error { error }
        }
        AgentStatus::Closed => WaitOutcome::Error {
            error: "Agent is closed".to_owned(),
        },
        AgentStatus::Initializing | AgentStatus::Running | AgentStatus::Idle => WaitOutcome::Idle,
    };
    Ok(TerminalWaitRefresh::Settled(outcome))
}

async fn watch_wait_loop(
    ctx: &mut WatchContext,
    client: &mut DaemonClient,
    timeout: Option<Duration>,
) -> Result<WaitOutcome, CliError> {
    let future = async {
        let mut awaiting_turn_start = false;
        loop {
            let message = match ctx.stash.pop_front() {
                Some(message) => message,
                None => client
                    .next_session_message()
                    .await
                    .map_err(crate::client::ClientError::into_cli_error)?,
            };
            match message {
                SessionOutboundMessage::AgentStream { payload }
                    if payload.agent_id == ctx.agent_id =>
                {
                    match payload.event {
                        AgentStreamEvent::TurnStarted { .. } => {
                            awaiting_turn_start = false;
                        }
                        AgentStreamEvent::PermissionRequested { request, .. } => {
                            return Ok(WaitOutcome::Permission {
                                request: Some(request),
                            });
                        }
                        AgentStreamEvent::TurnCompleted { .. }
                        | AgentStreamEvent::TurnCanceled { .. }
                        | AgentStreamEvent::TurnFailed { .. }
                            if !awaiting_turn_start =>
                        {
                            match refresh_wait_after_terminal(ctx, client).await? {
                                TerminalWaitRefresh::Continue => {
                                    awaiting_turn_start = true;
                                }
                                TerminalWaitRefresh::Settled(outcome) => {
                                    return Ok(outcome);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                SessionOutboundMessage::AgentPermissionRequest { payload }
                    if payload.agent_id == ctx.agent_id =>
                {
                    return Ok(WaitOutcome::Permission {
                        request: Some(Box::new(payload.request.clone())),
                    });
                }
                SessionOutboundMessage::AgentStatus { payload }
                    if payload.agent_id == ctx.agent_id =>
                {
                    match payload.status.as_str() {
                        "idle" if !awaiting_turn_start => return Ok(WaitOutcome::Idle),
                        "error" => {
                            let error = payload
                                .info
                                .last_error
                                .clone()
                                .unwrap_or_else(|| "Agent finished with error".to_owned());
                            return Ok(WaitOutcome::Error { error });
                        }
                        "closed" => {
                            return Ok(WaitOutcome::Error {
                                error: "Agent is closed".to_owned(),
                            });
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    };
    match timeout {
        Some(limit) => match tokio::time::timeout(limit, future).await {
            Ok(result) => result,
            Err(_) => Ok(WaitOutcome::Timeout),
        },
        None => future.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_failure_classifies_resume_failures() {
        let resume = send_failure(
            "Failed to resume agent: Claude Code CLI is not available: Claude executable `claude` was not found",
        );
        assert_eq!(resume.code, "AGENT_RESUME_FAILED");
        assert!(resume.message.starts_with("Failed to resume agent:"));

        let other = send_failure("Agent message queue is full (limit 10)");
        assert_eq!(other.code, "SEND_FAILED");
    }
}
