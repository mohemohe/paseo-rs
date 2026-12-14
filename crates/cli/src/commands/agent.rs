use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Arg, ArgAction, Command};
use paseo_core::paths::resolve_path_string;
use paseo_protocol::{
    ActiveScope, AgentCreateFields, AgentCreateRequest, AgentPermissionRequest,
    AgentRefreshedStatusPayload, AgentSessionConfig, AgentSnapshot, AgentStatus, AgentStreamEvent,
    AgentTimelineItem, FetchAgentsRequestPayload, FetchWorkspacesRequestPayload, OptionalNullable,
    PageLimit, PageRequest, SendAgentMessageRequestPayload, SessionEventSubscription,
    SessionInboundMessage, SessionOutboundMessage, UuidString, WaitForFinishRequestPayload,
    WaitForFinishResponsePayload, WaitForFinishStatus, WorkspaceCreateRequestPayload,
    WorkspaceCreateSource, WorkspaceDescriptor, WorkspaceDirectoryFilter, WorkspacePageRequest,
};

use crate::client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::commands::workspace::{WorktreeFlags, print_table};
use crate::home::{
    GlobalOptions, expand_user_path, resolve_connection_target, select_daemon_target,
};
use crate::output::{CliError, print_json};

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
            Command::new("reload")
                .about("Reload an agent (restarts the underlying process)")
                .arg(
                    Arg::new("id")
                        .index(1)
                        .required(true)
                        .help("Agent ID, prefix, or name"),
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

async fn existing_run_workspace(
    client: &mut DaemonClient,
    id: &str,
) -> Result<WorkspaceDescriptor, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::FetchWorkspaces(Box::new(FetchWorkspacesRequestPayload {
        request_id: request_id.clone(),
        filter: Some(WorkspaceDirectoryFilter {
            cwd: None,
            query: Some(id.to_owned()),
            project_id: None,
            id_prefix: None,
            include_internal: None,
            include_background: None,
        }),
        page: Some(WorkspacePageRequest {
            limit: PageLimit::new(200).expect("valid page limit"),
            cursor: None,
        }),
        include_background: None,
        sort: None,
        subscribe: None,
        sync: None,
    }));
    let response = client
        .request(message, &request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::FetchWorkspacesResponse { payload } = response else {
        return Err(unexpected_response("fetch_workspaces_response"));
    };
    payload
        .entries
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| CliError::new("WORKSPACE_NOT_FOUND", format!("Workspace not found: {id}")))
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
        Some(("reload", submatches)) => reload_agent(submatches, global).await,
        Some(("stop", submatches)) => stop_agent(submatches, global).await,
        Some(("wait", submatches)) => wait_agent(submatches, global).await,
        _ => Err(CliError::unknown("unknown agent subcommand")),
    }
}

async fn connect(global: &GlobalOptions) -> Result<DaemonClient, CliError> {
    connect_with_timeout(global, DEFAULT_REQUEST_TIMEOUT).await
}

