use std::path::Path;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_core::git_remote::parse_git_remote_location;
use paseo_core::paths::resolve_path_string;
use paseo_protocol::{
    ProjectGithubCloneProtocol, ProjectKind, ProjectRemoveBlockedWorkspace, SessionInboundMessage,
    SessionOutboundMessage, TrimmedNonEmptyString, WorkspaceProjectDescriptor,
};
use serde_json::{Value, json};

use crate::client::{ClientError, DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::commands::workspace::resolve_caller_path;
use crate::commands::{connect, daemon_request};
use crate::home::{DaemonTarget, GlobalOptions, select_daemon_target};
use crate::output::{CliError, QuietId, print_output, print_table};

const CLONE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub fn command() -> Command {
    let id = || {
        Arg::new("project-id")
            .value_name("project-id")
            .required(true)
            .help("Project id")
    };
    Command::new("project")
        .about("Manage projects")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("create")
                .about("Register a project directory")
                .arg(Arg::new("path").help("Project directory (default: current directory)")),
        )
        .subcommand(Command::new("ls").about("List projects"))
        .subcommand(
            Command::new("rename")
                .about("Set a project's user-visible name")
                .arg(id())
                .arg(Arg::new("name").help("New project name"))
                .arg(
                    Arg::new("reset")
                        .long("reset")
                        .action(ArgAction::SetTrue)
                        .help("Clear the custom name and use the directory name"),
                ),
        )
        .subcommand(
            Command::new("delete")
                .about("Delete a project and its workspaces")
                .arg(id())
                .arg(
                    Arg::new("force")
                        .long("force")
                        .action(ArgAction::SetTrue)
                        .help("Remove the project even if workspaces have warnings"),
                ),
        )
}

pub fn clone_command() -> Command {
    Command::new("clone")
        .about("Clone a GitHub repo and register it as a Paseo workspace")
        .arg(
            Arg::new("repo")
                .required(true)
                .help("GitHub repo in owner/repo format or a full git remote URL"),
        )
        .arg(
            Arg::new("dir")
                .long("dir")
                .value_name("path")
                .required(true)
                .help("Parent directory to clone into (for example: ~/workspace)"),
        )
        .arg(
            Arg::new("protocol")
                .long("protocol")
                .value_name("protocol")
                .value_parser(["https", "ssh"])
                .help("Protocol for owner/repo shorthand repositories"),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("create", args)) => create(args, global).await,
        Some(("ls", _)) => list(global).await,
        Some(("rename", args)) => rename(args, global).await,
        Some(("delete", args)) => delete(args, global).await,
        _ => Err(CliError::unknown("unknown project subcommand")),
    }
}

fn unexpected_response(expected: &str) -> CliError {
    CliError::new(
        "DAEMON_PROTOCOL_ERROR",
        format!("expected {expected} from daemon"),
    )
}

fn project_value(project: &WorkspaceProjectDescriptor) -> Value {
    json!({
        "projectId": project.project_id,
        "name": project.project_display_name,
        "kind": project.project_kind,
        "path": project.project_root_path,
    })
}

fn print_projects(projects: &[WorkspaceProjectDescriptor]) {
    let rows = projects
        .iter()
        .map(|project| {
            let kind = match project.project_kind {
                ProjectKind::Git => "git",
                ProjectKind::NonGit => "non_git",
                ProjectKind::Directory => "directory",
            };
            vec![
                project.project_id.clone(),
                project.project_display_name.clone(),
                kind.to_owned(),
                project.project_root_path.clone(),
            ]
        })
        .collect::<Vec<_>>();
    print_table(
        &[("PROJECT ID", 20), ("NAME", 24), ("KIND", 10), ("PATH", 42)],
        &rows,
    );
}

async fn list(global: &GlobalOptions) -> Result<(), CliError> {
    let request_id = new_request_id();
    let message = paseo_client::project_list_request(&request_id, None);
    let response = daemon_request(global, message, &request_id).await?;
    let SessionOutboundMessage::ProjectListResponse { payload } = response else {
        return Err(unexpected_response("project.list.response"));
    };
    print_output(
        &Value::Array(payload.projects.iter().map(project_value).collect()),
        QuietId::Field("projectId"),
        || print_projects(&payload.projects),
    )
}

