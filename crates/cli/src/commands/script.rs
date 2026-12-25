//! `script`: the configured scripts of a workspace (upstream packages/cli/src/commands/script).

use clap::{Arg, ArgMatches, Command};
use paseo_core::paths::resolve_path_string;
use paseo_protocol::{
    SessionOutboundMessage, WorkspaceScript, WorkspaceScriptLifecycle, WorkspaceScriptType,
};
use serde_json::{Value, json};

use crate::client::{ClientError, DaemonClient, new_request_id};
use crate::commands::workspace::fetch_workspaces;
use crate::commands::{connect, supports};
use crate::home::GlobalOptions;
use crate::output::{CliError, QuietId, print_output, print_table};

pub fn command() -> Command {
    let by_workspace = |command: Command| {
        command
            .arg(
                Arg::new("cwd")
                    .long("cwd")
                    .value_name("path")
                    .help("Workspace directory (default: current directory)"),
            )
            .arg(
                Arg::new("workspace")
                    .long("workspace")
                    .value_name("workspace-id")
                    .help("Workspace ID (required when a directory has multiple workspaces)"),
            )
    };
    let name = || Arg::new("name").required(true);
    Command::new("script")
        .about("Manage configured workspace scripts")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(by_workspace(
            Command::new("ls").about("List configured workspace scripts"),
        ))
        .subcommand(by_workspace(
            Command::new("start")
                .about("Start a configured workspace script")
                .arg(name()),
        ))
        .subcommand(by_workspace(
            Command::new("stop")
                .about("Stop a running workspace script")
                .arg(name()),
        ))
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (operation, args) = matches
        .subcommand()
        .ok_or_else(|| CliError::unknown("unknown script subcommand"))?;
    let mut client = connect(global).await?;
    let (code, action) = match operation {
        "ls" => ("WORKSPACE_SCRIPT_LIST_FAILED", "list workspace scripts"),
        "start" => ("WORKSPACE_SCRIPT_START_FAILED", "start workspace script"),
        _ => ("WORKSPACE_SCRIPT_STOP_FAILED", "stop workspace script"),
    };
    let result = scripts(&mut client, operation, args, code).await;
    client.close().await;
    let scripts = result.map_err(|error| error.in_action(code, action))?;
    let value = if operation == "ls" {
        json!(scripts)
    } else {
        json!(scripts[0])
    };
    print_output(&value, QuietId::Field("scriptName"), || {
        print_table(
            &[
                ("NAME", 20),
                ("TYPE", 9),
                ("LIFECYCLE", 10),
                ("HEALTH", 10),
                ("PORT", 7),
                ("LOCAL URL", 24),
                ("TUNNEL", 42),
                ("TERMINAL", 12),
            ],
            &scripts.iter().map(cells).collect::<Vec<_>>(),
        );
    })
}

fn cells(script: &WorkspaceScript) -> Vec<String> {
    let text = |value: Value| match value {
        Value::Null => "-".to_owned(),
        Value::String(text) => text,
        value => value.to_string(),
    };
    let url = match script.port.as_option() {
        Some(port)
            if script.kind == WorkspaceScriptType::Service
                && script.lifecycle == WorkspaceScriptLifecycle::Running =>
        {
            format!("http://localhost:{port}")
        }
        _ => "-".to_owned(),
    };
    let tunnel = match (script.tunnel.as_value(), script.public_proxy_url.as_value()) {
        (Some(tunnel), _) if tunnel["url"].is_string() => text(tunnel["url"].clone()),
        (Some(tunnel), _) => text(tunnel["state"].clone()),
        (None, Some(url)) if !url.is_empty() => url.clone(),
        _ => "-".to_owned(),
    };
    vec![
        script.script_name.clone(),
        text(json!(script.kind)),
        text(json!(script.lifecycle)),
        text(json!(script.health)),
        text(json!(script.port)),
        url,
        tunnel,
        text(json!(script.terminal_id)),
    ]
}

/// Runs the operation. `start` and `stop` return the one script.
async fn scripts(
    client: &mut DaemonClient,
    operation: &str,
    args: &ArgMatches,
    code: &str,
) -> Result<Vec<WorkspaceScript>, CliError> {
    if !supports(client, "workspaceScriptManagement") {
        return Err(CliError::new(
            "DAEMON_UPDATE_REQUIRED",
            "Update the host to use workspace script management.",
        ));
    }
    let workspace = workspace_id(client, args).await?;
    let request_id = new_request_id();
    let name = (operation != "ls")
        .then(|| args.get_one::<String>("name"))
        .flatten();
    let message = match name {
        None => paseo_client::workspace_script_list_request(&request_id, &workspace),
        Some(name) if operation == "start" => {
            paseo_client::workspace_script_start_request(&request_id, &workspace, name)
        }
        Some(name) => paseo_client::workspace_script_stop_request(&request_id, &workspace, name),
    };
    let (SessionOutboundMessage::WorkspaceScriptListResponse { payload }
    | SessionOutboundMessage::WorkspaceScriptStartResponse { payload }
    | SessionOutboundMessage::WorkspaceScriptStopResponse { payload }) = client
        .request(message, &request_id)
        .await
        .map_err(ClientError::into_cli_error)?
    else {
        return Err(CliError::unknown("expected a workspace script response"));
    };
    if let Some(error) = payload.error.0.filter(|error| !error.is_empty()) {
        return Err(match name {
            None => CliError::unknown(error),
            // The daemon names the script.
            Some(_) => CliError::new(code, error),
        });
    }
    match (name, payload.script) {
        (None, _) => Ok(payload.scripts.unwrap_or_default()),
        (_, paseo_protocol::OptionalNullable::Value(script)) => Ok(vec![script]),
        (Some(name), _) => Err(CliError::new(
            code,
            format!("Script '{name}' did not return status metadata"),
        )),
    }
}

async fn workspace_id(client: &mut DaemonClient, args: &ArgMatches) -> Result<String, CliError> {
    if let Some(id) = args
        .get_one::<String>("workspace")
        .filter(|id| !id.is_empty())
    {
        return Ok(id.clone());
    }
    let cwd = resolve_path_string(args.get_one::<String>("cwd").map_or(".", String::as_str));
    let mut found = fetch_workspaces(client, false)
        .await?
        .into_iter()
        .filter(|workspace| resolve_path_string(&workspace.workspace_directory) == cwd);
    match (found.next(), found.next()) {
        (Some(workspace), None) => Ok(workspace.id),
        (None, _) => Err(CliError::new(
            "WORKSPACE_NOT_FOUND",
            format!("No Paseo workspace found for {cwd}"),
        )
        .with_details("Open the directory in Paseo first, or pass --workspace <workspace-id>.")),
        _ => Err(CliError::new(
            "WORKSPACE_AMBIGUOUS",
            format!("Multiple workspaces use {cwd}"),
        )
        .with_details("Pass --workspace <workspace-id> to select one.")),
    }
}
