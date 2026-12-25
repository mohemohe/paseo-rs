#[path = "../support/binary.rs"]
mod binary;
#[path = "../support/daemon.rs"]
mod daemon;
#[path = "../../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;
#[allow(dead_code)]
#[path = "../../../daemon/tests/support/hub.rs"]
mod fake_hub;
#[path = "../../../desktop/tests/support/upstream.rs"]
mod interop;
#[path = "../../../desktop/tests/support/offline_integrations.rs"]
mod offline_daemon;
#[path = "../../../../tests/support/paths.rs"]
mod test_paths;

mod access;
mod agent_import;
mod agent_logs;
mod agent_ls_stop;
mod agent_manage;
mod agent_options;
mod agent_reload;
mod auth_cli;
mod cli;
mod cli_interop;
mod cli_tls;
mod client_composer;
mod composer_interop;
mod daemon_config;
mod daemon_lifecycle;
mod daemon_listen;
mod frame_interop;
mod hooks;
mod hub_cli;
mod output_format;
mod permit;
mod provider_cli;
mod schedule_cli;
mod set_password;
#[cfg(unix)]
mod terminal_restart;
mod usage_cli;
mod workspace_agent;
mod workspace_tools;
mod worktree_cli;
