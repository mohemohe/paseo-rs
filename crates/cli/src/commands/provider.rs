use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_client::{list_provider_models_request, providers_snapshot_request};
use paseo_protocol::{
    OptionalNullable, ProviderStatus, SessionInboundMessage, SessionOutboundMessage,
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
        _ => unreachable!("clap requires a provider subcommand"),
    }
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
