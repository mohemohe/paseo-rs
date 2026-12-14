use std::path::Path;
use std::time::Duration;

use clap::{Arg, ArgAction, Command};
use paseo_core::config::resolve_listen_address;
use paseo_core::read_persisted_config;
use paseo_daemon::{DaemonConfig as RuntimeDaemonConfig, DaemonError, start_daemon};
use serde_json::Value;

use crate::client::{ClientError, DaemonClient};
use crate::home::{
    DaemonTarget, GlobalOptions, env_var_raw, normalize_host_target, read_running_lock,
    resolve_connection_target, select_daemon_target,
};
use crate::output::{CliError, print_json};

const STATUS_CONNECT_TIMEOUT: Duration = Duration::from_millis(1_500);

pub fn command() -> Command {
    Command::new("daemon")
        .about("Manage the Paseo daemon")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("run")
                .about("Run a local daemon in the foreground")
                .arg(
                    Arg::new("listen")
                        .long("listen")
                        .value_name("listen")
                        .help(
                            "Loopback TCP listen target; overrides PASEO_LISTEN, \
                             config.json daemon.listen, and 127.0.0.1:${PORT:-6767}",
                        )
                        .num_args(1)
                        .action(ArgAction::Set),
                ),
        )
        .subcommand(Command::new("status").about("Observe the selected daemon"))
}

pub async fn run(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    match matches.subcommand() {
        Some(("run", submatches)) => run_foreground(submatches, global).await,
        Some(("status", _)) => status(global).await,
        _ => Err(CliError::unknown("unknown daemon subcommand")),
    }
}

async fn run_foreground(
    matches: &clap::ArgMatches,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    let target = select_daemon_target(global, true)?;
    let DaemonTarget::Instance { home } = target else {
        return Err(CliError::new(
            "LOCAL_OPERATION",
            "This is a local operation; use --home. --host is not supported.",
        ));
    };
    let mut listen = resolve_run_listen(
        &home,
        matches.get_one::<String>("listen").map(String::as_str),
        env_var_raw,
    )?;
    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        let handle = start_daemon(RuntimeDaemonConfig {
            paseo_home: home.clone(),
            listen,
        })
        .await
        .map_err(map_daemon_start_error)?;
        // Keep the bound port even if the initial listen target requested port zero.
        listen = handle.local_addr().to_string();
        println!("listening on {listen}");
        let restart = tokio::select! {
            biased;
            result = &mut shutdown => {
                result?;
                false
            }
            request = handle.wait_restart_request() => {
                println!("daemon restart requested (reason: {:?})", request.reason);
                true
            }
        };
        handle.shutdown().await.map_err(|error| {
            CliError::unknown(format!("failed to stop daemon cleanly: {error}"))
        })?;
        println!("daemon stopped");
        if !restart {
            return Ok(());
        }
    }
}

