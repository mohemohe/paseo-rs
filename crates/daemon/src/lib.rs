//! Paseo daemon service.
//!
//! Responsibility: enforce the upstream singleton pid-lock lifecycle, accept
//! TCP and Unix WebSocket sessions, route protocol requests, fan out event
//! subscriptions, and coordinate core state, agent sessions, and plugin RPC for
//! the native MVP. Clients elsewhere reach it through a relay, end-to-end encrypted.
//!
//! MVP boundary: this crate does not render UI, implement protocol wire types,
//! contain provider-specific process logic, execute JavaScript itself, or provide
//! Hub behavior. Blocking network, agent, and plugin work must
//! remain off the desktop UI thread.
#![forbid(unsafe_code)]

pub mod integrations;
mod projectless;
mod router;
mod services;
mod transport;

pub use integrations::{
    ClaudeCredentials, ClaudeHttpResponse, ClaudeUsageBackend, DaemonIntegrations,
    PushNotification, PushSender, SystemClaudeUsageBackend,
};
pub use paseo_core::agent_hooks::AgentHookFiles;
pub use services::access::{AccessError, OfflineAccess};
pub use services::browser::{BrowserExecutionContext, BrowserToolsBroker};
#[cfg(unix)]
pub use services::terminal::{UnconfirmedTerminal, close_leftover_terminals, run_terminal_host};
pub use transport::{
    DaemonConfig, DaemonError, DaemonHandle, DaemonLaunchOptions, offline_pairing_link,
    start_daemon, start_daemon_with_hello_timeout, start_daemon_with_integrations,
    start_daemon_with_integrations_and_options, start_daemon_with_options,
    start_daemon_with_pid_lock_heartbeat_interval, start_daemon_with_push_sender,
    start_daemon_with_websocket_size_limit,
};

#[cfg(test)]
#[path = "../../../tests/support/paths.rs"]
mod test_paths;
