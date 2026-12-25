//! `terminal`: the terminals of the workspaces (upstream packages/cli/src/commands/terminal).

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_client::{CreateTerminalOptions, DaemonClient};
use paseo_protocol::{
    CaptureTerminalRequestPayload, ListTerminalsRequestPayload, SessionInboundMessage,
    SessionOutboundMessage, TerminalClientMessage, TerminalListItem,
};
use serde_json::{Value, json};

use crate::client::new_request_id;
use crate::commands::workspace::{fetch_workspaces, resolve_caller_path};
use crate::commands::{connect, supports};
use crate::home::{GlobalOptions, select_daemon_target};
use crate::output::{CliError, QuietId, print_output, print_table};

pub fn command() -> Command {
    let id = || {
        Arg::new("terminal-id")
            .required(true)
            .help("Terminal ID, ID prefix, or name")
    };
    let workspace = || {
        Arg::new("workspace")
            .long("workspace")
            .value_name("id")
            .help("Workspace ID")
    };
    let cwd = || {
        Arg::new("cwd")
            .long("cwd")
            .value_name("path")
            .help("Working directory")
    };
    let line = |name: &'static str, help: &'static str| {
        Arg::new(name)
            .long(name)
            .value_name("n")
            .allow_hyphen_values(true)
            .help(help)
    };
    Command::new("terminal")
        .about("Manage workspace terminals")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("ls")
                .about("List terminals")
                .arg(
                    Arg::new("all")
                        .long("all")
                        .action(ArgAction::SetTrue)
                        .conflicts_with_all(["cwd", "workspace"])
                        .help("List terminals across all workspaces"),
                )
                .arg(workspace())
                .arg(cwd()),
        )
        .subcommand(
            Command::new("create")
                .about("Create a terminal")
                .arg(workspace())
                .arg(cwd())
                .arg(
                    Arg::new("name")
                        .long("name")
                        .value_name("name")
                        .help("Terminal name"),
                ),
        )
        .subcommand(Command::new("kill").about("Kill a terminal").arg(id()))
        .subcommand(
            Command::new("capture")
                .about("Capture terminal output")
                .arg(id())
                .arg(line("start", "Capture start line"))
                .arg(line("end", "Capture end line"))
                .arg(
                    Arg::new("scrollback")
                        .short('S')
                        .long("scrollback")
                        .action(ArgAction::SetTrue)
                        .help("Capture from the beginning of scrollback"),
                )
                .arg(
                    Arg::new("ansi")
                        .long("ansi")
                        .action(ArgAction::SetTrue)
                        .help("Preserve ANSI escape codes"),
                ),
        )
        .subcommand(
            Command::new("send-keys")
                .about("Send keys to a terminal")
                .arg(id())
                .arg(
                    Arg::new("keys")
                        .required(true)
                        .num_args(1..)
                        .help("Keys to send"),
                )
                .arg(
                    Arg::new("literal")
                        .short('l')
                        .long("literal")
                        .action(ArgAction::SetTrue)
                        .help("Send raw keys without interpreting special tokens"),
                ),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (name, args) = matches
        .subcommand()
        .ok_or_else(|| CliError::unknown("unknown terminal subcommand"))?;
    let (code, action) = match name {
        "ls" => ("TERMINAL_LIST_FAILED", "list terminals"),
        "create" => ("TERMINAL_CREATE_FAILED", "create terminal"),
        "kill" => ("TERMINAL_KILL_FAILED", "kill terminal"),
        "capture" => ("TERMINAL_CAPTURE_FAILED", "capture terminal output"),
        _ => ("TERMINAL_SEND_KEYS_FAILED", "send terminal keys"),
    };
    match name {
        "ls" => list(args, global).await,
        "create" => create(args, global).await,
        "kill" => kill(args, global).await,
        "capture" => capture(args, global).await,
        _ => send_keys(args, global).await,
    }
    .map_err(|error| error.in_action(code, action))
}

