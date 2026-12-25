#[path = "../../src/services/upload/base64.rs"]
mod base64;
#[path = "../../../desktop/tests/support/fake_claude.rs"]
mod fake_claude;
#[allow(dead_code)]
#[path = "../support/hub.rs"]
mod fake_hub;
#[cfg(unix)]
#[path = "../../../../tests/support/isolated.rs"]
mod isolated;
#[path = "../../../desktop/tests/support/offline_integrations.rs"]
mod offline_daemon;
mod omp_tools;
#[path = "../support/paseo_tools.rs"]
mod paseo_tools;
#[path = "../support/plugin_activity.rs"]
mod plugin_activity;
#[path = "../support/ports.rs"]
mod ports;
#[path = "../support/relay.rs"]
mod relay_server;
#[path = "../../../../tests/support/paths.rs"]
mod test_paths;
#[path = "../support/workspace_rpc.rs"]
mod workspace_rpc;

mod access;
mod agent_attention;
mod agent_config;
mod agent_creation_lifecycle;
mod agent_directory_sync;
mod agent_fork_metrics;
mod agent_hello;
mod agent_import;
mod agent_lifecycle;
mod agent_ops;
mod agent_reload;
mod agent_resume;
mod agent_rewind;
mod agent_skills;
#[cfg(unix)]
mod agent_steer;
mod agent_timeline_append;
mod agent_turns;
mod branch_queries;
mod browser_host;
mod browser_tools;
mod browser_tools_agent;
mod change_request_forges;
mod check_details;
mod checkout_actions;
mod checkout_diff_subscription;
mod checkout_watch;
mod client_tls;
mod client_transport;
mod clients_frames;
mod commit_message;
mod connected_hosts;
mod daemon_config_rpc;
mod daemon_ops;
mod directory_sync;
mod file_download;
mod file_explorer;
mod forge_resolution;
mod fs_entries;
mod fs_watch;
mod gitea_status;
mod github_batch;
mod gitlab_status;
mod hosts_interop;
mod hub;
#[allow(dead_code)]
#[path = "../../../desktop/tests/support/upstream.rs"]
mod interop;
mod mcp_http;
mod mcp_server;
mod network_tunnel;
mod opencode_agent;
mod owned_delivery;
mod palette;
mod paseo_tools_agents;
mod paseo_tools_change_requests;
mod paseo_tools_core;
mod paseo_tools_hosts;
mod paseo_tools_messaging;
mod paseo_tools_plugins;
mod paseo_tools_providers;
mod paseo_tools_schedules;
#[cfg(unix)]
mod paseo_tools_terminals;
mod paseo_tools_workspaces;
mod paseo_worktree;
mod plugin_access;
mod plugin_agent_launch;
mod plugin_authentication;
mod plugin_catalog;
mod plugin_lifecycle_hooks;
mod plugin_management;
mod plugin_node_host;
mod plugin_paseo_api;
mod plugin_policy;
mod plugin_provider;
mod plugin_rpc_timeout;
mod plugin_runtime;
mod pr_actions;
#[cfg(unix)]
mod pr_checkout;
mod project_add;
mod project_config;
mod project_manage;
mod projectless_workspaces;
mod provider_image;
mod provider_import;
mod provider_installation;
mod provider_instances;
mod provider_snapshot;
mod provider_switch;
mod provider_work;
mod relay;
mod request_survives_disconnect;
mod restart;
mod schedule_runs;
mod schedules;
mod session_scope;
mod shared_registries;
mod sidebar_git;
#[cfg(unix)]
mod terminal;
#[cfg(unix)]
mod terminal_activity;
mod transport;
mod transport_auth;
mod tunnels;
mod usage_observations;
mod workspace;
mod workspace_actions;
mod workspace_archive_warnings;
mod workspace_base_branch;
mod workspace_creation_progress;
mod workspace_labels_manage;
mod workspace_manage;
mod workspace_naming;
mod workspace_reconciliation;
mod workspace_recovery;
mod workspace_reimport;
mod workspace_scripts;
mod workspace_setup;
mod worktree_plugin_hooks;
mod worktree_sessions;
