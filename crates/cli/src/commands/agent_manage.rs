use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_client::{set_agent_mode_request, set_agent_thinking_request};
use paseo_protocol::{AgentSnapshot, SessionInboundMessage, SessionOutboundMessage};
use serde_json::{Value, json};

use super::{connect, display_model, resolve_agent, shorten_home_path};
use crate::client::{DaemonClient, new_request_id};
use crate::home::GlobalOptions;
use crate::output::{CliError, QuietId, print_output, print_table};

fn id_arg() -> Arg {
    Arg::new("id").help("Agent ID (or prefix)")
}

pub(super) fn open_command() -> Command {
    Command::new("open")
        .about("Open an existing agent in Paseo Desktop")
        .arg(id_arg().value_name("agent-id").help("Existing agent ID"))
        .arg(
            Arg::new("server")
                .long("server")
                .value_name("server-id")
                .help("Server ID (defaults to the local daemon)"),
        )
}

pub(super) async fn open(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let id = args
        .get_one::<String>("id")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| CliError::new("MISSING_AGENT_ID", "Agent ID is required."))?;
    let (server, agent) = match args.get_one::<String>("server").map(|v| v.trim()) {
        Some(server) if !server.is_empty() => (server.to_owned(), id.to_owned()),
        _ => resolve_open_target(global, id).await?,
    };
    launch_desktop(&agent_url(&server, &agent))?;
    let data = json!({"serverId": server, "agentId": agent, "status": "opened"});
    print_output(&data, QuietId::Field("agentId"), || {
        print_table(
            &[("AGENT ID", 0), ("SERVER ID", 0), ("STATUS", 0)],
            &[vec![agent, server, "opened".to_owned()]],
        )
    })
}

async fn resolve_open_target(
    global: &GlobalOptions,
    id: &str,
) -> Result<(String, String), CliError> {
    let unavailable = || {
        CliError::new(
            "SERVER_ID_UNAVAILABLE",
            "The daemon did not report a server ID.",
        )
    };
    let mut client = connect(global).await.map_err(|err| {
        // The protocol requires serverId, so a missing field fails during the handshake.
        if err.message.starts_with("invalid daemon handshake frame:")
            && err.message.contains("missing field `serverId`")
        {
            unavailable()
        } else {
            err
        }
    })?;
    let server = client.server_info().server_id.as_str().trim().to_owned();
    let result = if server.is_empty() {
        Err(unavailable())
    } else {
        resolve_agent(&mut client, id)
            .await
            .map(|agent| (server, agent.id))
            .map_err(|err| {
                if err.code == "AGENT_NOT_FOUND" {
                    err.with_details(r#"Use "paseo ls" to list available agents"#)
                } else {
                    CliError::new(
                        "OPEN_FAILED",
                        format!("Failed to open agent: {}", err.message),
                    )
                }
            })
    };
    client.close().await;
    result
}

fn agent_url(server: &str, agent: &str) -> String {
    fn encode_component(value: &str) -> String {
        use std::fmt::Write;
        let mut encoded = String::with_capacity(value.len());
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                encoded.push(char::from(byte));
            } else {
                write!(encoded, "%{byte:02X}").expect("writing to a String cannot fail");
            }
        }
        encoded
    }
    format!(
        "paseo://h/{}/agent/{}",
        encode_component(server),
        encode_component(agent)
    )
}

fn macos_app(locations: &[PathBuf]) -> Option<PathBuf> {
    ["Paseo.rs.app", "Paseo.app"]
        .into_iter()
        .flat_map(|name| locations.iter().map(move |dir| dir.join(name)))
        .find(|path| path.exists())
}

fn desktop_app() -> Option<PathBuf> {
    let (system, user): (&[&str], Option<PathBuf>) = match std::env::consts::OS {
        "macos" => {
            let mut locations = vec![PathBuf::from("/Applications")];
            if let Some(home) = std::env::home_dir() {
                locations.push(home.join("Applications"));
            }
            return macos_app(&locations);
        }
        "linux" => (
            &["/usr/bin/Paseo", "/opt/Paseo/Paseo"],
            std::env::home_dir().map(|p| p.join("Applications/Paseo.AppImage")),
        ),
        "windows" => (
            &[],
            std::env::var_os("LOCALAPPDATA")
                .filter(|p| !p.is_empty())
                .map(|p| PathBuf::from(p).join("Programs/Paseo/Paseo.exe")),
        ),
        _ => return None,
    };
    system
        .iter()
        .map(PathBuf::from)
        .chain(user)
        .find(|path| path.exists())
}

