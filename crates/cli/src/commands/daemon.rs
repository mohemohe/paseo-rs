use std::path::Path;
use std::time::Duration;

use clap::{Arg, ArgAction, Command};
use paseo_core::PidLockInfo;
use paseo_core::config::{
    RequestPolicyEnv, resolve_listen_address, resolve_managed_listen_address,
};
use paseo_core::read_persisted_config;
use paseo_daemon::{
    AgentHookFiles, DaemonConfig as RuntimeDaemonConfig, DaemonError, DaemonLaunchOptions,
    start_daemon_with_options,
};
use paseo_protocol::SessionOutboundMessage;
use serde_json::{Value, json};

use crate::client::{ClientError, DaemonClient};
use crate::home::{
    DaemonTarget, GlobalOptions, env_var_raw, normalize_host_target, read_running_lock,
    resolve_connection_target, select_daemon_target,
};
use crate::output::{CliError, QuietId, print_output};

const STATUS_CONNECT_TIMEOUT: Duration = Duration::from_millis(1_500);

pub(super) fn live_lock(home: &Path) -> Result<Option<PidLockInfo>, CliError> {
    match read_running_lock(home) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.code == "DAEMON_NOT_RUNNING" => Ok(None),
        Err(error) => Err(error),
    }
}

const REMOVED_FLAGS: [&str; 2] = ["port", "listen"];

fn launch_command(command: Command) -> Command {
    command.args(REMOVED_FLAGS.map(|name| {
        Arg::new(name)
            .long(name)
            .hide(true)
            .allow_negative_numbers(true)
    }))
}

pub fn command() -> Command {
    Command::new("daemon")
        .about("Manage the Paseo daemon")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(launch_command(
            Command::new("run")
                .about("Run a local daemon in the foreground")
                .arg(
                    Arg::new("managed")
                        .long("managed")
                        .hide(true)
                        .action(ArgAction::SetTrue),
                ),
        ))
        .subcommands(shortcut_commands())
        .subcommand(super::daemon_lifecycle::stop_command())
        .subcommand(super::daemon_config::command())
        .subcommand(
            Command::new("set-password")
                .about("Set, change, or remove the daemon password")
                .arg(
                    Arg::new("remove")
                        .long("remove")
                        .action(ArgAction::SetTrue)
                        .help("Remove the daemon password"),
                ),
        )
}

/// The commands that also work without `daemon` in front.
pub fn shortcut_commands() -> [Command; 5] {
    [
        launch_command(super::daemon_lifecycle::start_command()),
        launch_command(super::daemon_lifecycle::restart_command()),
        Command::new("status").about("Observe the selected daemon"),
        super::daemon_pair::command(),
        Command::new("reload").about("Reload config.json without restarting"),
    ]
}

pub async fn run(matches: &clap::ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let (name, args) = matches
        .subcommand()
        .ok_or_else(|| CliError::unknown("unknown daemon subcommand"))?;
    run_command(name, args, global).await
}

pub async fn run_command(
    name: &str,
    args: &clap::ArgMatches,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    if matches!(name, "run" | "start" | "restart") {
        for flag in REMOVED_FLAGS {
            if args.contains_id(flag) {
                return Err(CliError::new(
                    "REMOVED_LAUNCH_OPTION",
                    format!(
                        "--{flag} was removed. Use paseo daemon config set daemon.listen <value> --home <path>, then start or restart. Deployment environment overrides belong to paseo daemon run."
                    ),
                ));
            }
        }
    }
    match name {
        "restart" => super::daemon_lifecycle::restart(args, global).await,
        "run" => run_foreground(args, global).await,
        "start" => super::daemon_lifecycle::start(args, global).await,
        "stop" => super::daemon_lifecycle::stop(args, global).await,
        "status" => status(global).await,
        "pair" => super::daemon_pair::run(args.get_flag("relay"), global).await,
        "config" => super::daemon_config::run(args, global).await,
        "set-password" => super::daemon_password::run(args.get_flag("remove"), global).await,
        "reload" => super::daemon_config::reload(global).await,
        _ => Err(CliError::unknown("unknown daemon subcommand")),
    }
}