/// Sends one request on a new connection. A failure after connecting has the code `code`.
async fn request(
    global: &GlobalOptions,
    message: SessionInboundMessage,
    request_id: &str,
    timeout: Duration,
    code: &str,
) -> Result<SessionOutboundMessage, CliError> {
    let mut client = connect(global).await?;
    let result = client
        .request_with_timeout(message, request_id, timeout)
        .await
        .map_err(|error| CliError::new(code, error.into_cli_error().message));
    client.close().await;
    result
}

/// The directory to register. A daemon on another machine has no current directory of ours.
fn project_path(path: Option<&str>, cwd: &Path, target: &DaemonTarget) -> Result<String, CliError> {
    match (path, target) {
        (Some(path), DaemonTarget::Endpoint { .. }) => Ok(path.to_owned()),
        (None, DaemonTarget::Endpoint { .. }) => Err(CliError::new(
            "MISSING_PATH",
            "Project path is required when targeting a daemon explicitly",
        )
        .with_details("Usage: paseo project create <path> --host <host>")),
        (path, DaemonTarget::Instance { .. }) => Ok(resolve_path_string(
            &cwd.join(path.unwrap_or(".")).to_string_lossy(),
        )),
    }
}

async fn create(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    const FAILED: &str = "PROJECT_CREATE_FAILED";
    let target = select_daemon_target(global, false)?;
    let cwd = std::env::current_dir().map_err(|error| CliError::new(FAILED, error.to_string()))?;
    let path = project_path(
        matches.get_one::<String>("path").map(String::as_str),
        &cwd,
        &target,
    )?;
    let request_id = new_request_id();
    let message = paseo_client::project_add_request(&request_id, &path);
    let response = request(
        global,
        message,
        &request_id,
        DEFAULT_REQUEST_TIMEOUT,
        FAILED,
    )
    .await?;
    let SessionOutboundMessage::ProjectAddResponse { payload } = response else {
        return Err(unexpected_response("project.add.response"));
    };
    let Some(project) = payload.project.as_option() else {
        return Err(CliError::new(
            FAILED,
            payload
                .error
                .as_option()
                .map_or("Project creation failed", String::as_str),
        ));
    };
    print_output(&project_value(project), QuietId::Field("projectId"), || {
        print_projects(std::slice::from_ref(project));
    })
}

fn project_name(name: Option<&str>, reset: bool) -> Result<Option<String>, CliError> {
    match (reset, name.map(str::trim)) {
        (true, None) => Ok(None),
        (true, Some(_)) => Err(CliError::new(
            "INVALID_OPTIONS",
            "--reset cannot be combined with a name",
        )),
        (false, Some(name)) if !name.is_empty() => Ok(Some(name.to_owned())),
        (false, _) => Err(
            CliError::new("MISSING_NAME", "Project name cannot be empty")
                .with_details("Usage: paseo project rename <project-id> <name> | --reset"),
        ),
    }
}

async fn rename(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    const FAILED: &str = "PROJECT_RENAME_FAILED";
    let project_id = matches
        .get_one::<String>("project-id")
        .expect("required project id");
    let name = project_name(
        matches.get_one::<String>("name").map(String::as_str),
        matches.get_flag("reset"),
    )?;
    let request_id = new_request_id();
    let message = paseo_client::project_rename_request(&request_id, project_id, name);
    let response = request(
        global,
        message,
        &request_id,
        DEFAULT_REQUEST_TIMEOUT,
        FAILED,
    )
    .await?;
    let SessionOutboundMessage::ProjectRenameResponse { payload } = response else {
        return Err(unexpected_response("project.rename.response"));
    };
    if !payload.accepted {
        return Err(CliError::new(
            FAILED,
            payload
                .error
                .as_option()
                .map_or("renameProject rejected", String::as_str),
        ));
    }
    let name = payload.custom_name.as_option();
    print_output(
        &json!({"projectId": project_id, "name": name}),
        QuietId::Field("projectId"),
        || {
            print_table(
                &[("PROJECT ID", 20), ("NAME", 30)],
                &[vec![project_id.clone(), name.cloned().unwrap_or_default()]],
            );
        },
    )
}