async fn connect_with_timeout(
    global: &GlobalOptions,
    timeout: Duration,
) -> Result<DaemonClient, CliError> {
    let target = select_daemon_target(global, false)?;
    let connection = resolve_connection_target(&target)?;
    DaemonClient::connect(&connection.listen, &connection.client_home, timeout)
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
        order: None,
        sort: None,
        page: Some(PageRequest {
            limit: PageLimit::new(1).expect("1 is a valid page limit"),
            cursor: None,
        }),
        subscribe: Some(client.subscribe_request()),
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

/// Live delivery of one agent's frames on this connection.
#[derive(Default)]
struct AgentObservation {
    /// The host id tagging this agent's `agent_stream` frames, when an owned
    /// timeline subscription was accepted. Untagged frames (implicit delivery
    /// that a host may still send next to the owned copy) are then ignored, so
    /// every event is seen once.
    timeline_subscription_id: Option<String>,
}

impl AgentObservation {
    fn routes_stream(&self, subscription_id: Option<&String>) -> bool {
        match &self.timeline_subscription_id {
            Some(expected) => subscription_id == Some(expected),
            None => true,
        }
    }
}

/// Subscribes the connection to the agent's timeline and to permission requests the way
/// upstream's CLI observes an agent (`subscribeAgentTimeline`): a modern daemon delivers
/// `agent_stream` and `agent_permission_request` only through such subscriptions. A daemon
/// that rejects them with `rpc_error`, or a legacy daemon without the features, streams
/// implicitly instead, so the rejection is not an error. Subscribe before the request whose
/// effects are watched: frames that arrive while subscribing are not kept.
async fn observe_agent(
    client: &mut DaemonClient,
    agent_id: &str,
) -> Result<AgentObservation, CliError> {
    let timeline_subscription_id = match client.observe_timeline(vec![agent_id.to_owned()]).await {
        Ok(subscription) => subscription.and_then(|subscription| subscription.subscription_id),
        Err(error) if error.is_rpc_rejection() => None,
        Err(error) => return Err(error.into_cli_error()),
    };
    match client
        .observe_events(&[SessionEventSubscription::AgentPermissionRequest], None)
        .await
    {
        Ok(_) => {}
        Err(error) if error.is_rpc_rejection() => {}
        Err(error) => return Err(error.into_cli_error()),
    }
    Ok(AgentObservation {
        timeline_subscription_id,
    })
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

/// Prefix of the daemon's error when a stored agent's Claude session could not be resumed
/// for a message (upstream `Failed to resume agent: ${message}`, session.ts:5505).
const AGENT_RESUME_FAILED_PREFIX: &str = "Failed to resume agent:";

/// A rejected send. A failed resume of a stopped agent is reported apart from other send
/// failures so it can be told from, e.g., a full queue.
fn send_failure(error: &str, error_code: Option<&str>) -> CliError {
    if error_code == Some("agent_resume_failed") || error.starts_with(AGENT_RESUME_FAILED_PREFIX) {
        CliError::new("AGENT_RESUME_FAILED", error)
    } else {
        CliError::new("SEND_FAILED", error)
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
            order: None,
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

fn display_model(runtime: Option<&str>, saved: Option<&str>) -> Option<String> {
    runtime
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .or_else(|| {
            saved
                .map(str::trim)
                .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("default"))
        })
        .map(str::to_owned)
}

impl AgentListItem {
    fn from_snapshot(agent: &AgentSnapshot) -> Self {
        let model = display_model(
            agent
                .runtime_info
                .as_ref()
                .and_then(|info| info.model.as_value())
                .map(String::as_str),
            agent.model.as_option().map(String::as_str),
        );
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
// shared turn waiting
// ---------------------------------------------------------------------------

/// Grace the client allows past a daemon-side wait timeout before it stops waiting for the
/// reply, as upstream's `waitForFinish` (`timeout + 5000` ms).
const WAIT_REPLY_GRACE: Duration = Duration::from_secs(5);
/// The largest `timeoutMs` the protocol carries (a JavaScript safe integer).
const MAX_WAIT_TIMEOUT_MS: u64 = (1 << 53) - 1;

/// The daemon's answer to `wait_for_finish_request` (upstream `WaitForFinishResult`).
struct FinishState {
    status: WaitForFinishStatus,
    final_agent: Option<Box<AgentSnapshot>>,
    error: Option<String>,
    last_message: Option<String>,
}

impl FinishState {
    fn pending_permission(&self) -> Option<&AgentPermissionRequest> {
        self.final_agent
            .as_ref()
            .and_then(|agent| agent.pending_permissions.first())
    }

    fn error_message(&self) -> String {
        self.error
            .clone()
            .unwrap_or_else(|| "Agent finished with error".to_owned())
    }
}

/// What the stream carried after the latest assistant message, as upstream's
/// `readLastAssistantMessage` (`assistant-message.ts:34-59`) delimits a message.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterMessage {
    /// Nothing: the next chunk continues the message unless its turn or message id differs
    /// (`continuesAssistantMessage`, `assistant-message.ts:7-15`).
    Nothing,
    /// Only notifications of its turn: only a chunk with the same message id continues it.
    Notices,
    /// Another timeline item, such as a tool call: the next chunk starts a new message.
    Break,
}

/// The latest assistant message the stream carried.
struct StreamedMessage {
    text: String,
    turn_id: Option<String>,
    message_id: Option<String>,
    after: AfterMessage,
}

/// Prints the watched agent's assistant text as it streams in while a wait is outstanding.
/// Only output: whether the turn finished is the daemon's answer to the wait.
struct TurnStream {
    agent_id: String,
    observation: AgentObservation,
    print: bool,
    /// Whether streamed text was written without a trailing newline yet.
    printed: bool,
    /// All assistant text of the turn streamed so far.
    text: Option<String>,
    /// The latest assistant message, delimited the way the daemon's `last_message` is.
    message: Option<StreamedMessage>,
}

impl TurnStream {
    fn new(agent_id: String, observation: AgentObservation, print: bool) -> Self {
        Self {
            agent_id,
            observation,
            print,
            printed: false,
            text: None,
            message: None,
        }
    }

    fn observe(&mut self, message: &SessionOutboundMessage) {
        let SessionOutboundMessage::AgentStream { payload } = message else {
            return;
        };
        if payload.agent_id != self.agent_id
            || !self
                .observation
                .routes_stream(payload.subscription_id.as_ref())
        {
            return;
        }
        let AgentStreamEvent::Timeline { item, turn_id, .. } = &payload.event else {
            return;
        };
        match item.as_ref() {
            AgentTimelineItem::AssistantMessage { text, message_id } => {
                if self.print {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                    self.printed = true;
                }
                self.text.get_or_insert_with(String::new).push_str(text);
                let continues = self.message.as_ref().is_some_and(|current| {
                    current.turn_id == *turn_id
                        && match current.after {
                            AfterMessage::Nothing => {
                                message_id.is_none() || *message_id == current.message_id
                            }
                            AfterMessage::Notices => {
                                message_id.is_some() && *message_id == current.message_id
                            }
                            AfterMessage::Break => false,
                        }
                });
                match &mut self.message {
                    Some(current) if continues => {
                        current.text.push_str(text);
                        current.message_id.clone_from(message_id);
                        current.after = AfterMessage::Nothing;
                    }
                    _ => {
                        self.message = Some(StreamedMessage {
                            text: text.clone(),
                            turn_id: turn_id.clone(),
                            message_id: message_id.clone(),
                            after: AfterMessage::Nothing,
                        });
                    }
                }
            }
            // A notice of the same turn interrupts a message without ending it.
            AgentTimelineItem::Notification { .. } => {
                if let Some(current) = &mut self.message
                    && current.after != AfterMessage::Break
                {
                    current.after = if turn_id.is_none() || *turn_id == current.turn_id {
                        AfterMessage::Notices
                    } else {
                        AfterMessage::Break
                    };
                }
            }
            _ => {
                if let Some(current) = &mut self.message {
                    current.after = AfterMessage::Break;
                }
            }
        }
    }

    /// The turn's final text once the wait reply said the turn finished: the streamed text,
    /// completed from the daemon's `last_message` when the stream fell short of it. Upstream
    /// 0.20.3 queues `agent_stream` frames behind pending `agent_update`s
    /// (`session.ts:2504-2506`) but sends `wait_for_finish_response` at once
    /// (`session.ts:10555-10558`), so the reply can overtake the end of the assistant text
    /// and the connection closes before that text arrives. `last_message` is only the latest
    /// assistant message (`assistant-message.ts:34-59`), so it is compared with the latest
    /// streamed message, not with earlier messages of the turn: when that message is missing
    /// (none was streamed, or a later item such as a tool call ended the streamed one) or is a
    /// strict prefix of `last_message`, the missing remainder is printed and appended to the
    /// streamed text; otherwise the streamed text stands.
    fn finish(&mut self, last_message: Option<String>) -> Option<String> {
        let streamed = self.text.take();
        let message = self.message.take();
        let Some(last_message) = last_message else {
            return streamed;
        };
        let have = match &message {
            None => 0,
            Some(current) if current.text == last_message => return streamed,
            // The daemon's latest message came after the streamed one ended.
            Some(current) if current.after == AfterMessage::Break => 0,
            Some(current) if last_message.starts_with(&current.text) => current.text.len(),
            Some(_) => return streamed,
        };
        let remainder = &last_message[have..];
        if self.print && !remainder.is_empty() {
            print!("{remainder}");
            let _ = std::io::stdout().flush();
            self.printed = true;
        }
        let mut text = streamed.unwrap_or_default();
        text.push_str(remainder);
        Some(text)
    }

    fn end_line(&mut self) {
        if self.printed {
            println!();
            self.printed = false;
        }
    }
}

/// Waits for the agent to finish its turn the way upstream's CLI does
/// (`DaemonClient.waitForFinish`): one `wait_for_finish_request`, whose reply says whether the
/// agent became idle, asked for a permission, failed, or did not finish within `timeout`. The
/// daemon decides when the turn that took the message is over, so a message steered into a
/// running turn finishes with that turn, and a create that reports `initializing` then `idle`
/// before its first turn does not end the wait. `stash` holds frames read before the request;
/// they and every frame read meanwhile only feed `stream`.
async fn wait_for_finish(
    client: &mut DaemonClient,
    agent_id: &str,
    timeout: Option<Duration>,
    mut stash: VecDeque<SessionOutboundMessage>,
    mut stream: Option<&mut TurnStream>,
) -> Result<FinishState, CliError> {
    let request_id = new_request_id();
    let timeout_ms = timeout.map(|limit| {
        u64::try_from(limit.as_millis())
            .unwrap_or(u64::MAX)
            .clamp(1, MAX_WAIT_TIMEOUT_MS)
    });
    client
        .send(SessionInboundMessage::WaitForFinish(Box::new(
            WaitForFinishRequestPayload {
                request_id: request_id.clone(),
                agent_id: agent_id.to_owned(),
                timeout_ms,
            },
        )))
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let receive = async {
        loop {
            let message = match stash.pop_front() {
                Some(message) => message,
                None => client
                    .next_session_message_answering(Some(&request_id))
                    .await
                    .map_err(crate::client::ClientError::into_cli_error)?,
            };
            if let SessionOutboundMessage::WaitForFinishResponse { payload } = &message
                && payload.request_id == request_id
            {
                return Ok::<WaitForFinishResponsePayload, CliError>((**payload).clone());
            }
            if let Some(stream) = stream.as_deref_mut() {
                stream.observe(&message);
            }
        }
    };
    let reply = match timeout {
        // The daemon answers `timeout` itself once the limit passes; the client stops waiting
        // for that answer only after a grace period.
        Some(limit) => {
            match tokio::time::timeout(limit.saturating_add(WAIT_REPLY_GRACE), receive).await {
                Ok(reply) => reply?,
                Err(_) => {
                    return Ok(FinishState {
                        status: WaitForFinishStatus::Timeout,
                        final_agent: None,
                        error: None,
                        last_message: None,
                    });
                }
            }
        }
        None => receive.await?,
    };
    Ok(FinishState {
        status: reply.status,
        final_agent: reply.final_agent.into_option(),
        error: reply.error.into_option(),
        last_message: reply.last_message.into_option(),
    })
}

/// Reads frames until the daemon answers the `agent.create` request `request_id`, keeping the
/// other frames in `stash`. Returns the created snapshot.
async fn admit_create(
    client: &mut DaemonClient,
    request_id: &str,
    stash: &mut VecDeque<SessionOutboundMessage>,
) -> Result<Box<AgentSnapshot>, CliError> {
    let receive = async {
        loop {
            let incoming = client
                .next_session_message_answering(Some(request_id))
                .await?;
            if let SessionOutboundMessage::AgentCreateResponse { payload } = &incoming
                && payload.request_id == request_id
            {
                return Ok::<SessionOutboundMessage, crate::client::ClientError>(incoming);
            }
            stash.push_back(incoming);
        }
    };
    let response = match tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, receive).await {
        Ok(result) => result.map_err(crate::client::ClientError::into_cli_error)?,
        Err(_) => {
            return Err(CliError::new(
                "DAEMON_REQUEST_TIMEOUT",
                format!("daemon request {request_id} timed out"),
            ));
        }
    };
    let SessionOutboundMessage::AgentCreateResponse { payload } = response else {
        return Err(unexpected_response("agent.create.response"));
    };
    if let Some(error) = payload.error.as_option() {
        return Err(CliError::new("AGENT_CREATE_FAILED", error.clone()));
    }
    let Some(agent) = payload.agent.into_option() else {
        return Err(CliError::new(
            "AGENT_CREATE_FAILED",
            "The daemon did not return the created agent",
        ));
    };
    Ok(agent)
}

fn run_title<'a>(
    created: &'a AgentSnapshot,
    final_agent: Option<&'a AgentSnapshot>,
) -> Option<&'a str> {
    final_agent
        .unwrap_or(created)
        .title
        .as_option()
        .map(String::as_str)
}

/// Reports a permission the wait ended on; the daemon may not name it (a stored agent).
fn report_permission(request: Option<&AgentPermissionRequest>) {
    match request {
        Some(request) => permission_stderr(request),
        None => eprintln!("Permission requested"),
    }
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
    let workspace = if let Some(source) = workspace_source {
        create_run_workspace(&mut client, source).await.map(Some)
    } else if let Ok(id) = std::env::var("PASEO_WORKSPACE_ID")
        && !id.trim().is_empty()
    {
        existing_run_workspace(&mut client, id.trim())
            .await
            .map(Some)
    } else {
        Ok(None)
    };
    let (workspace_id, cwd) = match workspace {
        Ok(Some(workspace)) => (Some(workspace.id), workspace.workspace_directory),
        Ok(None) => (None, cwd),
        Err(error) => {
            client.close().await;
            return Err(error);
        }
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
                title: match title {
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
    // The agent id is minted here, so its timeline is observed before it exists.
    let observation = match observe_agent(&mut client, &agent_uuid).await {
        Ok(observation) => observation,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };
    client
        .send(create_message)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let mut stash = VecDeque::new();
    let mut stream = TurnStream::new(agent_uuid.clone(), observation, !global.json);
    let result = async {
        let created = admit_create(&mut client, &request_id, &mut stash).await?;
        let state = if created.status == AgentStatus::Error {
            FinishState {
                status: WaitForFinishStatus::Error,
                final_agent: None,
                error: Some(
                    created
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "Agent finished with error".to_owned()),
                ),
                last_message: None,
            }
        } else {
            wait_for_finish(&mut client, &agent_uuid, timeout, stash, Some(&mut stream)).await?
        };
        Ok((created, state))
    }
    .await;
    let (created, mut state) = match result {
        Ok(result) => result,
        Err(error) => {
            stream.end_line();
            client.close().await;
            return Err(error);
        }
    };
    let turn_text = if state.status == WaitForFinishStatus::Idle {
        stream.finish(state.last_message.take())
    } else {
        None
    };
    stream.end_line();
    client.close().await;

    let resolved_title = run_title(&created, state.final_agent.as_deref());
    let (status, text) = match state.status {
        // The streamed text of the turn, completed from the daemon's last assistant message
        // when the stream fell short of it.
        WaitForFinishStatus::Idle => ("completed", turn_text),
        WaitForFinishStatus::Permission => {
            report_permission(state.pending_permission());
            ("permission", None)
        }
        WaitForFinishStatus::Error => {
            eprintln!("Agent finished with error: {}", state.error_message());
            ("error", None)
        }
        WaitForFinishStatus::Timeout => {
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
        resolved_title,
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
    let source_agent_id = std::env::var("PASEO_AGENT_ID")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .and_then(|value| paseo_protocol::NonEmptyString::new(value).ok());

    if source_agent_id.is_some()
        && client
            .server_info()
            .features
            .as_ref()
            .and_then(|features| features.get("agentMessageProvenance"))
            != Some(&serde_json::Value::Bool(true))
    {
        client.close().await;
        return Err(CliError::new(
            "UNSUPPORTED_HOST",
            "Update the Paseo host to send messages with agent provenance.",
        ));
    }

    let agent = match resolve_agent(&mut client, identifier).await {
        Ok(agent) => agent,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };
    let agent_id = agent.id.clone();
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
        return Err(send_failure(error, payload.error_code.as_deref()));
    }
    if !payload.accepted {
        client.close().await;
        return Err(CliError::new(
            "SEND_FAILED",
            "The daemon did not accept the message",
        ));
    }

    if no_wait {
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

    // As upstream's `paseo send`: the daemon reports when the agent is done with the message,
    // whether it started a turn, was steered into the running one, or was queued behind it.
    let state = wait_for_finish(&mut client, &agent_id, timeout, VecDeque::new(), None).await;
    client.close().await;
    let state = state?;

    let (status, message) = match state.status {
        WaitForFinishStatus::Idle => (
            "completed",
            "Agent completed processing the message".to_owned(),
        ),
        WaitForFinishStatus::Permission => {
            report_permission(state.pending_permission());
            ("permission", "Agent is waiting for permission".to_owned())
        }
        WaitForFinishStatus::Error => ("error", state.error_message()),
        WaitForFinishStatus::Timeout => (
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
// agent reload
// ---------------------------------------------------------------------------

async fn reload_agent(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let identifier = matches
        .get_one::<String>("id")
        .map(String::as_str)
        .unwrap_or_default();
    if identifier.trim().is_empty() {
        return Err(CliError::new("MISSING_AGENT_ID", "Agent ID is required"));
    }

    let mut client = connect_with_timeout(global, Duration::from_secs(60))
        .await
        .map_err(reload_failed)?;
    let result = async {
        let agent = resolve_agent(&mut client, identifier)
            .await
            .map_err(|error| {
                if error.code == "AGENT_NOT_FOUND" {
                    error
                } else {
                    reload_failed(error)
                }
            })?;
        let request_id = new_request_id();
        let request = paseo_client::refresh_agent_request(&request_id, &agent.id);
        let response = client
            .request(request, &request_id)
            .await
            .map_err(|error| reload_failed(error.into_cli_error()))?;
        let SessionOutboundMessage::OtherStatus { payload } = response else {
            return Err(reload_failed(unexpected_response("agent_refreshed")));
        };
        parse_reload(&payload.to_value(), &agent.id).map_err(reload_failed)
    }
    .await;
    client.close().await;
    let refreshed = result?;
    if global.json {
        print_json(&reload_json(&refreshed))
    } else {
        print_table(
            &[("AGENT ID", 12), ("STATUS", 12), ("TIMELINE", 10)],
            &[reload_row(&refreshed)],
        );
        Ok(())
    }
}

fn reload_failed(error: CliError) -> CliError {
    CliError::new("RELOAD_FAILED", format!("Failed to reload agent: {error}"))
}

fn parse_reload(
    value: &serde_json::Value,
    agent_id: &str,
) -> Result<AgentRefreshedStatusPayload, CliError> {
    AgentRefreshedStatusPayload::from_status_value(value)
        .filter(|result| result.agent_id == agent_id)
        .ok_or_else(|| unexpected_response("agent_refreshed"))
}

fn reload_json(result: &AgentRefreshedStatusPayload) -> serde_json::Value {
    serde_json::json!({
        "agentId": result.agent_id,
        "status": "reloaded",
        "timelineSize": result.timeline_size.unwrap_or_default(),
    })
}

fn reload_row(result: &AgentRefreshedStatusPayload) -> Vec<String> {
    vec![
        result.agent_id.chars().take(7).collect(),
        "reloaded".to_owned(),
        result.timeline_size.unwrap_or_default().to_string(),
    ]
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

async fn wait_agent_inner(
    client: &mut DaemonClient,
    identifier: &str,
    timeout: Option<Duration>,
) -> Result<(String, String, String, Option<Box<AgentPermissionRequest>>), CliError> {
    let resolved = resolve_agent(client, identifier).await?;
    let state = wait_for_finish(client, &resolved.id, timeout, VecDeque::new(), None).await?;
    let outcome = match state.status {
        WaitForFinishStatus::Idle => WaitOutcome::Idle,
        WaitForFinishStatus::Permission => WaitOutcome::Permission {
            request: state.pending_permission().cloned().map(Box::new),
        },
        // Upstream answers an identifier it cannot resolve with an error and no agent; an
        // agent that finished in error always comes with its payload.
        WaitForFinishStatus::Error if state.final_agent.is_none() => {
            return Err(CliError::new(
                "AGENT_NOT_FOUND",
                state
                    .error
                    .unwrap_or_else(|| format!("Agent not found: {identifier}")),
            ));
        }
        WaitForFinishStatus::Error => WaitOutcome::Error {
            error: state.error_message(),
        },
        WaitForFinishStatus::Timeout => WaitOutcome::Timeout,
    };
    Ok(wait_result_tuple(resolved.id, outcome))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_model_prefers_runtime_then_non_default_saved_model() {
        assert_eq!(
            display_model(Some(" live "), Some("saved")).as_deref(),
            Some("live")
        );
        assert_eq!(
            display_model(Some(" "), Some(" saved ")).as_deref(),
            Some("saved")
        );
        assert_eq!(display_model(None, Some(" DeFaUlT ")), None);
        assert_eq!(display_model(None, Some(" ")), None);
        assert_eq!(
            display_model(Some("default"), None).as_deref(),
            Some("default")
        );
    }

    #[test]
    fn run_title_uses_final_snapshot_even_when_untitled() {
        use serde_json::json;
        let snapshot = |title: Option<&str>| -> AgentSnapshot {
            serde_json::from_value(json!({
                "id": "test", "provider": "claude", "cwd": "/repo", "model": null,
                "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z",
                "lastUserMessageAt": null, "status": "idle",
                "capabilities": {
                    "supportsStreaming": true, "supportsSessionPersistence": true,
                    "supportsDynamicModes": true, "supportsMcpServers": true,
                    "supportsReasoningStream": true, "supportsToolInvocations": true
                },
                "currentModeId": null, "availableModes": [], "pendingPermissions": [],
                "persistence": null, "title": title
            }))
            .unwrap()
        };
        let created = snapshot(Some("created"));
        assert_eq!(run_title(&created, None), Some("created"));
        assert_eq!(
            run_title(&created, Some(&snapshot(Some("final")))),
            Some("final")
        );
        assert_eq!(run_title(&created, Some(&snapshot(None))), None);
    }

    #[tokio::test]
    async fn reload_rejects_blank_ids_before_connecting() {
        for id in ["", "   "] {
            let matches = command()
                .try_get_matches_from(["agent", "reload", id])
                .unwrap();
            let error = run(&matches, &GlobalOptions::default()).await.unwrap_err();
            assert_eq!(
                error,
                CliError::new("MISSING_AGENT_ID", "Agent ID is required")
            );
        }
    }

    #[test]
    fn reload_parses_and_renders_status() {
        use serde_json::json;
        let mut value = json!({"status":"agent_refreshed","agentId":"abcdefgh","requestId":"r"});
        let result = parse_reload(&value, "abcdefgh").unwrap();
        assert_eq!(reload_row(&result), ["abcdefg", "reloaded", "0"]);
        value["timelineSize"] = json!(42);
        let result = parse_reload(&value, "abcdefgh").unwrap();
        assert_eq!(
            reload_json(&result),
            json!({"agentId":"abcdefgh","status":"reloaded","timelineSize":42})
        );
        assert!(parse_reload(&value, "other").is_err());
        value["status"] = json!("agent_resumed");
        let error = reload_failed(parse_reload(&value, "abcdefgh").unwrap_err());
        assert_eq!(error.code, "RELOAD_FAILED");
        assert!(error.message.starts_with("Failed to reload agent: "));
    }

    #[test]
    fn send_failure_classifies_resume_failures() {
        let coded = send_failure("provider unavailable", Some("agent_resume_failed"));
        assert_eq!(coded.code, "AGENT_RESUME_FAILED");
        let resume = send_failure(
            "Failed to resume agent: Claude Code CLI is not available: Claude executable `claude` was not found",
            None,
        );
        assert_eq!(resume.code, "AGENT_RESUME_FAILED");
        assert!(resume.message.starts_with("Failed to resume agent:"));

        let other = send_failure("Agent message queue is full (limit 10)", None);
        assert_eq!(other.code, "SEND_FAILED");
    }
}
