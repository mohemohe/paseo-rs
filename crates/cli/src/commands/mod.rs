use clap::{Arg, ArgAction, Command};
use paseo_protocol::SessionOutboundMessage;

use crate::client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient};
use crate::home::{GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::CliError;

pub mod access;
pub mod agent;
mod agent_activity;
pub mod agent_support;
pub mod auth;
pub mod daemon;
mod daemon_config;
mod daemon_lifecycle;
mod daemon_pair;
mod daemon_password;
pub mod hooks;
pub mod host;
pub mod hub;
pub mod onboard;
pub mod permit;
pub mod plugin;
mod plugin_scaffold;
mod plugin_update;
pub mod project;
mod prompts;
pub mod provider;
pub mod schedule;
pub mod script;
pub mod terminal;
#[cfg(unix)]
pub mod terminal_host;
pub mod usage;
pub mod workspace;
pub mod worktree;

pub fn root_command() -> Command {
    let command = Command::new("paseo-rs")
        .color(clap::ColorChoice::Never)
        .version(env!("CARGO_PKG_VERSION"))
        .about("Native Rust Paseo MVP command line")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(
            Arg::new("home")
                .long("home")
                .value_name("dir")
                .help("Select a local daemon home (default: ~/.paseo)")
                .global(true)
                .num_args(1)
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("host")
                .long("host")
                .value_name("endpoint")
                .help("Connect to host:port, tcp://host:port, tcp://host:port?ssl=true, ws://host, wss://host, a Unix socket path (or unix://), a Windows named pipe (or pipe://), or ssh://")
                .global(true)
                .num_args(1)
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .help("Output in JSON format")
                .global(true)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("format")
                .short('o')
                .long("format")
                .value_name("format")
                .help("Output format (table, json, yaml)")
                .global(true),
        )
        .arg(
            Arg::new("quiet")
                .short('q')
                .long("quiet")
                .help("Print only IDs")
                .global(true)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no-color")
                .long("no-color")
                .help("Disable colored output")
                .global(true)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no-headers")
                .long("no-headers")
                .help("Omit table headers")
                .global(true)
                .action(ArgAction::SetTrue),
        )
        .subcommand(access::command())
        .subcommand(agent::command())
        .subcommands(agent::shortcut_commands())
        .subcommand(auth::command())
        .subcommand(daemon::command())
        .subcommands(daemon::shortcut_commands())
        .subcommand(hooks::command())
        .subcommand(host::command())
        .subcommand(hub::command())
        .subcommand(onboard::command())
        .subcommand(permit::command())
        .subcommand(provider::command())
        .subcommand(schedule::command())
        .subcommand(schedule::heartbeat::command())
        .subcommand(script::command())
        .subcommand(terminal::command())
        .subcommand(usage::command())
        .subcommand(plugin::command())
        .subcommand(project::command())
        .subcommand(project::clone_command())
        .subcommand(workspace::command())
        .subcommand(worktree::command());
    #[cfg(unix)]
    let command = command.subcommand(terminal_host::command());
    command
}

/// Waits until the person or the system ends the command.
async fn stop() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {result=tokio::signal::ctrl_c()=>result,_=term.recv()=>Ok(())}
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

/// Whether the daemon announces `feature`.
fn supports(client: &DaemonClient, feature: &str) -> bool {
    client
        .server_info()
        .features
        .as_ref()
        .and_then(|features| features.get(feature))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Connects to the daemon that `global` names.
async fn connect(global: &GlobalOptions) -> Result<DaemonClient, CliError> {
    let target = select_daemon_target(global, false)?;
    let connection = resolve_connection_target(&target)?;
    DaemonClient::connect(
        &connection.listen,
        &connection.client_home,
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await
    .map_err(crate::client::ClientError::into_cli_error)
}

pub async fn daemon_request(
    global: &GlobalOptions,
    message: paseo_protocol::SessionInboundMessage,
    request_id: &str,
) -> Result<SessionOutboundMessage, CliError> {
    let mut client = connect(global).await?;
    let result = client
        .request(message, request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error);
    client.close().await;
    result
}