fn launch_options(
    managed: bool,
    env: impl Fn(&str) -> Option<String>,
) -> Result<DaemonLaunchOptions, CliError> {
    if managed {
        return Ok(DaemonLaunchOptions {
            relay: Some(paseo_relay::Overrides::default()),
            ..Default::default()
        });
    }
    let relay = paseo_relay::Overrides::from_env(&env)
        .map_err(|message| CliError::new("CONFIG_INVALID", message))?;
    Ok(DaemonLaunchOptions {
        relay: Some(relay),
        listen_override: env("PASEO_LISTEN").is_some(),
        password_env: env("PASEO_PASSWORD"),
        request_policy_env: RequestPolicyEnv {
            hostnames: env("PASEO_HOSTNAMES").or_else(|| env("PASEO_ALLOWED_HOSTS")),
            cors_origins: env("PASEO_CORS_ORIGINS"),
        },
        ..Default::default()
    })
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
    let managed = matches.get_flag("managed");
    let mut previous = None;
    let options = DaemonLaunchOptions {
        agent_hooks: AgentHookFiles::of_user(),
        opencode_service: true,
        ..launch_options(managed, env_var_raw)?
    };
    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        let resolved = if managed {
            configured_listen(&home)?
        } else {
            resolve_run_listen(&home, env_var_raw)?
        };
        // Keep allocated ports and live extra listeners only for an unchanged launch.
        let listen = match previous {
            Some((prior, bound)) if prior == resolved => bound,
            _ => resolved.clone(),
        };
        let handle = start_daemon_with_options(
            RuntimeDaemonConfig {
                paseo_home: home.clone(),
                listen,
            },
            options.clone(),
        )
        .await
        .map_err(map_daemon_start_error)?;
        println!("listening on {}", handle.listen_address());
        let restart = tokio::select! {
            biased;
            result = &mut shutdown => {
                result?;
                false
            }
            _ = handle.wait_shutdown_request() => false,
            message = handle.wait_fatal() => {
                let _ = handle.shutdown().await;
                return Err(CliError::new("DAEMON_FAILED", message));
            }
            request = handle.wait_restart_request() => {
                println!("daemon restart requested (reason: {:?})", request.reason);
                true
            }
        };
        previous = Some((resolved, handle.restart_listen()));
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
/// (`packages/server/src/server/config.ts:467-483`):
/// `PASEO_LISTEN`, then `config.json` `daemon.listen`, then
/// `127.0.0.1:${PORT ?? 6767}`. `daemon run` is upstream's foreground
/// "deployment" launch, which keeps `PASEO_LISTEN`/`PORT` in the daemon
/// environment (`packages/server/src/server/config-environment.ts:80-96`).
/// Like upstream `loadConfig`, `config.json` is always read so an invalid
/// file fails startup even when a higher-precedence override is present.
fn resolve_run_listen(
    home: &Path,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<String, CliError> {
    let config = read_config(home)?;
    Ok(resolve_listen_address(None, env_var, &config))
}

fn configured_listen(home: &Path) -> Result<String, CliError> {
    Ok(resolve_managed_listen_address(&read_config(home)?))
}

fn read_config(home: &Path) -> Result<paseo_core::config::PersistedConfig, CliError> {
    read_persisted_config(home, true).map_err(|error| {
        CliError::new(
            "CONFIG_INVALID",
            format!("failed to read config.json in {}: {error}", home.display()),
        )
    })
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
    let mut data = match &target {
        DaemonTarget::Instance { home } => {
            let lock = live_lock(home)?;
            let record = lock.as_ref();
            let listen = record
                .and_then(|r| r.listen.as_deref())
                .filter(|s| !s.is_empty());
            let state = if record.is_none() {
                "stopped"
            } else if listen.is_none() {
                "not_ready"
            } else {
                "running"
            };
            let mut data = json!({
                "home":home,"pid":record.map(|r|r.pid),"startedAt":record.map(|r|&r.started_at),
                "listen":listen,"hostname":record.map(|r|&r.hostname),
                "configuredListen":configured_listen(home)?,"localDaemon":state,
                "desktopManaged":record.and_then(|r|r.desktop_managed)==Some(true),
                "logPath":home.join("daemon.log"),"connectedDaemon":"not_probed",
                "running":listen.is_some(),"status":state,"connected":false,"serverInfo":null
            });
            if let Some(Some(id)) = record.and_then(|r| r.server_id.as_ref()) {
                data["serverId"] = json!(id);
            }
            if let Some(listen) = listen {
                match probe(listen, home, &mut data).await {
                    Err(error) => {
                        data["connectedDaemon"] = json!("unreachable");
                        data["note"] = json!(error.message);
                    }
                    Ok(()) => {
                        if live_lock(home)?
                            .as_ref()
                            .zip(record)
                            .is_none_or(|(a, b)| !paseo_core::pid_lock::is_same_pid_lock(a, b))
                        {
                            return Err(CliError::new(
                                "DAEMON_REPLACED",
                                "Supervisor exited or was replaced during status observation.",
                            ));
                        }
                    }
                }
            }
            data
        }
        DaemonTarget::Endpoint { host } => {
            let connection = resolve_connection_target(&target)?;
            let mut data =
                json!({"host":crate::home::display_host(host),"running":true,"status":"reachable"});
            probe(&connection.listen, &connection.client_home, &mut data).await?;
            data
        }
    };
    let endpoint = data.get("host").is_some();
    if endpoint {
        data["pid"] = Value::Null;
        data["listen"] = data["host"].clone();
    }
    print_output(&data, QuietId::Values(vec!["daemon".to_owned()]), || {
        let fields: &[_] = if endpoint {
            &["host", "serverId"]
        } else {
            &[
                "home",
                "pid",
                "startedAt",
                "listen",
                "serverId",
                "hostname",
                "configuredListen",
                "localDaemon",
                "desktopManaged",
                "logPath",
            ]
        };
        for key in fields.iter().chain(&[
            "daemonVersion",
            "workerPid",
            "daemonNode",
            "providers",
            "relay",
            "tailscale",
            "extraListeners",
            "terminalCleanupUnconfirmed",
            "connectedDaemon",
            "note",
        ]) {
            if let Some(value) = data.get(*key) {
                match value {
                    Value::String(text) => println!("{key}: {text}"),
                    _ => println!("{key}: {value}"),
                }
            }
        }
    })
}

async fn probe(listen: &str, home: &Path, data: &mut Value) -> Result<(), CliError> {
    let mut client = DaemonClient::connect(
        &normalize_host_target(listen)?,
        home,
        STATUS_CONNECT_TIMEOUT,
    )
    .await
    .map_err(ClientError::into_cli_error)?;
    let info = client.server_info();
    data["serverInfo"] = json!({"serverId":info.server_id,"version":info.version});
    data["serverId"] = json!(info.server_id);
    if let Some(version) = &info.version {
        data["daemonVersion"] = json!(version);
    }
    data["connected"] = json!(true);
    data["connectedDaemon"] = json!("reachable");
    let id = paseo_client::new_request_id();
    let response = client
        .request_with_timeout(
            paseo_client::daemon_status_request(&id, true),
            &id,
            STATUS_CONNECT_TIMEOUT,
        )
        .await;
    client.close().await;
    match response {
        Ok(SessionOutboundMessage::DaemonGetStatusResponse { payload }) => {
            if let Some(version) = payload.version.as_value() {
                data["daemonVersion"] = json!(version);
            }
            data["workerPid"] = json!(payload.pid);
            data["daemonNode"] = json!(payload.node_path);
            data["providers"] = json!(payload.providers);
            if let Some(relay) = payload.relay {
                data["relay"] = relay;
            }
            if let Some(tailscale) = payload.tailscale {
                data["tailscale"] = tailscale;
            }
            if let Some(listeners) = payload.extra_listeners {
                data["extraListeners"] = listeners;
            }
            if let Some(left) = payload.terminal_cleanup_unconfirmed {
                data["terminalCleanupUnconfirmed"] = left;
            }
        }
        result => {
            let failure = match result {
                Err(error) => error.into_cli_error(),
                Ok(_) => CliError::unknown("Unexpected daemon status response"),
            };
            data["note"] = json!(format!(
                "Status details unavailable ({}): {}",
                failure.code, failure.message
            ));
        }
    }
    Ok(())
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
    fn config_allowlist_overrides_are_deployment_only() {
        let vars = env(&[
            ("PASEO_HOSTNAMES", "primary.example"),
            ("PASEO_ALLOWED_HOSTS", "fallback.example"),
            ("PASEO_CORS_ORIGINS", "*"),
        ]);
        let managed = launch_options(true, &vars).unwrap().request_policy_env;
        assert!(managed.hostnames.is_none());
        assert!(managed.cors_origins.is_none());
        let run = launch_options(false, vars).unwrap().request_policy_env;
        assert_eq!(run.hostnames.as_deref(), Some("primary.example"));
        assert_eq!(run.cors_origins.as_deref(), Some("*"));
        let fallback =
            launch_options(false, env(&[("PASEO_ALLOWED_HOSTS", "fallback.example")])).unwrap();
        assert_eq!(
            fallback.request_policy_env.hostnames.as_deref(),
            Some("fallback.example")
        );
    }

    #[test]
    fn paseo_listen_env_overrides_config_and_port() {
        let home = home_with_config(Some(CONFIG_WITH_LISTEN));
        let listen = resolve_run_listen(home.path(), env(ALL_ENV)).expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:7001");
    }

    #[test]
    fn config_listen_overrides_port() {
        let home = home_with_config(Some(CONFIG_WITH_LISTEN));
        let listen =
            resolve_run_listen(home.path(), env(&[("PORT", "7002")])).expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:7003");
    }

    #[test]
    fn port_env_applies_when_config_has_no_listen() {
        let home = home_with_config(Some(CONFIG_WITHOUT_LISTEN));
        let listen =
            resolve_run_listen(home.path(), env(&[("PORT", "7002")])).expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:7002");
    }

    #[test]
    fn missing_config_uses_upstream_default_listen_and_writes_nothing() {
        let home = home_with_config(None);
        let listen =
            resolve_run_listen(home.path(), env(&[("PORT", "7002")])).expect("resolve listen");
        // Upstream initializes a missing config.json with daemon.listen
        // 127.0.0.1:6767, which outranks PORT.
        assert_eq!(listen, "127.0.0.1:6767");
        assert!(!home.path().join("config.json").exists());

        let listen = resolve_run_listen(home.path(), env(&[])).expect("resolve listen");
        assert_eq!(listen, "127.0.0.1:6767");
    }

    #[test]
    fn invalid_config_fails_even_with_higher_precedence_overrides() {
        let home = home_with_config(Some("{not json"));
        let error = resolve_run_listen(home.path(), env(ALL_ENV))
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
