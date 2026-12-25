use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Arg, ArgAction, Command};
use paseo_core::Utf16Text;
use paseo_core::paths::resolve_path_string;
use paseo_protocol::{
    ActiveScope, AgentActiveTurnBehavior, AgentCreateFields, AgentCreateRequest,
    AgentDirectoryFilter, AgentPermissionRequest, AgentRefreshedStatusPayload, AgentSessionConfig,
    AgentSnapshot, AgentSort, AgentSortKey, AgentStatus, AgentTimelineDirection,
    AgentTimelineProjection, FetchAgentTimelineRequestPayload, FetchAgentsRequestPayload,
    FetchAgentsResponsePayload, FetchWorkspacesRequestPayload, OptionalNullable, PageLimit,
    PageRequest, SendAgentMessageRequestPayload, SessionInboundMessage, SessionOutboundMessage,
    SortDirection, UuidString, WaitForFinishRequestPayload, WaitForFinishResponsePayload,
    WaitForFinishStatus, WorkspaceCreateRequestPayload, WorkspaceCreateSource, WorkspaceDescriptor,
    WorkspaceDirectoryFilter, WorkspacePageRequest,
};

use super::agent_support::{
    KeyValueKind, append_activity, format_recent_activity, parse_key_values, parse_timeout_option,
    permission_message, read_run_images, read_send_images, render_status_json, render_status_yaml,
    resolve_provider_model, validate_thinking, wait_timeout_message,
};
use crate::client::{
    DEFAULT_REQUEST_TIMEOUT, DaemonClient, Liveness, create_response_deadline, new_request_id,
};
use crate::commands::workspace::{WorktreeFlags, resolve_caller_path};
use crate::home::{
    DaemonConnectionTarget, DaemonTarget, GlobalOptions, expand_user_path,
    resolve_connection_target, select_daemon_target,
};
use crate::output::{
    CliError, OutputFormat, QuietId, TableStyle, output_options, print_output, print_styled_table,
    print_table,
};

#[path = "agent_lifecycle.rs"]
mod agent_lifecycle;
#[path = "agent_manage.rs"]
pub mod agent_manage;
#[path = "agent_stream.rs"]
mod agent_stream;
#[path = "agent_output_schema.rs"]
mod output_schema;

use agent_lifecycle::Selection;

const SEND_DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(600);

pub fn command() -> Command {
    Command::new("agent")
        .about("Manage agents")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommands(shortcut_commands())
        .subcommand(reload_command())
        .subcommand(agent_manage::open_command())
        .subcommand(agent_manage::mode_command())
        .subcommand(agent_manage::update_command())
        .subcommand(agent_lifecycle::detach_command())
}

pub fn shortcut_commands() -> Vec<Command> {
    vec![
        agent_manage::inspect_command(),
        agent_stream::logs_command(),
        agent_stream::attach_command(),
        ls_command(),
        run_command(),
        import_command(),
        send_command(),
        stop_command(),
        wait_command(),
        agent_lifecycle::archive_command(),
        agent_lifecycle::delete_command(),
    ]
}

fn ls_command() -> Command {
    Command::new("ls")
        .about("List agents. By default excludes archived agents.")
        .arg(
            Arg::new("all")
                .short('a')
                .long("all")
                .help("Include archived and background agents")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("global")
                .short('g')
                .long("global")
                .help("List agents across all directories")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("background")
                .long("background")
                .help("Include background agents and agents in background workspaces")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("label")
                .long("label")
                .value_name("key=value")
                .help("Filter by label (can be used multiple times)")
                .action(ArgAction::Append),
        )
        .arg(
            Arg::new("thinking")
                .long("thinking")
                .value_name("id")
                .help("Filter by thinking option ID"),
        )
}

fn image_arg() -> Arg {
    Arg::new("image")
        .long("image")
        .value_name("path")
        .action(ArgAction::Append)
        .help("Attach an image (repeatable)")
}

fn run_command() -> Command {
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
                .help("Agent provider (e.g. claude, codex, copilot, opencode, pi, omp, antigravity, muse)")
                .num_args(1)
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("no-wait")
                .long("no-wait")
                .help("Return immediately without waiting for completion")
                .action(ArgAction::SetTrue),
        )
        .arg(Arg::new("model").long("model").value_name("model"))
        .arg(
            Arg::new("thinking")
                .long("thinking")
                .value_name("id")
                .help("Thinking option ID"),
        )
        .arg(
            Arg::new("env")
                .long("env")
                .value_name("key=value")
                .action(ArgAction::Append)
                .help("Set an environment variable (repeatable)"),
        )
        .arg(
            Arg::new("label")
                .long("label")
                .value_name("key=value")
                .action(ArgAction::Append)
                .help("Set an agent label (repeatable)"),
        )
        .arg(image_arg())
        .arg(
            Arg::new("workspace")
                .long("workspace")
                .value_name("id")
                .help("Use an existing workspace"),
        )
        .arg(
            Arg::new("worktree")
                .long("worktree")
                .value_name("name")
                .hide(true),
        )
        .arg(Arg::new("name").long("name").hide(true))
        .arg(
            Arg::new("background")
                .long("background")
                .short('d')
                .action(ArgAction::SetTrue)
                .hide(true),
        )
        .arg(
            Arg::new("detach")
                .long("detach")
                .action(ArgAction::SetTrue)
                .hide(true),
        )
        .arg(
            Arg::new("timeout")
                .long("timeout")
                .allow_hyphen_values(true)
                .value_name("duration")
                .hide(true),
        )
        .arg(
            Arg::new("wait-timeout")
                .long("wait-timeout")
                .allow_hyphen_values(true)
                .value_name("duration")
                .help("Maximum wait for completion (e.g. 5m, default: no limit)"),
        )
        .arg(
            Arg::new("output-schema")
                .long("output-schema")
                .value_name("file-or-inline-json")
                .help("Output JSON matching the provided schema file path or inline JSON schema"),
        )
        .args(new_workspace_args())
}

fn send_command() -> Command {
    Command::new("send")
        .about("Send a message to an existing agent")
        .arg(Arg::new("id").index(1).required(true))
        .arg(Arg::new("prompt").index(2).required(false))
        .arg(Arg::new("inline-prompt").long("prompt").value_name("text"))
        .arg(image_arg())
        .arg(
            Arg::new("behavior")
                .long("behavior")
                .value_name("behavior")
                .value_parser(clap::builder::PossibleValuesParser::new([
                    "queue",
                    "steer",
                    "interrupt",
                ]))
                .help("How to deliver while a turn is active"),
        )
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
                .allow_hyphen_values(true)
                .value_name("duration")
                .help("Maximum time to wait for the agent to finish (default: 600s)")
                .num_args(1)
                .action(ArgAction::Set),
        )
}

fn reload_command() -> Command {
    Command::new("reload")
        .about("Reload an agent (restarts the underlying process)")
        .arg(
            Arg::new("id")
                .index(1)
                .required(true)
                .help("Agent ID, prefix, or name"),
        )
}

