//! `onboard`: saves the first choices, starts the daemon, and shows how to connect to it.
use std::path::Path;

use clap::{Arg, ArgAction, ArgMatches, Command};
use paseo_core::config::set_persisted_config_value;
use serde_json::{Value, json};

use super::prompts::{Prompts, can_ask};
use super::{daemon_config, daemon_lifecycle, daemon_pair};
use crate::home::{DaemonTarget, GlobalOptions, select_daemon_target};
use crate::output::CliError;

const RELAY_DOCS: &str = "https://paseo.sh/docs/security";

pub fn command() -> Command {
    let flag = |name: &'static str, help: &'static str| {
        Arg::new(name)
            .long(name)
            .action(ArgAction::SetTrue)
            .help(help)
    };
    Command::new("onboard")
        .about("Run first-time setup, start daemon, and print pairing instructions")
        .arg(
            Arg::new("listen")
                .long("listen")
                .value_name("listen")
                .help("Listen target (host:port, port, or unix socket path)"),
        )
        .arg(
            Arg::new("port")
                .long("port")
                .value_name("port")
                .help("Port to listen on (default: 6767)"),
        )
        .arg(flag("relay", "Enable relay connection without prompting").overrides_with("no-relay"))
        .arg(flag("no-relay", "Disable relay connection").overrides_with("relay"))
        .arg(flag("no-mcp", "Disable the Agent MCP HTTP endpoint"))
        .arg(
            Arg::new("hostnames")
                .long("hostnames")
                .alias("allowed-hosts")
                .value_name("hosts")
                .help(
                    "Daemon hostnames (comma-separated, e.g. \"myhost,.example.com\" or \"true\" for any)",
                ),
        )
        .arg(
            daemon_lifecycle::seconds("timeout", "600")
                .help("Max time to wait for daemon readiness"),
        )
        .arg(
            Arg::new("voice")
                .long("voice")
                .value_name("mode")
                .value_parser(["ask", "enable", "disable"])
                .default_value("ask")
                .help("Save whether voice features are on; this daemon has none yet, so ask changes nothing"),
        )
}

/// The settings that `args` choose, in the order to save them.
fn choices(args: &ArgMatches) -> Result<Vec<(&'static str, Value)>, CliError> {
    let text = |name: &str| args.get_one::<String>(name).filter(|text| !text.is_empty());
    let mut choices = Vec::new();
    match (text("listen"), text("port")) {
        (Some(_), Some(_)) => {
            return Err(CliError::unknown("Cannot use --listen and --port together"));
        }
        (Some(listen), None) => choices.push(("daemon.listen", json!(listen))),
        (None, Some(port)) => {
            choices.push(("daemon.listen", json!(format!("127.0.0.1:{port}"))));
        }
        (None, None) => {}
    }
    if args.get_flag("relay") || args.get_flag("no-relay") {
        choices.push(("daemon.relay.enabled", json!(args.get_flag("relay"))));
    }
    if args.get_flag("no-mcp") {
        choices.push(("daemon.mcp.enabled", json!(false)));
    }
    if let Some(hosts) = text("hostnames") {
        let hosts = match hosts.as_str() {
            "true" => json!(true),
            hosts => json!(hosts.split(',').collect::<Vec<_>>()),
        };
        choices.push(("daemon.hostnames", hosts));
    }
    if let Some(mode @ ("enable" | "disable")) = text("voice").map(String::as_str) {
        for path in ["features.dictation.enabled", "features.voiceMode.enabled"] {
            choices.push((path, json!(mode == "enable")));
        }
    }
    Ok(choices)
}