fn launch_plan<'a>(macos: bool, app: &'a Path, url: &'a str) -> (&'a OsStr, Vec<&'a OsStr>) {
    if macos {
        (
            OsStr::new("open"),
            vec![
                "-n".as_ref(),
                "-g".as_ref(),
                "-a".as_ref(),
                app.as_os_str(),
                "--args".as_ref(),
                url.as_ref(),
            ],
        )
    } else {
        (app.as_os_str(), vec![url.as_ref()])
    }
}

fn launch_desktop(url: &str) -> Result<(), CliError> {
    if std::env::var_os("PASEO_DESKTOP_CLI").as_deref() == Some(OsStr::new("1")) {
        return Err(CliError::unknown(
            "Cannot open Paseo Desktop while running in desktop CLI passthrough mode.",
        ));
    }
    let app = desktop_app().ok_or_else(|| CliError::unknown("Paseo desktop app not found. Install it from https://github.com/getpaseo/paseo/releases"))?;
    let (program, args) = launch_plan(cfg!(target_os = "macos"), &app, url);
    let mut command = ProcessCommand::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("ELECTRON_NO_ATTACH_CONSOLE")
        .env_remove("PASEO_NODE_ENV");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        command.creation_flags(0x00000008 | 0x00000200);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|err| CliError::unknown(err.to_string()))
}

pub(super) fn inspect_command() -> Command {
    Command::new("inspect")
        .about("Show detailed information about an agent")
        .arg(id_arg())
}

pub(super) fn mode_command() -> Command {
    Command::new("mode")
        .about("Change an agent's operational mode")
        .arg(id_arg().required(true))
        .arg(Arg::new("mode").help("Mode to set (required unless --list)"))
        .arg(
            Arg::new("list")
                .long("list")
                .action(ArgAction::SetTrue)
                .help("List available modes for this agent"),
        )
}

pub(super) fn update_command() -> Command {
    Command::new("update")
        .about("Update an agent's settings or metadata")
        .arg(id_arg())
        .arg(
            Arg::new("name")
                .long("name")
                .help("Update the agent's display name"),
        )
        .arg(
            Arg::new("thinking")
                .long("thinking")
                .value_name("id")
                .help("Update the agent's thinking option ID"),
        )
        .arg(
            Arg::new("label")
                .long("label")
                .action(ArgAction::Append)
                .help(
                    "Add/set label(s) on the agent (can be used multiple times or comma-separated)",
                ),
        )
}

fn parse_labels<'a>(
    raw: impl Iterator<Item = &'a str>,
) -> Result<BTreeMap<String, String>, CliError> {
    let mut labels = BTreeMap::new();
    for label in raw
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let invalid = || CliError::new("INVALID_LABEL", format!("Invalid label format: {label}"));
        let (key, value) = label
            .split_once('=')
            .ok_or_else(|| invalid().with_details("Labels must be in key=value format"))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(
                invalid().with_details("Labels must include a non-empty key in key=value format")
            );
        }
        labels.insert(key.to_owned(), value.to_owned());
    }
    Ok(labels)
}

enum Operation<'a> {
    Inspect,
    ListModes,
    Mode(&'a str),
    Metadata {
        name: Option<String>,
        labels: BTreeMap<String, String>,
    },
    Thinking(&'a str),
}

fn changes(args: &ArgMatches) -> Result<Operation<'_>, CliError> {
    let name = args.get_one::<String>("name").map(|s| s.trim());
    if name == Some("") {
        return Err(CliError::new("INVALID_NAME", "Name cannot be empty")
            .with_details("Use --name <name> with a non-empty value"));
    }
    let labels = parse_labels(
        args.get_many::<String>("label")
            .into_iter()
            .flatten()
            .map(String::as_str),
    )?;
    let metadata = name.is_some() || !labels.is_empty();
    match args.get_one::<String>("thinking").map(|s| s.trim()) {
        Some("") => Err(
            CliError::new("INVALID_THINKING_OPTION", "--thinking cannot be empty").with_details(
                concat!(
                    "Provide a thinking option ID. Use ",
                    r#""paseo provider models <provider> --thinking" to list valid IDs."#
                ),
            ),
        ),
        Some(_) if metadata => Err(CliError::new(
            "INVALID_OPTIONS",
            "--thinking cannot be combined with --name or --label",
        )
        .with_details("Run separate agent update commands for runtime settings and metadata.")),
        Some(id) => Ok(Operation::Thinking(id)),
        None if metadata => Ok(Operation::Metadata {
            name: name.map(str::to_owned),
            labels,
        }),
        None => Err(
            CliError::new("NO_CHANGES_PROVIDED", "Nothing to update").with_details(
                "Provide at least one of: --name <name>, --label <key=value>, --thinking <id>",
            ),
        ),
    }
}