fn stop_command() -> Command {
    Command::new("stop")
        .about("Interrupt an agent if it is running (no-op for idle agents)")
        .arg(Arg::new("id").index(1))
        .arg(
            Arg::new("all")
                .long("all")
                .help("Stop all agents")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("cwd")
                .long("cwd")
                .value_name("path")
                .help("Stop all agents in directory"),
        )
}

fn wait_command() -> Command {
    Command::new("wait")
        .about("Wait for an agent to become idle")
        .arg(Arg::new("id").index(1).required(true))
        .arg(
            Arg::new("timeout")
                .long("timeout")
                .allow_hyphen_values(true)
                .value_name("duration")
                .help("Maximum wait time (e.g. 30s, 2m, default: no limit)")
                .allow_negative_numbers(true)
                .num_args(1)
                .action(ArgAction::Set),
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
    let legacy = matches.get_one::<String>("worktree");
    if new_workspace.is_some() && legacy.is_some() {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "--new-workspace conflicts with --worktree",
        ));
    }
    if matches.contains_id("workspace") && (legacy.is_some() || new_workspace.is_some()) {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "--workspace conflicts with --new-workspace or --worktree",
        ));
    }
    let new_workspace = new_workspace.or(legacy.map(|_| "worktree"));
    if let Some(kind) = new_workspace
        && kind != "local"
        && kind != "worktree"
    {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            format!("Unsupported new workspace kind: {kind}"),
        ));
    }
    let mut flags = WorktreeFlags::from_matches(matches, "worktree-mode");
    flags.worktree_slug = flags.worktree_slug.or_else(|| legacy.cloned());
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
        Some(_) => Ok(Some(local_run_source(cwd))),
        None => Ok(None),
    }
}

fn local_run_source(cwd: &str) -> WorkspaceCreateSource {
    WorkspaceCreateSource::Directory {
        path: cwd.to_owned(),
        project_id: None,
    }
}

