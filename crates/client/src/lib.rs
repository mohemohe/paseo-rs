//! Shared daemon WebSocket client and daemon target resolution used by the
//! `paseo-rs` CLI and the desktop application.
#![forbid(unsafe_code)]

mod client;
mod invite;
pub mod network_tunnel;
mod requests;
mod target;
mod transport;

pub use client::{
    ClientError, ClientIdentity, CreateTerminalOptions, DEFAULT_REQUEST_TIMEOUT, DaemonClient,
    Entered, FileBytes, IMPORT_TIMEOUT, MAX_UPLOAD_BYTES, OMITTED_SUBSCRIPTION_ID,
    ObservedSubscription, ObservedTerminals, PluginRpcEvent, PluginRpcOutput, PluginRpcReceiver,
    RejectionAction, SharedDaemonConnection, TerminalStreamChunk, TerminalStreamEvent,
    TerminalStreamRouter, UPLOAD_CHUNK_BYTES, WarningSink, browser_host_register_request,
    events_subscription_request, new_request_id, subscription_release_request,
    supports_terminal_keep, timeline_subscription_request,
};
pub use invite::{direct_invite_link, invite_of_link, relay_invite_link};
pub use network_tunnel::{NetworkTunnel, NetworkTunnelOpenError, NetworkTunnelStream};
pub use paseo_protocol::FileTransferEncoding;
pub use paseo_relay::connect_pipe;
pub use requests::{
    ScheduleCreateOptions, SchedulePatch, agent_config_apply_request, agent_fork_context_request,
    agent_queue_promote_request, agent_queue_sync_request, agent_queue_withdraw_request,
    agent_rewind_request, agent_timeline_append_request, agent_usage_reports_request,
    archive_workspace_request, branch_suggestions_request, checkout_commit_request,
    checkout_commit_request_with_paths, checkout_diff_get_request,
    checkout_discard_changes_request, checkout_merge_from_base_request, checkout_merge_request,
    checkout_pr_status_request, checkout_pull_request, checkout_push_request,
    checkout_refresh_request, checkout_status_request, checkout_switch_branch_request,
    clear_agent_attention_request, client_heartbeat, create_paseo_worktree_request,
    creation_subscribe_request, daemon_config_reload_request, daemon_pairing_offer_request,
    daemon_status_request, daemon_update_request, detach_agent_request,
    directory_suggestions_request, fetch_provider_subagent_timeline_request,
    fetch_recent_provider_sessions_request, fetch_workspace_request, fetch_workspaces_request,
    file_download_token_request, fs_entry_create_request, fs_entry_delete_request,
    fs_entry_duplicate_request, fs_entry_rename_request, fs_file_subscribe_request,
    fs_file_unsubscribe_request, fs_file_write_request, get_daemon_config_request,
    import_agent_request, list_available_providers_request, list_background_work_request,
    list_commands_request, list_directory_request, list_provider_features_request,
    list_provider_models_request, list_provider_modes_request, list_provider_subagents_request,
    open_project_request, paseo_worktree_archive_request, paseo_worktree_list_request,
    project_add_request, project_create_directory_request, project_github_clone_request,
    project_icon_get_request, project_icon_request, project_icon_set_request, project_list_request,
    project_remove_request, project_rename_request, project_suggestions_request,
    provider_controls_list_request, provider_usage_list_request, providers_snapshot_request,
    providers_snapshot_request_with_if_none_match, push_unregister_request, read_file_request,
    read_project_config_request, refresh_agent_request, refresh_providers_snapshot_request,
    register_push_token, restart_server_request, resume_agent_request, schedule_create_request,
    schedule_delete_request, schedule_inspect_request, schedule_list_request,
    schedule_logs_request, schedule_pause_request, schedule_resume_request,
    schedule_run_once_request, schedule_update_request, set_agent_mode_request,
    set_agent_model_request, set_agent_thinking_request, set_daemon_config_request,
    shutdown_server_request, start_workspace_script_request, stash_list_request, stash_pop_request,
    stash_save_request, stop_background_work_request, subscribe_checkout_diff_request,
    unsubscribe_checkout_diff_request, usage_list_reports_request, validate_branch_request,
    workspace_archive_inspect_request, workspace_archive_list_request,
    workspace_archive_undo_request, workspace_base_branch_set_request,
    workspace_clear_attention_request, workspace_github_search_repositories_request,
    workspace_label_assignment_set_request, workspace_label_delete_inspect_request,
    workspace_label_delete_request, workspace_label_list_request, workspace_label_update_request,
    workspace_mark_unread_request, workspace_metadata_update_request, workspace_pin_set_request,
    workspace_recovery_inspect_request, workspace_recovery_restore_request,
    workspace_script_list_request, workspace_script_start_request, workspace_script_stop_request,
    workspace_setup_run_request, workspace_setup_status_request, workspace_setup_subscribe_request,
    workspace_title_set_request, write_project_config_request,
};
pub use requests::{
    daemon_tailscale_set_request, hosts_add_request, hosts_link_ack_request,
    hosts_link_open_request, hosts_list_request, hosts_remove_request, hosts_route_close_request,
    hosts_route_frame_request, hosts_route_open_request, hosts_update_request,
    network_tunnel_create_ticket_request, tunnel_exposure_close_request,
    tunnel_exposure_open_request, tunnel_exposures_list_request, tunnel_providers_list_request,
    workspace_script_tunnel_close_request, workspace_script_tunnel_open_request,
};

pub use target::{
    DaemonConnectionTarget, DaemonEndpoint, DaemonTarget, DaemonTransport, TargetError,
    daemon_not_running, describe_target, endpoint_matches_published_listen, expand_user_path,
    normalize_host_target, parse_daemon_endpoint, read_running_lock, resolve_connection_target,
    resolve_connection_target_with_env, resolve_home, running_daemon_listen, select_daemon_target,
    ssh_tunnel_args, target_with_password,
};

#[cfg(test)]
#[path = "../../../tests/support/paths.rs"]
mod test_paths;

/// Match the upstream CLI, which sends every non-empty PASEO_PASSWORD verbatim.
pub fn normalize_env_password(value: Option<String>) -> Option<String> {
    value.filter(|password| !password.is_empty())
}

#[test]
fn client_env_password_preserves_whitespace() {
    assert_eq!(normalize_env_password(None), None);
    assert_eq!(normalize_env_password(Some(String::new())), None);
    for value in [" \t\n", "  two words\n"] {
        assert_eq!(
            normalize_env_password(Some(value.into())).as_deref(),
            Some(value)
        );
    }
}