pub(super) async fn run(
    command: &str,
    args: &ArgMatches,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    let id = args
        .get_one::<String>("id")
        .map(String::as_str)
        .unwrap_or_default();
    if command != "mode" && id.trim().is_empty() {
        return Err(
            CliError::new("MISSING_AGENT_ID", "Agent ID is required").with_details(
                if command == "inspect" {
                    "Usage: paseo agent inspect <id>"
                } else {
                    "Usage: paseo agent update <id> [--name <name>] [--label <key=value>]"
                },
            ),
        );
    }
    let op = match command {
        "inspect" => Operation::Inspect,
        "update" => changes(args)?,
        "mode" if args.get_flag("list") => Operation::ListModes,
        "mode" => Operation::Mode(
            args.get_one::<String>("mode")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CliError::new(
                        "MISSING_ARGUMENT",
                        "Mode argument required unless --list is specified",
                    )
                    .with_details(
                        "Usage: paseo agent mode <id> <mode> | paseo agent mode --list <id>",
                    )
                })?,
        ),
        _ => unreachable!(),
    };
    let (code, action) = match op {
        Operation::Inspect => ("INSPECT_FAILED", "inspect agent"),
        Operation::ListModes => ("MODE_OPERATION_FAILED", "list modes"),
        Operation::Mode(_) => ("MODE_OPERATION_FAILED", "set mode"),
        _ => ("UPDATE_FAILED", "update agent"),
    };
    let mut client = connect(global).await?;
    let result = execute(&mut client, id, op).await;
    client.close().await;
    result.map_err(|err| match err.code.as_str() {
        "AGENT_NOT_FOUND" if command == "mode" => {
            CliError::new("AGENT_NOT_FOUND", format!("No agent found matching: {id}"))
                .with_details("Use `paseo ls` to list available agents")
        }
        "AGENT_NOT_FOUND" => err.with_details(r#"Use "paseo ls" to list available agents"#),
        "DAEMON_UPDATE_REQUIRED" => err,
        _ => CliError::new(code, format!("Failed to {action}: {}", err.message)),
    })
}

async fn execute(client: &mut DaemonClient, id: &str, op: Operation<'_>) -> Result<(), CliError> {
    let agent = resolve_agent(client, id).await?;
    let id = &agent.id;
    let request_id = new_request_id();
    let (message, fallback) = match op {
        Operation::Inspect => return inspect(&agent),
        Operation::ListModes => return list_modes(&agent),
        Operation::Mode(mode) => (
            set_agent_mode_request(&request_id, id, mode, None),
            "setAgentMode rejected",
        ),
        Operation::Thinking(thinking) => {
            if client
                .server_info()
                .features
                .as_ref()
                .and_then(|f| f.get("agentThinkingUpdate"))
                != Some(&Value::Bool(true))
            {
                return Err(CliError::new(
                    "DAEMON_UPDATE_REQUIRED",
                    "Update the host to use agent thinking updates.",
                ));
            }
            (
                set_agent_thinking_request(&request_id, id, Some(thinking), None),
                "setAgentThinkingOption rejected",
            )
        }
        Operation::Metadata {
            ref name,
            ref labels,
        } => (
            SessionInboundMessage::UpdateAgent {
                request_id: request_id.clone(),
                agent_id: id.clone(),
                name: name.clone(),
                labels: (!labels.is_empty()).then(|| labels.clone()),
            },
            "updateAgent rejected",
        ),
    };
    let response = client
        .request(message, &request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error)?;
    let ack = match (&op, response) {
        (Operation::Mode(_), SessionOutboundMessage::SetAgentModeResponse { payload })
        | (Operation::Thinking(_), SessionOutboundMessage::SetAgentThinkingResponse { payload })
        | (Operation::Metadata { .. }, SessionOutboundMessage::UpdateAgentResponse { payload }) => {
            payload
        }
        _ => return Err(CliError::unknown("Unexpected agent action response")),
    };
    if !ack.accepted {
        return Err(CliError::unknown(
            ack.error
                .as_option()
                .map(String::as_str)
                .unwrap_or(fallback),
        ));
    }
    if let Operation::Mode(mode) = op {
        let short: String = id.chars().take(7).collect();
        return print_output(
            &json!({"agentId": short, "mode": mode}),
            QuietId::Field("agentId"),
            || {
                print_table(
                    &[("AGENT ID", 12), ("MODE", 20)],
                    &[vec![short, mode.into()]],
                )
            },
        );
    }
    let updated = resolve_agent(client, id).await.map_err(|e| {
        if e.code == "AGENT_NOT_FOUND" {
            CliError::unknown(format!("Agent not found after update: {id}"))
        } else {
            e
        }
    })?;
    let notice = if matches!(op, Operation::Thinking(_)) {
        json!(ack.notice.as_value())
    } else {
        Value::Null
    };
    print_update(&updated, &notice)
}