async fn run_caller(client: &mut DaemonClient) -> Result<Option<String>, CliError> {
    let value = std::env::var("PASEO_AGENT_ID").unwrap_or_default();
    let id = value.trim();
    if id.is_empty() {
        return Ok(None);
    }
    match resolve_agent(client, id).await {
        Ok(agent) => Ok((agent.id == id).then(|| id.to_owned())),
        Err(error)
            if matches!(
                error.code.as_str(),
                "AGENT_NOT_FOUND" | "AGENT_RESOLUTION_FAILED"
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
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
    caller_agent_id: Option<String>,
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
        caller_agent_id,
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
    let branch = workspace
        .git_runtime
        .as_value()
        .and_then(|git| git.current_branch.as_value())
        .filter(|branch| !branch.is_empty())
        .map(|branch| format!(" ({branch})"))
        .unwrap_or_default();
    eprintln!(
        "Created workspace {} - {}{branch}",
        workspace.id, workspace.name
    );
    if let Some(reason) = payload.setup_skipped_reason.filter(|s| !s.is_empty()) {
        eprintln!("{reason}");
    }
    eprintln!(
        "Tip: pass --workspace <id> (or set PASEO_WORKSPACE_ID) to run in an existing workspace."
    );
    Ok((**workspace).clone())
}

pub async fn run(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (name, args) = matches
        .subcommand()
        .ok_or_else(|| CliError::unknown("unknown agent subcommand"))?;
    run_shortcut(name, args, global).await
}

pub async fn run_shortcut(
    name: &str,
    submatches: &clap::ArgMatches,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    match name {
        "ls" => list(submatches, global).await,
        "import" => import_agent(submatches, global).await,
        "run" => run_agent(submatches, global).await,
        "send" => send_message(submatches, global).await,
        "reload" => reload_agent(submatches, global).await,
        "stop" => stop_agent(submatches, global).await,
        "wait" => wait_agent(submatches, global).await,
        "open" => agent_manage::open(submatches, global).await,
        "archive" | "delete" | "detach" => agent_lifecycle::run(name, submatches, global).await,
        "inspect" | "mode" | "update" => agent_manage::run(name, submatches, global).await,
        "logs" | "attach" => agent_stream::run(name, submatches, global).await,
        _ => Err(CliError::unknown("unknown agent subcommand")),
    }
}

pub(super) async fn connect(global: &GlobalOptions) -> Result<DaemonClient, CliError> {
    connect_with_timeout(global, DEFAULT_REQUEST_TIMEOUT).await
}

async fn connect_with_timeout(
    global: &GlobalOptions,
    timeout: Duration,
) -> Result<DaemonClient, CliError> {
    connect_to(connection_target(global)?, timeout).await
}

fn connection_target(global: &GlobalOptions) -> Result<DaemonConnectionTarget, CliError> {
    resolve_connection_target(&select_daemon_target(global, false)?)
}

async fn connect_to(
    connection: DaemonConnectionTarget,
    timeout: Duration,
) -> Result<DaemonClient, CliError> {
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

fn parse_label_filters<'a>(
    labels: impl Iterator<Item = &'a str>,
) -> Result<BTreeMap<String, String>, CliError> {
    labels
        .map(|label| {
            let (key, value) = label
                .split_once('=')
                .filter(|(key, _)| !key.trim().is_empty())
                .ok_or_else(|| {
                    CliError::new("INVALID_LABEL", format!("Invalid label format: {label}"))
                        .with_details("Labels must include a non-empty key in key=value format")
                })?;
            Ok((key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn directory_filter(include_archived: bool) -> AgentDirectoryFilter {
    AgentDirectoryFilter {
        query: None,
        workspace_id: None,
        cwd: None,
        labels: None,
        project_keys: None,
        statuses: None,
        include_archived: include_archived.then_some(true),
        archived_only: None,
        exclude_subagents: None,
        requires_attention: None,
        thinking_option_id: OptionalNullable::Missing,
        include_internal: None,
        include_background: None,
    }
}

async fn fetch_directory(
    client: &mut DaemonClient,
    scope: Option<ActiveScope>,
    filter: Option<AgentDirectoryFilter>,
    page: Option<PageRequest>,
) -> Result<FetchAgentsResponsePayload, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
        request_id: request_id.clone(),
        scope,
        include_background: None,
        filter,
        order: None,
        sort: page.as_ref().map(|_| {
            vec![AgentSort {
                key: AgentSortKey::CreatedAt,
                direction: SortDirection::Desc,
            }]
        }),
        page,
        subscribe: None,
        sync: None,
    }));
    match client
        .request(message, &request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?
    {
        SessionOutboundMessage::FetchAgentsResponse { payload } => Ok(*payload),
        _ => Err(unexpected_response("fetch_agents_response")),
    }
}

fn supports_background(client: &DaemonClient) -> bool {
    crate::commands::supports(client, "backgroundWorkspaces")
}

async fn fetch_all_agents(
    client: &mut DaemonClient,
    scope: Option<ActiveScope>,
    filter: Option<AgentDirectoryFilter>,
) -> Result<Vec<AgentSnapshot>, CliError> {
    let mut agents = Vec::new();
    let mut cursor = None;
    loop {
        let page = PageRequest {
            limit: PageLimit::new(200).expect("valid page limit"),
            cursor,
        };
        let payload = fetch_directory(client, scope, filter.clone(), Some(page)).await?;
        agents.extend(payload.entries.into_iter().map(|entry| entry.agent));
        cursor = payload
            .page_info
            .next_cursor
            .as_option()
            .and_then(|next| paseo_protocol::NonEmptyString::new(next.clone()).ok());
        if cursor.is_none() {
            break;
        }
    }
    Ok(agents)
}

/// A short agent ID for every directory that agents ran in.
pub(super) async fn agents_by_directory(
    client: &mut DaemonClient,
) -> Result<HashMap<String, String>, CliError> {
    let mut agents = fetch_all_agents(client, None, Some(directory_filter(true))).await?;
    agents.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
    Ok(agents
        .into_iter()
        .map(|agent| (agent.cwd, agent.id.chars().take(7).collect()))
        .collect())
}

fn matches_thinking(requested: Option<&str>, effective: &OptionalNullable<String>) -> bool {
    requested.is_none_or(|id| effective.as_value().is_some_and(|value| value == id))
}

async fn list(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let all = matches.get_flag("all");
    let inclusive = all || matches.get_flag("background");
    let labels = parse_label_filters(
        matches
            .get_many::<String>("label")
            .into_iter()
            .flatten()
            .map(String::as_str),
    )?;
    let mut client = connect(global).await?;
    let thinking = matches.get_one::<String>("thinking").map(|id| id.trim());
    if thinking == Some("") {
        client.close().await;
        return Err(CliError::new(
            "LIST_AGENTS_FAILED",
            "Failed to list agents: [object Object]",
        ));
    }
    let filter =
        (inclusive || !labels.is_empty() || thinking.is_some()).then(|| AgentDirectoryFilter {
            include_background: inclusive.then_some(true),
            labels: (!labels.is_empty()).then(|| labels.clone()),
            thinking_option_id: thinking.map_or(OptionalNullable::Missing, |id| {
                OptionalNullable::Value(id.to_owned())
            }),
            ..directory_filter(all)
        });
    let scope = (!all && !matches.get_flag("global")).then_some(ActiveScope::Active);
    if inclusive && !supports_background(&client) {
        client.close().await;
        return Err(CliError::new(
            "LIST_AGENTS_FAILED",
            "Failed to list agents: Update the host to use background workspaces.",
        ));
    }
    let result = fetch_all_agents(&mut client, scope, filter).await;
    client.close().await;
    let mut agents = result.map_err(|error| {
        CliError::new(
            "LIST_AGENTS_FAILED",
            format!("Failed to list agents: {error}"),
        )
    })?;
    agents.retain(|agent| {
        (all || agent.archived_at.as_value().is_none())
            && matches_thinking(thinking, &agent.effective_thinking_option_id)
            && labels
                .iter()
                .all(|(key, value)| agent.labels.get(key) == Some(value))
    });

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
    let value = serde_json::Value::Array(items.iter().map(AgentListItem::to_json).collect());
    print_output(&value, QuietId::Field("shortId"), || {
        print_agent_table(&items, inclusive)
    })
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
    archived_at: OptionalNullable<String>,
    background_work: Option<paseo_protocol::AgentBackgroundWorkSummary>,
    waiting_on: Option<u64>,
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
            archived_at: agent.archived_at.clone(),
            background_work: agent.background_work.clone(),
            waiting_on: agent.waiting_on,
            background: agent.background == Some(true),
            labels: agent.labels.clone(),
            workspace_id: agent.workspace_id.clone(),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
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
            "background": self.background,
            "labels": self.labels,
            "workspaceId": self.workspace_id,
        });
        if !self.archived_at.is_missing() {
            value["archivedAt"] = serde_json::json!(self.archived_at);
        }
        if let Some(work) = &self.background_work {
            value["backgroundWork"] = serde_json::json!(work);
        }
        if let Some(count) = self.waiting_on {
            value["waitingOn"] = count.into();
        }
        value
    }
}

fn print_agent_table(items: &[AgentListItem], inclusive: bool) {
    if items.is_empty() {
        return;
    }
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            let mut row = vec![
                item.short_id.clone(),
                item.name.clone(),
                item.provider.clone(),
                item.thinking.clone(),
                item.status.clone(),
                item.cwd.clone(),
                item.created.clone(),
            ];
            if inclusive {
                row.push(if item.background { "yes" } else { "-" }.to_owned());
            }
            row
        })
        .collect();
    let mut columns = vec![
        ("AGENT ID", 12_usize),
        ("NAME", 20),
        ("PROVIDER", 15),
        ("THINKING", 12),
        ("STATUS", 10),
        ("CWD", 30),
        ("CREATED", 15),
    ];
    if inclusive {
        columns.push(("BACKGROUND", 10));
    }
    print_styled_table(&columns, &rows, TableStyle::AgentList);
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
fn is_same_or_descendant_path_lexical(base_path: &str, candidate_path: &str) -> bool {
    let normalize = |value: &str| -> String {
        // A backslash belongs to a file name on POSIX. A UNC path can start with `//`.
        let posix = value.starts_with('/') && !value.starts_with("//");
        let replaced = if posix {
            value.to_owned()
        } else {
            value.replace('\\', "/")
        };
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

pub(super) fn shorten_home_path(path: &str) -> String {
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
    last_message: Option<String>,
    status: WaitForFinishStatus,
    final_agent: Option<Box<AgentSnapshot>>,
    error: Option<String>,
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

/// Waits for the agent to finish its turn the way upstream's CLI does
/// (`DaemonClient.waitForFinish`): one `wait_for_finish_request`, whose reply says whether the
/// agent became idle, asked for a permission, failed, or did not finish within `timeout`. The
/// daemon decides when the turn that took the message is over, so a message steered into a
/// running turn finishes with that turn, and a create that reports `initializing` then `idle`
/// before its first turn does not end the wait.
async fn wait_for_finish(
    client: &mut DaemonClient,
    agent_id: &str,
    timeout: Option<Duration>,
    mut stash: VecDeque<SessionOutboundMessage>,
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
        let mut liveness = Liveness::new();
        loop {
            let message = match stash.pop_front() {
                Some(message) => message,
                None => client
                    .next_session_message_answering_live(Some(&request_id), &mut liveness)
                    .await
                    .map_err(crate::client::ClientError::into_cli_error)?,
            };
            if let SessionOutboundMessage::WaitForFinishResponse { payload } = &message
                && payload.request_id == request_id
            {
                return Ok::<WaitForFinishResponsePayload, CliError>((**payload).clone());
            }
        }
    };
    let reply = match timeout_ms {
        Some(ms) => {
            let deadline = Duration::from_millis(ms) + WAIT_REPLY_GRACE;
            tokio::time::timeout(deadline, receive)
                .await
                .map_err(|_| {
                    CliError::new(
                        "DAEMON_REQUEST_TIMEOUT",
                        format!(
                            "No response to wait_for_finish_request after {}ms",
                            deadline.as_millis()
                        ),
                    )
                })??
        }
        None => receive.await?,
    };
    Ok(FinishState {
        last_message: reply.last_message.into_option(),
        status: reply.status,
        final_agent: reply.final_agent.into_option(),
        error: reply.error.into_option(),
    })
}

/// Reads frames until the daemon answers the `agent.create` request `request_id`, keeping the
/// other frames in `stash`. Returns the created snapshot.
async fn admit_create(
    client: &mut DaemonClient,
    request_id: &str,
    stash: &mut VecDeque<SessionOutboundMessage>,
    liveness: &mut Liveness,
) -> Result<Box<AgentSnapshot>, CliError> {
    let receive = async {
        loop {
            let incoming = client
                .next_session_message_answering_live(Some(request_id), liveness)
                .await?;
            if let SessionOutboundMessage::AgentCreateResponse { payload } = &incoming
                && payload.request_id == request_id
            {
                return Ok::<SessionOutboundMessage, crate::client::ClientError>(incoming);
            }
            stash.push_back(incoming);
        }
    };
    let response = match create_response_deadline() {
        Some(deadline) => match tokio::time::timeout(deadline, receive).await {
            Ok(result) => result.map_err(crate::client::ClientError::into_cli_error)?,
            Err(_) => {
                return Err(CliError::new(
                    "DAEMON_REQUEST_TIMEOUT",
                    format!("daemon request {request_id} timed out"),
                ));
            }
        },
        None => receive
            .await
            .map_err(crate::client::ClientError::into_cli_error)?,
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

// ---------------------------------------------------------------------------
// agent run
// ---------------------------------------------------------------------------

fn option<'a>(matches: &'a clap::ArgMatches, id: &str) -> Option<&'a str> {
    matches.get_one::<String>(id).map(String::as_str)
}

fn repeated(matches: &clap::ArgMatches, id: &str) -> Vec<String> {
    matches
        .get_many::<String>(id)
        .into_iter()
        .flatten()
        .cloned()
        .collect()
}

fn image_base() -> Result<std::path::PathBuf, CliError> {
    std::env::current_dir()
        .map_err(|error| CliError::unknown(format!("Failed to resolve current directory: {error}")))
}

fn build_create_fields(
    matches: &clap::ArgMatches,
    cwd: String,
) -> Result<AgentCreateFields, CliError> {
    let prompt = matches
        .get_one::<String>("prompt")
        .map(String::as_str)
        .unwrap_or_default();
    if prompt.trim().is_empty() {
        return Err(CliError::new("MISSING_PROMPT", "A prompt is required"));
    }
    let (provider, model) =
        resolve_provider_model(option(matches, "provider"), option(matches, "model"))?;
    let provider = provider.as_deref().unwrap_or("claude");

    let title = matches
        .get_one::<String>("title")
        .or_else(|| matches.get_one::<String>("name"))
        .cloned();
    let mode = matches.get_one::<String>("mode").cloned();
    let thinking_option_id = validate_thinking(option(matches, "thinking"))?;
    let env = parse_key_values(&repeated(matches, "env"), KeyValueKind::Env)?;
    let labels = parse_key_values(&repeated(matches, "label"), KeyValueKind::Label)?;
    let images = read_run_images(&repeated(matches, "image"), &image_base()?)?;
    Ok(AgentCreateFields {
        detached: false,
        config: AgentSessionConfig {
            provider: provider.to_owned(),
            cwd,
            mode_id: mode,
            model,
            thinking_option_id,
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
        env: (!env.is_empty()).then_some(env),
        caller_agent_id: None,
        initial_prompt: Some(prompt.to_owned()),
        client_message_id: None,
        output_schema: None,
        images: (!images.is_empty()).then_some(images),
        auto_archive: None,
        internal: None,
        background: None,
        labels,
        metadata: None,
    })
}

fn import_command() -> Command {
    Command::new("import")
        .about("Import an existing provider session as a Paseo agent")
        .arg(
            Arg::new("id")
                .required(true)
                .help("Provider session/thread ID to import"),
        )
        .arg(
            Arg::new("provider")
                .long("provider")
                .required(true)
                .help("Agent provider id"),
        )
        .arg(
            Arg::new("cwd")
                .long("cwd")
                .value_name("path")
                .help("Working directory for providers that require it"),
        )
        .arg(
            Arg::new("label")
                .long("label")
                .value_name("key=value")
                .action(ArgAction::Append)
                .help("Add label(s) to the agent (can be used multiple times)"),
        )
}

async fn import_agent(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    const USAGE: &str = "Usage: paseo import --provider <provider> <id>";
    let session_id = option(matches, "id").unwrap_or_default().trim();
    if session_id.is_empty() {
        return Err(
            CliError::new("MISSING_SESSION_ID", "Session ID is required").with_details(USAGE),
        );
    }
    let provider = option(matches, "provider").unwrap_or_default().trim();
    if provider.is_empty() {
        return Err(CliError::new("MISSING_PROVIDER", "Provider is required").with_details(USAGE));
    }
    let cwd = match option(matches, "cwd").map(str::trim) {
        Some("") => {
            return Err(CliError::new("INVALID_CWD", "--cwd cannot be empty")
                .with_details("Provide a working directory path or omit --cwd"));
        }
        Some(path) => path.to_owned(),
        None => std::env::current_dir()
            .map_err(|e| CliError::unknown(e.to_string()))?
            .to_string_lossy()
            .into_owned(),
    };
    let mut labels = BTreeMap::new();
    for label in repeated(matches, "label") {
        let invalid = || CliError::new("INVALID_LABEL", format!("Invalid label format: {label}"));
        let (key, value) = label
            .split_once('=')
            .ok_or_else(|| invalid().with_details("Labels must be in key=value format"))?;
        if key.trim().is_empty() {
            return Err(
                invalid().with_details("Labels must include a non-empty key in key=value format")
            );
        }
        labels.insert(key.trim().to_owned(), value.to_owned());
    }
    let target = connection_target(global)?;
    let mut client = paseo_client::DaemonClient::connect(
        &target.listen,
        &target.client_home,
        DEFAULT_REQUEST_TIMEOUT,
        &crate::client::cli_identity(),
    )
    .await?;
    let result = client
        .import_agent_with_timeout(
            paseo_protocol::ImportAgentOptions {
                provider: Some(provider.to_owned()),
                session_id: Some(session_id.to_owned()),
                cwd: Some(cwd),
                labels: (!labels.is_empty()).then_some(labels),
                ..Default::default()
            },
            paseo_client::IMPORT_TIMEOUT,
        )
        .await;
    client.close().await;
    let agent = result.map_err(|error| match error {
        paseo_client::ClientError::Timeout { .. } => CliError::new(
            "DAEMON_REQUEST_TIMEOUT",
            format!(
                "No response to import_agent_request after {}ms",
                paseo_client::IMPORT_TIMEOUT.as_millis()
            ),
        ),
        paseo_client::ClientError::Closed { message }
        | paseo_client::ClientError::Connect { message } => {
            CliError::new("DAEMON_CONNECTION_LOST", message)
        }
        paseo_client::ClientError::Rpc { code: Some(_), .. } => CliError::from(error),
        _ => CliError::new(
            "AGENT_IMPORT_FAILED",
            format!("Failed to import agent: {error}"),
        ),
    })?;
    let status = if agent.status == AgentStatus::Running {
        "running"
    } else {
        "created"
    };
    print_run_result(
        &agent.id,
        status,
        &agent.provider,
        &agent.cwd,
        agent.title.as_option().map(String::as_str),
    )
}

async fn run_agent(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    if matches.get_flag("background") {
        eprintln!("Warning: --background (-d) is deprecated. Use --no-wait instead.");
    }
    let no_wait =
        matches.get_flag("no-wait") || matches.get_flag("background") || matches.get_flag("detach");
    let timeout = parse_timeout_option(
        option(matches, "wait-timeout").or(option(matches, "timeout")),
        "Invalid wait timeout value",
    )?;
    let target = select_daemon_target(global, false)?;
    let cwd = match (matches.get_one::<String>("cwd"), &target) {
        (None, _) => resolve_path_string("."),
        (Some(path), DaemonTarget::Instance { .. }) => resolve_path_string(&expand_user_path(path)),
        (Some(path), DaemonTarget::Endpoint { .. }) => resolve_caller_path(path, &target),
    };
    let workspace_source = run_workspace_source(matches, &cwd)?;
    let mut fields = build_create_fields(matches, cwd)?;
    let structured = option(matches, "output-schema")
        .map(|source| output_schema::prepare(source, no_wait, &mut fields))
        .transpose()?;
    let mut client =
        connect_to(resolve_connection_target(&target)?, DEFAULT_REQUEST_TIMEOUT).await?;
    fields.caller_agent_id = run_caller(&mut client).await?;
    let ambient = std::env::var("PASEO_WORKSPACE_ID").ok();
    let existing = option(matches, "workspace")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            ambient
                .as_deref()
                .filter(|_| fields.caller_agent_id.is_none())
                .map(str::trim)
                .filter(|id| !id.is_empty())
        });
    let workspace = if let Some(source) = workspace_source {
        create_run_workspace(&mut client, source, fields.caller_agent_id.clone())
            .await
            .map(Some)
    } else if let Some(id) = existing {
        existing_run_workspace(&mut client, id)
            .await
            .map(|workspace| {
                eprintln!("Using workspace {id}");
                Some(workspace)
            })
    } else if fields.caller_agent_id.is_some() {
        Ok(None)
    } else {
        create_run_workspace(&mut client, local_run_source(&fields.config.cwd), None)
            .await
            .map(Some)
    };
    let workspace_id = match workspace {
        Ok(Some(workspace)) => {
            fields.config.cwd = workspace.workspace_directory;
            Some(workspace.id)
        }
        Ok(None) => None,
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
        fields,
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
        return print_run_result(
            &agent_uuid,
            status,
            &provider,
            &agent_cwd,
            resolved_title.as_deref(),
        );
    }
    client
        .send(create_message)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let mut stash = VecDeque::new();
    let result = async {
        let mut liveness = Liveness::new();
        let created = admit_create(&mut client, &request_id, &mut stash, &mut liveness).await?;
        let state = if structured.is_none() && created.status == AgentStatus::Error {
            FinishState {
                last_message: None,
                status: WaitForFinishStatus::Error,
                final_agent: None,
                error: Some(
                    created
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "Agent finished with error".to_owned()),
                ),
            }
        } else {
            wait_for_finish(&mut client, &agent_uuid, timeout, stash).await?
        };
        if let Some(schema) = structured {
            let value = schema
                .finish(&mut client, &agent_uuid, timeout, state)
                .await?;
            let options = crate::output::output_options();
            if options.structured() && !options.quiet {
                return crate::output::print_json(&value);
            }
            return print_run_result(
                &agent_uuid,
                "completed",
                &created.provider,
                &created.cwd,
                created.title.as_option().map(String::as_str),
            );
        }
        print_finished_run(&agent_uuid, &created, state)
    }
    .await;
    client.close().await;
    result
}

