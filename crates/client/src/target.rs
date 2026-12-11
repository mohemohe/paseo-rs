use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use paseo_core::{
    PidLockInfo, PidLockStatus, is_locked, is_same_pid_lock, resolve_paseo_home_with,
};

const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DAEMON_READY_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetError {
    pub code: String,
    pub message: String,
}

impl TargetError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for TargetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TargetError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DaemonTarget {
    Instance { home: PathBuf },
    Endpoint { host: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonConnectionTarget {
    pub listen: String,
    pub client_home: PathBuf,
}

pub fn select_daemon_target(
    home: Option<&str>,
    host: Option<&str>,
    local_only: bool,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<DaemonTarget, TargetError> {
    validate_selector("home", home)?;
    validate_selector("host", host)?;
    if home.is_some() && host.is_some() {
        return Err(target_ambiguous(
            "Choose either --home or --host, not both.",
        ));
    }

    if local_only {
        if host.is_some() {
            return Err(TargetError::new(
                "LOCAL_OPERATION",
                "This is a local operation; use --home. --host is not supported.",
            ));
        }
        let home = match home {
            Some(home) => resolve_home(Some(home)),
            None => resolve_home(env_var("PASEO_HOME").as_deref()),
        };
        return Ok(DaemonTarget::Instance { home });
    }

    if let Some(home) = home {
        return Ok(DaemonTarget::Instance {
            home: resolve_home(Some(home)),
        });
    }
    if let Some(host) = host {
        return Ok(DaemonTarget::Endpoint {
            host: normalize_host_target(host)?,
        });
    }

    let env_home = env_var("PASEO_HOME");
    let env_host = env_var("PASEO_HOST").filter(|value| !value.is_empty());
    if env_home.as_deref().is_some_and(|value| !value.is_empty()) && env_host.is_some() {
        return Err(target_ambiguous(
            "PASEO_HOME and PASEO_HOST are both set. Choose --home or --host explicitly.",
        ));
    }
    if let Some(host) = env_host {
        return Ok(DaemonTarget::Endpoint {
            host: normalize_host_target(&host)?,
        });
    }
    Ok(DaemonTarget::Instance {
        home: resolve_home(env_home.as_deref()),
    })
}

fn validate_selector(name: &str, value: Option<&str>) -> Result<(), TargetError> {
    if value.is_some_and(|value| value.trim().is_empty()) {
        return Err(TargetError::new(
            "TARGET_INVALID",
            format!("--{name} requires a non-empty value."),
        ));
    }
    Ok(())
}

fn target_ambiguous(message: &str) -> TargetError {
    TargetError::new("TARGET_AMBIGUOUS", message)
}

fn user_home() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn resolve_home(raw: Option<&str>) -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let home = user_home();
    resolve_paseo_home_with(raw.map(OsStr::new), &home, &cwd).into_path()
}

pub fn expand_user_path(value: &str) -> String {
    if value == "~" {
        return user_home().to_string_lossy().into_owned();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return user_home().join(rest).to_string_lossy().into_owned();
    }
    value.to_owned()
}

pub fn normalize_host_target(raw: &str) -> Result<String, TargetError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TargetError::new(
            "TARGET_INVALID",
            "--host requires a non-empty value.",
        ));
    }
    if trimmed.starts_with("wss://") {
        return Err(TargetError::new(
            "TARGET_INVALID",
            "TLS daemon endpoints are not supported by the paseo-rs MVP client",
        ));
    }
    let without_scheme = trimmed
        .strip_prefix("tcp://")
        .or_else(|| trimmed.strip_prefix("ws://"))
        .unwrap_or(trimmed);
    if without_scheme
        .chars()
        .any(|character| matches!(character, '/' | '?' | '#' | '@'))
    {
        return Err(TargetError::new("TARGET_INVALID", "Invalid daemon target"));
    }
    if !without_scheme.is_empty() && without_scheme.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(format!("127.0.0.1:{without_scheme}"));
    }
    if without_scheme.contains(':') {
        return Ok(without_scheme.to_owned());
    }
    Err(TargetError::new("TARGET_INVALID", "Invalid daemon target"))
}

pub fn daemon_not_running(home: &Path) -> TargetError {
    TargetError::new(
        "DAEMON_NOT_RUNNING",
        format!("daemon is not running (home: {})", home.display()),
    )
}

pub fn read_running_lock(home: &Path) -> Result<PidLockInfo, TargetError> {
    let status = is_locked(home).map_err(|error| {
        TargetError::new(
            error.code().unwrap_or("DAEMON_STATE_READ_FAILED"),
            error.to_string(),
        )
    })?;
    match status {
        PidLockStatus::Locked(info) => Ok(info),
        PidLockStatus::Unlocked | PidLockStatus::Abandoned(_) => Err(daemon_not_running(home)),
    }
}

pub fn running_daemon_listen(home: &Path) -> Result<(PidLockInfo, String), TargetError> {
    let deadline = Instant::now() + DAEMON_CONNECT_TIMEOUT;
    let mut expected_instance: Option<PidLockInfo> = None;
    loop {
        let info = read_running_lock(home)?;
        if let Some(expected) = &expected_instance {
            if !is_same_pid_lock(expected, &info) {
                return Err(TargetError::new(
                    "DAEMON_REPLACED",
                    format!(
                        "supervisor changed for {}; refusing to follow PID {}",
                        home.display(),
                        info.pid
                    ),
                ));
            }
        } else {
            expected_instance = Some(info.clone());
        }
        if let Some(listen) = info.listen.clone() {
            let listen = normalize_host_target(&listen)?;
            return Ok((info, listen));
        }
        if Instant::now() >= deadline {
            return Err(TargetError::new(
                "DAEMON_NOT_READY",
                format!(
                    "daemon pid {} remains running but is not ready (home: {})",
                    info.pid,
                    home.display()
                ),
            ));
        }
        thread::sleep(DAEMON_READY_POLL_INTERVAL);
    }
}

pub fn resolve_connection_target(
    target: &DaemonTarget,
) -> Result<DaemonConnectionTarget, TargetError> {
    resolve_connection_target_with_env(target, |name| env::var(name).ok())
}

pub fn resolve_connection_target_with_env(
    target: &DaemonTarget,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<DaemonConnectionTarget, TargetError> {
    match target {
        DaemonTarget::Endpoint { host } => Ok(DaemonConnectionTarget {
            listen: normalize_host_target(host)?,
            client_home: resolve_home(env_var("PASEO_HOME").as_deref()),
        }),
        DaemonTarget::Instance { home } => {
            let (_info, listen) = running_daemon_listen(home)?;
            Ok(DaemonConnectionTarget {
                listen,
                client_home: home.clone(),
            })
        }
    }
}