fn value<'a>(matches: &'a ArgMatches, name: &str) -> Option<&'a str> {
    matches.get_one::<String>(name).map(String::as_str)
}

fn current_dir() -> Result<String, CliError> {
    std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| CliError::unknown(error.to_string()))
}

async fn connect_terminals(
    global: &GlobalOptions,
) -> Result<crate::client::DaemonClient, CliError> {
    let client = connect(global).await?;
    if supports(&client, "workspaceTerminals") {
        return Ok(client);
    }
    client.close().await;
    Err(CliError::unknown(
        "Update the host to use workspace terminals through the SDK.",
    ))
}

/// The four fields that upstream prints for a terminal.
fn row(terminal: &TerminalListItem) -> Value {
    json!({
        "id": terminal.id,
        "workspaceId": terminal.workspace_id,
        "cwd": terminal.cwd,
        "name": terminal.name,
    })
}

fn print_terminals(value: &Value) -> Result<(), CliError> {
    print_output(value, QuietId::Field("id"), || {
        let rows = value
            .as_array()
            .map_or(std::slice::from_ref(value), Vec::as_slice)
            .iter()
            .map(|row| {
                let cell = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
                vec![
                    short(&cell("id")),
                    cell("name"),
                    cell("cwd"),
                    cell("workspaceId"),
                ]
            })
            .collect::<Vec<_>>();
        print_table(
            &[("ID", 8), ("NAME", 24), ("CWD", 48), ("WORKSPACE", 24)],
            &rows,
        );
    })
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

async fn fetch(
    client: &mut DaemonClient,
    cwd: Option<String>,
    workspace_id: Option<String>,
) -> Result<Vec<TerminalListItem>, CliError> {
    let request_id = new_request_id();
    let message = SessionInboundMessage::ListTerminals(Box::new(ListTerminalsRequestPayload {
        cwd,
        workspace_id,
        request_id: request_id.clone(),
    }));
    match client.request(message, &request_id).await? {
        SessionOutboundMessage::ListTerminalsResponse { payload } => Ok(payload.terminals),
        _ => Err(CliError::unknown("expected list_terminals_response")),
    }
}

async fn list(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let workspace = value(matches, "workspace").map(str::to_owned);
    let cwd = if matches.get_flag("all") || workspace.is_some() {
        None
    } else {
        let cwd = value(matches, "cwd").map_or_else(current_dir, |path| Ok(path.to_owned()))?;
        Some(resolve_caller_path(
            &cwd,
            &select_daemon_target(global, false)?,
        ))
    };
    let mut client = connect_terminals(global).await?.into_inner();
    let terminals = fetch(&mut client, cwd, workspace).await;
    client.close().await;
    print_terminals(&Value::Array(terminals?.iter().map(row).collect()))
}

async fn create(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let target = select_daemon_target(global, false)?;
    let cwd = value(matches, "cwd").map(|path| resolve_caller_path(path, &target));
    let mut client = connect_terminals(global).await?;
    let place = place(&mut client, value(matches, "workspace"), cwd).await;
    let mut client = client.into_inner();
    let result = async {
        let (workspace_id, cwd) = place?;
        let payload = client
            .create_terminal(CreateTerminalOptions {
                cwd,
                workspace_id: Some(workspace_id),
                name: value(matches, "name").map(str::to_owned),
                ..Default::default()
            })
            .await?;
        match (payload.error.0, payload.terminal.0) {
            (None, Some(terminal)) => Ok(terminal),
            (error, _) => {
                Err(CliError::unknown(error.unwrap_or_else(|| {
                    "The daemon did not create a terminal".to_owned()
                })))
            }
        }
    }
    .await;
    client.close().await;
    print_terminals(&row(&result?.into()))
}

/// The workspace of a new terminal and the directory that it starts in.
async fn place(
    client: &mut crate::client::DaemonClient,
    workspace: Option<&str>,
    cwd: Option<String>,
) -> Result<(String, String), CliError> {
    if let Some(id) = workspace {
        if let Some(cwd) = cwd {
            return Ok((id.to_owned(), cwd));
        }
        let background = supports(client, "backgroundWorkspaces");
        return fetch_workspaces(client, background)
            .await?
            .into_iter()
            .find(|workspace| workspace.id == id && !workspace.workspace_directory.is_empty())
            .map(|workspace| (workspace.id, workspace.workspace_directory))
            .ok_or_else(|| {
                CliError::unknown(format!(
                    "Workspace {id} is not active or has no available directory"
                ))
            });
    }
    let cwd = cwd.map_or_else(current_dir, Ok)?;
    let request_id = new_request_id();
    let response = client
        .request_with_timeout(
            paseo_client::open_project_request(&request_id, &cwd),
            &request_id,
            std::time::Duration::MAX,
        )
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let SessionOutboundMessage::OpenProjectResponse { payload } = response else {
        return Err(CliError::unknown("expected open_project_response"));
    };
    match (payload.error.0, payload.workspace.0) {
        (None, Some(workspace)) => Ok((workspace.id, cwd)),
        (error, _) => Err(CliError::unknown(error.unwrap_or_else(|| {
            format!("The daemon did not open a workspace for {cwd}")
        }))),
    }
}

/// The terminal that `query` names: its ID, or the only one with that ID prefix or name.
/// Upstream `resolveTerminalIdentifier`.
fn resolve<'a>(query: &str, terminals: &'a [TerminalListItem]) -> Option<&'a str> {
    if query.is_empty() {
        return None;
    }
    if let Some(exact) = terminals.iter().find(|terminal| terminal.id == query) {
        return Some(&exact.id);
    }
    let lower = query.to_lowercase();
    let find = |matches: &dyn Fn(&TerminalListItem) -> bool| {
        terminals
            .iter()
            .filter(|terminal| matches(terminal))
            .map(|terminal| terminal.id.as_str())
            .collect::<Vec<_>>()
    };
    let prefixes = find(&|terminal| terminal.id.to_lowercase().starts_with(&lower));
    if let Some(first) = prefixes.first() {
        return (prefixes.len() == 1).then_some(first);
    }
    [
        find(&|terminal| terminal.name.to_lowercase() == lower),
        find(&|terminal| terminal.name.to_lowercase().contains(&lower)),
    ]
    .into_iter()
    .find_map(|names| (names.len() == 1).then(|| names[0]))
}