fn print_finished_run(
    agent_uuid: &str,
    created: &AgentSnapshot,
    state: FinishState,
) -> Result<(), CliError> {
    let resolved_title = run_title(created, state.final_agent.as_deref());
    let status = match state.status {
        WaitForFinishStatus::Idle => "completed",
        WaitForFinishStatus::Permission => "permission",
        WaitForFinishStatus::Error => "error",
        WaitForFinishStatus::Timeout => "timeout",
    };
    let snapshot = state.final_agent.as_deref().unwrap_or(created);
    print_run_result(
        agent_uuid,
        status,
        &snapshot.provider,
        &snapshot.cwd,
        resolved_title,
    )
}

fn run_json(
    agent_id: &str,
    status: &str,
    provider: &str,
    cwd: &str,
    title: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "agentId": agent_id,
        "status": status,
        "provider": provider,
        "cwd": cwd,
        "title": title,
    })
}

fn print_run_result(
    agent_id: &str,
    status: &str,
    provider: &str,
    cwd: &str,
    title: Option<&str>,
) -> Result<(), CliError> {
    let value = run_json(agent_id, status, provider, cwd, title);
    print_output(&value, QuietId::Field("agentId"), || {
        print_table(
            &[
                ("AGENT ID", 12_usize),
                ("STATUS", 10),
                ("PROVIDER", 10),
                ("CWD", 30),
                ("TITLE", 20),
            ],
            &[vec![
                agent_id.to_owned(),
                status.to_owned(),
                provider.to_owned(),
                cwd.to_owned(),
                title.unwrap_or_default().to_owned(),
            ]],
        );
    })
}