/// Upstream `formatProjectRemoveBlockedMessage`.
fn blocked_message(blocked: &[ProjectRemoveBlockedWorkspace], removed: &[String]) -> String {
    let mut lines = vec!["Project removal blocked:".to_owned()];
    for workspace in blocked {
        for warning in &workspace.warnings {
            let plugin = warning
                .plugin
                .as_ref()
                .map(|plugin| format!("{}: ", plugin.name))
                .unwrap_or_default();
            lines.push(format!(
                "  - {}: {plugin}{}",
                workspace.workspace_id, warning.message
            ));
        }
    }
    lines.push(if removed.is_empty() {
        "Nothing was changed. Re-run with --force to remove anyway.".to_owned()
    } else {
        format!(
            "Archived {} {} before removal stopped ({}); the project was kept. Re-run with --force to remove the remaining workspaces and project.",
            removed.len(),
            if removed.len() == 1 { "workspace" } else { "workspaces" },
            removed.join(", ")
        )
    });
    lines.join("\n")
}

async fn delete(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    const FAILED: &str = "PROJECT_DELETE_FAILED";
    let project_id = matches
        .get_one::<String>("project-id")
        .expect("required project id");
    let request_id = new_request_id();
    let message =
        paseo_client::project_remove_request(&request_id, project_id, matches.get_flag("force"));
    // The daemon archives every workspace first, and limits each step itself.
    let response = request(global, message, &request_id, Duration::MAX, FAILED).await?;
    let SessionOutboundMessage::ProjectRemoveResponse { payload } = response else {
        return Err(unexpected_response("project.remove.response"));
    };
    let removed = &payload.removed_workspace_ids;
    if !payload.accepted {
        if let Some(blocked) = payload.blocked.as_ref().filter(|list| !list.is_empty()) {
            let mut details = json!({"projectId": project_id, "blocked": blocked});
            if !removed.is_empty() {
                details["removedWorkspaceIds"] = json!(removed);
            }
            return Err(
                CliError::new("PROJECT_REMOVE_BLOCKED", blocked_message(blocked, removed))
                    .with_json_field("details", details),
            );
        }
        return Err(CliError::new(
            FAILED,
            payload
                .error
                .as_option()
                .map_or("removeProject rejected", String::as_str),
        ));
    }
    print_output(
        &json!({"projectId": project_id, "removedWorkspaceIds": removed}),
        QuietId::Field("projectId"),
        || {
            print_table(
                &[("PROJECT ID", 20), ("REMOVED WORKSPACES", 18)],
                &[vec![project_id.clone(), removed.len().to_string()]],
            );
        },
    )
}

pub async fn clone(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let repo = matches.get_one::<String>("repo").expect("required repo");
    let directory = matches.get_one::<String>("dir").expect("required dir");
    if directory.trim().is_empty() {
        return Err(CliError::new("INVALID_ARGUMENT", "--dir is required"));
    }
    // A complete remote names its protocol itself.
    let protocol = if parse_git_remote_location(repo).is_some() {
        None
    } else {
        match matches.get_one::<String>("protocol").map(String::as_str) {
            Some("ssh") => Some(ProjectGithubCloneProtocol::Ssh),
            Some(_) => Some(ProjectGithubCloneProtocol::Https),
            None => {
                return Err(CliError::new(
                    "INVALID_ARGUMENT",
                    "--protocol is required for owner/repo repository names",
                ));
            }
        }
    };
    let target = select_daemon_target(global, false)?;
    let directory = TrimmedNonEmptyString::new(resolve_caller_path(directory.trim(), &target))
        .map_err(|message| CliError::new("INVALID_ARGUMENT", message))?;
    let mut client = connect(global).await?;
    let result = clone_repo(&mut client, repo, protocol, directory).await;
    client.close().await;
    let value = result?;
    print_output(&value, QuietId::Field("projectId"), || {
        let cell = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
        print_table(
            &[("REPO", 28), ("PROJECT", 28), ("PATH", 56)],
            &[vec![
                cell("repo"),
                cell("projectName"),
                cell("checkoutPath"),
            ]],
        );
    })
}