/// Connects and finds the terminal of the `terminal-id` argument.
async fn open(
    matches: &ArgMatches,
    global: &GlobalOptions,
) -> Result<(DaemonClient, String), CliError> {
    let query = value(matches, "terminal-id").unwrap_or_default();
    let mut client = connect_terminals(global).await?.into_inner();
    let found = fetch(&mut client, None, None).await.and_then(|terminals| {
        resolve(query, &terminals)
            .map(str::to_owned)
            .ok_or_else(|| {
                CliError::new(
                    "TERMINAL_NOT_FOUND",
                    format!("No terminal found matching: {query}"),
                )
                .with_details("Use `paseo terminal ls --all` to list available terminals.")
            })
    });
    match found {
        Ok(id) => Ok((client, id)),
        Err(error) => {
            client.close().await;
            Err(error)
        }
    }
}

async fn kill(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (mut client, id) = open(matches, global).await?;
    let result = client.kill_terminal(&id).await;
    client.close().await;
    if !result?.success {
        return Err(CliError::unknown(format!("Failed to kill terminal {id}")));
    }
    print_output(
        &json!({"terminalId": id, "success": true}),
        QuietId::Field("terminalId"),
        || {
            print_table(
                &[("ID", 8), ("SUCCESS", 8)],
                &[vec![short(&id), "true".to_owned()]],
            );
        },
    )
}

