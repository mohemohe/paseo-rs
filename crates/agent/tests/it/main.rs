#[path = "../../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;

mod claude_provider;
mod claude_session_config;
mod discovery;
mod fake_mcp;
mod fake_upstream_shapes;
mod login_shell;
#[cfg(unix)]
mod muse;
#[cfg(unix)]
mod opencode_v1;
#[cfg(unix)]
mod opencode_v2;
mod plugin_provider;
#[cfg(unix)]
mod provider_import;
#[cfg(unix)]
mod provider_subagents;
mod providers;
mod sdk_mcp;
mod session_replay;
mod structured_generation;
