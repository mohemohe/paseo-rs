use clap::{Arg, ArgAction, Command};
use paseo_protocol::SessionOutboundMessage;

use crate::client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient};
use crate::home::{GlobalOptions, resolve_connection_target, select_daemon_target};
use crate::output::CliError;

pub mod agent;
pub mod daemon;
pub mod plugin;
pub mod project;
pub mod workspace;

pub fn root_command() -> Command {
    Command::new("paseo-rs")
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
                .value_name("host:port")
                .help("Connect directly to a daemon endpoint")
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
        .subcommand(agent::command())
        .subcommand(daemon::command())
        .subcommand(plugin::command())
        .subcommand(project::command())
        .subcommand(workspace::command())
}

pub async fn daemon_request(
    global: &GlobalOptions,
    message: paseo_protocol::SessionInboundMessage,
    request_id: &str,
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
    let result = client
        .request(message, request_id)
        .await
        .map_err(crate::client::ClientError::into_cli_error);
    client.close().await;
    result
}
