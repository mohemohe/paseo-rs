#[path = "../support/fake_claude.rs"]
mod fake_claude;
#[path = "../support/upstream.rs"]
mod interop;
#[path = "../../../../tests/support/isolated.rs"]
mod isolated;
#[path = "../support/offline_daemon.rs"]
mod offline_daemon;
#[path = "../support/png_decode.rs"]
mod png_decode;
#[path = "../support/rune_gpu.rs"]
mod rune_gpu;
#[path = "../support/paths.rs"]
mod test_paths;

mod bridge;
mod bridge_daemon;
mod browser_host;
mod browser_proxy;
mod composer_bridge;
mod desktop_import_session;
mod desktop_setup;
mod directory_bootstrap_retry;
mod explorer_bridge;
mod file_tab_bridge;
mod headless_snapshots;
mod live_e2e_tests;
mod owned_subscriptions;
mod permission_detail;
mod plugin_e2e_tests;
mod plugin_file_panel_e2e;
#[cfg(debug_assertions)]
mod plugin_greeting;
mod plugin_panel;
mod plugin_panel_workspace;
mod plugin_pills_e2e;
mod plugin_settings;
mod project_actions;
mod project_sync;
mod provider_account;
mod remote_agent_live;
mod remote_plugins;
mod schedules_bridge;
mod select_host;
mod text_segmentation;
mod timeline_epochs;
mod timeline_find;
mod timeline_images;
mod timeline_turn;
mod unknown_frames;
mod upstream_interop;
mod vertical_slice;
mod workspace_actions;
