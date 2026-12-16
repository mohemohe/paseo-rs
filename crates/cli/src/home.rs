use std::env;
use std::path::Path;

use paseo_core::PidLockInfo;

use crate::output::{CliError, OutputOptions};

pub use paseo_client::{DaemonConnectionTarget, DaemonTarget, expand_user_path};

#[derive(Clone, Default, Eq, PartialEq)]
pub struct GlobalOptions {
    pub home: Option<String>,
    pub host: Option<String>,
    pub json: bool,
    pub output: OutputOptions,
}

pub fn select_daemon_target(
    options: &GlobalOptions,
    local_only: bool,
) -> Result<DaemonTarget, CliError> {
    paseo_client::select_daemon_target(
        options.home.as_deref(),
        options.host.as_deref(),
        local_only,
        env_var_raw,
    )
    .map_err(CliError::from)
}

/// Raw process environment lookup. Commands take this as an injectable
/// `Fn(&str) -> Option<String>` so tests never mutate the real environment.
pub fn env_var_raw(name: &str) -> Option<String> {
    env::var(name).ok()
}

/// Exclude query credentials from human-readable and structured output.
pub fn display_host(host: &str) -> &str {
    host.split_once('?').map_or(host, |(address, _)| address)
}

pub fn normalize_host_target(raw: &str) -> Result<String, CliError> {
    paseo_client::normalize_host_target(raw).map_err(CliError::from)
}

pub fn read_running_lock(home: &Path) -> Result<PidLockInfo, CliError> {
    paseo_client::read_running_lock(home).map_err(CliError::from)
}

pub fn resolve_connection_target(
    target: &DaemonTarget,
) -> Result<DaemonConnectionTarget, CliError> {
    paseo_client::resolve_connection_target_with_env(target, env_var_raw).map_err(CliError::from)
}