fn line_number(flag: &str, value: Option<&str>) -> Result<Option<i64>, CliError> {
    const MAX_SAFE: u64 = (1 << 53) - 1;
    value
        .map(|text| {
            text.parse::<i64>()
                .ok()
                .filter(|line| !text.starts_with('+') && line.unsigned_abs() <= MAX_SAFE)
                .ok_or_else(|| {
                    CliError::new(
                        "INVALID_LINE_NUMBER",
                        format!("Invalid {flag} value: {text}"),
                    )
                    .with_details("Use an integer line number.")
                })
        })
        .transpose()
}

async fn capture(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let start = if matches.get_flag("scrollback") {
        Some(0)
    } else {
        line_number("--start", value(matches, "start"))?
    };
    let end = line_number("--end", value(matches, "end"))?;
    let (mut client, id) = open(matches, global).await?;
    let request_id = new_request_id();
    let message = SessionInboundMessage::CaptureTerminal(Box::new(CaptureTerminalRequestPayload {
        terminal_id: id,
        start,
        end,
        strip_ansi: !matches.get_flag("ansi"),
        request_id: request_id.clone(),
    }));
    let response = client.request(message, &request_id).await;
    client.close().await;
    let SessionOutboundMessage::CaptureTerminalResponse { payload } = response? else {
        return Err(CliError::unknown("expected capture_terminal_response"));
    };
    let value = json!({
        "terminalId": payload.terminal_id,
        "lines": payload.lines,
        "totalLines": payload.total_lines,
    });
    print_output(&value, QuietId::Values(payload.lines.clone()), || {
        for line in &payload.lines {
            println!("{line}");
        }
    })
}

/// Upstream `resolveKeyToken` (packages/client/src/terminals/index.ts).
fn key_bytes(key: &str) -> &str {
    match key {
        "Enter" => "\r",
        "Tab" => "\t",
        "Escape" => "\u{1b}",
        "Space" => " ",
        "BSpace" => "\u{7f}",
        "C-c" => "\u{3}",
        "C-d" => "\u{4}",
        "C-z" => "\u{1a}",
        "C-l" => "\u{c}",
        "C-a" => "\u{1}",
        "C-e" => "\u{5}",
        text => text,
    }
}

async fn send_keys(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let literal = matches.get_flag("literal");
    let data = matches
        .get_many::<String>("keys")
        .into_iter()
        .flatten()
        .map(|key| if literal { key } else { key_bytes(key) })
        .collect::<String>();
    let sent = data.encode_utf16().count();
    let (mut client, id) = open(matches, global).await?;
    let result = client
        .send_terminal_input(&id, TerminalClientMessage::Input { data })
        .await;
    client.close().await;
    result?;
    print_output(
        &json!({"terminalId": id, "keysSent": sent}),
        QuietId::Values(Vec::new()),
        || {},
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_are_found_by_id_prefix_or_name() {
        let terminals = [("abc1", "Build"), ("abd2", "Dev server"), ("fff3", "Dev")]
            .map(|(id, name)| serde_json::from_value(json!({"id": id, "name": name})).unwrap());
        for (query, expected) in [
            ("abc1", Some("abc1")),
            ("ABC", Some("abc1")),
            ("ab", None),
            ("dev", Some("fff3")),
            ("server", Some("abd2")),
            ("d", None),
            ("", None),
        ] {
            assert_eq!(resolve(query, &terminals), expected, "{query}");
        }
    }

    #[test]
    fn line_numbers_are_integers() {
        assert_eq!(line_number("--start", Some("-20")).unwrap(), Some(-20));
        assert_eq!(line_number("--start", None).unwrap(), None);
        for text in ["", "1.5", "+1", "x", "9007199254740992"] {
            assert_eq!(
                line_number("--end", Some(text)).unwrap_err().code,
                "INVALID_LINE_NUMBER"
            );
        }
    }
}
