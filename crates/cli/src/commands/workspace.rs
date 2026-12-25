use clap::{Arg, ArgAction, Command};
use paseo_core::paths::{looks_like_definite_windows_path, resolve_path_string};
use paseo_protocol::{
    ChangeRequestCheckoutSource, ChangeRequestKindLiteral, FetchWorkspacesRequestPayload,
    NonEmptyString, PageLimit, SessionInboundMessage, SessionOutboundMessage,
    WorkspaceCreateRequestPayload, WorkspaceCreateSource, WorkspaceDescriptor, WorkspaceKind,
    WorkspacePageRequest, WorktreeAction,
};

use crate::client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::commands::daemon_request;
use crate::home::{
    DaemonTarget, GlobalOptions, expand_user_path, resolve_connection_target, select_daemon_target,
};
use crate::output::{CliError, QuietId, print_output, print_table};

pub fn command() -> Command {
    Command::new("workspace")
        .about("Manage workspaces")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("create")
                .about("Create a workspace")
                .arg(Arg::new("path").index(1).required(false))
                .arg(
                    Arg::new("path-option")
                        .long("path")
                        .value_name("path")
                        .help("Directory for the workspace (default: current directory)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("isolation")
                        .long("isolation")
                        .value_name("local|worktree|managed")
                        .help("Workspace isolation (default: managed; required with a path, project, or worktree options)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("project")
                        .long("project")
                        .value_name("id")
                        .help("Attach the workspace to an existing project id")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("title")
                        .long("title")
                        .value_name("title")
                        .help("Assign a title to the workspace")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("mode")
                        .long("mode")
                        .value_name("mode")
                        .help(
                            "Worktree mode: branch-off, checkout-branch, or checkout-pr (default: branch-off)",
                        )
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("worktree-slug")
                        .long("worktree-slug")
                        .value_name("slug")
                        .help("Managed worktree path slug")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("new-branch")
                        .long("new-branch")
                        .value_name("name")
                        .help("New branch name (--mode branch-off)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("base")
                        .long("base")
                        .value_name("ref")
                        .help("Base ref (--mode branch-off). A bare branch resolves remote-first; use refs/heads/<name> for local commits")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("branch")
                        .long("branch")
                        .value_name("name")
                        .help("Existing branch (--mode checkout-branch)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("pr-number")
                        .long("pr-number")
                        .value_name("n")
                        .help("Pull request or change request number (--mode checkout-pr)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("forge")
                        .long("forge")
                        .value_name("forge")
                        .help("Forge for --mode checkout-pr (default: source checkout)")
                        .num_args(1)
                        .action(ArgAction::Set),
                )
                .arg(
                    Arg::new("background")
                        .long("background")
                        .help("Create the workspace in the background")
                        .action(ArgAction::SetTrue)
                        .conflicts_with("no-background"),
                )
                .arg(
                    Arg::new("no-background")
                        .long("no-background")
                        .help("Create the workspace in the foreground")
                        .action(ArgAction::SetTrue),
                ),
        )
        .subcommand(
            Command::new("archive")
                .about("Archive a workspace, unless that would lose or interrupt something")
                .arg(Arg::new("workspace-id").required(true).help("Workspace id"))
                .arg(
                    Arg::new("force")
                        .long("force")
                        .help("Archive even if checks warn, for example about uncommitted changes")
                        .action(ArgAction::SetTrue),
                ),
        )
        .subcommand(
            Command::new("rename")
                .about("Set a workspace title")
                .arg(Arg::new("workspace-id").required(true))
                .arg(Arg::new("title"))
                .arg(Arg::new("reset").long("reset").help("Clear the title and use the derived name").action(ArgAction::SetTrue)),
        )
        .subcommand(
            Command::new("setup")
                .about("Allow and run setup for a workspace")
                .arg(Arg::new("workspace-id").required(true).help("Workspace id")),
        )
        .subcommand(
            Command::new("ls").about("List workspaces").arg(
                Arg::new("background")
                    .long("background")
                    .help("Include background workspaces")
                    .action(ArgAction::SetTrue),
            ),
        )
}

pub async fn run(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("create", submatches)) => create(submatches, global).await,
        Some(("archive", submatches)) => archive(submatches, global).await,
        Some(("rename", submatches)) => rename(submatches, global).await,
        Some(("setup", submatches)) => setup(submatches, global).await,
        Some(("ls", submatches)) => list(submatches, global).await,
        _ => Err(CliError::unknown("unknown workspace subcommand")),
    }
}

async fn setup(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let workspace_id = matches
        .get_one::<String>("workspace-id")
        .expect("required workspace id");
    let mut client = crate::commands::connect(global).await?;
    let result = async {
        if !crate::commands::supports(&client, "workspaceSetupRun") {
            return Err(CliError::new(
                "DAEMON_UPDATE_REQUIRED",
                "Update the host to run workspace setup.",
            ));
        }
        let request_id = new_request_id();
        let message = paseo_client::workspace_setup_run_request(&request_id, workspace_id);
        client.request(message, &request_id).await.map_err(|error| {
            CliError::new("WORKSPACE_SETUP_FAILED", error.into_cli_error().message)
        })
    }
    .await;
    client.close().await;
    let SessionOutboundMessage::WorkspaceSetupRunResponse { payload } = result? else {
        return Err(unexpected_response("workspace.setup.run.response"));
    };
    if let Some(error) = payload.error.as_option().filter(|text| !text.is_empty()) {
        return Err(CliError::new("WORKSPACE_SETUP_FAILED", error.clone()));
    }
    let status = if payload.started {
        "started"
    } else {
        "already_allowed"
    };
    print_output(
        &serde_json::json!({"workspaceId": workspace_id, "status": status}),
        QuietId::Field("workspaceId"),
        || {
            print_table(
                &[("WORKSPACE ID", 20), ("STATUS", 18)],
                &[vec![workspace_id.clone(), status.to_owned()]],
            );
        },
    )
}

fn archive_blocked_message(warnings: &[paseo_protocol::WorkspaceArchiveWarning]) -> String {
    let mut message = "Archive blocked:".to_owned();
    for warning in warnings {
        message.push_str("\n  - ");
        if let Some(plugin) = &warning.plugin {
            message.push_str(&plugin.name);
            message.push_str(": ");
        }
        message.push_str(&warning.message);
    }
    message.push_str("\nNothing was changed. Re-run with --force to archive anyway.");
    message
}

async fn archive(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let workspace_id = matches
        .get_one::<String>("workspace-id")
        .expect("required workspace id");
    let request_id = new_request_id();
    let message = paseo_client::archive_workspace_request(
        &request_id,
        workspace_id,
        matches.get_flag("force"),
    );
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::ArchiveWorkspaceResponse { payload } = response else {
        return Err(unexpected_response("archive_workspace_response"));
    };
    if let Some(warnings) = payload.warnings.as_ref().filter(|w| !w.is_empty()) {
        return Err(CliError::new(
            "WORKSPACE_ARCHIVE_BLOCKED",
            archive_blocked_message(warnings),
        ));
    }
    if let Some(error) = payload.error.as_option().filter(|s| !s.is_empty()) {
        return Err(CliError::new("WORKSPACE_ARCHIVE_FAILED", error.clone()));
    }
    let Some(at) = payload.archived_at.as_option().filter(|s| !s.is_empty()) else {
        return Err(CliError::new(
            "WORKSPACE_ARCHIVE_FAILED",
            "Workspace archive did not return an archive timestamp",
        ));
    };
    let mut value = serde_json::json!({
        "workspaceId": workspace_id,
        "status": "archived",
        "archivedAt": at,
    });
    if let Some(removed) = payload.removed_directory {
        value["removedDirectory"] = removed.into();
    }
    let retained = payload.directory_left_behind.as_ref();
    if let Some(directory) = retained {
        value["directoryLeftBehind"] = serde_json::json!(directory);
    }
    print_output(&value, QuietId::Field("workspaceId"), || {
        print_table(
            &[
                ("WORKSPACE ID", 20),
                ("STATUS", 10),
                ("ARCHIVED AT", 26),
                ("RETAINED PATH", 0),
                ("REASON", 0),
            ],
            &[vec![
                workspace_id.clone(),
                "archived".to_owned(),
                at.clone(),
                retained.map(|d| d.path.clone()).unwrap_or_default(),
                retained.map(|d| d.reason.clone()).unwrap_or_default(),
            ]],
        );
    })
}

async fn rename(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let workspace_id = matches
        .get_one::<String>("workspace-id")
        .expect("required workspace id");
    let title = match (
        matches.get_flag("reset"),
        matches.get_one::<String>("title"),
    ) {
        (true, Some(_)) => {
            return Err(CliError::new(
                "INVALID_OPTIONS",
                "--reset cannot be combined with a title",
            )
            .with_details(
                "Pass a title to rename the workspace, or --reset to revert to the derived name",
            ));
        }
        (true, None) => None,
        (false, Some(title)) if !title.trim().is_empty() => Some(title.trim().to_owned()),
        (false, _) => {
            return Err(CliError::new("MISSING_TITLE", "Title cannot be empty")
                .with_details("Usage: paseo workspace rename <workspace-id> <title> | --reset"));
        }
    };
    let request_id = new_request_id();
    let message = paseo_client::workspace_title_set_request(&request_id, workspace_id, title);
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::WorkspaceTitleSetResponse { payload } = response else {
        return Err(unexpected_response("workspace.title.set.response"));
    };
    if !payload.accepted {
        return Err(CliError::new(
            "WORKSPACE_RENAME_FAILED",
            payload
                .error
                .as_option()
                .cloned()
                .unwrap_or_else(|| "Failed to rename workspace".to_owned()),
        ));
    }
    let title = payload.title.as_option();
    print_output(
        &serde_json::json!({"workspaceId": workspace_id, "title": title}),
        QuietId::Field("workspaceId"),
        || {
            print_table(
                &[("WORKSPACE ID", 20), ("TITLE", 30)],
                &[vec![
                    workspace_id.clone(),
                    title.cloned().unwrap_or_default(),
                ]],
            );
        },
    )
}

/// Worktree-source flags shared by `workspace create` and `agent run`, built into a source like
/// upstream `buildWorkspaceSource` (packages/cli/src/commands/workspace/create.ts:56-136).
#[derive(Default)]
pub(crate) struct WorktreeFlags {
    pub mode: Option<String>,
    pub worktree_slug: Option<String>,
    pub new_branch: Option<String>,
    pub base: Option<String>,
    pub branch: Option<String>,
    pub pr_number: Option<String>,
    pub forge: Option<String>,
}

impl WorktreeFlags {
    /// Read the flags, with the worktree mode under `mode_id` (`mode` or `worktree-mode`).
    pub(crate) fn from_matches(matches: &clap::ArgMatches, mode_id: &str) -> Self {
        let value = |id: &str| matches.get_one::<String>(id).cloned();
        Self {
            mode: value(mode_id),
            worktree_slug: value("worktree-slug"),
            new_branch: value("new-branch"),
            base: value("base"),
            branch: value("branch"),
            pr_number: value("pr-number"),
            forge: value("forge"),
        }
    }

    pub(crate) fn any_present(&self) -> bool {
        [
            &self.mode,
            &self.worktree_slug,
            &self.new_branch,
            &self.base,
            &self.branch,
            &self.pr_number,
            &self.forge,
        ]
        .iter()
        .any(|value| value.is_some())
    }

    /// Upstream `buildWorktreeWorkspaceSource` (create.ts:106).
    pub(crate) fn build_source(
        &self,
        cwd: Option<String>,
        project_id: Option<String>,
    ) -> Result<WorkspaceCreateSource, String> {
        let non_empty = |value: &Option<String>| {
            value
                .clone()
                .filter(|value| !value.is_empty())
                .and_then(|value| NonEmptyString::new(value).ok())
        };
        let worktree_slug = self.worktree_slug.clone().filter(|slug| !slug.is_empty());
        let (action, ref_name, base_branch, branch_name, checkout_source) = match self
            .mode
            .as_deref()
            .unwrap_or("branch-off")
        {
            "branch-off" => {
                assert_absent(
                    &[&self.branch, &self.pr_number, &self.forge],
                    "--branch, --pr-number, and --forge require a checkout mode",
                )?;
                (
                    WorktreeAction::BranchOff,
                    None,
                    self.base.clone().filter(|base| !base.is_empty()),
                    non_empty(&self.new_branch),
                    None,
                )
            }
            "checkout-branch" => {
                let Some(branch) = non_empty(&self.branch) else {
                    return Err("--branch is required for --mode checkout-branch".to_owned());
                };
                assert_absent(
                    &[&self.new_branch, &self.base, &self.pr_number, &self.forge],
                    "--new-branch, --base, --pr-number, and --forge are not valid for --mode checkout-branch",
                )?;
                (WorktreeAction::Checkout, Some(branch), None, None, None)
            }
            "checkout-pr" => {
                let number = match self.pr_number.as_deref() {
                    None | Some("") => {
                        return Err("--pr-number is required for --mode checkout-pr".to_owned());
                    }
                    Some(text) => text
                        .parse::<u64>()
                        .ok()
                        .filter(|number| *number > 0)
                        .ok_or_else(|| "--pr-number must be a positive integer".to_owned())?,
                };
                assert_absent(
                    &[&self.new_branch, &self.base, &self.branch],
                    "--new-branch, --base, and --branch are not valid for --mode checkout-pr",
                )?;
                let checkout_source = ChangeRequestCheckoutSource {
                    kind: ChangeRequestKindLiteral,
                    forge: self.forge.clone().filter(|forge| !forge.is_empty()),
                    number,
                    project_path: None,
                };
                (
                    WorktreeAction::Checkout,
                    None,
                    None,
                    None,
                    Some(checkout_source),
                )
            }
            other => return Err(format!("Unsupported worktree mode: {other}")),
        };
        Ok(WorkspaceCreateSource::Worktree {
            cwd,
            project_id,
            action: Some(action),
            ref_name,
            base_branch,
            branch_name,
            checkout_source,
            github_pr_number: None,
            worktree_slug,
        })
    }
}

fn assert_absent(values: &[&Option<String>], message: &str) -> Result<(), String> {
    if values.iter().any(|value| value.is_some()) {
        Err(message.to_owned())
    } else {
        Ok(())
    }
}

pub(crate) fn resolve_caller_path(input: &str, target: &DaemonTarget) -> String {
    if matches!(target, DaemonTarget::Instance { .. })
        && input != "~"
        && !input.starts_with("~/")
        && !input.starts_with(['/', '\\'])
        && !looks_like_definite_windows_path(input)
    {
        resolve_path_string(input)
    } else {
        input.to_owned()
    }
}

async fn create(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let worktree_flags = WorktreeFlags::from_matches(matches, "mode");

    let positional = matches.get_one::<String>("path").map(String::as_str);
    let option_path = matches.get_one::<String>("path-option").map(String::as_str);
    if positional.is_some() && option_path.is_some() {
        return Err(CliError::new(
            "INVALID_OPTIONS",
            "Provide the workspace directory either as an argument or with --path, not both",
        ));
    }
    let project_id = matches.get_one::<String>("project").cloned();
    let isolation = match matches.get_one::<String>("isolation").map(String::as_str) {
        Some(isolation @ ("local" | "worktree" | "managed")) => isolation,
        Some(isolation) => {
            return Err(CliError::new(
                "INVALID_OPTIONS",
                format!("Unknown isolation mode: {isolation}"),
            ));
        }
        None if positional.is_none()
            && option_path.is_none()
            && project_id.is_none()
            && !worktree_flags.any_present() =>
        {
            "managed"
        }
        None => {
            return Err(CliError::new(
                "WORKSPACE_CREATE_FAILED",
                "--isolation <local|worktree|managed> is required when specifying path, project, or worktree options",
            ));
        }
    };
    let target = select_daemon_target(global, false)?;
    let caller_path = positional
        .or(option_path)
        .map(|input| resolve_caller_path(input, &target));
    let source = if isolation == "worktree" {
        // Upstream: a worktree source defaults to the current directory unless a project names it.
        let source_path = caller_path.or_else(|| {
            project_id
                .is_none()
                .then(|| resolve_path_string(&expand_user_path(".")))
        });
        worktree_flags
            .build_source(source_path, project_id)
            .map_err(|message| CliError::new("WORKSPACE_CREATE_FAILED", message))?
    } else {
        if worktree_flags.any_present() {
            return Err(CliError::new(
                "WORKSPACE_CREATE_FAILED",
                "Worktree options require --isolation worktree",
            ));
        }
        if isolation == "managed" {
            if let Some(option) = [
                ("path", caller_path.is_some()),
                ("project", project_id.is_some()),
            ]
            .iter()
            .find_map(|(name, given)| given.then_some(name))
            {
                return Err(CliError::new(
                    "WORKSPACE_CREATE_FAILED",
                    format!("--{option} cannot be set with --isolation managed"),
                ));
            }
            WorkspaceCreateSource::ManagedDirectory {}
        } else {
            let path = caller_path.unwrap_or_else(|| resolve_path_string(&expand_user_path(".")));
            WorkspaceCreateSource::Directory { path, project_id }
        }
    };

    let background = if matches.get_flag("background") {
        Some(true)
    } else if matches.get_flag("no-background") {
        Some(false)
    } else {
        None
    };
    let title = matches.get_one::<String>("title").cloned();

    let request_id = new_request_id();
    let message = SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
        workspace_id: None,
        agent: None,
        subscribe: None,
        request_id: request_id.clone(),
        idempotency_key: None,
        title,
        metadata: None,
        first_agent_context: None,
        internal: None,
        background,
        caller_agent_id: None,
        source,
    }));
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::WorkspaceCreateResponse { payload } = response else {
        return Err(unexpected_response("workspace.create.response"));
    };
    let payload = *payload;
    let Some(workspace) = payload.workspace.as_option() else {
        let message = payload
            .error
            .as_option()
            .cloned()
            .unwrap_or_else(|| "Failed to create workspace".to_owned());
        return Err(CliError::new("WORKSPACE_CREATE_FAILED", message));
    };

    let row = WorkspaceRow::from_descriptor(workspace);
    print_output(&row.to_json(), QuietId::Field("workspaceId"), || {
        print_workspace_table(std::slice::from_ref(&row), false);
    })
}