// ---------------------------------------------------------------------------
// agent send
// ---------------------------------------------------------------------------

fn resolve_send_prompt(matches: &clap::ArgMatches) -> Result<String, CliError> {
    let nonblank = |id| option(matches, id).filter(|s| !s.trim().is_empty());
    let positional = nonblank("prompt");
    let inline = nonblank("inline-prompt");
    let file = nonblank("prompt-file").map(str::trim);
    if [positional, inline, file].into_iter().flatten().count() > 1 {
        return Err(CliError::new(
            "CONFLICTING_PROMPT_INPUT",
            "Provide exactly one of prompt argument, --prompt, or --prompt-file",
        ));
    }
    if let Some(prompt) = positional.or(inline) {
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
        return Ok(contents);
    }
    Err(CliError::new("MISSING_PROMPT", "A prompt is required"))
}

fn build_send_request(
    matches: &clap::ArgMatches,
    agent_id: String,
) -> Result<SendAgentMessageRequestPayload, CliError> {
    let text = resolve_send_prompt(matches)?;
    let images = read_send_images(&repeated(matches, "image"), &image_base()?)?;
    let active_turn_behavior = option(matches, "behavior").map(|value| match value {
        "queue" => AgentActiveTurnBehavior::Queue,
        "interrupt" => AgentActiveTurnBehavior::Interrupt,
        "steer" => AgentActiveTurnBehavior::Steer,
        _ => unreachable!("validated by clap"),
    });
    Ok(SendAgentMessageRequestPayload {
        request_id: new_request_id(),
        agent_id,
        text,
        source_agent_id: std::env::var("PASEO_AGENT_ID")
            .ok()
            .and_then(|value| paseo_protocol::NonEmptyString::new(value.trim().to_owned()).ok()),
        source_agent_server_id: None,
        session_mode: None,
        message_id: Some(uuid::Uuid::new_v4().to_string()),
        active_turn_behavior,
        images: (!images.is_empty()).then_some(images),
        attachments: None,
    })
}

