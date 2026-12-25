use std::path::Path;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_client::daemon_config_reload_request;
use paseo_core::config::{
    ConfigPathError, get_persisted_config_value, set_persisted_config_value,
    unset_persisted_config_value,
};
use paseo_protocol::{DaemonConfigReloadResponsePayload, SessionOutboundMessage};
use serde_json::{Value, json};

use crate::client::{ClientError, DaemonClient, new_request_id};
use crate::home::{
    DaemonTarget, GlobalOptions, normalize_host_target, read_running_lock, select_daemon_target,
};
use crate::output::{CliError, QuietId, print_output};

pub fn command() -> Command {
    Command::new("config")
        .about("Read or edit persistent local configuration (local operation)")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(Command::new("get").arg(Arg::new("path")))
        .subcommand(
            Command::new("set")
                .arg(Arg::new("path").required(true))
                .arg(
                    Arg::new("value")
                        .required(true)
                        .allow_negative_numbers(true),
                )
                .arg(
                    Arg::new("string")
                        .long("string")
                        .action(ArgAction::SetTrue)
                        .help("Interpret value literally as a string"),
                ),
        )
        .subcommand(Command::new("unset").arg(Arg::new("path").required(true)))
}

impl From<ConfigPathError> for CliError {
    fn from(error: ConfigPathError) -> Self {
        Self::new(error.code, error.message)
    }
}

fn sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "token",
        "secret",
        "authorization",
        "apikey",
        "api_key",
        "api-key",
        "privatekey",
        "private_key",
        "private-key",
        "accesskey",
        "access_key",
        "access-key",
    ]
    .iter()
    .any(|term| key.contains(term))
}

fn redact(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, item) in fields {
                if sensitive(key) {
                    *item = json!("[redacted]");
                } else {
                    redact(item);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

pub async fn run(matches: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let DaemonTarget::Instance { home } = select_daemon_target(global, true)? else {
        return Err(CliError::new(
            "LOCAL_OPERATION",
            "Configuration edits require --home",
        ));
    };
    let (action, args) = matches.subcommand().expect("required config subcommand");
    let path = args.get_one::<String>("path").map(String::as_str);
    let quiet = QuietId::Values(vec!["configuration".into()]);
    if action == "get" {
        let configured = get_persisted_config_value(&home, path)?;
        let set = configured.is_some();
        let mut value = configured.unwrap_or(Value::Null);
        if path.is_some_and(sensitive) {
            value = json!("[redacted]");
        } else {
            redact(&mut value);
        }
        let data = json!({"source":"configured", "path":path, "set":set, "value":value});
        return print_output(&data, quiet, || println!("{value:#}"));
    }
    let path = path.expect("required edit path");
    if action == "set" {
        let raw = args.get_one::<String>("value").expect("required value");
        let value = if args.get_flag("string") {
            Value::String(raw.clone())
        } else {
            serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.clone()))
        };
        set_persisted_config_value(&home, path, value)?;
    } else {
        unset_persisted_config_value(&home, path)?;
    }
    let data = apply_saved(&home).await?;
    print_output(&data, quiet, || println!("{data:#}"))
}

fn reload_payload(
    message: SessionOutboundMessage,
) -> Result<Box<DaemonConfigReloadResponsePayload>, CliError> {
    match message {
        SessionOutboundMessage::DaemonConfigReloadResponse { payload } => Ok(payload),
        _ => Err(CliError::new(
            "DAEMON_PROTOCOL_ERROR",
            "Unexpected daemon config reload response",
        )),
    }
}

fn paths(payload: &DaemonConfigReloadResponsePayload) -> Value {
    json!({
        "appliedPaths": payload.applied_paths,
        "restartRequiredPaths": payload.restart_required_paths,
        "overrideControlledPaths": payload.override_controlled_paths,
    })
}

async fn apply_saved(home: &Path) -> Result<Value, CliError> {
    let unapplied = |command: &str| {
        json!({
            "action":"saved", "applied":false, "message":"Saved; not applied to a running daemon",
            "nextCommand":format!("paseo-rs daemon {command} --home {}", json!(home.to_string_lossy())),
        })
    };
    let listen = match read_running_lock(home) {
        Ok(lock) => lock.listen,
        Err(e) if e.code == "DAEMON_NOT_RUNNING" => None,
        Err(e) => return Err(e),
    };
    let Some(listen) = listen.filter(|s| !s.is_empty()) else {
        return Ok(unapplied("start"));
    };
    let Ok(listen) = normalize_host_target(&listen) else {
        return Ok(unapplied("reload"));
    };
    let Ok(mut client) = DaemonClient::connect(&listen, home, Duration::from_millis(1500)).await
    else {
        return Ok(unapplied("reload"));
    };
    let id = new_request_id();
    let result = client.request(daemon_config_reload_request(&id), &id).await;
    client.close().await;
    let payload = result
        .map_err(ClientError::into_cli_error)
        .and_then(reload_payload)
        .map_err(|error| {
            CliError::new(
                "CONFIG_SAVED_RELOAD_FAILED",
                format!("Saved; reload failed: {error}"),
            )
        })?;
    let mut data = paths(&payload);
    data["action"] = json!("saved");
    Ok(data)
}