async fn list(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let include_background = matches.get_flag("background");
    let target = select_daemon_target(global, false)?;
    let connection = resolve_connection_target(&target)?;
    let mut client = DaemonClient::connect(
        &connection.listen,
        &connection.client_home,
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await
    .map_err(crate::client::ClientError::into_cli_error)?;

    let mut rows = Vec::new();
    let mut cursor: Option<NonEmptyString> = None;
    loop {
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::FetchWorkspaces(Box::new(FetchWorkspacesRequestPayload {
                include_background: if include_background { Some(true) } else { None },
                request_id: request_id.clone(),
                filter: None,
                sort: None,
                page: Some(WorkspacePageRequest {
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
        let SessionOutboundMessage::FetchWorkspacesResponse { payload } = response else {
            client.close().await;
            return Err(unexpected_response("fetch_workspaces_response"));
        };
        for entry in &payload.entries {
            rows.push(WorkspaceRow::from_descriptor(entry));
        }
        match payload.page_info.next_cursor.as_option() {
            Some(next) => {
                cursor = NonEmptyString::new(next.clone()).ok();
                if cursor.is_none() {
                    break;
                }
            }
            None => break,
        }
    }
    client.close().await;

    let value = serde_json::Value::Array(rows.iter().map(WorkspaceRow::to_json).collect());
    print_output(&value, QuietId::Field("workspaceId"), || {
        print_workspace_table(&rows, include_background);
    })
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceRow {
    pub workspace_id: String,
    pub project: String,
    pub name: String,
    pub isolation: String,
    pub cwd: String,
    pub background: bool,
}

impl WorkspaceRow {
    fn from_descriptor(workspace: &WorkspaceDescriptor) -> Self {
        Self {
            workspace_id: workspace.id.clone(),
            project: workspace
                .project_display_name
                .as_option()
                .cloned()
                .unwrap_or_else(|| "No project".to_owned()),
            name: workspace.name.clone(),
            isolation: if workspace.workspace_kind == WorkspaceKind::Worktree {
                "worktree".to_owned()
            } else if workspace.project_id.is_null() {
                "managed".to_owned()
            } else {
                "local".to_owned()
            },
            cwd: workspace.workspace_directory.clone(),
            background: workspace.background == Some(true),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "workspaceId": self.workspace_id,
            "project": self.project,
            "name": self.name,
            "isolation": self.isolation,
            "cwd": self.cwd,
            "background": self.background,
        })
    }
}

fn print_workspace_table(rows: &[WorkspaceRow], include_background: bool) {
    if rows.is_empty() {
        return;
    }
    let mut table: Vec<Vec<String>> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cells = vec![
            row.workspace_id.clone(),
            row.project.clone(),
            row.name.clone(),
            row.isolation.clone(),
            row.cwd.clone(),
        ];
        if include_background {
            cells.push(if row.background {
                "yes".to_owned()
            } else {
                String::new()
            });
        }
        table.push(cells);
    }
    let mut headers = vec![
        ("WORKSPACE ID", 20_usize),
        ("PROJECT", 20),
        ("NAME", 22),
        ("ISOLATION", 10),
        ("CWD", 42),
    ];
    if include_background {
        headers.push(("BACKGROUND", 8));
    }
    print_table(&headers, &table);
}

fn unexpected_response(expected: &str) -> CliError {
    CliError::new(
        "DAEMON_PROTOCOL_ERROR",
        format!("expected {expected} from daemon"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_paths_depend_on_daemon_target() {
        let local = DaemonTarget::Instance {
            home: "home".into(),
        };
        let remote = DaemonTarget::Endpoint {
            host: "example.invalid:1234".into(),
        };
        let cwd = std::env::current_dir().unwrap();
        for input in ["foo", "./foo"] {
            assert_eq!(
                resolve_caller_path(input, &local),
                cwd.join("foo").to_string_lossy()
            );
            assert_eq!(resolve_caller_path(input, &remote), input);
        }
        for input in [
            "~",
            "~/foo",
            "/a/../foo",
            r"C:\x",
            "C:/x",
            r"\\server\share",
            r"\root",
        ] {
            for target in [&local, &remote] {
                assert_eq!(resolve_caller_path(input, target), input);
            }
        }
    }
}
