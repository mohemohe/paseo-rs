use std::path::Path;
use std::time::Duration;

use clap::{Arg, ArgAction, Command};
use paseo_core::config::set_persisted_config_value;
use paseo_protocol::SessionOutboundMessage;
use paseo_relay::{Offer, terminal_qr};
use serde_json::{Value, json};

use super::daemon::live_lock;
use crate::client::{ClientError, DaemonClient, new_request_id};
use crate::home::{DaemonTarget, GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::{CliError, QuietId, print_output};

const RPC_TIMEOUT: Duration = Duration::from_millis(1_500);

pub fn command() -> Command {
    Command::new("pair")
        .about("Print the daemon pairing QR code and link")
        .arg(
            Arg::new("relay")
                .long("relay")
                .action(ArgAction::SetTrue)
                .help("Enable relay without prompting"),
        )
}

/// How to pair with a daemon whose relay is on.
pub(super) struct Pairing {
    url: String,
    qr: Option<String>,
}

pub async fn run(enable_relay: bool, global: &GlobalOptions) -> Result<(), CliError> {
    let target = select_daemon_target(global, false)?;
    let pairing = match &target {
        DaemonTarget::Instance { home } if live_lock(home)?.is_none() => {
            let pairing = offline(home, enable_relay)?;
            eprintln!(
                "Offline pairing offer. Start with: paseo-rs daemon start --home {}",
                json!(home.to_string_lossy())
            );
            pairing
        }
        _ => running(&target, enable_relay).await?,
    };
    let Some(pairing) = pairing else {
        relay_disabled(global);
    };
    let connection_uri = match Offer::parse(&pairing.url) {
        Some(Ok((offer, _))) => Some(offer.uri(None)),
        _ => None,
    };
    let data = json!({
        "relayEnabled": true,
        "url": pairing.url,
        "qr": pairing.qr,
        "connectionUri": connection_uri,
    });
    print_output(&data, QuietId::Values(vec![pairing.url.clone()]), || {
        print!(
            "{}",
            instructions(
                &pairing,
                connection_uri.as_deref(),
                paseo_core::process::terminal_columns()
            )
        );
    })
}

fn offline(home: &Path, enable_relay: bool) -> Result<Option<Pairing>, CliError> {
    if enable_relay {
        set_persisted_config_value(home, "daemon.relay.enabled", json!(true))?;
    }
    let link = paseo_daemon::offline_pairing_link(home).map_err(CliError::unknown)?;
    Ok(link.map(|url| Pairing {
        qr: terminal_qr(&url),
        url,
    }))
}

pub(super) async fn running(
    target: &DaemonTarget,
    enable_relay: bool,
) -> Result<Option<Pairing>, CliError> {
    let connection = resolve_connection_target(target)?;
    let mut client =
        DaemonClient::connect(&connection.listen, &connection.client_home, RPC_TIMEOUT)
            .await
            .map_err(ClientError::into_cli_error)?;
    let result = ask(&mut client, enable_relay).await;
    client.close().await;
    result
}

async fn ask(client: &mut DaemonClient, enable_relay: bool) -> Result<Option<Pairing>, CliError> {
    let has = |client: &DaemonClient, feature: &str| {
        let features = client.server_info().features.as_ref();
        features.is_some_and(|features| features.get(feature) == Some(&Value::Bool(true)))
    };
    if !has(client, "daemonStatusRpc") {
        return Err(CliError::unknown(
            "Update the Paseo daemon before pairing from this command.",
        ));
    }
    let pairing = offer(client).await?;
    if pairing.is_some() || !enable_relay {
        return Ok(pairing);
    }
    if !has(client, "relayConfig") {
        return Err(CliError::unknown(
            "Update the Paseo daemon before enabling relay from this command.",
        ));
    }
    let id = new_request_id();
    let patch = json!({"relay": {"enabled": true}});
    client
        .request(paseo_client::set_daemon_config_request(&id, patch), &id)
        .await
        .map_err(ClientError::into_cli_error)?;
    offer(client).await.map_err(|mut error| {
        error.message = format!(
            "Relay configuration was saved, but fetching the pairing offer failed: {}",
            error.message
        );
        error
    })
}

async fn offer(client: &mut DaemonClient) -> Result<Option<Pairing>, CliError> {
    let id = new_request_id();
    let request = paseo_client::daemon_pairing_offer_request(&id);
    match client.request_with_timeout(request, &id, RPC_TIMEOUT).await {
        Ok(SessionOutboundMessage::DaemonGetPairingOfferResponse { payload }) => {
            let ready = payload.relay_enabled && !payload.url.is_empty();
            Ok(ready.then(|| Pairing {
                qr: payload.qr.as_value().cloned(),
                url: payload.url,
            }))
        }
        Ok(_) => Err(CliError::new(
            "DAEMON_PROTOCOL_ERROR",
            "Unexpected daemon pairing offer response",
        )),
        Err(error) => Err(error.into_cli_error()),
    }
}

/// As upstream says it, which is not how other errors look.
fn relay_disabled(global: &GlobalOptions) -> ! {
    let message = "Relay pairing is disabled for this daemon.";
    if global.json {
        let error = json!({
            "code": "RELAY_DISABLED",
            "message": message,
            "action": "Run paseo-rs daemon pair --relay --json to enable it explicitly.",
        });
        eprintln!("{error}");
    } else {
        eprintln!("{message}\nRun paseo-rs daemon pair --relay to enable it.");
    }
    std::process::exit(1);
}

pub(super) fn instructions(
    pairing: &Pairing,
    connection_uri: Option<&str>,
    columns: Option<u16>,
) -> String {
    let uri = connection_uri.map_or(String::new(), |uri| format!("\n\nConnection URI:\n{uri}"));
    format!(
        "\nScan to pair:\n{}\n\nPairing link:\n{}{uri}\n\n\
         Treat this pairing link like a password. Anyone with it can access this daemon.\n",
        shown_qr(pairing.qr.as_deref(), columns),
        pairing.url
    )
}

fn shown_qr(qr: Option<&str>, columns: Option<u16>) -> String {
    let Some(qr) = qr else {
        return "QR code is unavailable. Use the pairing link below.".to_owned();
    };
    let Some(columns) = columns else {
        return "QR code not shown because terminal width could not be detected.".to_owned();
    };
    let width = qr.lines().map(visible_width).max().unwrap_or(0);
    if usize::from(columns) <= width {
        return format!(
            "QR code not shown. Resize the terminal to at least {} columns, \
             then run this command again.",
            width + 1
        );
    }
    qr.to_owned()
}

/// Leaves out the color codes.
fn visible_width(line: &str) -> usize {
    let mut parts = line.split("\x1b[");
    let first = parts.next().unwrap_or_default().chars().count();
    let colored = parts.map(|part| {
        let text = part.split_once('m').map_or(part, |(_, text)| text);
        text.chars().count()
    });
    first + colored.sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_qr_code_is_shown_only_where_it_fits() {
        let qr = terminal_qr("https://app.example/#offer=e30").unwrap();
        let width = qr.lines().map(visible_width).max().unwrap();
        assert_eq!(qr.lines().map(visible_width).min(), Some(width));
        let columns = u16::try_from(width).unwrap();
        assert_eq!(shown_qr(Some(&qr), Some(columns + 1)), qr);
        assert_eq!(
            shown_qr(Some(&qr), Some(columns)),
            format!(
                "QR code not shown. Resize the terminal to at least {} columns, then run this command again.",
                width + 1
            )
        );
        assert!(shown_qr(Some(&qr), None).contains("could not be detected"));
        assert!(shown_qr(None, Some(200)).contains("is unavailable"));
    }
}