async fn send_turn(
    client: &mut DaemonClient,
    request: SendAgentMessageRequestPayload,
) -> Result<Box<paseo_protocol::SendAgentMessageResponsePayload>, CliError> {
    let request_id = request.request_id.clone();
    let response = client
        .request_with_timeout(
            SessionInboundMessage::SendAgentMessage(Box::new(request)),
            &request_id,
            Duration::from_secs(150),
        )
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::SendAgentMessageResponse { payload } = response else {
        return Err(unexpected_response("send_agent_message_response"));
    };
    if let Some(error) = payload.error.as_option() {
        return Err(send_failure(error, payload.error_code.as_deref()));
    }
    if !payload.accepted {
        return Err(CliError::new(
            "SEND_FAILED",
            "The daemon did not accept the message",
        ));
    }
    Ok(payload)
}

async fn send_message(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let identifier = matches
        .get_one::<String>("id")
        .map(String::as_str)
        .unwrap_or_default();
    if identifier.trim().is_empty() {
        return Err(CliError::new("MISSING_AGENT_ID", "Agent ID is required"));
    }
    let mut request = build_send_request(matches, identifier.to_owned())?;
    let no_wait = matches.get_flag("no-wait");
    let timeout = parse_timeout_option(option(matches, "timeout"), "Invalid timeout value")?
        .or(Some(SEND_DEFAULT_WAIT_TIMEOUT));
    let mut client = connect(global).await?;
    if request.source_agent_id.is_some()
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
    let agent_id = agent.id;
    request.agent_id = agent_id.clone();
    let payload = match send_turn(&mut client, request).await {
        Ok(payload) => payload,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };

    if no_wait {
        let (status, message) = match payload.delivery_status {
            Some(paseo_protocol::QueuedDeliveryStatus::Queued) => (
                "queued",
                payload
                    .guidance
                    .as_deref()
                    .unwrap_or("Message queued for delivery after the current turn ends"),
            ),
            None => ("sent", "Message sent, not waiting for completion"),
        };
        client.close().await;
        print_status_result(
            identifier,
            &agent_id,
            status,
            &Utf16Text::from(message),
            payload.active_turn_behavior,
        )?;
        return Ok(());
    }

    // As upstream's `paseo send`: the daemon reports when the agent is done with the message,
    // whether it started a turn, was steered into the running one, or was queued behind it.
    let state = wait_for_finish(&mut client, &agent_id, timeout, VecDeque::new()).await;
    client.close().await;
    let state = state?;

    let (status, message) = match state.status {
        WaitForFinishStatus::Idle => (
            "completed",
            "Agent completed processing the message".to_owned(),
        ),
        WaitForFinishStatus::Permission => {
            ("permission", "Agent is waiting for permission".to_owned())
        }
        WaitForFinishStatus::Error => ("error", state.error_message()),
        WaitForFinishStatus::Timeout => (
            "timeout",
            "Timed out waiting for agent to finish".to_owned(),
        ),
    };
    let final_id = state
        .final_agent
        .as_ref()
        .map_or(identifier, |agent| agent.id.as_str());
    print_status_result(final_id, final_id, status, &Utf16Text::from(message), None)
}

fn status_row(agent_id: &str, status: &str, message: &str) -> Vec<String> {
    vec![agent_id.to_owned(), status.to_owned(), message.to_owned()]
}

