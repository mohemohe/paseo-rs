use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_client::{
    list_provider_models_request, providers_snapshot_request, set_daemon_config_request,
};
use paseo_protocol::{
    OptionalNullable, ProviderStatus, RefreshProvidersSnapshotRequestPayload,
    SessionInboundMessage, SessionOutboundMessage,
};
use serde_json::{Value, json};

use crate::client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id};
use crate::home::{GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::{CliError, QuietId, TableStyle, print_output, print_styled_table};

pub fn command() -> Command {
    Command::new("provider")
        .about("Manage agent providers")
        .subcommand_required(true)
        .subcommand(Command::new("ls").about("List available providers and status"))
        .subcommand(
            Command::new("diagnostic")
                .about("Show a provider diagnostic report")
                .arg(Arg::new("provider").required(true)),
        )
        .subcommand(
            Command::new("models")
                .about("List models for a provider")
                .arg(Arg::new("provider").required(true))
                .arg(
                    Arg::new("thinking")
                        .long("thinking")
                        .help("Include thinking option IDs for each model")
                        .action(ArgAction::SetTrue),
                ),
        )
        .subcommand(
            Command::new("add")
                .about("Add or configure a provider")
                .arg(Arg::new("id").required(true).help("Provider ID"))
                .arg(
                    Arg::new("extends")
                        .long("extends")
                        .help("Base provider to extend (e.g. acp, claude, codex)"),
                )
                .arg(
                    Arg::new("label")
                        .long("label")
                        .help("Display label for the provider"),
                )
                .arg(
                    Arg::new("description")
                        .long("description")
                        .help("Description for the provider"),
                )
                .arg(
                    Arg::new("command")
                        .long("command")
                        .allow_hyphen_values(true)
                        .action(ArgAction::Append)
                        .help("Executable and arguments for the provider (repeatable)"),
                )
                .arg(
                    Arg::new("env")
                        .long("env")
                        .value_name("KEY=VALUE")
                        .action(ArgAction::Append)
                        .help("Environment variable for the provider (repeatable)"),
                )
                .arg(
                    Arg::new("disabled")
                        .long("disabled")
                        .action(ArgAction::SetTrue)
                        .help("Add the provider in disabled state"),
                ),
        )
        .subcommand(
            Command::new("remove")
                .about("Remove a configured provider")
                .arg(Arg::new("id").required(true).help("Provider ID")),
        )
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("ls", _)) => list(global).await,
        Some(("diagnostic", args)) => {
            diagnostic(global, args.get_one::<String>("provider").unwrap()).await
        }
        Some(("models", args)) => {
            models(
                global,
                args.get_one::<String>("provider").unwrap(),
                args.get_flag("thinking"),
            )
            .await
        }
        Some(("add", args)) => add(global, args).await,
        Some(("remove", args)) => remove(global, args.get_one::<String>("id").unwrap()).await,
        _ => unreachable!("clap requires a provider subcommand"),
    }
}

fn parse_env_pairs(values: Vec<&String>) -> Result<serde_json::Map<String, Value>, CliError> {
    let mut map = serde_json::Map::new();
    for raw in values {
        let Some((key, val)) = raw.split_once('=') else {
            return Err(CliError::new(
                "INVALID_ENV",
                format!("Invalid --env entry `{raw}`: expected KEY=VALUE"),
            ));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(CliError::new(
                "INVALID_ENV",
                format!("Invalid --env entry `{raw}`: key cannot be empty"),
            ));
        }
        map.insert(key.to_owned(), Value::String(val.to_owned()));
    }
    Ok(map)
}

pub(crate) fn build_add_provider_patch(matches: &ArgMatches) -> Result<(String, Value), CliError> {
    let id = matches
        .get_one::<String>("id")
        .unwrap()
        .trim()
        .to_lowercase();
    if id.is_empty() {
        return Err(CliError::new(
            "INVALID_PROVIDER_ID",
            "Provider ID cannot be empty",
        ));
    }
    let mut entry = serde_json::Map::new();
    entry.insert(
        "enabled".to_owned(),
        Value::Bool(!matches.get_flag("disabled")),
    );
    if let Some(extends) = matches.get_one::<String>("extends") {
        let extends = extends.trim();
        if !extends.is_empty() {
            entry.insert("extends".to_owned(), Value::String(extends.to_owned()));
        }
    }
    if let Some(label) = matches.get_one::<String>("label") {
        entry.insert("label".to_owned(), Value::String(label.clone()));
    }
    if let Some(description) = matches.get_one::<String>("description") {
        entry.insert("description".to_owned(), Value::String(description.clone()));
    }
    if let Some(cmd) = matches.get_many::<String>("command") {
        let argv: Vec<Value> = cmd.map(|s| Value::String(s.clone())).collect();
        if !argv.is_empty() {
            entry.insert("command".to_owned(), Value::Array(argv));
        }
    }
    if let Some(envs) = matches.get_many::<String>("env") {
        let map = parse_env_pairs(envs.collect())?;
        if !map.is_empty() {
            entry.insert("env".to_owned(), Value::Object(map));
        }
    }
    Ok((
        id.clone(),
        json!({
            "providers": {
                id: Value::Object(entry),
            }
        }),
    ))
}

