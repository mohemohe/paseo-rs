//! `worktree`: the older name for worktree workspaces, kept for scripts
//! (upstream packages/cli/src/commands/worktree).

use std::collections::HashMap;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_core::paths::{looks_like_definite_windows_path, resolve_path_string};
use paseo_protocol::{
    CreatePaseoWorktreeRequestPayload, NonEmptyString, PaseoWorktree,
    PaseoWorktreeArchiveRequestPayload, PaseoWorktreeArchiveScope, PositiveU64,
    SessionOutboundMessage, WorktreeAction,
};
use serde_json::{Value, json};

use crate::client::{ClientError, DaemonClient, new_request_id};
use crate::commands::agent::{agents_by_directory, shorten_home_path};
use crate::commands::connect;
use crate::commands::workspace::archive_blocked_message;
use crate::home::{DaemonTarget, GlobalOptions, select_daemon_target};
use crate::output::{CliError, QuietId, print_output, print_table};

const MODES: &str = "Expected one of: branch-off, checkout-branch, checkout-pr";

pub fn command() -> Command {
    let option = |name: &'static str, label: &'static str, help: &'static str| {
        Arg::new(name).long(name).value_name(label).help(help)
    };
    let cwd = || option("cwd", "path", "Repository directory (default: current)");
    Command::new("worktree")
        .about("Manage Paseo-managed git worktrees")
        .hide(true)
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("ls")
                .about("List Paseo-managed git worktrees")
                .arg(cwd()),
        )
        .subcommand(
            Command::new("create")
                .about("Create a Paseo-managed git worktree")
                .arg(option(
                    "mode",
                    "mode",
                    "Creation mode: branch-off, checkout-branch, or checkout-pr",
                ))
                .arg(option("new-branch", "name", "New branch name (--mode branch-off)"))
                .arg(option(
                    "base",
                    "ref",
                    "Base ref for new branch (--mode branch-off, defaults to repo default). A bare branch resolves remote-first; use refs/heads/<name> for local commits",
                ))
                .arg(option(
                    "branch",
                    "name",
                    "Existing branch to check out (--mode checkout-branch)",
                ))
                .arg(option("pr-number", "n", "Pull request number (--mode checkout-pr)"))
                .arg(cwd()),
        )
        .subcommand(
            Command::new("archive")
                .about("Archive a worktree, keeping the branch and blocking if checks report warnings")
                .arg(
                    Arg::new("name")
                        .required(true)
                        .help("Worktree name, branch name, or absolute path"),
                )
                .arg(
                    Arg::new("force")
                        .long("force")
                        .action(ArgAction::SetTrue)
                        .help("Archive anyway even if checks report warnings"),
                )
                .arg(cwd()),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("ls", args)) => list(args, global)
            .await
            .map_err(|error| error.in_action("WORKTREE_LIST_FAILED", "list worktrees")),
        Some(("create", args)) => create(args, global)
            .await
            .map_err(|error| error.in_action("WORKTREE_CREATE_FAILED", "create worktree")),
        Some(("archive", args)) => archive(args, global)
            .await
            .map_err(|error| error.in_action("WORKTREE_ARCHIVE_FAILED", "archive worktree")),
        _ => Err(CliError::unknown("unknown worktree subcommand")),
    }
}

fn value<'a>(matches: &'a ArgMatches, name: &str) -> Option<&'a str> {
    matches.get_one::<String>(name).map(String::as_str)
}

/// The repository to work in. A path for another machine is left to its daemon.
fn repository(matches: &ArgMatches, global: &GlobalOptions) -> Result<String, CliError> {
    Ok(
        match (value(matches, "cwd"), select_daemon_target(global, false)?) {
            (Some(path), DaemonTarget::Endpoint { .. }) => path.to_owned(),
            (path, _) => resolve_path_string(path.unwrap_or(".")),
        },
    )
}

fn base_name(path: &str) -> &str {
    let separators: &[char] = if path.starts_with('/') {
        &['/']
    } else {
        &['/', '\\']
    };
    let path = path.trim_end_matches(separators);
    path.rsplit(separators).next().unwrap_or(path)
}

async fn fetch(client: &mut DaemonClient, cwd: &str) -> Result<Vec<PaseoWorktree>, CliError> {
    let request_id = new_request_id();
    let message = paseo_client::paseo_worktree_list_request(&request_id, Some(cwd), None);
    let response = client
        .request(message, &request_id)
        .await
        .map_err(ClientError::into_cli_error)?;
    let SessionOutboundMessage::PaseoWorktreeListResponse { payload } = response else {
        return Err(CliError::unknown("expected paseo_worktree_list_response"));
    };
    match payload.error.0 {
        Some(error) => Err(CliError::new(
            "WORKTREE_LIST_FAILED",
            format!("Failed to list worktrees: {}", error.message),
        )),
        None => Ok(payload.worktrees),
    }
}