/// Resolve the `daemon run` listen string with upstream precedence
/// (`packages/server/src/server/config.ts:467-483`): `--listen`, then
/// `PASEO_LISTEN`, then `config.json` `daemon.listen`, then
/// `127.0.0.1:${PORT ?? 6767}`. `daemon run` is upstream's foreground
/// "deployment" launch, which keeps `PASEO_LISTEN`/`PORT` in the daemon
/// environment (`packages/server/src/server/config-environment.ts:80-96`).
/// Like upstream `loadConfig`, `config.json` is always read so an invalid
/// file fails startup even when a higher-precedence override is present.
fn resolve_run_listen(
    home: &Path,
    cli_listen: Option<&str>,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<String, CliError> {
    let config = read_persisted_config(home, true).map_err(|error| {
        CliError::new(
            "CONFIG_INVALID",
            format!("failed to read config.json in {}: {error}", home.display()),
        )
    })?;
    Ok(resolve_listen_address(cli_listen, env_var, &config))
}

fn map_daemon_start_error(error: DaemonError) -> CliError {
    match error {
        DaemonError::AlreadyRunning => {
            CliError::new("ALREADY_RUNNING", "another Paseo daemon is already running")
        }
        error @ DaemonError::InvalidListen { .. } => {
            CliError::new("LISTEN_INVALID", error.to_string())
        }
        error @ DaemonError::UnsupportedListen { .. } => {
            CliError::new("LISTEN_UNSUPPORTED", error.to_string())
        }
        other => CliError::new("DAEMON_START_FAILED", other.to_string()),
    }
}

async fn wait_for_shutdown_signal() -> Result<(), CliError> {
    wait_for_shutdown_signal_impl().await.map_err(|error| {
        CliError::unknown(format!("failed to listen for shutdown signals: {error}"))
    })
}

#[cfg(unix)]
async fn wait_for_shutdown_signal_impl() -> std::io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal_impl() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

async fn status(global: &GlobalOptions) -> Result<(), CliError> {
    let target = select_daemon_target(global, false)?;
    match target {
        DaemonTarget::Instance { home } => local_status(&home, global.json).await,
        DaemonTarget::Endpoint { host } => endpoint_status(&host, global.json).await,
    }
}

async fn local_status(home: &Path, json: bool) -> Result<(), CliError> {
    let lock = read_running_lock(home)?;
    let listen = lock
        .listen
        .as_deref()
        .map(normalize_host_target)
        .transpose()?;
    let mut connected = false;
    let mut server_info = None;
    if let Some(listen) = listen.as_deref()
        && let Ok(client) = DaemonClient::connect(listen, home, STATUS_CONNECT_TIMEOUT).await
    {
        connected = true;
        server_info = Some(server_info_json(client.server_info()));
        client.close().await;
    }

    let running = listen.is_some();
    let output = serde_json::json!({
        "home": home.display().to_string(),
        "running": running,
        "status": if running { "running" } else { "not_ready" },
        "pid": lock.pid,
        "startedAt": lock.started_at,
        "hostname": lock.hostname,
        "listen": listen,
        "connected": connected,
        "serverInfo": server_info,
    });
    if json {
        print_json(&output)
    } else {
        print_status_human(&output);
        Ok(())
    }
}

async fn endpoint_status(host: &str, json: bool) -> Result<(), CliError> {
    let connection = resolve_connection_target(&DaemonTarget::Endpoint {
        host: host.to_owned(),
    })?;
    let client = DaemonClient::connect(
        &connection.listen,
        &connection.client_home,
        STATUS_CONNECT_TIMEOUT,
    )
    .await
    .map_err(ClientError::into_cli_error)?;
    let server_info = server_info_json(client.server_info());
    client.close().await;
    let output = serde_json::json!({
        "host": host,
        "running": true,
        "status": "reachable",
        "pid": Value::Null,
        "listen": host,
        "connected": true,
        "serverInfo": server_info,
    });
    if json {
        print_json(&output)
    } else {
        print_status_human(&output);
        Ok(())
    }
}

fn server_info_json(info: &paseo_protocol::ServerInfoStatusPayload) -> Value {
    serde_json::json!({
        "serverId": info.server_id.as_str(),
        "version": info.version.as_deref(),
    })
}

fn print_status_human(output: &Value) {
    if let Some(status) = output.get("status").and_then(Value::as_str) {
        println!("status: {status}");
    }
    if let Some(pid) = output.get("pid").and_then(Value::as_u64) {
        println!("pid: {pid}");
    }
    if let Some(listen) = output.get("listen").and_then(Value::as_str) {
        println!("listen: {listen}");
    }
    if let Some(host) = output.get("host").and_then(Value::as_str) {
        println!("host: {host}");
    }
    if let Some(connected) = output.get("connected").and_then(Value::as_bool) {
        println!("connected: {connected}");
    }
    if let Some(server) = output.get("serverInfo").filter(|server| !server.is_null()) {
        if let Some(server_id) = server.get("serverId").and_then(Value::as_str) {
            println!("server id: {server_id}");
        }
        if let Some(version) = server.get("version").and_then(Value::as_str) {
            println!("server version: {version}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let values = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<HashMap<_, _>>();
        move |name| values.get(name).cloned()
    }

    fn home_with_config(config: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().expect("temp PASEO_HOME");
        if let Some(config) = config {
            fs::write(home.path().join("config.json"), config).expect("write config.json");
        }
        home
    }

    const CONFIG_WITH_LISTEN: &str = r#"{"version":1,"daemon":{"listen":"127.0.0.1:7003"}}"#;
    const CONFIG_WITHOUT_LISTEN: &str = r#"{"version":1,"daemon":{}}"#;
    const ALL_ENV: &[(&str, &str)] = &[("PASEO_LISTEN", "127.0.0.1:7001"), ("PORT", "7002")];

    #[test]
    fn listen_flag_has_highest_precedence() {
        let home = home_with_config(Some(CONFIG_WITH_LISTEN));
        let listen = resolve_run_listen(home.path(), Some("127.0.0.1:7000"), env(ALL_ENV))
            .expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:7000");
    }

    #[test]
    fn paseo_listen_env_overrides_config_and_port() {
        let home = home_with_config(Some(CONFIG_WITH_LISTEN));
        let listen = resolve_run_listen(home.path(), None, env(ALL_ENV)).expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:7001");
    }

    #[test]
    fn config_listen_overrides_port() {
        let home = home_with_config(Some(CONFIG_WITH_LISTEN));
        let listen = resolve_run_listen(home.path(), None, env(&[("PORT", "7002")]))
            .expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:7003");
    }

    #[test]
    fn port_env_applies_when_config_has_no_listen() {
        let home = home_with_config(Some(CONFIG_WITHOUT_LISTEN));
        let listen = resolve_run_listen(home.path(), None, env(&[("PORT", "7002")]))
            .expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:7002");
    }

    #[test]
    fn missing_config_uses_upstream_default_listen_and_writes_nothing() {
        let home = home_with_config(None);
        let listen = resolve_run_listen(home.path(), None, env(&[("PORT", "7002")]))
            .expect("resolve listen");
        // Upstream initializes a missing config.json with daemon.listen
        // 127.0.0.1:6767, which outranks PORT.
        assert_eq!(listen, "127.0.0.1:6767");
        assert!(!home.path().join("config.json").exists());

        let listen = resolve_run_listen(home.path(), None, env(&[])).expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:6767");
    }

    #[test]
    fn invalid_config_fails_even_with_higher_precedence_overrides() {
        let home = home_with_config(Some("{not json"));
        let error = resolve_run_listen(home.path(), Some("127.0.0.1:0"), env(ALL_ENV))
            .expect_err("invalid config.json must fail startup");
        assert_eq!(error.code, "CONFIG_INVALID");
    }

    #[test]
    fn listen_errors_map_to_distinct_cli_codes() {
        let invalid = map_daemon_start_error(DaemonError::InvalidListen {
            listen: "127.0.0.1:".to_owned(),
            reason: "Invalid port in listen string: 127.0.0.1:".to_owned(),
        });
        assert_eq!(invalid.code, "LISTEN_INVALID");
        assert!(invalid.message.contains("invalid daemon listen target"));

        let unsupported = map_daemon_start_error(DaemonError::UnsupportedListen {
            listen: "/tmp/paseo.sock".to_owned(),
            reason: "Unix socket listen targets are not supported by paseo-rs".to_owned(),
        });
        assert_eq!(unsupported.code, "LISTEN_UNSUPPORTED");
        assert!(
            unsupported
                .message
                .contains("unsupported daemon listen target")
        );

        let other = map_daemon_start_error(DaemonError::Internal {
            message: "boom".to_owned(),
        });
        assert_eq!(other.code, "DAEMON_START_FAILED");
    }
}