pub async fn reload(global: &GlobalOptions) -> Result<(), CliError> {
    let target = select_daemon_target(global, false)?;
    let id = new_request_id();
    let payload = reload_payload(
        super::daemon_request(global, daemon_config_reload_request(&id), &id).await?,
    )?;
    let mut data = paths(&payload);
    if !payload.restart_required_paths.is_empty() {
        match target {
            DaemonTarget::Endpoint { host } => {
                // Target normalization can shorten tcp://...?ssl=false to host:port.
                let input = global
                    .host
                    .clone()
                    .or_else(|| crate::home::env_var_raw("PASEO_HOST"));
                let host = json!(restart_hint_host(input.as_deref().unwrap_or(&host)));
                data["restartCommand"] = json!(format!("paseo-rs daemon restart --host {host}"));
            }
            DaemonTarget::Instance { home } => {
                if read_running_lock(&home)?.desktop_managed == Some(true) {
                    data["message"] =
                        json!("Quit and reopen the Paseo.rs app to restart the daemon.");
                } else {
                    let home = json!(home.to_string_lossy());
                    data["restartCommand"] =
                        json!(format!("paseo-rs daemon restart --home {home}"));
                }
            }
        }
    }
    print_output(&data, QuietId::Values(vec!["daemon-config".into()]), || {
        println!("Configuration reloaded.");
        if !payload.restart_required_paths.is_empty() {
            println!("\nWarning: These changes require a daemon restart:");
            for path in &payload.restart_required_paths {
                println!("  {path}");
            }
            if let Some(command) = data["restartCommand"].as_str() {
                println!("\nRun: {command}");
            } else if let Some(message) = data["message"].as_str() {
                println!("\n{message}");
            }
        }
        if !payload.override_controlled_paths.is_empty() {
            println!("\nWarning: These settings are controlled by daemon launch overrides:");
            for path in &payload.override_controlled_paths {
                println!("  {path}");
            }
        }
    })
}

// Match describeDaemonTarget for validated endpoints. Only routing values are public.
fn restart_hint_host(host: &str) -> String {
    let host = host.trim();
    if ["/", "~/", "unix://", "pipe://", r"\\.\pipe\"]
        .iter()
        .any(|socket| host.starts_with(socket))
    {
        return host.to_owned();
    }
    if matches!(paseo_relay::Offer::parse(host), Some(Ok(_))) {
        return paseo_client::describe_target(host);
    }
    let (address, query) = host.split_once('?').unwrap_or((host, ""));
    let mut hint = address.to_owned();
    let ssh = address.starts_with("ssh://");
    if let Some((user, server)) = address
        .strip_prefix("ssh://")
        .and_then(|s| s.split_once('@'))
        && user.to_ascii_lowercase().contains("%3a")
    {
        hint = format!("ssh://REDACTED@{server}");
    }
    let pairs: Vec<_> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect();
    let valid_ssl = pairs
        .iter()
        .all(|&(key, value)| key != "ssl" || matches!(value, "true" | "false"));
    for (i, (key, value)) in pairs.into_iter().enumerate() {
        hint.push(if i == 0 { '?' } else { '&' });
        hint.push_str(key);
        hint.push('=');
        if (ssh && key == "daemonPort") || (key == "ssl" && valid_ssl) {
            hint.push_str(value);
        } else {
            hint.push_str("REDACTED");
        }
    }
    hint
}

#[cfg(test)]
mod tests {
    use super::restart_hint_host;

    #[test]
    fn restart_hint_preserves_only_routing_values() {
        assert_eq!(
            restart_hint_host("ssh://alice@host?daemonPort=6768&password=secret"),
            "ssh://alice@host?daemonPort=6768&password=REDACTED"
        );
        assert_eq!(
            restart_hint_host("tcp://host:443?ssl=true&token=secret"),
            "tcp://host:443?ssl=true&token=REDACTED"
        );
        assert_eq!(
            restart_hint_host("ssh://alice%3Asecret@host?daemonPort=6768"),
            "ssh://REDACTED@host?daemonPort=6768"
        );
        assert_eq!(
            restart_hint_host("ws://host?ssl=secret"),
            "ws://host?ssl=REDACTED"
        );
        assert_eq!(
            restart_hint_host("relay://relay.example:443/srv?key=k&password=secret"),
            "relay://relay.example:443/srv"
        );
    }
}
