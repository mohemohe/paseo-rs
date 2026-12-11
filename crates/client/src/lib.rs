//! Shared daemon WebSocket client and daemon target resolution used by the
//! `paseo-rs` CLI and the desktop application.
#![forbid(unsafe_code)]

mod client;
mod target;

pub use client::{
    ClientError, ClientIdentity, DEFAULT_REQUEST_TIMEOUT, DaemonClient, new_request_id,
};
pub use target::{
    DaemonConnectionTarget, DaemonTarget, TargetError, daemon_not_running, expand_user_path,
    normalize_host_target, read_running_lock, resolve_connection_target,
    resolve_connection_target_with_env, resolve_home, running_daemon_listen, select_daemon_target,
};