async fn list(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let cwd = repository(matches, global)?;
    let mut client = connect(global).await?;
    let result = async {
        let agents = agents_by_directory(&mut client).await?;
        Ok::<_, CliError>((agents, fetch(&mut client, &cwd).await?))
    }
    .await;
    client.close().await;
    let (agents, worktrees) = result?;
    let rows = worktrees
        .iter()
        .map(|worktree| worktree_row(worktree, &agents))
        .collect::<Vec<_>>();
    print_rows(
        &Value::Array(rows),
        "name",
        &[
            ("NAME", 20, "name"),
            ("BRANCH", 25, "branch"),
            ("CWD", 45, "cwd"),
            ("AGENT", 10, "agent"),
        ],
    )
}

fn worktree_row(worktree: &PaseoWorktree, agents: &HashMap<String, String>) -> Value {
    json!({
        "name": base_name(&worktree.worktree_path),
        "branch": worktree.branch_name.as_value().map_or("-", String::as_str),
        "cwd": shorten_home_path(&worktree.worktree_path),
        "agent": agents
            .get(&worktree.worktree_path)
            .map_or("-", String::as_str),
    })
}

fn print_rows(value: &Value, id: &str, columns: &[(&str, usize, &str)]) -> Result<(), CliError> {
    print_output(value, QuietId::Field(id), || {
        let rows = value
            .as_array()
            .map_or(std::slice::from_ref(value), Vec::as_slice)
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|(_, _, key)| row[key].as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .collect::<Vec<_>>();
        let headers = columns
            .iter()
            .map(|(label, width, _)| (*label, *width))
            .collect::<Vec<_>>();
        print_table(&headers, &rows);
    })
}

/// Upstream `buildCreateWorktreeRequest`.
fn create_request(
    matches: &ArgMatches,
    cwd: String,
) -> Result<CreatePaseoWorktreeRequestPayload, CliError> {
    let given = |name: &str| value(matches, name).filter(|text| !text.is_empty());
    let mode = given("mode")
        .ok_or_else(|| CliError::new("MISSING_MODE", "--mode is required").with_details(MODES))?;
    let required = |name: &str, code: &str| {
        given(name)
            .ok_or_else(|| CliError::new(code, format!("--{name} is required for --mode {mode}")))
    };
    let name = |text: &str| NonEmptyString::new(text.to_owned()).ok();
    let mut request = CreatePaseoWorktreeRequestPayload {
        request_id: new_request_id(),
        cwd,
        project_id: None,
        worktree_slug: None,
        name_context: None,
        attachments: None,
        first_agent_context: None,
        ref_name: None,
        action: Some(WorktreeAction::Checkout),
        checkout_source: None,
        github_pr_number: None,
    };
    match mode {
        "branch-off" => {
            request.worktree_slug = Some(required("new-branch", "MISSING_NEW_BRANCH")?.to_owned());
            request.action = Some(WorktreeAction::BranchOff);
            request.ref_name = given("base").and_then(name);
        }
        "checkout-branch" => {
            request.ref_name = name(required("branch", "MISSING_BRANCH")?);
        }
        "checkout-pr" => {
            let text = required("pr-number", "MISSING_PR_NUMBER")?;
            let number = text
                .parse()
                .ok()
                .and_then(|number| PositiveU64::new(number).ok());
            request.github_pr_number = Some(number.ok_or_else(|| {
                CliError::new("INVALID_PR_NUMBER", format!("Invalid --pr-number: {text}"))
                    .with_details("Expected a positive integer")
            })?);
        }
        _ => {
            return Err(
                CliError::new("INVALID_MODE", format!("Invalid --mode: {mode}"))
                    .with_details(MODES),
            );
        }
    }
    Ok(request)
}

async fn create(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let request = create_request(matches, repository(matches, global)?)?;
    let request_id = request.request_id.clone();
    let mut client = connect(global).await?;
    let response = client
        .request_with_timeout(
            paseo_client::create_paseo_worktree_request(request),
            &request_id,
            Duration::MAX,
        )
        .await
        .map_err(ClientError::into_cli_error);
    client.close().await;
    let SessionOutboundMessage::CreatePaseoWorktreeResponse { payload } = response? else {
        return Err(CliError::unknown("expected create_paseo_worktree_response"));
    };
    let workspace = match (payload.error.0, payload.workspace.0) {
        (None, Some(workspace)) => workspace,
        (error, _) => {
            return Err(CliError::unknown(
                error.unwrap_or_else(|| "no workspace returned".to_owned()),
            ));
        }
    };
    let path = &workspace.workspace_directory;
    if path.is_empty() {
        return Err(CliError::unknown(
            "workspace directory missing from daemon response",
        ));
    }
    print_rows(
        &json!({"name": base_name(path), "branchName": workspace.name, "worktreePath": path}),
        "worktreePath",
        &[
            ("NAME", 24, "name"),
            ("BRANCH", 28, "branchName"),
            ("PATH", 50, "worktreePath"),
        ],
    )
}