async fn refresh_snapshot(
    global: &GlobalOptions,
    providers: Option<Vec<String>>,
) -> Result<(), CliError> {
    let id = new_request_id();
    let request = SessionInboundMessage::RefreshProvidersSnapshot(Box::new(
        RefreshProvidersSnapshotRequestPayload {
            request_id: id.clone(),
            cwd: None,
            providers,
        },
    ));
    let _ = provider_request(global, request, &id, Duration::from_secs(60)).await?;
    Ok(())
}

async fn add(global: &GlobalOptions, matches: &ArgMatches) -> Result<(), CliError> {
    let (provider_id, patch) = build_add_provider_patch(matches)?;
    let req_id = new_request_id();
    let request = set_daemon_config_request(&req_id, patch);
    let response = provider_request(global, request, &req_id, Duration::from_secs(30)).await?;
    let SessionOutboundMessage::SetDaemonConfigResponse { .. } = response else {
        return Err(CliError::unknown("Unexpected set_daemon_config response"));
    };
    let _ = refresh_snapshot(global, Some(vec![provider_id.clone()])).await;
    let value = json!({ "provider": provider_id, "added": true });
    print_output(&value, QuietId::Field("provider"), || {
        println!("Added provider '{provider_id}'");
    })
}

async fn remove(global: &GlobalOptions, provider: &str) -> Result<(), CliError> {
    let provider_id = provider.trim().to_lowercase();
    if provider_id.is_empty() {
        return Err(CliError::new(
            "INVALID_PROVIDER_ID",
            "Provider ID cannot be empty",
        ));
    }
    let patch = json!({
        "providers": {
            provider_id.clone(): Value::Null,
        }
    });
    let req_id = new_request_id();
    let request = set_daemon_config_request(&req_id, patch);
    let response = provider_request(global, request, &req_id, Duration::from_secs(30)).await?;
    let SessionOutboundMessage::SetDaemonConfigResponse { .. } = response else {
        return Err(CliError::unknown("Unexpected set_daemon_config response"));
    };
    let _ = refresh_snapshot(global, None).await;
    let value = json!({ "provider": provider_id, "removed": true });
    print_output(&value, QuietId::Field("provider"), || {
        println!("Removed provider '{provider_id}'");
    })
}

async fn list(global: &GlobalOptions) -> Result<(), CliError> {
    let id = new_request_id();
    let response =
        super::daemon_request(global, providers_snapshot_request(&id, None), &id).await?;
    let SessionOutboundMessage::GetProvidersSnapshotResponse { payload } = response else {
        return Err(CliError::unknown("Unexpected providers snapshot response"));
    };
    let entries = payload.resolved_entries().map_err(CliError::unknown)?;
    let rows = entries
        .into_iter()
        .map(|entry| {
            let enabled = if entry.is_enabled() {
                "Enabled"
            } else {
                "Disabled"
            };
            let status = match entry.status {
                ProviderStatus::Ready => "available",
                _ => entry.status.as_str(),
            };
            let default_mode = match &entry.default_mode_id {
                OptionalNullable::Value(mode) => mode.as_str(),
                _ => "default",
            };
            let modes = entry
                .modes
                .unwrap_or_default()
                .into_iter()
                .map(|mode| mode.label)
                .collect::<Vec<_>>();
            json!({
                "provider": entry.provider,
                "label": entry.label.as_ref().unwrap_or(&entry.provider),
                "status": status,
                "enabled": enabled,
                "defaultMode": default_mode,
                "modes": modes.join(", "),
            })
        })
        .collect();
    render(
        rows,
        "provider",
        &[
            ("PROVIDER", 12, "provider"),
            ("LABEL", 16, "label"),
            ("STATUS", 12, "status"),
            ("ENABLED", 10, "enabled"),
            ("DEFAULT MODE", 14, "defaultMode"),
            ("MODES", 30, "modes"),
        ],
    )
}