async fn clone_repo(
    client: &mut DaemonClient,
    repo: &str,
    protocol: Option<ProjectGithubCloneProtocol>,
    directory: TrimmedNonEmptyString,
) -> Result<Value, CliError> {
    if !crate::commands::supports(client, "projectGithubClone") {
        return Err(CliError::new(
            "UNSUPPORTED_BY_HOST",
            "This daemon does not support cloning GitHub repos.",
        )
        .with_details("Update the host to a newer Paseo version."));
    }
    let failed = |message: &str| {
        CliError::new(
            "CLONE_FAILED",
            format!("Failed to clone GitHub repo: {message}"),
        )
    };
    let request_id = new_request_id();
    let message =
        paseo_client::project_github_clone_request(&request_id, repo, protocol, directory);
    let response = client
        .request_with_timeout(message, &request_id, CLONE_TIMEOUT)
        .await
        .map_err(ClientError::into_cli_error)
        .map_err(|error| failed(&error.message))?;
    let SessionOutboundMessage::ProjectGithubCloneResponse { payload } = response else {
        return Err(unexpected_response("project.github.clone.response"));
    };
    match (
        payload.error.as_option(),
        payload.project.as_option(),
        payload.checkout_path.as_option(),
    ) {
        (None, Some(project), Some(path)) => Ok(json!({
            "repo": payload.repo,
            "checkoutPath": path,
            "projectId": project.project_id,
            "projectName": project.project_display_name,
        })),
        (error, ..) => Err(failed(error.map_or("no project returned", String::as_str))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_belong_to_the_machine_of_the_daemon() {
        let local = DaemonTarget::Instance {
            home: "home".into(),
        };
        let remote = DaemonTarget::Endpoint {
            host: "example.invalid:1".into(),
        };
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            project_path(Some("repo"), &cwd, &local).unwrap(),
            cwd.join("repo").to_string_lossy()
        );
        assert_eq!(
            project_path(None, &cwd, &local).unwrap(),
            cwd.to_string_lossy()
        );
        for path in ["/srv/repo", "~/repo", "repo"] {
            assert_eq!(project_path(Some(path), &cwd, &remote).unwrap(), path);
        }
        assert_eq!(
            project_path(None, &cwd, &remote).unwrap_err().code,
            "MISSING_PATH"
        );
    }

    #[test]
    fn a_name_or_reset_is_required() {
        assert_eq!(
            project_name(Some("  New name "), false).unwrap().as_deref(),
            Some("New name")
        );
        assert_eq!(project_name(None, true).unwrap(), None);
        assert_eq!(
            project_name(Some("x"), true).unwrap_err().code,
            "INVALID_OPTIONS"
        );
        for name in [None, Some("  ")] {
            assert_eq!(project_name(name, false).unwrap_err().code, "MISSING_NAME");
        }
    }

    #[test]
    fn a_blocked_removal_lists_its_reasons() {
        let blocked: Vec<ProjectRemoveBlockedWorkspace> = serde_json::from_value(json!([
            {"workspaceId": "w1", "warnings": [
                {"id": "dirty", "message": "Uncommitted changes"},
                {"id": "guard", "message": "Deploying", "plugin": {"id": "p", "name": "Deploy"}},
            ]},
        ]))
        .unwrap();
        assert_eq!(
            blocked_message(&blocked, &[]),
            "Project removal blocked:\n  - w1: Uncommitted changes\n  - w1: Deploy: Deploying\n\
             Nothing was changed. Re-run with --force to remove anyway."
        );
        assert!(
            blocked_message(&blocked, &["w0".to_owned()])
                .ends_with("Archived 1 workspace before removal stopped (w0); the project was kept. Re-run with --force to remove the remaining workspaces and project.")
        );
    }
}