fn print_status_result(
    agent_id: &str,
    table_id: &str,
    status: &str,
    message: &Utf16Text,
    behavior: Option<AgentActiveTurnBehavior>,
) -> Result<(), CliError> {
    let options = output_options();
    if options.format == OutputFormat::Json && !options.quiet {
        println!(
            "{}",
            render_status_json(agent_id, status, message, behavior)
        );
        return Ok(());
    }
    if options.format == OutputFormat::Yaml && !options.quiet {
        print!(
            "{}",
            render_status_yaml(agent_id, status, message, behavior)?
        );
        return Ok(());
    }
    let message = message.lossy();
    let mut value = serde_json::json!({"agentId":agent_id,"status":status});
    if let Some(behavior) = behavior {
        value["activeTurnBehavior"] = serde_json::json!(behavior);
    }
    value["message"] = message.into();
    print_output(&value, QuietId::Field("agentId"), || {
        print_table(
            &[("AGENT ID", 12_usize), ("STATUS", 12), ("MESSAGE", 40)],
            &[status_row(table_id, status, message)],
        );
    })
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
        return Err(CliError::new("MISSING_AGENT_ID", "Agent ID is required")
            .with_details("Usage: paseo agent reload <id-or-name>"));
    }

    let mut client = connect_with_timeout(global, Duration::from_secs(60))
        .await
        .map_err(reload_failed)?;
    let result = async {
        let agent = agent_lifecycle::resolve_entry(&mut client, identifier)
            .await
            .map_err(reload_failed)?
            .ok_or_else(|| {
                CliError::new("AGENT_NOT_FOUND", format!("Agent not found: {identifier}"))
                    .with_details("Use \"paseo ls\" to list available agents")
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
    print_output(&reload_json(&refreshed), QuietId::Field("agentId"), || {
        print_table(
            &[("AGENT ID", 12), ("STATUS", 12), ("TIMELINE", 10)],
            &[reload_row(&refreshed)],
        );
    })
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

async fn cancel_agent(client: &mut DaemonClient, id: &str) -> Result<(), CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::CancelAgent {
        request_id: Some(request_id.clone()),
        agent_id: id.to_owned(),
    };
    let response = client
        .request(message, &request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::CancelAgentResponse { payload } = response else {
        return Err(unexpected_response("cancel_agent_response"));
    };
    if let OptionalNullable::Value(error) = payload.error {
        return Err(CliError::new("STOP_AGENT_FAILED", error));
    }
    Ok(())
}

async fn stop_targets(
    client: &mut DaemonClient,
    selection: &Selection<'_>,
) -> Result<Vec<AgentSnapshot>, CliError> {
    if let Selection::Id(id) = selection {
        return resolve_agent(client, id).await.map(|agent| vec![agent]);
    }
    let filter = AgentDirectoryFilter {
        include_background: supports_background(client).then_some(true),
        ..directory_filter(true)
    };
    Ok(fetch_all_agents(client, None, Some(filter))
        .await?
        .into_iter()
        .filter(|agent| agent.archived_at.as_value().is_none() && selection.covers(agent))
        .collect())
}

async fn stop_agent(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let selection = agent_lifecycle::selection("stop", matches)?;
    let mut client = connect(global).await?;
    let agents = match stop_targets(&mut client, &selection).await {
        Ok(agents) => agents,
        Err(error) => {
            client.close().await;
            return Err(match (error.code.as_str(), selection) {
                ("AGENT_NOT_FOUND", Selection::Id(id)) => {
                    CliError::new("AGENT_NOT_FOUND", format!("No agent found matching: {id}"))
                        .with_details("Use `paseo ls` to list available agents")
                }
                _ => CliError::new(
                    "STOP_AGENT_FAILED",
                    format!("Failed to stop agent(s): {error}"),
                ),
            });
        }
    };
    let mut stopped = Vec::new();
    for agent in agents
        .into_iter()
        .filter(|agent| agent.status == AgentStatus::Running)
    {
        match cancel_agent(&mut client, &agent.id).await {
            Ok(()) => stopped.push(agent.id),
            Err(error) => eprintln!(
                "Warning: Failed to stop agent {}: {error}",
                agent.id.chars().take(7).collect::<String>()
            ),
        }
    }
    client.close().await;

    let value = serde_json::json!({
        "stoppedCount": stopped.len(),
        "agentIds": stopped,
    });
    print_output(&value, QuietId::Fields("agentIds"), || {
        let count = stopped.len().to_string();
        print_table(&[("INTERRUPTED", 10_usize)], &[vec![count]]);
    })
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
    let timeout = parse_timeout_option(option(matches, "timeout"), "Invalid timeout value")?;
    let mut client = connect(global).await?;
    let result = wait_agent_inner(&mut client, identifier, timeout).await;
    client.close().await;
    let (agent_id, status, message) = result?;
    print_status_result(&agent_id, &agent_id, status, &message, None)
}

fn wait_failed(error: CliError) -> CliError {
    CliError::new(
        "WAIT_FAILED",
        format!("Failed to wait for agent: {}", error.message),
    )
}

async fn wait_agent_inner(
    client: &mut DaemonClient,
    identifier: &str,
    timeout: Option<Duration>,
) -> Result<(String, &'static str, Utf16Text), CliError> {
    let state = wait_for_finish(client, identifier, timeout, VecDeque::new())
        .await
        .map_err(wait_failed)?;
    let id = state
        .final_agent
        .as_ref()
        .map_or(identifier, |agent| agent.id.as_str());
    let (status, message) = match state.status {
        WaitForFinishStatus::Idle => ("idle", Utf16Text::from("Agent is idle.")),
        WaitForFinishStatus::Timeout => (
            "timeout",
            Utf16Text::from(wait_timeout_message(id, timeout)),
        ),
        WaitForFinishStatus::Permission => (
            "permission",
            Utf16Text::from(permission_message(
                state
                    .pending_permission()
                    .map(permission_kind_name)
                    .as_deref(),
            )),
        ),
        WaitForFinishStatus::Error if state.final_agent.is_none() => {
            return Err(
                CliError::new("AGENT_NOT_FOUND", format!("Agent not found: {id}"))
                    .with_details("Use `paseo ls` to list available agents"),
            );
        }
        WaitForFinishStatus::Error => ("error", Utf16Text::from(state.error_message())),
    };
    let message = if matches!(
        state.status,
        WaitForFinishStatus::Idle | WaitForFinishStatus::Timeout
    ) {
        append_activity(message.lossy(), recent_activity(client, id).await.as_ref())
    } else {
        message
    };
    Ok((id.to_owned(), status, message))
}

async fn recent_activity(client: &mut DaemonClient, id: &str) -> Option<Utf16Text> {
    let page = projected_page(client, id, None, 0, Duration::from_secs(2))
        .await
        .ok()?;
    Some(format_recent_activity(page.entries))
}

async fn projected_page(
    client: &mut DaemonClient,
    id: &str,
    cursor: Option<paseo_protocol::AgentTimelineCursor>,
    limit: u64,
    timeout: Duration,
) -> Result<Box<paseo_protocol::FetchAgentTimelineResponsePayload>, CliError> {
    let request_id = new_request_id();
    let request =
        SessionInboundMessage::FetchAgentTimeline(Box::new(FetchAgentTimelineRequestPayload {
            request_id: request_id.clone(),
            agent_id: id.to_owned(),
            direction: Some(if cursor.is_some() {
                AgentTimelineDirection::Before
            } else {
                AgentTimelineDirection::Tail
            }),
            projection: Some(AgentTimelineProjection::Projected),
            limit: Some(limit),
            cursor,
            merge_window: None,
            whole_turns: None,
        }));
    let response = client
        .request_with_timeout(request, &request_id, timeout)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::FetchAgentTimelineResponse { payload } = response else {
        return Err(unexpected_response("fetch_agent_timeline_response"));
    };
    if let Some(error) = payload.error.as_option() {
        return Err(CliError::unknown(error.clone()));
    }
    Ok(payload)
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
    fn list_rechecks_effective_thinking_id() {
        let high = OptionalNullable::Value("high".to_owned());
        assert!(matches_thinking(Some("high"), &high));
        assert!(!matches_thinking(Some("High"), &high));
        assert!(!matches_thinking(Some("auto"), &OptionalNullable::Missing));
        assert!(!matches_thinking(Some("low"), &OptionalNullable::Null));
        assert!(matches_thinking(None, &OptionalNullable::Missing));
    }

    #[test]
    fn list_labels_preserve_values_and_overwrite_duplicates() {
        let labels = parse_label_filters(["a=b", "a=c=d", " key ="].into_iter()).unwrap();
        assert_eq!(labels["a"], "c=d");
        assert_eq!(labels[" key "], "");
        for bad in ["missing", "=value", "  =value"] {
            assert_eq!(
                parse_label_filters([bad].into_iter()).unwrap_err().code,
                "INVALID_LABEL"
            );
        }
    }

    #[test]
    fn send_and_wait_table_keeps_full_agent_id() {
        let id = "12345678-1234-1234-1234-123456789abc";
        assert_eq!(status_row(id, "idle", "done"), [id, "idle", "done"]);
    }

    #[test]
    fn negative_timeouts_reach_duration_parser() {
        for (command, args, key) in [
            (
                run_command(),
                &["run", "hi", "--wait-timeout"][..],
                "wait-timeout",
            ),
            (run_command(), &["run", "hi", "--timeout"], "timeout"),
            (
                send_command(),
                &["send", "id", "hi", "--timeout"],
                "timeout",
            ),
            (wait_command(), &["wait", "id", "--timeout"], "timeout"),
        ] {
            let matches = command
                .try_get_matches_from(args.iter().copied().chain(["-1"]))
                .unwrap();
            assert_eq!(
                parse_timeout_option(option(&matches, key), "invalid"),
                Err(CliError::new("INVALID_TIMEOUT", "invalid").with_details(
                    "Invalid duration format: -1. Use formats like: 5m, 30s, 1h, 2h30m, 1d"
                ))
            );
        }
    }

    #[test]
    fn run_options_build_create_fields() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("file.png");
        std::fs::write(&image, b"abc").unwrap();
        let path = image.to_str().unwrap();
        let m = run_command()
            .try_get_matches_from([
                "run",
                "hi",
                "--provider",
                "claude/a",
                "--model",
                " a ",
                "--thinking",
                " high ",
                "--name",
                "legacy",
                "--env",
                "A=1",
                "--env",
                "A=x=y",
                "--label",
                "team=a",
                "--label",
                "b=c",
                "--image",
                path,
                "--image",
                path,
                "--workspace",
                "id",
                "--wait-timeout",
                "1h2m",
                "--timeout",
                "1",
                "-d",
                "--detach",
            ])
            .unwrap();
        assert!(m.get_flag("background") && m.get_flag("detach"));
        assert_eq!(option(&m, "workspace"), Some("id"));
        assert_eq!(option(&m, "wait-timeout"), Some("1h2m"));
        let v = serde_json::to_value(build_create_fields(&m, "/repo".into()).unwrap()).unwrap();
        assert_eq!(v["config"]["model"], "a");
        assert_eq!(v["config"]["thinkingOptionId"], "high");
        assert_eq!(v["config"]["title"], "legacy");
        assert_eq!(v["env"]["A"], "x=y");
        assert_eq!(v["labels"], serde_json::json!({"team":"a","b":"c"}));
        assert_eq!(v["images"][0]["mimeType"], "image/png");
        assert_eq!(v["images"][1]["data"], "YWJj");
    }

    #[test]
    fn workspace_conflicts_and_legacy_slug() {
        for pair in [
            ["--workspace", "id", "--new-workspace", "local"],
            ["--workspace", "id", "--worktree", "foo"],
            ["--new-workspace", "worktree", "--worktree", "foo"],
        ] {
            let m = run_command()
                .try_get_matches_from(["run", "hi"].into_iter().chain(pair))
                .unwrap();
            assert_eq!(
                run_workspace_source(&m, "/repo").unwrap_err().code,
                "INVALID_OPTIONS"
            );
        }
        for (args, slug) in [(&[][..], "foo"), (&["--worktree-slug", "bar"][..], "bar")] {
            let m = run_command()
                .try_get_matches_from(
                    ["run", "hi", "--worktree", "foo"]
                        .into_iter()
                        .chain(args.iter().copied()),
                )
                .unwrap();
            let v = serde_json::to_value(run_workspace_source(&m, "/repo").unwrap()).unwrap();
            assert_eq!(v["worktreeSlug"], slug);
        }
    }

    #[test]
    fn send_options_build_request() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("file.webp");
        std::fs::write(&image, b"abc").unwrap();
        let path = image.to_str().unwrap();
        for behavior in ["queue", "steer", "interrupt"] {
            let m = send_command()
                .try_get_matches_from([
                    "send",
                    "id",
                    " ",
                    "--prompt",
                    " hi ",
                    "--behavior",
                    behavior,
                    "--image",
                    path,
                    "--image",
                    path,
                    "--timeout",
                    "3m",
                ])
                .unwrap();
            let v = serde_json::to_value(build_send_request(&m, "id".into()).unwrap()).unwrap();
            assert_eq!(v["text"], " hi ");
            assert_eq!(v["activeTurnBehavior"], behavior);
            assert_eq!(v["images"][1]["mimeType"], "image/webp");
            assert_eq!(
                uuid::Uuid::parse_str(v["messageId"].as_str().unwrap())
                    .unwrap()
                    .get_version_num(),
                4
            );
            assert_ne!(v["requestId"], v["messageId"]);
        }
        assert!(
            send_command()
                .try_get_matches_from(["send", "id", "hi", "--behavior", "Queue"])
                .is_err()
        );
    }

    #[test]
    fn send_requires_one_nonblank_prompt_source() {
        for (args, code) in [
            (&["--image", "x"][..], "MISSING_PROMPT"),
            (&["hi", "--prompt", "x"][..], "CONFLICTING_PROMPT_INPUT"),
            (
                &["--prompt", "x", "--prompt-file", "file"][..],
                "CONFLICTING_PROMPT_INPUT",
            ),
        ] {
            let m = send_command()
                .try_get_matches_from(["send", "id"].into_iter().chain(args.iter().copied()))
                .unwrap();
            assert_eq!(resolve_send_prompt(&m).unwrap_err().code, code);
        }
    }

    #[test]
    fn shortcuts_parse_like_agent_subcommands() {
        for args in [
            &["ls", "-g"][..],
            &["run", "--provider", "claude", "hi"],
            &["send", "abc", "hi"],
            &["stop", "abc"],
            &["wait", "abc", "--timeout", "5"],
        ] {
            let parse = |prefix: &[&str]| {
                crate::commands::root_command()
                    .try_get_matches_from(prefix.iter().chain(args).copied())
                    .unwrap()
            };
            let direct = parse(&["paseo-rs"]);
            let nested = parse(&["paseo-rs", "agent"]);
            assert_eq!(
                direct.subcommand(),
                nested.subcommand_matches("agent").unwrap().subcommand()
            );
        }
    }

    #[test]
    fn run_json_preserves_key_order() {
        let value = run_json("abc", "completed", "claude", "/repo", None);
        assert_eq!(
            value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["agentId", "status", "provider", "cwd", "title"]
        );
        assert!(value["title"].is_null());
    }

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
                    .with_details("Usage: paseo agent reload <id-or-name>")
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

    #[tokio::test]
    async fn admit_create_fails_when_the_daemon_stops_answering_pings() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::time::timeout;
        use tokio_tungstenite::tungstenite::Message;

        const SERVER_INFO: &str =
            include_str!("../../../../tests/fixtures/protocol/server_info_session.json");
        const LIMIT: Duration = Duration::from_secs(5);
        const INTERVAL: Duration = Duration::from_millis(10);
        const DEADLINE: Duration = Duration::from_millis(80);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            stream.set_nodelay(true).unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            socket.send(Message::text(SERVER_INFO)).await.unwrap();
            let mut probes = 0;
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                assert_eq!(text.as_str(), r#"{"type":"ping"}"#);
                probes += 1;
            }
            probes
        });
        let home = tempfile::tempdir().unwrap();
        let mut client = DaemonClient::connect(&listen, home.path(), LIMIT)
            .await
            .unwrap();
        let mut liveness = Liveness::with_timings(INTERVAL, DEADLINE, 2);
        let mut stash = VecDeque::new();
        let error = timeout(
            LIMIT,
            admit_create(&mut client, "create", &mut stash, &mut liveness),
        )
        .await
        .expect("heartbeat stalled")
        .unwrap_err();
        assert_eq!(error.code, "DAEMON_CONNECTION_LOST");
        assert_eq!(error.message, "Liveness check timed out (80ms)");
        client.close().await;
        assert_eq!(server.await.unwrap(), 2);
    }
}