pub async fn run(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let DaemonTarget::Instance { home } = select_daemon_target(global, true)? else {
        return Err(CliError::new(
            "LOCAL_OPERATION",
            "Onboarding requires a local home",
        ));
    };
    let choices = choices(args)?;
    let limit = daemon_lifecycle::timeout(args, "timeout")?;
    let may_ask = can_ask(global);
    if may_ask {
        println!("Welcome to Paseo\n\nPaseo home: {}", home.display());
    }
    for (path, value) in choices {
        set_persisted_config_value(&home, path, value)?;
    }
    if args.get_one::<String>("voice").map(String::as_str) == Some("enable") {
        println!("Saved the voice setting, but this daemon has no voice features yet.");
    }

    let (daemon, started) = daemon_lifecycle::ensure_started(&home, limit).await?;
    if !started {
        println!(
            "Daemon already running (PID {}); retaining its supervisor.",
            daemon.pid
        );
    }
    let listen = daemon_lifecycle::wait_until_listening(&home, limit).await?;
    if !started {
        // What the environment selects may be another daemon.
        let this = GlobalOptions {
            home: Some(home.to_string_lossy().into_owned()),
            host: None,
            ..global.clone()
        };
        daemon_config::reload(&this).await?;
    }
    println!("Daemon ready on {listen}");

    if args.get_flag("no-relay") {
        println!("Relay pairing skipped because --no-relay was provided.");
        print!("{}", next_steps(&home, false));
        return Ok(());
    }
    let target = DaemonTarget::Instance { home: home.clone() };
    let mut pairing = daemon_pair::running(&target, args.get_flag("relay")).await?;
    if pairing.is_none() && may_ask && confirm_relay(&mut Prompts::terminal()) {
        pairing = daemon_pair::running(&target, true).await?;
        println!("Relay enabled");
    }
    match &pairing {
        Some(pairing) => {
            let columns = paseo_core::process::terminal_columns();
            print!("{}", daemon_pair::instructions(pairing, None, columns));
        }
        None => println!(
            "Daemon is running with relay off.\n\
             To connect another device directly, use the daemon's TCP address over your LAN, Tailscale, or another VPN.\n\
             Learn more: {RELAY_DOCS}#direct-connections"
        ),
    }
    print!("{}", next_steps(&home, pairing.is_some()));
    Ok(())
}

fn confirm_relay(prompts: &mut Prompts) -> bool {
    println!(
        "Your connection is end-to-end encrypted. Paseo cannot read your code or messages.\n\
         Learn how it works: {RELAY_DOCS}"
    );
    prompts.confirm("Enable relay to pair a device?", false) == Some(true)
}

fn next_steps(home: &Path, paired: bool) -> String {
    let log = home.join("daemon.log");
    let home = json!(home.to_string_lossy());
    let open = if paired {
        "scan the QR code above, or paste the pairing link."
    } else {
        "connect to your daemon."
    };
    format!(
        "\nNext steps:\n\
         1. Open Paseo and {open}\n\
         2. Web app: https://app.paseo.sh\n\
         3. Desktop app: https://github.com/mohemohe/paseo-rs/releases\n\
         4. Docs: https://paseo.sh/docs\n\
         5. Example: paseo-rs run --home {home} --output-schema schema.json \"extract fields\"\n\
         \nCLI quick reference:\n\
         1. paseo-rs --help\n\
         2. paseo-rs ls --home {home}\n\
         3. paseo-rs run --home {home} \"your prompt\"\n\
         4. paseo-rs status --home {home}\n\
         5. Daemon logs: {}\n",
        log.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(args: &[&str]) -> Result<Value, CliError> {
        let args = [&["onboard"], args].concat();
        let choices = choices(&command().try_get_matches_from(args).unwrap())?;
        Ok(choices
            .into_iter()
            .map(|(path, value)| (path.to_owned(), value))
            .collect::<serde_json::Map<_, _>>()
            .into())
    }

    #[test]
    fn only_what_was_chosen_is_saved() {
        assert_eq!(chosen(&[]).unwrap(), json!({}));
        assert_eq!(
            chosen(&["--port", "7000", "--relay", "--hostnames", "a,.b.example"]).unwrap(),
            json!({
                "daemon.listen": "127.0.0.1:7000",
                "daemon.relay.enabled": true,
                "daemon.hostnames": ["a", ".b.example"],
            })
        );
        let last = ["--listen", "/tmp/s", "--relay", "--no-relay", "--no-mcp"];
        assert_eq!(
            chosen(
                &[
                    &last[..],
                    &["--allowed-hosts", "true", "--voice", "disable"]
                ]
                .concat()
            )
            .unwrap(),
            json!({
                "daemon.listen": "/tmp/s",
                "daemon.relay.enabled": false,
                "daemon.mcp.enabled": false,
                "daemon.hostnames": true,
                "features.dictation.enabled": false,
                "features.voiceMode.enabled": false,
            })
        );
        let error = chosen(&["--listen", "7000", "--port", "7000"]).unwrap_err();
        assert_eq!(error.message, "Cannot use --listen and --port together");
    }
}