fn print_update(a: &AgentSnapshot, notice: &Value) -> Result<(), CliError> {
    let labels = if a.labels.is_empty() {
        "-".to_owned()
    } else {
        a.labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let thinking = a.effective_thinking_option_id.as_value();
    let value = json!({
        "agentId": a.id, "name": a.title, "labels": labels,
        "thinkingOptionId": thinking, "noticeType": notice["type"], "notice": notice["message"],
    });
    print_output(&value, QuietId::Field("agentId"), || {
        print_table(
            &[
                ("AGENT ID", 0),
                ("NAME", 0),
                ("LABELS", 0),
                ("THINKING", 0),
                ("NOTICE", 0),
            ],
            &[vec![
                a.id.clone(),
                a.title.as_option().cloned().unwrap_or_default(),
                labels,
                thinking.cloned().unwrap_or_default(),
                notice["message"].as_str().unwrap_or_default().into(),
            ]],
        )
    })
}

fn list_modes(a: &AgentSnapshot) -> Result<(), CliError> {
    let items = a
        .available_modes
        .iter()
        .map(|m| {
            let mut item = json!({"id": m.id, "label": m.label});
            if let Some(description) = &m.description {
                item["description"] = json!(description);
            }
            item
        })
        .collect();
    print_output(&Value::Array(items), QuietId::Field("id"), || {
        let rows = a
            .available_modes
            .iter()
            .map(|m| {
                vec![
                    m.id.clone(),
                    m.label.clone(),
                    m.description.clone().unwrap_or_default(),
                ]
            })
            .collect::<Vec<_>>();
        print_table(&[("MODE", 15), ("LABEL", 25), ("DESCRIPTION", 40)], &rows);
    })
}

fn inspect(a: &AgentSnapshot) -> Result<(), CliError> {
    let model = display_model(
        a.runtime_info
            .as_ref()
            .and_then(|i| i.model.as_value())
            .map(String::as_str),
        a.model.as_option().map(String::as_str),
    );
    let archived = a.archived_at.as_value();
    let caps = &a.capabilities;
    let usage = a.last_usage.as_ref().map(|u| {
        json!({
            "InputTokens": u.input_tokens.unwrap_or_default() as u64,
            "OutputTokens": u.output_tokens.unwrap_or_default() as u64,
            "CachedTokens": u.cached_input_tokens.unwrap_or_default() as u64,
            "CostUsd": u.total_cost_usd.unwrap_or_default(),
        })
    });
    let data = json!({
        "Id": a.id, "Name": a.title.as_option().map(String::as_str).unwrap_or("-"),
        "Provider": a.provider, "Model": model.as_deref().unwrap_or("-"),
        "Thinking": a.effective_thinking_option_id.as_value().map(String::as_str).unwrap_or("auto"),
        "Status": a.status, "Archived": archived.is_some(), "ArchivedAt": archived,
        "Mode": a.current_mode_id.as_option().map(String::as_str).unwrap_or("default"),
        "Cwd": a.cwd, "CreatedAt": a.created_at, "UpdatedAt": a.updated_at,
        "LastUsage": usage,
        "Capabilities": {
            "Streaming": caps.supports_streaming, "Persistence": caps.supports_session_persistence,
            "DynamicModes": caps.supports_dynamic_modes, "McpServers": caps.supports_mcp_servers,
        },
        "AvailableModes": a.available_modes.iter().map(|m|json!({"id": m.id, "label": m.label})).collect::<Vec<_>>(),
        "PendingPermissions": a.pending_permissions.iter().map(|p|json!({"id": p.id, "tool": p.name})).collect::<Vec<_>>(),
        "Worktree": a.labels.get("paseo.worktree"), "ParentAgentId": a.labels.get("paseo.parent-agent-id"),
    });
    let scalar = |key: &str| {
        vec![
            key.to_owned(),
            match &data[key] {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            },
        ]
    };
    let mut rows = [
        "Id",
        "Name",
        "Provider",
        "Model",
        "Thinking",
        "Status",
        "Archived",
        "ArchivedAt",
        "Mode",
    ]
    .into_iter()
    .map(scalar)
    .collect::<Vec<_>>();
    rows.push(vec!["Cwd".into(), shorten_home_path(&a.cwd)]);
    rows.extend([scalar("CreatedAt"), scalar("UpdatedAt")]);
    if let Some(u) = usage {
        let cost = u["CostUsd"].as_f64().unwrap_or_default();
        let precision = if cost != 0.0 && cost < 0.01 { 4 } else { 2 };
        rows.push(vec![
            "LastUsage".into(),
            format!(
                "InputTokens: {}, OutputTokens: {}, CachedTokens: {}, CostUsd: ${cost:.precision$}",
                u["InputTokens"], u["OutputTokens"], u["CachedTokens"]
            ),
        ]);
    }
    rows.push(vec![
        "Capabilities".into(),
        format!(
            "Streaming: {}, Persistence: {}, DynamicModes: {}, McpServers: {}",
            caps.supports_streaming,
            caps.supports_session_persistence,
            caps.supports_dynamic_modes,
            caps.supports_mcp_servers
        ),
    ]);
    if !a.available_modes.is_empty() {
        rows.push(vec![
            "AvailableModes".into(),
            a.available_modes
                .iter()
                .map(|m| format!("{} ({})", m.id, m.label))
                .collect::<Vec<_>>()
                .join(", "),
        ]);
    }
    rows.push(vec![
        "PendingPermissions".into(),
        if a.pending_permissions.is_empty() {
            "[]".into()
        } else {
            a.pending_permissions
                .iter()
                .map(|p| format!("{} ({})", p.id, p.name))
                .collect::<Vec<_>>()
                .join(", ")
        },
    ]);
    rows.extend([scalar("Worktree"), scalar("ParentAgentId")]);
    let keys = rows.iter().map(|row| row[0].clone()).collect();
    print_output(&data, QuietId::Values(keys), || {
        print_table(&[("KEY", 0), ("VALUE", 0)], &rows)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_url_encodes_each_utf8_component() {
        assert_eq!(
            agent_url("a/Z ?#%", "猫+&:="),
            "paseo://h/a%2FZ%20%3F%23%25/agent/%E7%8C%AB%2B%26%3A%3D"
        );
        assert_eq!(
            agent_url("Az09", "-_.!~*'()"),
            "paseo://h/Az09/agent/-_.!~*'()"
        );
    }

    #[test]
    fn macos_prefers_rust_bundle_before_upstream() -> std::io::Result<()> {
        let apps = tempfile::tempdir()?;
        let rust = apps.path().join("Paseo.rs.app");
        std::fs::create_dir(&rust)?;
        std::fs::create_dir(apps.path().join("Paseo.app"))?;
        assert_eq!(macos_app(&[apps.path().to_owned()]), Some(rust));
        Ok(())
    }

    #[test]
    fn macos_prefers_user_rust_bundle_over_system_upstream() -> std::io::Result<()> {
        let system = tempfile::tempdir()?;
        let user = tempfile::tempdir()?;
        let rust = user.path().join("Paseo.rs.app");
        std::fs::create_dir(system.path().join("Paseo.app"))?;
        std::fs::create_dir(&rust)?;
        let locations = [system.path().to_owned(), user.path().to_owned()];
        assert_eq!(macos_app(&locations), Some(rust));
        Ok(())
    }

    #[test]
    fn desktop_launch_arguments() {
        let url = "paseo://h/server/agent/id";
        let app = Path::new("/My Apps/Paseo.app");
        let (program, args) = launch_plan(true, app, url);
        assert_eq!(program, "open");
        assert_eq!(
            args,
            ["-n", "-g", "-a", "/My Apps/Paseo.app", "--args", url].map(OsStr::new)
        );
        for app in ["/usr/bin/Paseo", r"C:\Programs\Paseo\Paseo.exe"] {
            let (program, args) = launch_plan(false, Path::new(app), url);
            assert_eq!(program, app);
            assert_eq!(args, [OsStr::new(url)]);
        }
    }

    #[test]
    fn labels_preserve_values_and_replace_duplicates() {
        let labels = parse_labels(["x=old, , y = a=b , ", " x =new,empty="].into_iter()).unwrap();
        assert_eq!(labels["x"], "new");
        assert_eq!(labels["y"], " a=b");
        assert_eq!(labels["empty"], "");
        assert_eq!(labels.len(), 3);
    }
    #[test]
    fn labels_require_separator_and_key() {
        for input in ["x=1,bad", " =value"] {
            assert_eq!(
                parse_labels([input].into_iter()).unwrap_err().code,
                "INVALID_LABEL"
            );
        }
    }
}