async fn provider_request(
    global: &GlobalOptions,
    request: SessionInboundMessage,
    id: &str,
    timeout: Duration,
) -> Result<SessionOutboundMessage, CliError> {
    let target = select_daemon_target(global, false)?;
    let connection = resolve_connection_target(&target)?;
    let mut client = DaemonClient::connect(
        &connection.listen,
        &connection.client_home,
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await
    .map_err(crate::client::ClientError::into_cli_error)?;
    let response = client.request_with_timeout(request, id, timeout).await;
    client.close().await;
    response.map_err(crate::client::ClientError::into_cli_error)
}

async fn diagnostic(global: &GlobalOptions, provider: &str) -> Result<(), CliError> {
    let id = new_request_id();
    let request = paseo_client::DaemonClient::provider_diagnostic_request(
        &id,
        &provider.trim().to_lowercase(),
    );
    let response = provider_request(global, request, &id, Duration::from_secs(180)).await?;
    let SessionOutboundMessage::ProviderDiagnosticResponse { payload } = response else {
        return Err(CliError::unknown("Unexpected provider diagnostic response"));
    };
    let value = json!({"provider": payload.provider, "diagnostic": payload.diagnostic});
    print_output(&value, QuietId::Field("provider"), || {
        println!("{}", payload.diagnostic);
    })
}

async fn models(global: &GlobalOptions, provider: &str, thinking: bool) -> Result<(), CliError> {
    let id = new_request_id();
    let request = list_provider_models_request(&id, &provider.to_lowercase(), None);
    let response = provider_request(global, request, &id, Duration::from_secs(90)).await?;
    let SessionOutboundMessage::ListProviderModelsResponse { payload } = response else {
        return Err(CliError::unknown("Unexpected provider models response"));
    };
    if let OptionalNullable::Value(error) = payload.error
        && !error.is_empty()
    {
        return Err(CliError::new(
            "PROVIDER_ERROR",
            format!("Failed to fetch models for {provider}: {error}"),
        ));
    }
    let rows = payload
        .models
        .unwrap_or_default()
        .into_iter()
        .map(|model| {
            let ids = model
                .thinking_options
                .unwrap_or_default()
                .into_iter()
                .map(|option| option.id)
                .collect::<Vec<_>>();
            let options = ids.join(", ");
            json!({
                "model": model.label,
                "id": model.id,
                "description": model.description.unwrap_or_default(),
                "thinkingOptionIds": ids,
                "defaultThinkingOptionId": model.default_thinking_option_id,
                "thinkingOptions": if options.is_empty() { "none" } else { &options },
            })
        })
        .collect();
    let mut columns = vec![("ID", 30, "id"), ("MODEL", 30, "model")];
    if thinking {
        columns.extend([
            ("THINKING IDS", 40, "thinkingOptions"),
            ("DEFAULT THINKING", 18, "defaultThinkingOptionId"),
        ]);
    } else {
        columns.push(("DESCRIPTION", 40, "description"));
    }
    render(rows, "id", &columns)
}

fn render(rows: Vec<Value>, id: &str, columns: &[(&str, usize, &str)]) -> Result<(), CliError> {
    let value = Value::Array(rows);
    print_output(&value, QuietId::Field(id), || {
        let headers = columns
            .iter()
            .map(|&(name, width, _)| (name, width))
            .collect::<Vec<_>>();
        let cells = value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|&(_, _, field)| {
                        let fallback = if field == "defaultThinkingOptionId" {
                            "auto"
                        } else {
                            ""
                        };
                        row[field].as_str().unwrap_or(fallback).to_owned()
                    })
                    .collect()
            })
            .collect::<Vec<_>>();
        print_styled_table(&headers, &cells, TableStyle::ProviderList);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_add_provider_patch_includes_fields() {
        let matches = command()
            .try_get_matches_from([
                "provider",
                "add",
                "my-acp",
                "--extends",
                "acp",
                "--label",
                "My ACP",
                "--description",
                "Custom ACP agent",
                "--command",
                "my-acp",
                "--command",
                "--acp",
                "--env",
                "FOO=bar",
                "--disabled",
            ])
            .unwrap();
        let (_, args) = matches.subcommand().unwrap();
        let (id, patch) = build_add_provider_patch(args).unwrap();
        assert_eq!(id, "my-acp");
        assert_eq!(
            patch,
            json!({
                "providers": {
                    "my-acp": {
                        "enabled": false,
                        "extends": "acp",
                        "label": "My ACP",
                        "description": "Custom ACP agent",
                        "command": ["my-acp", "--acp"],
                        "env": { "FOO": "bar" }
                    }
                }
            })
        );
    }

    #[test]
    fn build_add_provider_patch_rejects_bad_env() {
        let matches = command()
            .try_get_matches_from(["provider", "add", "my-acp", "--env", "NO_EQUALS"])
            .unwrap();
        let (_, args) = matches.subcommand().unwrap();
        assert!(build_add_provider_patch(args).is_err());
    }
}