async fn worktree_path(
    client: &mut DaemonClient,
    cwd: &str,
    name: &str,
) -> Result<String, CliError> {
    if name.starts_with(['/', '\\']) || looks_like_definite_windows_path(name) {
        return Ok(name.to_owned());
    }
    fetch(client, cwd)
        .await?
        .into_iter()
        .find(|worktree| {
            base_name(&worktree.worktree_path) == name
                || worktree
                    .branch_name
                    .as_value()
                    .is_some_and(|branch| branch == name)
        })
        .map(|worktree| worktree.worktree_path)
        .ok_or_else(|| {
            CliError::new("WORKTREE_NOT_FOUND", format!("Worktree not found: {name}"))
                .with_details("Use \"paseo worktree ls\" to list available worktrees")
        })
}

async fn archive(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let name = value(matches, "name").unwrap_or_default();
    if name.trim().is_empty() {
        return Err(
            CliError::new("MISSING_WORKTREE_NAME", "Worktree name is required")
                .with_details("Usage: paseo worktree archive <name>"),
        );
    }
    let cwd = repository(matches, global)?;
    let mut client = connect(global).await?;
    let result = async {
        let path = worktree_path(&mut client, &cwd, name).await?;
        let request_id = new_request_id();
        let message =
            paseo_client::paseo_worktree_archive_request(PaseoWorktreeArchiveRequestPayload {
                request_id: request_id.clone(),
                worktree_path: Some(path.clone()),
                repo_root: None,
                branch_name: None,
                workspace_id: None,
                scope: PaseoWorktreeArchiveScope::Worktree,
                force: matches.get_flag("force").then_some(true),
                delete_worktree_from_disk: false,
            });
        let response = client
            .request_with_timeout(message, &request_id, Duration::MAX)
            .await
            .map_err(ClientError::into_cli_error)?;
        Ok::<_, CliError>((path, response))
    }
    .await;
    client.close().await;
    let (path, response) = result?;
    let SessionOutboundMessage::PaseoWorktreeArchiveResponse { payload } = response else {
        return Err(CliError::unknown(
            "expected paseo_worktree_archive_response",
        ));
    };
    if let Some(warnings) = payload.warnings.filter(|list| !list.is_empty()) {
        return Err(CliError::new(
            "WORKTREE_ARCHIVE_BLOCKED",
            archive_blocked_message(&warnings),
        )
        .with_json_field(
            "details",
            json!({"worktreePath": path, "warnings": warnings}),
        ));
    }
    if let Some(error) = payload.error.0 {
        return Err(CliError::unknown(error.message));
    }
    let removed = payload.removed_agents.unwrap_or_default();
    let name = Some(base_name(&path))
        .filter(|base| !base.is_empty())
        .unwrap_or(name);
    let mut value = json!({"name": name, "status": "archived", "removedAgents": removed});
    if let Some(directory) = payload.removed_directory {
        value["removedDirectory"] = directory.into();
    }
    let retained = payload.directory_left_behind;
    if let Some(directory) = &retained {
        value["directoryLeftBehind"] = json!(directory);
    }
    print_output(&value, QuietId::Field("name"), || {
        let (path, reason) = retained
            .map(|directory| (directory.path, directory.reason))
            .unwrap_or_default();
        let agents = if removed.is_empty() {
            "-".to_owned()
        } else {
            removed.join(", ")
        };
        print_table(
            &[
                ("NAME", 0),
                ("STATUS", 0),
                ("RETAINED PATH", 0),
                ("REASON", 0),
                ("REMOVED AGENTS", 0),
            ],
            &[vec![
                name.to_owned(),
                "archived".to_owned(),
                path,
                reason,
                agents,
            ]],
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: &[&str]) -> Result<CreatePaseoWorktreeRequestPayload, CliError> {
        let matches = command()
            .try_get_matches_from([&["worktree", "create"], args].concat())
            .unwrap();
        create_request(matches.subcommand().unwrap().1, "/repo".to_owned())
    }

    #[test]
    fn each_mode_needs_its_option() {
        for (args, code) in [
            (&[][..], "MISSING_MODE"),
            (&["--mode", "x"], "INVALID_MODE"),
            (&["--mode", "branch-off"], "MISSING_NEW_BRANCH"),
            (&["--mode", "checkout-branch"], "MISSING_BRANCH"),
            (&["--mode", "checkout-pr"], "MISSING_PR_NUMBER"),
            (
                &["--mode", "checkout-pr", "--pr-number", "0"],
                "INVALID_PR_NUMBER",
            ),
        ] {
            assert_eq!(request(args).unwrap_err().code, code, "{args:?}");
        }
        let new = request(&[
            "--mode",
            "branch-off",
            "--new-branch",
            "a/b",
            "--base",
            "main",
        ]);
        let new = new.unwrap();
        assert_eq!(new.worktree_slug.as_deref(), Some("a/b"));
        assert_eq!(new.action, Some(WorktreeAction::BranchOff));
        assert_eq!(new.ref_name.unwrap().as_str(), "main");
    }

    #[test]
    fn names_are_the_last_part_of_a_path() {
        assert_eq!(base_name("/a/b"), "b");
        assert_eq!(base_name("/a/b\\c"), "b\\c");
        assert_eq!(base_name("C:\\a\\b"), "b");
        assert_eq!(base_name("/"), "");
    }
}
