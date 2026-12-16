use std::io::{self, IsTerminal};
use std::path::Path;

use paseo_client::{DEFAULT_REQUEST_TIMEOUT, DaemonClient, running_daemon_listen};
use paseo_core::auth::{
    DAEMON_PASSWORD_COST, MAX_PASSWORD_BYTES, bcrypt_hash, read_local_credential,
};
use paseo_core::config::{
    default_persisted_config, parse_persisted_config_str, read_persisted_config_document,
};
use paseo_core::write_private_file_atomic;
use serde_json::json;

use crate::client::cli_identity;
use crate::home::{DaemonTarget, GlobalOptions, select_daemon_target};
use crate::output::{CliError, QuietId, print_output};

fn input_error(error: io::Error) -> CliError {
    CliError::new("PASSWORD_INPUT_FAILED", error.to_string())
}

fn line() -> Result<String, CliError> {
    let mut value = String::new();
    io::stdin().read_line(&mut value).map_err(input_error)?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    Ok(value)
}

fn read_password(confirm: bool) -> Result<String, CliError> {
    if confirm {
        eprint!("New daemon password: ");
    }
    let password = line()?;
    if password.is_empty() {
        return Err(CliError::new(
            "PASSWORD_REQUIRED",
            "Password cannot be empty",
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(CliError::new(
            "INVALID_PASSWORD",
            format!("Password must be {MAX_PASSWORD_BYTES} bytes or fewer"),
        ));
    }
    if confirm {
        eprint!("\nConfirm daemon password: ");
        if password != line()? {
            return Err(CliError::new("PASSWORD_MISMATCH", "Passwords do not match"));
        }
    }
    Ok(password)
}

#[cfg(unix)]
async fn prompt() -> Result<String, CliError> {
    use std::process::Command;
    use tokio::signal::unix::{SignalKind, signal};

    struct RestoreEcho;
    impl Drop for RestoreEcho {
        fn drop(&mut self) {
            let _ = Command::new("stty").arg("echo").status();
            eprintln!();
        }
    }

    // Register before hiding input so Ctrl-C also unwinds the echo guard.
    let mut interrupt = signal(SignalKind::interrupt()).map_err(input_error)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(input_error)?;
    let _guard = RestoreEcho;
    if !Command::new("stty")
        .arg("-echo")
        .status()
        .map_err(input_error)?
        .success()
    {
        return Err(CliError::new(
            "PASSWORD_INPUT_FAILED",
            "Cannot disable terminal echo",
        ));
    }

    // A blocked terminal read must not hold up runtime shutdown on cancellation.
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_password(true));
    });
    tokio::select! {
        result = rx => return result.map_err(|e| CliError::unknown(e.to_string()))?,
        _ = interrupt.recv() => {},
        _ = terminate.recv() => {},
    }
    Err(CliError::new(
        "PASSWORD_CANCELLED",
        "Password update cancelled",
    ))
}

#[cfg(not(unix))]
async fn prompt() -> Result<String, CliError> {
    Err(CliError::new(
        "PASSWORD_INPUT_FAILED",
        "Cannot disable terminal echo on this platform",
    ))
}

fn persist(home: &Path, password: Option<String>) -> Result<(), CliError> {
    let hash = password
        .map(|pw| bcrypt_hash(&pw, DAEMON_PASSWORD_COST))
        .transpose()
        .map_err(|e| CliError::new("PASSWORD_UPDATE_FAILED", e.to_string()))?;
    // Edit the original document like the daemon, preserving loose and legacy keys.
    let mut raw = read_persisted_config_document(home)
        .map_err(|e| CliError::new("CONFIG_INVALID", e.to_string()))?
        .map_or_else(|| json!(default_persisted_config()), |(raw, _)| raw);
    if let Some(hash) = hash {
        raw["daemon"]["auth"]["password"] = json!(hash);
    } else if let Some(daemon) = raw["daemon"].as_object_mut() {
        if let Some(auth) = daemon.get_mut("auth").and_then(|v| v.as_object_mut()) {
            auth.remove("password");
            if auth.is_empty() {
                daemon.remove("auth");
            }
        }
        if daemon.is_empty() {
            raw.as_object_mut().unwrap().remove("daemon");
        }
    }
    let data = format!("{raw:#}\n");
    parse_persisted_config_str(&data)
        .map_err(|e| CliError::new("CONFIG_INVALID", e.to_string()))?;
    write_private_file_atomic(&home.join("config.json"), data)
        .map_err(|e| CliError::new("CONFIG_WRITE_FAILED", e.to_string()))
}

pub async fn run(remove: bool, global: &GlobalOptions) -> Result<(), CliError> {
    let DaemonTarget::Instance { home } = select_daemon_target(global, true)? else {
        return Err(CliError::new(
            "LOCAL_OPERATION",
            "Password changes require --home",
        ));
    };
    let password = if remove {
        None
    } else if io::stdin().is_terminal() {
        Some(prompt().await?)
    } else {
        Some(read_password(false)?)
    };
    let config_path = home.join("config.json");
    let mut data = json!({
        "action": if remove { "password_removed" } else { "password_set" },
        "configPath": config_path, "passwordConfigured": !remove,
        "appliedLive": false, "disconnectedSessionCount": 0,
    });
    let running = match running_daemon_listen(&home) {
        Ok((_, listen)) => {
            let mut identity = cli_identity();
            // Suppress the environment password so hello selects the local token.
            if read_local_credential(&home).is_some() {
                identity.password = None;
            }
            let mut client =
                DaemonClient::connect(&listen, &home, DEFAULT_REQUEST_TIMEOUT, &identity).await?;
            if client
                .server_info()
                .features
                .as_ref()
                .and_then(|f| f.daemon_password_management)
                == Some(true)
            {
                let result = client
                    .set_daemon_password(password, identity.password)
                    .await;
                client.close().await;
                let response = result.map_err(|e| {
                    let mut err = CliError::from(e);
                    if err.code == "managed_by_env" {
                        err.code = "PASSWORD_MANAGED_BY_ENV".into();
                        err.details = Some("Update or unset PASEO_PASSWORD in the daemon's environment and restart.".into());
                    }
                    err
                })?;
                let count = response.disconnected_session_count;
                let message = if remove {
                    "Daemon password removed.".to_owned()
                } else {
                    let suffix = if count == 1 { "" } else { "s" };
                    format!(
                        "Daemon password updated.\nDisconnected {count} other remote session{suffix}."
                    )
                };
                data["appliedLive"] = json!(true);
                data["passwordConfigured"] = json!(response.password_configured);
                data["disconnectedSessionCount"] = json!(count);
                data["message"] = json!(message);
                return print_output(&data, QuietId::Field("action"), || println!("{message}"));
            }
            client.close().await;
            true
        }
        Err(e) if e.code == "DAEMON_NOT_RUNNING" => false,
        Err(e) => return Err(e.into()),
    };
    persist(&home, password)?;
    let verb = if remove { "removed from" } else { "written to" };
    let mut message = format!("Password {verb} {}", config_path.display());
    if running {
        let restart = format!(
            "paseo-rs daemon stop --home {0} && paseo-rs daemon start --home {0}",
            json!(home)
        );
        message.push_str(&format!(
            "\nRestart the daemon for the change to take effect.\nRun: {restart}"
        ));
        data["restartCommand"] = json!(restart);
    }
    data["message"] = json!(message);
    print_output(&data, QuietId::Field("action"), || println!("{message}"))
}
