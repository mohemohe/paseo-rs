//! Rune-facing glue for the desktop daemon bridge.
//!
//! This module contains no network or daemon work. It only installs the bridge during the real
//! app startup path, drains already-produced bridge events in `AppSpec::poll`, and hands bounded
//! quit cleanup to a waiter thread.

use std::time::Duration;

use rune::{QuitCleanup, Tx, Waker};

use crate::bridge::{self, BridgeCommand, BridgeEvent, BridgeOptions, RemoteAgentLiveEvent};
use crate::i18n::{tr, trf};
use crate::preferences::PreferenceStore;
use crate::state::{
    ConnectionStatus, DaemonAction, State, TimelineKind, TimelineLoad, VisibleError,
};
use crate::{composer, editors, sidebar_actions};

const QUIT_WAIT: Duration = Duration::from_secs(3);
/// The outer limit on quitting, long enough to install an update. Everything else in
/// `quit_cleanup` has its own, shorter limit.
pub(crate) const QUIT_DEADLINE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[doc(hidden)]
pub enum WindowRole {
    #[default]
    Primary,
    Project,
}

fn load_window_stores(state: &mut State, home: &std::path::Path, role: WindowRole) {
    let path = PreferenceStore::default_path(home);
    if !onboarding_store_readable(&path) {
        state.onboarding = crate::state::Onboarding::Hidden;
    }
    state.provider_cache =
        PreferenceStore::load_for_window(home.join("desktop/provider-catalog.json"));
    crate::state::apply_preference_store(state, PreferenceStore::load_for_window(path));
    // Only the primary restores and saves tabs, panes and last_workspace.
    if role == WindowRole::Primary {
        state.set_layout_store_path(home.join("desktop-layout.json"));
    }
}

// PreferenceStore::load returns an empty map on errors. Distinguish a missing
// file (normal first launch) from an unreadable store before deciding to open.
pub(crate) fn onboarding_store_readable(path: &std::path::Path) -> bool {
    match std::fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).is_ok()
        }
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Only the primary window owns the notification click waker: it lives for the whole app, so a
/// project window closing later cannot leave a dead waker behind.
fn registers_click_waker(role: WindowRole) -> bool {
    role == WindowRole::Primary
}

/// `AppSpec::setup` hook for the real desktop app. Headless/scene tooling never installs this
/// hook; the `is_headless` guard is retained as a second line of defense.
pub(crate) fn setup(state: &mut State, waker: Waker) {
    if rune::is_headless() || state.live_mode {
        return;
    }
    state.enter_live_mode();
    state.attention.enable_os_notifications();
    let role = if state.initial_project.is_some() {
        WindowRole::Project
    } else {
        WindowRole::Primary
    };
    if registers_click_waker(role) {
        crate::notifications::set_click_waker(waker.clone());
    }
    state.compose.set_waker(waker.clone());
    state.editors.clear();
    state.preferred_editor = None;
    let options = BridgeOptions::default();
    state.support.home = options.home.clone();
    let home = options.home.clone();
    state.editor_detection = Some(background(move || editors::detect_editors(&home)));
    if role == WindowRole::Primary {
        state.update.pacing = crate::updates::pacing::Pacing::open(
            options.home.join("desktop/app-update-pacing.json"),
            env!("CARGO_PKG_VERSION"),
            crate::pull_request::now_millis(),
        );
    }
    // The first live poll starts the update check; headless tests never install this hook.
    state.update.next_check = Some(std::time::Instant::now());
    load_window_stores(state, &options.home, role);
    state.prefs.set_waker(waker.clone());
    match bridge::spawn_for_window(options, waker, role, state.bridge_lang.clone()) {
        Ok(handle) => {
            state.bridge_commands = Some(handle.commands);
            state.bridge_events = Some(handle.events);
            state.bridge_done = Some(handle.done);
            // Window creation and bridge setup may happen in either order.
            if state.browser_webview_available {
                sync_browser_host(state);
            }
        }
        Err(error) => {
            let lang = state.settings.lang();
            state.connection = ConnectionStatus::Disconnected {
                reason: trf(
                    lang,
                    "デーモンの起動に失敗しました（ブリッジスレッド）: {0}",
                    &[&error.to_string()],
                ),
            };
            state.visible_error = Some(VisibleError {
                title: tr(lang, "デーモンブリッジが利用できません").to_owned(),
                message: trf(
                    lang,
                    "デスクトップのブリッジスレッドを起動できませんでした: {0}",
                    &[&error.to_string()],
                ),
            });
        }
    }
}

pub(crate) fn sync_browser_host(state: &mut State) {
    if cfg!(target_os = "macos")
        && state.live_mode
        && let Some(commands) = &state.bridge_commands
    {
        let _ = commands.send(BridgeCommand::SetBrowserHost(
            state.browser_webview_available,
        ));
    }
}

fn refresh_browser_proxy(state: &mut State) {
    use crate::browser_tabs::BrowserProxyRoute;

    let Some(server_id) = state.browser_proxy_server_id.clone() else {
        return;
    };
    // The browser proxy exists for remote hosts only. A daemon on this Mac, even one bound to a
    // LAN address, must keep its existing local data store (macOS 14+ isolates it when the proxy
    // route changes the data store identifier).
    let routing = state.host_browser_routing(&server_id);
    let route = if routing.is_remote_supported() {
        match (
            state.browser_proxy_connect_listen.clone(),
            state.browser_proxy_home.clone(),
        ) {
            (Some(connect_listen), Some(home)) => {
                // A remote session is routed through the manager, so the tunnel target is the
                // displayed host's server id.
                match crate::browser_proxy::host::HostBrowserProxy::acquire(
                    connect_listen.as_str(),
                    &home,
                    bridge::desktop_identity(),
                    Some(server_id.clone()),
                ) {
                    Ok(proxy) => {
                        let port = proxy.port();
                        state.browser_proxies.insert(server_id.clone(), proxy);
                        Some(BrowserProxyRoute {
                            port,
                            server_id: server_id.clone(),
                        })
                    }
                    Err(_) => {
                        state.browser_proxies.remove(&server_id);
                        None
                    }
                }
            }
            _ => {
                state.browser_proxies.remove(&server_id);
                None
            }
        }
    } else {
        state.browser_proxies.remove(&server_id);
        None
    };
    state.browser_tabs.borrow_mut().set_proxy(&server_id, route);
}

#[cfg(target_os = "macos")]
#[test]
fn browser_host_availability_is_per_window() {
    let window = || {
        let mut state = State::default();
        let (commands, receiver) = std::sync::mpsc::channel();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.browser_webview_available = true;
        sync_browser_host(&mut state);
        assert!(matches!(
            receiver.try_recv(),
            Ok(BridgeCommand::SetBrowserHost(true))
        ));
        (state, receiver)
    };
    let (mut first, commands) = window();
    let (_second, other_commands) = window();
    first.browser_webview_available = false;
    sync_browser_host(&mut first);
    assert!(matches!(
        commands.try_recv(),
        Ok(BridgeCommand::SetBrowserHost(false))
    ));
    assert!(other_commands.try_recv().is_err());
}

/// `AppSpec::poll` hook. It only drains nonblocking in-memory channels and therefore never
/// blocks rendering on network, agent, daemon, or plugin work.
pub(crate) fn poll(state: &mut State, seconds: f64, tx: &mut Tx) -> bool {
    state.prune_workspace_browsers(true);
    let mut changed = composer::poll_lightbox(&mut state.compose);
    changed |= crate::notifications::drain_click(state, tx);
    let (expired, next_load) = state.poll_browser_loads();
    changed |= expired;
    if let Some(remaining) = next_load {
        tx.wake_after(remaining);
    }
    if !state.live_mode {
        return changed | sidebar_actions::poll_history(state, tx);
    }
    changed |= crate::state::sync_preferences(state);
    state.sync_explorer_page();
    changed |= state.add_found_pull_request();
    changed |= crate::import_session::poll(state, tx);
    state.poll_composer_draft(tx);
    changed |= composer::drain_picked_files(state);
    changed |= crate::file_dialog::poll(state);
    changed |= sidebar_actions::drain_base_refs(state);
    changed |= composer::search::poll(state, tx);
    changed |= composer::poll_thumbnail_errors(&mut state.compose);
    changed |= crate::sidebar_rows::poll_finder(state, tx);
    changed |= crate::sidebar_actions::poll_editor_launches(state);
    changed |= crate::updates::flow::poll(state, tx);
    if !state.pending_editors.is_empty() {
        tx.wake_after(Duration::from_millis(50));
    }
    loop {
        let next = state
            .bridge_events
            .as_ref()
            .map(std::sync::mpsc::Receiver::try_recv);
        let event = match next {
            Some(Ok(event)) => event,
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => break,
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                let stopped = tr(
                    state.settings.lang(),
                    "デーモンブリッジが予期せず停止しました",
                );
                crate::import_session::disconnected(state);
                state.attention.disconnected();
                state.support.disconnected();
                state.provider_settings.awaiting_refresh = state.provider_settings.busy;
                state.connection = ConnectionStatus::Disconnected {
                    reason: stopped.to_owned(),
                };
                state.confirm_restart = false;
                if state.daemon_action.busy() {
                    state.daemon_action = DaemonAction::Error(
                        tr(state.settings.lang(), "ホストが利用できません").to_owned(),
                    );
                    state.restart_deadline = None;
                }
                state.fail_pending_fork();
                state.pending_timeline_link = None;
                state.fail_pending_rewinds();
                state.fail_tab_archives(stopped);
                state.fail_in_flight_sidebar_requests(stopped);
                state.fail_explorer(stopped);
                state.schedules_disconnected(stopped);
                state.permission_responses.clear();
                state.remote_permission_responses.clear();
                state.clear_tracks();
                state.bridge_events = None;
                composer::fail_in_flight(state, stopped);
                state.fail_in_flight_plugin_requests(tr(
                    state.settings.lang(),
                    "応答を受け取る前にデーモンブリッジが停止しました",
                ));
                state.requested_rows.clear();
                state.clear_plugin_snapshots();
                changed = true;
                break;
            }
        };
        changed = true;
        match event {
            BridgeEvent::BrowserAutomationRequest(request) => {
                state.start_browser_automation(*request)
            }
            BridgeEvent::Explorer {
                workspace,
                path,
                generation,
                result,
            } => {
                let listed = matches!(&result, Ok(crate::bridge::ExplorerReply::Listed(_)));
                if !sidebar_actions::finish_link_directory_probe(
                    state, &workspace, &path, generation, listed,
                ) {
                    state.apply_explorer(&workspace, &path, generation, result);
                }
                sidebar_actions::drain_link_copy(state, tx);
            }
            BridgeEvent::Attention(payload) => crate::notifications::deliver(state, &payload),
            BridgeEvent::TerminalAttention(payload) => {
                crate::notifications::deliver_terminal(state, &payload)
            }
            BridgeEvent::PluginNotification(payload) => {
                crate::notifications::deliver_plugin(state, &payload)
            }
            BridgeEvent::AttentionCleared { agent_id, result } => {
                crate::notifications::cleared(state, &agent_id, result)
            }
            BridgeEvent::RemoteAttentionCleared {
                server_id,
                agent_id,
                result,
            } => crate::notifications::remote_cleared(state, &server_id, &agent_id, result),
            BridgeEvent::ForgeSupported(supported) => {
                state.forge_search = supported;
                if !supported && state.open_menu == Some(crate::state::ShellMenu::ComposerResources)
                {
                    crate::state::set_open_menu(state, None);
                }
            }
            BridgeEvent::AttachmentResults(id, results) => {
                composer::search::finish(state, id, results)
            }
            BridgeEvent::QueueSupported(supported) => {
                state.queue_supported = supported;
                state
                    .queues
                    .retain(|key, _| crate::state::is_remote_queue_key(key));
            }
            BridgeEvent::QueueSnapshot {
                server_id,
                agent_id,
                snapshot,
                cursor,
            } => state.queue_snapshot(
                crate::state::queue_key(server_id.as_deref(), &agent_id),
                snapshot,
                cursor,
            ),
            BridgeEvent::QueueUpdate {
                server_id,
                agent_id,
                update,
            } => state.queue_update_host(server_id, agent_id, update),
            BridgeEvent::QueueWithdrawalFailed {
                server_id,
                agent_id,
                message_id,
                error,
            } => {
                state.queue_edits.remove(&message_id);
                let owner = crate::state::queue_key(server_id.as_deref(), &agent_id);
                if let Some(queue) = state.queues.get_mut(&owner) {
                    queue.rollback_withdraw(&message_id);
                }
                if let Some(message) = error {
                    state.visible_error = Some(VisibleError {
                        title: tr(state.settings.lang(), "メッセージキュー").into(),
                        message,
                    });
                } else {
                    composer::show_notice(
                        state,
                        &owner,
                        composer::ProviderNotice {
                            level: crate::timeline::NoticeLevel::Error,
                            message: tr(state.settings.lang(), "メッセージはすでに送信中です")
                                .into(),
                        },
                    );
                }
            }
            BridgeEvent::QueueEdit {
                server_id,
                agent_id,
                item,
            } => {
                state.restore_queued_host(server_id.as_deref(), &agent_id, *item);
                let selected = state.selected_composer_key();
                let target_shown = match server_id.as_deref() {
                    Some(server_id) => selected.as_ref().is_some_and(|key| {
                        key.server_id.as_deref() == Some(server_id) && key.agent_id == agent_id
                    }),
                    None => state.composer_agent().is_some_and(|a| a.id == agent_id),
                };
                if target_shown && let Some(owner) = selected.as_ref() {
                    let input = state.composer_input_key(owner);
                    tx.focus(&input, false);
                }
            }
            BridgeEvent::Track(event) => state.apply_track(event),
            BridgeEvent::Terminal(event) => crate::terminal::apply(state, event, seconds, tx),
            BridgeEvent::ServerIdentity {
                supports_rewind,
                agent_history_search,
                archived_agents_filter,
                server_id,
                endpoint,
                connect_listen,
                local_daemon: _,
                home,
            } => {
                state.connect_drafts(&server_id, &endpoint);
                state.connect_layout(&server_id, &endpoint);
                state.supports_rewind = supports_rewind;
                state.history_controls.search_supported = agent_history_search;
                state.row_actions.archived_agents_filter = archived_agents_filter;
                state.browser_proxy_connect_listen = Some(connect_listen);
                state.browser_proxy_server_id = Some(server_id);
                state.browser_proxy_home = Some(home);
                refresh_browser_proxy(state);
            }
            BridgeEvent::ServerInfo(info, role) => {
                if !crate::state::server_info_applies(state, &role) {
                    continue;
                }
                state.compose.profiles.clear();
                state.compose.host_profiles.clear();
                state.support.connected(&info);
                crate::state::apply_server_info(state, info, role);
                state.reconcile_schedules(false);
                if state.page == crate::state::Page::Settings
                    && state.settings_section == crate::state::SettingsSection::Daemon
                    && state.managed_host.is_none()
                {
                    state.refresh_settings_host();
                }
                // The sheet may have opened during the initial handshake or a reconnect.
                if state.support.dialog == Some(crate::diagnostics::Dialog::Diagnostics) {
                    crate::diagnostics::collect(state);
                }
                refresh_browser_proxy(state);
            }
            BridgeEvent::ActivityLog { server_id, payload } => {
                state.support.activity(&server_id, *payload);
            }
            BridgeEvent::DiagnosticsLatency {
                server_id,
                request_id,
                result,
            } => {
                state.support.latency(&server_id, &request_id, result);
            }
            BridgeEvent::DiagnosticsReport {
                server_id,
                request_id,
                result,
            } => {
                state.support.report(&server_id, &request_id, result);
            }
            BridgeEvent::DaemonRestart { server_id, result } => {
                if state.settings_target_server_id() == Some(&server_id)
                    && matches!(state.daemon_action, DaemonAction::Restarting(_))
                {
                    match result {
                        Ok(()) if state.managed_host.is_some() => {
                            // The bridge has already verified the replacement worker over a new route.
                            state.daemon_action = DaemonAction::Restarted;
                            state.refresh_settings_host();
                        }
                        Ok(()) => {
                            state.restart_deadline =
                                Some(std::time::Instant::now() + Duration::from_secs(60))
                        }
                        Err(error) => {
                            state.daemon_action = DaemonAction::Error(error);
                            state.restart_deadline = None;
                        }
                    }
                }
            }
            BridgeEvent::RestartConfirmed { server_id, result } => {
                if state.settings_target_server_id() == Some(&server_id)
                    && matches!(state.daemon_action, DaemonAction::Restarting(_))
                {
                    state.restart_deadline = None;
                    state.daemon_action =
                        result.map_or_else(DaemonAction::Error, |()| DaemonAction::Restarted);
                }
            }
            BridgeEvent::DaemonUpdateProgress { server_id, phase } => {
                if state.settings_target_server_id() == Some(&server_id)
                    && let DaemonAction::Updating(current) = &mut state.daemon_action
                {
                    *current = phase;
                }
            }
            BridgeEvent::DaemonUpdate { server_id, result } => {
                if state.settings_target_server_id() == Some(&server_id)
                    && matches!(state.daemon_action, DaemonAction::Updating(_))
                {
                    state.daemon_action = match result {
                        Ok(version) if state.managed_host.is_some() => {
                            state.refresh_settings_host();
                            DaemonAction::Updated(version)
                        }
                        Ok(version) => {
                            state.restart_deadline =
                                Some(std::time::Instant::now() + Duration::from_secs(600));
                            DaemonAction::AwaitingUpdateRestart(version)
                        }
                        Err(error) => DaemonAction::Error(trf(
                            state.settings.lang(),
                            "デーモンの更新に失敗しました: {0}",
                            &[&error],
                        )),
                    };
                }
            }
            BridgeEvent::ManagerConfigChanged {
                server_id,
                config,
                read_at,
            } => {
                match read_at {
                    // The read started before a change that is already applied.
                    Some(read_at)
                        if state
                            .daemon_config_changed_at
                            .get(&server_id)
                            .is_some_and(|changed| *changed > read_at) =>
                    {
                        continue;
                    }
                    Some(_) => {}
                    None => state.daemon_config_changed(&server_id),
                }
                composer::update_profiles(state, &server_id, &config);
                crate::terminal::remember_config(state, &server_id, &config);
                if state.managed_host.is_none()
                    && state.settings_target_server_id() == Some(&server_id)
                {
                    state.remote_settings.apply_config(config);
                }
            }
            BridgeEvent::HostPasswordStatus {
                server_id,
                configured,
                managed_by_env,
            } => {
                if state.settings_target_server_id() == Some(&server_id) {
                    let settings = &mut state.remote_settings;
                    if settings.password_configured != configured || managed_by_env {
                        settings.password_editor = Default::default();
                    }
                    settings.password_configured = configured;
                    settings.password_managed_by_env = managed_by_env;
                }
            }
            BridgeEvent::HostDaemonPassword { server_id, result } => {
                if state.settings_target_server_id() == Some(&server_id) {
                    let settings = &mut state.remote_settings;
                    match result {
                        Ok((configured, _)) => {
                            settings.password_editor = Default::default();
                            settings.password_configured = Some(configured);
                            state.fetch_host_devices();
                        }
                        Err(error) => {
                            settings.password_editor.saving = false;
                            settings.password_editor.error = Some(error);
                        }
                    }
                }
            }
            BridgeEvent::HostDevices { server_id, part } => {
                state.apply_device_part(server_id, part)
            }
            BridgeEvent::Authentication {
                view,
                server_id,
                event,
            } => state.apply_authentication(view, server_id, event),
            BridgeEvent::McpServer { server_id, part } => state.apply_mcp_part(server_id, part),
            BridgeEvent::McpServerAnswer {
                server_id,
                request_id,
                result,
            } => state.apply_mcp_answer(&server_id, &request_id, result),
            BridgeEvent::HostAccounts {
                server_id,
                accounts,
            } => {
                state.accounts.insert(server_id, accounts);
            }
            BridgeEvent::AccountAvatar {
                server_id,
                account_id,
                revision,
                data,
            } => {
                let images = &state.compose.image_cache;
                let key = (server_id, account_id, revision);
                state.avatars.get_mut().received(key, data, images);
            }
            BridgeEvent::HostPluginUpdatePreview { server_id, result } => {
                if state.managed_host.as_ref() == Some(&server_id) {
                    state.remote_settings.plugin_preview_pending = false;
                    let plugins = match result {
                        Ok(plugins) => {
                            let errors: Vec<_> = plugins
                                .iter()
                                .filter(|p| {
                                    p.outcome == paseo_protocol::PluginUpdatePreviewOutcome::Error
                                })
                                .map(|p| p.error.as_deref().unwrap_or(p.id.as_str()))
                                .collect();
                            state.remote_settings.plugin_preview_error =
                                (!errors.is_empty()).then(|| errors.join("\n"));
                            plugins
                        }
                        Err(error) => {
                            state.remote_settings.plugin_preview_error = Some(error);
                            Vec::new()
                        }
                    };
                    state.remote_settings.plugin_updates = plugins
                        .into_iter()
                        .map(|p| (p.id.as_str().to_owned(), p))
                        .collect();
                }
            }
            BridgeEvent::HostPluginUpdateApplied { server_id, result } => {
                if state.managed_host.as_ref() == Some(&server_id) {
                    state.remote_settings.plugin_pending = false;
                    state.remote_settings.plugin_updates.clear();
                    state.remote_settings.plugin_error = match result {
                        Err(error) => Some(error),
                        Ok(plugins) => {
                            let errors: Vec<_> = plugins
                                .into_iter()
                                .filter(|p| {
                                    p.outcome == paseo_protocol::PluginUpdateApplyOutcome::Error
                                })
                                .map(|p| p.error.unwrap_or_else(|| p.id.as_str().to_owned()))
                                .collect();
                            (!errors.is_empty()).then(|| errors.join("\n"))
                        }
                    };
                    state.fetch_host_remote_data();
                }
            }
            BridgeEvent::HostPluginOperation { server_id, result } => {
                if state.managed_host.as_ref() == Some(&server_id) {
                    state.remote_settings.plugin_pending = false;
                    state.remote_settings.plugin_error = result.err();
                    // Enabling plugins can succeed even when installation fails.
                    if state.remote_settings.plugins_enabled != Some(true) {
                        state.refresh_settings_host();
                    } else if state.remote_settings.plugin_error.is_none() {
                        state.fetch_host_remote_data();
                    }
                }
            }
            BridgeEvent::HostWorkspaceDirectory { server_id, result } => {
                state.apply_host_workspace_directory(server_id, result);
            }
            BridgeEvent::HostRemoteData { server_id, data } => {
                if state.managed_host.as_ref() == Some(&server_id) && state.settings_online() {
                    state.remote_settings.data = data.localized(state.settings.lang());
                    state.remote_settings.plugin_updates.clear();
                    state.remote_settings.plugin_preview_error = None;
                    state.remote_settings.plugin_preview_pending = state.settings_section
                        == crate::state::SettingsSection::Plugins
                        && matches!(state.remote_settings.data.plugins, Some(Ok(_)))
                        && crate::state::send_host_command(
                            state,
                            BridgeCommand::HostPluginUpdatePreview { server_id },
                        );
                }
            }
            BridgeEvent::HostProviderControls {
                server_id,
                request_id,
                result,
            } => {
                state.finish_host_provider_controls(&server_id, &request_id, result);
            }
            BridgeEvent::HostDaemonConfig { server_id, result } => {
                if let Ok(config) = &result {
                    state.daemon_config_changed(&server_id);
                    composer::update_profiles(state, &server_id, config);
                    crate::terminal::remember_config(state, &server_id, config);
                }
                if state.settings_target_server_id() == Some(&server_id) {
                    let settings = &mut state.remote_settings;
                    settings.daemon_config_saving = false;
                    match result {
                        Ok(config) => {
                            settings.apply_config(config);
                            if std::mem::take(&mut settings.devices.relay_pending) {
                                state.fetch_host_devices();
                            }
                        }
                        Err(error) => settings.daemon_config_error = Some(error),
                    }
                }
            }
            BridgeEvent::HostProjectInspected {
                server_id,
                project_id,
                result,
            } => state.apply_project_check(&server_id, &project_id, result),
            BridgeEvent::HostProjectChanged {
                server_id,
                project_id,
                removed,
                result,
            } => {
                state.apply_project_change(&server_id, &project_id, removed, result);
            }
            BridgeEvent::HostProjectConfig {
                server_id,
                repo_root,
                result,
            } => {
                state.apply_project_config(&server_id, &repo_root, result);
            }
            BridgeEvent::RemoteSettings {
                server_id,
                info,
                config,
            } => {
                if let Ok(config) = &config {
                    composer::update_profiles(state, &server_id, config);
                    crate::terminal::remember_config(state, &server_id, config);
                }
                if let Some(info) = &info
                    && info.server_id == server_id
                {
                    state
                        .remote_host_features
                        .insert(server_id.clone(), info.features.clone());
                    state
                        .pending_browser_proxy_feature_requests
                        .remove(&server_id);
                }
                if state.settings_target_server_id() == Some(&server_id) {
                    let settings = &mut state.remote_settings;
                    settings.busy = false;
                    if info.is_some() {
                        settings.info = info;
                    }
                    match config {
                        Ok(config) => {
                            settings.apply_config(config);
                            settings.error = None;
                        }
                        Err(error) => {
                            settings.daemon_config = None;
                            settings.daemon_config_error = Some(error.clone());
                            settings.error = Some(error);
                        }
                    }
                }
                // Remote settings can supply the host features a pending browser tab waits for (#652).
                state.retry_pending_browser_proxies();
            }
            BridgeEvent::HostProviders {
                generation,
                server_id,
                entries,
                config,
            } => {
                if state.settings_target_server_id() == Some(&server_id) {
                    let settings = &mut state.provider_settings;
                    if generation != state.provider_generation.get()
                        || state.provider_writes.get_mut().contains_key(&server_id)
                        || (settings.busy
                            && (!settings.awaiting_refresh
                                || !matches!(state.connection, ConnectionStatus::Connected { .. })))
                    {
                        continue;
                    }
                    settings.awaiting_refresh = false;
                    settings.busy = false;
                    match config {
                        Ok(config) => settings.config = Some(config),
                        Err(error) => settings.error = Some(error),
                    }
                    if let Some(added_id) = settings.adding_provider_id.take()
                        && entries
                            .as_ref()
                            .is_ok_and(|list| list.iter().any(|entry| entry.id == added_id))
                    {
                        settings.select(Some(added_id));
                    }
                    state.host_providers = Some(entries);
                }
            }
            BridgeEvent::ConnectedHosts { server_id, result } => {
                if let Ok(directory) = &result
                    && crate::state::host_id(state) == Some(server_id.as_str())
                    && state.manager_supports("connectedHosts")
                {
                    state.peer_senders.get_mut().retain(|(server, _), lookup| {
                        if !matches!(lookup, crate::state::PeerLookup::Failed) {
                            return true;
                        }
                        let online = |host: &paseo_protocol::ConnectedHost| {
                            host.enabled
                                && host.status == paseo_protocol::HostStatus::Online
                                && host.server_id.as_option() == Some(server)
                        };
                        state.connected_hosts.iter().any(online)
                            || !directory.hosts.iter().any(online)
                    });
                }
                crate::state::apply_connected_hosts(state, server_id, result);
            }
            BridgeEvent::ConnectedHostChange { server_id, result } => {
                crate::state::apply_connected_host_change(state, server_id, result);
            }
            BridgeEvent::HostProviderChange {
                server_id,
                result,
                removed,
            } => {
                let read_during_write = state.provider_writes.get_mut().remove(&server_id);
                if state.settings_target_server_id() == Some(&server_id) {
                    let settings = &mut state.provider_settings;
                    match result {
                        Err(error) => {
                            settings.error = Some(error);
                            settings.adding_provider_id = None;
                            if !settings.awaiting_refresh {
                                settings.busy = false;
                                continue;
                            }
                        }
                        Ok(config) => {
                            if let Some(config) = config {
                                if let Some(id) = &settings.selected
                                    && config[id]["additionalModels"].as_array().is_some_and(
                                        |models| {
                                            models
                                                .iter()
                                                .any(|m| m["id"] == settings.model_id.text.trim())
                                        },
                                    )
                                {
                                    settings.model_id = rune::TextEdit::default();
                                    settings.model_label = rune::TextEdit::default();
                                }
                                settings.config = Some(config);
                            }
                            if removed {
                                settings.select(None);
                            }
                            if state.managed_host.is_none() {
                                composer::request_catalog(state);
                            }
                        }
                    }
                    // A reconnect or push may have read the old array before the write settled.
                    if read_during_write != Some(false) {
                        *state.provider_generation.get_mut() += 1;
                    }
                    state.provider_settings.awaiting_refresh = true;
                    state.provider_settings.busy = true;
                    if state.settings_online() {
                        crate::state::fetch_host_providers(state, server_id);
                    }
                }
            }
            BridgeEvent::ConnectionChanged(status) => {
                state.pending_timeline_link = None;
                let connected = matches!(status, ConnectionStatus::Connected { .. });
                if let Some(refusal) = &mut state.refusal
                    && matches!(status, ConnectionStatus::Disconnected { .. })
                {
                    refusal.connecting = false;
                }
                if connected && !matches!(state.connection, ConnectionStatus::Connected { .. }) {
                    state.refusal = None;
                    state.avatars.get_mut().reconnected();
                    if let Some(info) = &state.server_info {
                        state
                            .peer_senders
                            .get_mut()
                            .retain(|(server, _), lookup| match lookup {
                                crate::state::PeerLookup::Pending => server != &info.server_id,
                                crate::state::PeerLookup::Failed => false,
                                crate::state::PeerLookup::Resolved(_) => true,
                            });
                    }
                    state.compose.markdown_images.retry_failed_web_images();
                    state.compose.frame_images.retry_failed_web_images();
                }
                let disconnected_reason = match &status {
                    ConnectionStatus::Disconnected { reason } => Some(reason.clone()),
                    _ => None,
                };
                state.permission_responses.clear();
                state.remote_permission_responses.clear();
                state.clear_tracks();
                // A new session opens its own terminal connection.
                crate::terminal::disconnected(state);
                state.connection = status;
                if !connected {
                    state.remote_settings = Default::default();
                    state.mcp_disconnected();
                    state.remote_agent_disconnected();
                    crate::import_session::disconnected(state);
                    state.attention.disconnected();
                    state.support.disconnected();
                    state.provider_settings.awaiting_refresh = state.provider_settings.busy;
                    state.confirm_restart = false;
                }
                if connected {
                    use crate::state::SettingsSection;
                    crate::state::confirm_daemon_restart(state);
                    if state.page == crate::state::Page::Settings
                        && state.settings_section == SettingsSection::Providers
                    {
                        crate::state::refresh_host_providers(state);
                    } else if state.page == crate::state::Page::Settings
                        && (state.settings_section.uses_daemon_config()
                            || matches!(
                                state.settings_section,
                                SettingsSection::Projects
                                    | SettingsSection::Usage
                                    | SettingsSection::Plugins
                                    | SettingsSection::McpServer
                            ))
                    {
                        state.refresh_settings_host();
                    }
                    if state.page == crate::state::Page::Schedules {
                        state.schedules_refresh();
                    }
                    state.onboarding = state.onboarding_decision();
                    composer::retry_message_images(state);
                    state.reconnect_explorer();
                    composer::retry_uploads(state);
                    state.notify_selected_agent();
                    // The new supervisor starts on the default visible sidebar.
                    *state.plugin_navigation.get_mut() =
                        (true, None, Default::default(), Default::default());
                    state.notify_plugin_workspace();
                    composer::ensure_draft_controls(state);
                    state.resume_remote_agent_live();
                    state.resume_remote_agent_refresh();
                } else if let Some(reason) = disconnected_reason {
                    state.fail_pending_fork();
                    state.fail_pending_rewinds();
                    composer::fail_in_flight(state, &reason);
                    state.fail_in_flight_plugin_requests(&trf(
                        state.settings.lang(),
                        "応答を受け取る前にデーモンとの接続が切れました: {0}",
                        &[&reason],
                    ));
                    state.requested_rows.clear();
                    state.clear_plugin_snapshots();
                    state.fail_tab_archives(&reason);
                    state.fail_in_flight_sidebar_requests(&reason);
                    state.fail_explorer(&reason);
                    state.schedules_disconnected(&reason);
                }
            }
            BridgeEvent::ImportFeatures {
                workspace_target,
                search,
            } => {
                state.import_supported = workspace_target;
                state.import_search = search;
                crate::import_session::refresh(state, tx);
            }
            BridgeEvent::ImportSessionsListed { generation, result } => {
                crate::import_session::listed(state, generation, result)
            }
            BridgeEvent::SessionImported { generation, result } => {
                crate::import_session::imported(state, generation, result.map(|agent| agent.id))
            }
            BridgeEvent::InterruptFailed { agent_id } => {
                state.compose.cancelling.remove(&agent_id);
            }
            BridgeEvent::RemoteInterruptFinished {
                server_id,
                agent_id,
                result,
            } => {
                composer::finish_remote_interrupt(state, &server_id, &agent_id, result);
            }
            BridgeEvent::AgentArchiveFinished { agent_id, error } => {
                state.finish_child_archive(&agent_id, error.as_deref());
                state.finish_tab_archive(&agent_id, error);
            }
            BridgeEvent::WorkspaceAction(event) => {
                crate::sidebar_rows::handle(state, event, tx);
                state.prune_workspace_browsers(true);
            }
            BridgeEvent::Directory { mut workspaces } => {
                // A directory from the previous session can still be queued after a host switch
                // begins. ServerInfo precedes the new host's directory, so a handshake for another
                // host means this one must not mark the switched host as loaded.
                if let Some(info) = &state.server_info
                    && info.server_id != crate::state::displayed_host_id(state)
                {
                    continue;
                }
                crate::sidebar_archive::filter_directory(state, &mut workspaces);
                if state.replace_live_workspaces(workspaces) {
                    state.notify_selected_agent();
                }
                state.sync_heartbeats();
                state.reconcile_track_menu();
                crate::sidebar_rows::reconcile(state);
                crate::sidebar_archive::reconcile(state);
                sidebar_actions::open_created_workspace_if_listed(state);
                state.resolve_pending_host_workspace();
                composer::select_pending_agent(state);
                crate::import_session::focus_imported(state);
                sidebar_actions::reconcile_history_open(state, None);
                composer::ensure_draft_controls(state);
                state.notify_plugin_workspace();
            }
            BridgeEvent::Projects { projects } => {
                state.projects = projects;
                // The bridge emits Projects only after the initial workspace listing.
                state.projects_loaded = true;
                state.onboarding = state.onboarding_decision();
            }
            BridgeEvent::WorkspacePinFinished {
                workspace_id,
                error,
            } => {
                sidebar_actions::finish_workspace_pin(state, &workspace_id, error);
            }
            BridgeEvent::WorkspaceCreated { workspace_id } => {
                sidebar_actions::workspace_created(state, &workspace_id);
                state.notify_plugin_workspace();
            }
            BridgeEvent::WorkspaceCreateFailed { message } => {
                sidebar_actions::workspace_create_failed(state, message);
            }
            BridgeEvent::Schedule(id, request, result) => {
                state.schedules_received(&id, request, result)
            }
            BridgeEvent::PeerFetchFailed {
                server_id,
                agent_id,
            } => {
                state
                    .peer_senders
                    .get_mut()
                    .insert((server_id, agent_id), crate::state::PeerLookup::Failed);
            }
            BridgeEvent::PeerFetched {
                server_id,
                agent_id,
                row,
            } => {
                state.peer_senders.get_mut().insert(
                    (server_id, agent_id),
                    crate::state::PeerLookup::Resolved(row),
                );
            }
            BridgeEvent::RemoteAgent {
                server_id,
                agent_id,
                request_id,
                result,
            } => {
                let applies = state
                    .remote_view(&server_id, &agent_id)
                    .is_some_and(|view| view.request_id == request_id);
                if applies && let Ok(page) = &result {
                    composer::load_message_thumbnails(state, Some(&server_id), &page.entries);
                }
                let key = (server_id.clone(), agent_id.clone());
                state.apply_remote_agent(server_id, agent_id, request_id, result);
                if applies
                    && state
                        .remote_view(&key.0, &key.1)
                        .is_some_and(|view| !view.session.status.can_interrupt())
                {
                    state.compose.cancelling_remote.remove(&key);
                }
                composer::ensure_draft_controls(state);
            }
            BridgeEvent::RemoteMessageSent {
                server_id,
                agent_id,
                request_id,
                result,
            } => state.apply_remote_message_sent(server_id, agent_id, request_id, result),
            BridgeEvent::RemotePermissionResponded {
                server_id,
                agent_id,
                permission_id,
                result,
            } => {
                state.apply_remote_permission_responded(server_id, agent_id, permission_id, result)
            }
            BridgeEvent::RemoteRewindFinished {
                server_id,
                agent_id,
                request_id,
                result,
            } => state.apply_remote_rewind_finished(&server_id, &agent_id, request_id, result, tx),
            BridgeEvent::RemoteAgentLive {
                server_id,
                agent_id,
                event,
            } => {
                let applies = state.remote_view(&server_id, &agent_id).is_some();
                if applies {
                    match &event {
                        RemoteAgentLiveEvent::Page(page) => composer::load_message_thumbnails(
                            state,
                            Some(&server_id),
                            &page.entries,
                        ),
                        RemoteAgentLiveEvent::Entry(entry) => {
                            composer::load_message_thumbnails(
                                state,
                                Some(&server_id),
                                std::slice::from_ref(entry),
                            );
                        }
                        _ => {}
                    }
                }
                state.apply_remote_agent_live(&server_id, &agent_id, event);
                if applies
                    && state
                        .remote_view(&server_id, &agent_id)
                        .is_some_and(|view| !view.session.status.can_interrupt())
                {
                    state
                        .compose
                        .cancelling_remote
                        .remove(&(server_id, agent_id));
                }
                composer::ensure_draft_controls(state);
            }
            BridgeEvent::RemoteAgentLiveEnded {
                server_id,
                agent_id,
                error,
            } => state.apply_remote_agent_live_ended(&server_id, &agent_id, error),
            BridgeEvent::History {
                request_id,
                entries,
                next,
            } => sidebar_actions::finish_history(state, &request_id, entries, next),
            BridgeEvent::HistoryFailed {
                request_id,
                message,
            } => sidebar_actions::history_failed(state, &request_id, message),
            BridgeEvent::HistoryRefreshed { request_id } => {
                sidebar_actions::reconcile_history_open(state, Some(&request_id))
            }
            BridgeEvent::UsageReports { reports } => {
                state.usage_reports = reports;
                state.usage_error = None;
            }
            BridgeEvent::UsageFailed { message } => {
                state.usage_error = Some(message);
            }
            BridgeEvent::AgentUsageReport {
                agent,
                request_id,
                report,
            } => state.agent_usage.report(&agent, request_id, *report),
            BridgeEvent::AgentUsageFinished {
                agent,
                request_id,
                error,
            } => state.agent_usage.finish(&agent, request_id, error),
            BridgeEvent::AgentUsagePushed { report } => state.agent_usage.pushed(&report),
            BridgeEvent::GitActionFinished {
                workspace_id,
                action,
                error,
            } => {
                sidebar_actions::finish_git_action(state, &workspace_id, action, error);
            }
            BridgeEvent::TimelineSearchFinished {
                agent_id,
                request_id,
                result,
            } => {
                state.finish_search(&agent_id, request_id, result, tx);
            }
            BridgeEvent::TimelineWindowFinished {
                agent_id,
                request_id,
                result,
            } => {
                state.finish_window(&agent_id, request_id, result, tx);
            }
            BridgeEvent::TimelinePromptsFinished {
                agent_id,
                request_id,
                result,
            } => {
                state.finish_prompts(&agent_id, request_id, result);
            }
            BridgeEvent::SavedDirectory {
                server_id,
                timelines,
                workspaces,
                projects,
            } => state.show_saved_directory(&server_id, timelines, workspaces, projects),
            BridgeEvent::AgentTimelineSaved(saved) => {
                let server_id = crate::state::displayed_host(state).map(str::to_owned);
                composer::load_message_thumbnails(state, server_id.as_deref(), &saved.entries);
                state.show_saved_timeline(*saved);
            }
            BridgeEvent::AgentTimelineLoading { agent_id } => {
                let page = state.timeline_pages.entry(agent_id).or_default();
                if page.load != TimelineLoad::Retrying {
                    page.load = TimelineLoad::Loading;
                }
            }
            BridgeEvent::AgentTimelineCurrent { agent_id } => {
                let page = state.timeline_pages.entry(agent_id).or_default();
                page.history_ready = true;
                page.load = TimelineLoad::Idle;
            }
            BridgeEvent::AgentTimelineFailed {
                agent_id,
                older_request,
            } => {
                state
                    .timeline_pages
                    .entry(agent_id)
                    .or_default()
                    .failed(older_request);
            }
            BridgeEvent::RewindFinished { agent_id, result } => {
                state.finish_rewind(&agent_id, result, tx);
            }
            BridgeEvent::AgentTimelineRewind {
                agent_id,
                epoch,
                seq,
                retire_from_seq,
            } => {
                state.apply_timeline_retirements(
                    &agent_id,
                    &epoch,
                    &[paseo_protocol::AgentTimelineRetirement {
                        seq,
                        retire_from_seq,
                    }],
                );
            }
            BridgeEvent::AgentTimelineHistory {
                epoch,
                retirements,
                active_segment_start_seq,
                agent_id,
                entries,
                start_cursor,
                has_older,
                older_request,
            } => {
                let page = state.timeline_pages.entry(agent_id.clone()).or_default();
                let away = page.viewport.get().is_some_and(|view| view.away);
                if !page.finish(older_request, start_cursor, has_older) {
                    continue;
                }
                // A delayed older page must not reopen prompts from a previous segment.
                page.active_segment_start_seq =
                    page.active_segment_start_seq.max(active_segment_start_seq);
                // Automatic anchoring skips both offset zero and active scrolling.
                // A gap can be inside the timeline, so hold the first visible message.
                if older_request.is_some()
                    && away
                    && state.selected_agent == agent_id
                    && let Some(key) = page.first_row.clone()
                {
                    tx.keep_on_screen(key);
                }
                if let Some(epoch) = epoch {
                    state.apply_timeline_retirements(&agent_id, &epoch, &retirements);
                }
                let server_id = crate::state::displayed_host(state).map(str::to_owned);
                composer::load_message_thumbnails(state, server_id.as_deref(), &entries);
                let prompts = entries.iter().any(|entry| entry.kind == TimelineKind::User);
                state.merge_live_agent_history(&agent_id, entries, older_request.is_some());
                if prompts {
                    composer::forget_recorded_sends(state);
                }
            }
            BridgeEvent::AgentTimelineReset {
                agent_id,
                keep_epoch,
                keep_after,
            } => {
                state.clear_live_agent_timeline(&agent_id, keep_epoch.as_deref(), keep_after);
            }
            BridgeEvent::AgentTimeline { agent_id, entry } => {
                let server_id = crate::state::displayed_host(state).map(str::to_owned);
                composer::load_message_thumbnails(
                    state,
                    server_id.as_deref(),
                    std::slice::from_ref(&entry),
                );
                let prompt = entry.kind == TimelineKind::User;
                state.append_live_agent_entry(&agent_id, entry);
                if prompt {
                    composer::forget_recorded_sends(state);
                }
            }
            BridgeEvent::AgentThoughtFinished { agent_id } => {
                state.finish_thought(&agent_id);
            }
            BridgeEvent::AgentTurnMetrics {
                agent_id,
                turn_id,
                metrics,
            } => {
                state.finish_thought(&agent_id);
                state.complete_turn_metrics(agent_id, turn_id, metrics);
            }
            BridgeEvent::ForkContextFinished { request_id, result } => {
                state.finish_fork(&request_id, result);
            }
            BridgeEvent::ForkWorkspaceCreated {
                workspace_id,
                draft_id,
                created_workspace_id,
                agent_id,
            } => {
                composer::fork_workspace_created(
                    state,
                    &workspace_id,
                    &draft_id,
                    &created_workspace_id,
                    &agent_id,
                );
            }
            BridgeEvent::AgentPermissionRequested { agent_id, request } => {
                state.finish_thought(&agent_id);
                state.upsert_live_permission(&agent_id, &request);
            }
            BridgeEvent::PermissionResponseFailed {
                agent_id,
                permission_id,
            } => {
                state
                    .permission_responses
                    .remove(&(agent_id, permission_id));
            }
            BridgeEvent::AgentPermissionResolved {
                agent_id,
                permission_id,
            } => {
                state.finish_thought(&agent_id);
                state.resolve_live_permission(&agent_id, &permission_id);
            }
            BridgeEvent::PluginGallery(update) => {
                state.apply_plugin_gallery(update);
                state.request_plugin_registry_detail();
            }
            BridgeEvent::PluginList { plugins } => {
                state.replace_live_plugins(plugins);
                if state.page == crate::state::Page::Settings
                    && state.settings_section == crate::state::SettingsSection::Plugins
                {
                    state.request_plugin_update_preview();
                }
            }
            BridgeEvent::PluginListUnavailable => state.plugins_listed = true,
            BridgeEvent::PluginSidebarView(event) => {
                crate::plugin_sidebar_view::apply(state, event);
            }
            BridgeEvent::PluginRegistryDetail { id, result } => {
                state.plugin_registry_detail_pending.remove(&id);
                state.plugin_registry_details.insert(id, result);
            }
            BridgeEvent::PluginUpdatePreview { result } => {
                state.plugin_update_preview_pending = false;
                match result {
                    Ok(plugins) => {
                        let errors: Vec<_> = plugins
                            .iter()
                            .filter(|preview| {
                                preview.outcome == paseo_protocol::PluginUpdatePreviewOutcome::Error
                            })
                            .map(|preview| preview.error.as_deref().unwrap_or(preview.id.as_str()))
                            .collect();
                        state.plugin_update_preview_error =
                            (!errors.is_empty()).then(|| errors.join("\n"));
                        state.plugin_updates = plugins
                            .into_iter()
                            .map(|preview| (preview.id.as_str().to_owned(), preview))
                            .collect();
                    }
                    Err(error) => {
                        state.plugin_update_preview_error = Some(error);
                        state.plugin_updates.clear();
                    }
                }
            }
            BridgeEvent::PluginUpdateApplied { result } => {
                state.plugin_update_pending = false;
                state.plugin_updates.clear();
                state.plugin_error = match result {
                    Err(error) => Some(error),
                    Ok(plugins) => {
                        let errors: Vec<_> = plugins
                            .into_iter()
                            .filter(|plugin| {
                                plugin.outcome == paseo_protocol::PluginUpdateApplyOutcome::Error
                            })
                            .map(|plugin| {
                                plugin
                                    .error
                                    .unwrap_or_else(|| plugin.id.as_str().to_owned())
                            })
                            .collect();
                        (!errors.is_empty()).then(|| errors.join("\n"))
                    }
                };
                state.request_plugin_update_preview();
            }
            BridgeEvent::PluginActionFinished {
                plugin_id,
                action,
                outcome,
            } => {
                state.finish_plugin_action(&plugin_id, action, outcome);
            }
            BridgeEvent::PluginLogsLoaded { plugin_id, entries } => {
                state.replace_plugin_logs(&plugin_id, entries);
            }
            BridgeEvent::PluginLogsFailed {
                plugin_id,
                code,
                message,
            } => {
                state.fail_plugin_logs(&plugin_id, code, message);
            }
            BridgeEvent::OpenPluginBrowser {
                plugin_id,
                url,
                workspace_id,
                server_id,
            } => {
                if crate::state::displayed_host(state) == Some(server_id.as_str())
                    && state.plugin_allowed(&plugin_id)
                    && state.workspaces.iter().any(|ws| ws.id == workspace_id)
                    && let Some(url) = crate::browser::validated_url(&url)
                {
                    state.page = crate::state::Page::Workspace;
                    state.sync_settings_screen();
                    crate::state::select_workspace(state, &workspace_id);
                    state.open_browser_tab(Some(url));
                }
            }
            BridgeEvent::OpenPluginAgent {
                agent_id,
                server_id,
                focus_host,
            } => {
                sidebar_actions::open_plugin_agent(state, &server_id, &agent_id);
                if focus_host {
                    state.focus_sidebar_host(&server_id);
                }
            }
            BridgeEvent::OpenPluginWorkspace {
                workspace_id,
                server_id,
                focus_host,
            } => {
                sidebar_actions::open_host_workspace(state, &server_id, &workspace_id);
                if focus_host {
                    state.focus_sidebar_host(&server_id);
                }
            }
            BridgeEvent::PluginHtmlFramePost {
                plugin_id,
                frame,
                text,
            } => state.post_to_html_frame(&plugin_id, &frame, &text),
            BridgeEvent::OpenPluginUrl(url) => sidebar_actions::open_plugin_link(state, tx, &url),
            BridgeEvent::OpenPluginScreen(route) => state.open_plugin_screen(route),
            BridgeEvent::PluginActionDeclined(run_id) => {
                crate::shortcuts::declined(state, run_id, tx)
            }
            BridgeEvent::PluginNotificationOpened {
                plugin_id,
                notification_id,
                handled,
            } => {
                crate::plugin_notifications::finished(state, &plugin_id, &notification_id, handled)
            }
            BridgeEvent::TimelineTransformed(rows) => {
                state.timeline_transforms.get_mut().apply(*rows)
            }
            BridgeEvent::PluginComposer(event) => state.apply_plugin_composer(event),
            BridgeEvent::PluginToast { plugin_id, toast } => {
                if state.plugin_allowed(&plugin_id) {
                    state.compose.toast = Some(composer::Toast::new(toast));
                }
            }
            BridgeEvent::PluginComposerCall(call) => {
                if !state.plugin_on_display(&call.plugin_id) {
                    let error = "The plugin's host is not displayed.";
                    let error = paseo_plugin_ui::HostCallError::new(error);
                    call.reply.complete(Err(error));
                } else if state.plugin_allowed(&call.plugin_id) {
                    crate::plugin_composers::run(state, tx, *call);
                }
            }
            BridgeEvent::PluginFileTab(update) => state.apply_file_tab_update(update),
            BridgeEvent::OpenPluginSettings {
                plugin_id,
                screen_id,
            } => crate::state::open_plugin_settings(state, &plugin_id, &screen_id),
            BridgeEvent::OpenPluginPanel {
                plugin_id,
                panel_id,
                workspace_id,
                agent_id,
                agent_panel,
                location,
            } => {
                crate::state::open_requested_panel(
                    state,
                    &plugin_id,
                    &panel_id,
                    workspace_id.as_deref(),
                    agent_id.as_deref(),
                    agent_panel,
                    &location,
                );
            }
            BridgeEvent::PluginPanelsUpdated { plugins } => {
                state.replace_plugin_runtime_snapshots(plugins);
            }
            BridgeEvent::HostPlugins { server_id, update } => {
                state.update_host_plugins(&server_id, update)
            }
            BridgeEvent::Error { title, message } => {
                state.visible_error = Some(VisibleError { title, message });
            }
            BridgeEvent::Refused(refusal) => {
                state.refusal = Some(crate::state::Refusal::new(refusal));
            }
            BridgeEvent::SelectHostFinished {
                request_id,
                result,
                active_host,
            } => {
                crate::state::finish_host_switch(state, request_id, result.is_ok(), active_host);
            }
            BridgeEvent::ProvidersUpdated { server_id, payload } => {
                // A hash-only notification leaves the previous snapshot in place.
                if let Some(compact) = &payload.compact_snapshot {
                    state.plugin_icons.replace_snapshot(
                        &server_id,
                        crate::plugin_icons::snapshot_icons(&compact.entries),
                    );
                } else if !payload.entries.is_empty() {
                    state.plugin_icons.replace_snapshot(
                        &server_id,
                        crate::plugin_icons::snapshot_icons(&payload.entries),
                    );
                }
                // Pushes can be cwd-specific or hash-only. Fetch the host-wide snapshot
                // without resetting the settings editor or clearing the previous entries.
                if state.settings_target_server_id() == Some(&server_id) {
                    crate::state::fetch_host_providers(state, server_id.clone());
                }
                composer::catalog_update(state, &server_id, *payload)
            }
            BridgeEvent::ProviderIconsHydrated {
                server_id, icons, ..
            } => {
                state.plugin_icons.replace_snapshot(&server_id, icons);
            }
            BridgeEvent::ProvidersNotModified { generation, hash } => {
                composer::catalog_not_modified(state, generation, hash)
            }
            BridgeEvent::ProvidersLoaded {
                server_id,
                icons,
                generation,
                hash,
                catalogs,
                claude_disabled,
            } => {
                state.plugin_icons.replace_snapshot(&server_id, icons);
                composer::catalog_loaded(state, generation, hash, catalogs, claude_disabled);
            }
            BridgeEvent::ProvidersFailed {
                generation,
                message,
            } => {
                eprintln!("paseo-desktop: the provider catalogue could not be read: {message}");
                composer::catalog_failed(state, generation);
            }
            BridgeEvent::DirectorySuggestions {
                request_id,
                entries,
            } => {
                if !crate::terminal_links::finish_lookup(state, &request_id, &entries)
                    && !sidebar_actions::finish_link_suggestions(state, &request_id, &entries)
                {
                    crate::completion::files_loaded(state, &request_id, entries);
                }
                sidebar_actions::drain_link_copy(state, tx);
            }
            BridgeEvent::ListCommands {
                request_id,
                commands,
            } => {
                crate::completion::commands_loaded(state, &request_id, commands);
            }
            BridgeEvent::DraftControlsFailed {
                provider,
                workspace_id,
                draft_id,
                model,
                options,
            } => {
                composer::draft_controls_failed(
                    state,
                    &workspace_id,
                    &draft_id,
                    &provider,
                    model,
                    options,
                );
            }
            BridgeEvent::MessageQueued { send_id } => composer::message_queued(state, send_id),
            BridgeEvent::MessageSendFinished { send_id, accepted } => {
                composer::message_send_finished(state, send_id, accepted);
            }
            BridgeEvent::DraftControlsLoaded {
                provider,
                workspace_id,
                draft_id,
                model,
                options,
                controls,
            } => {
                composer::draft_controls_loaded(
                    state,
                    &workspace_id,
                    &draft_id,
                    &provider,
                    model,
                    options,
                    controls,
                );
            }
            BridgeEvent::AgentConfigFinished {
                agent_id,
                seq,
                error,
                notice,
            } => {
                composer::finish_config_change(state, &agent_id, seq, error, notice);
            }
            BridgeEvent::RemoteAgentControlsLoaded {
                server_id,
                agent_id,
                provider,
                model,
                toggles,
            } => composer::remote_controls_loaded(
                state, &server_id, &agent_id, &provider, model, toggles,
            ),
            BridgeEvent::RemoteAgentControlsFailed {
                server_id,
                agent_id,
                provider,
                model,
            } => composer::remote_controls_failed(state, &server_id, &agent_id, &provider, model),
            BridgeEvent::RemoteAgentConfigFinished {
                server_id,
                agent_id,
                seq,
                error,
                notice,
            } => composer::finish_remote_config_change(
                state, &server_id, &agent_id, seq, error, notice,
            ),
            BridgeEvent::MessageImageLoaded {
                server_id,
                path,
                bytes,
            } => {
                composer::finish_message_image(state, server_id.as_deref(), path, Some(bytes));
            }
            BridgeEvent::MessageImageFailed { server_id, path } => {
                composer::finish_message_image(state, server_id.as_deref(), path, None);
            }
            BridgeEvent::FileUploadFinished {
                attachment_id,
                result,
            } => {
                composer::upload_finished(state, attachment_id, result);
            }
            BridgeEvent::AgentCreated {
                workspace_id,
                draft_id,
                agent_id,
            } => {
                composer::agent_created(state, &workspace_id, &draft_id, &agent_id);
            }
            BridgeEvent::AgentCreateFailed {
                workspace_id,
                draft_id,
                message,
                agent_id_spent,
            } => {
                composer::agent_create_failed(
                    state,
                    &workspace_id,
                    &draft_id,
                    message,
                    agent_id_spent,
                );
            }
        }
    }
    if let Some(remaining) = state.poll_browser_automation() {
        tx.wake_after(remaining);
    }
    if let Some(deadline) = state.restart_deadline {
        if let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            tx.wake_after(remaining);
        } else {
            state.restart_deadline = None;
            let host = crate::state::host_display_label(state);
            state.daemon_action = DaemonAction::Error(
                if matches!(state.daemon_action, DaemonAction::AwaitingUpdateRestart(_)) {
                    trf(
                        state.settings.lang(),
                        "{0}が更新後にオンラインに戻りませんでした。デーモンが再起動されたことを確認してください。",
                        &[&host],
                    )
                } else {
                    trf(
                        state.settings.lang(),
                        "{0}がオンラインに戻りませんでした。再起動されたことを確認してください。",
                        &[&host],
                    )
                },
            );
            changed = true;
        }
    }
    changed |= state.sync_chats();
    state.sync_host_plugins();
    changed |= crate::completion::poll(state, tx);
    changed |= poll_editors(state, tx);
    // Apply queued directory updates before expiring pending history opens.
    changed |= sidebar_actions::poll_history(state, tx);
    // Rune's stick_bottom follows only while pinned. Sending and the down button
    // explicitly re-arm it; incoming history or live chunks never force a jump.
    changed |= state.poll_saved_directory();
    changed |= state.poll_navigation(tx);
    state.poll_saved_timelines(tx);
    changed |= state.poll_timeline_viewport();
    crate::view::session::sync_plugin_rows(state);
    composer::retry_failed_requests(state, seconds, tx);
    if composer::expire_notice(state, seconds, tx) {
        changed = true;
    }
    if sidebar_actions::expire_git_successes(state, seconds, tx) {
        changed = true;
    }
    if state.turn_overlay.expire(seconds) {
        changed = true;
    }
    if state.settings.sidebar_workspace_trailing
        == crate::preferences::SidebarWorkspaceTrailing::Timestamp
        && state.sidebar_visible()
        && state
            .workspaces
            .iter()
            .any(|w| w.status_entered_at.is_some())
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let ms = now.as_millis() as i64;
        tx.wake_after(Duration::from_millis(60_000 - (ms as u64 % 60_000)));
        if state.sidebar_now_ms / 60_000 != ms / 60_000 {
            state.sidebar_now_ms = ms;
            changed = true;
        }
    }
    changed |= state.tick_access(tx);
    state.tick_mcp();
    state.tick_authentication();
    if tick_running_elapsed(state, tx) {
        changed = true;
    }
    changed |= crate::sidebar_archive::tick(state, tx);
    changed |= crate::plugin_notifications::poll(state, tx);
    crate::notifications::poll(state, tx);
    changed |= crate::terminal::poll(state, seconds, tx);
    state.flush_layout();
    changed
}

fn background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> std::sync::mpsc::Receiver<T> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(work());
    });
    receive
}

fn completed<T>(pending: &mut Option<std::sync::mpsc::Receiver<T>>) -> Option<T> {
    let result = pending.as_ref()?.try_recv();
    if matches!(result, Err(std::sync::mpsc::TryRecvError::Empty)) {
        return None;
    }
    *pending = None;
    result.ok()
}

fn poll_editors(state: &mut State, tx: &mut Tx) -> bool {
    let mut changed = false;
    if let Some(targets) = completed(&mut state.editor_detection) {
        state.editor_icons = targets
            .iter()
            .filter_map(|editor| {
                let path = editor.icon_path.as_ref()?;
                Some((
                    editor.id.clone(),
                    state.compose.image_cache.file_scaled(path, 16.0, 2.0),
                ))
            })
            .collect();
        state.editors = targets;
        changed = true;
    }
    let loaded = state
        .editor_icons
        .values()
        .filter(|image| image.size().is_some())
        .count();
    if loaded != state.loaded_editor_icons {
        state.loaded_editor_icons = loaded;
        changed = true;
    }
    if state.editors.iter().any(|editor| editor.id == "xcode") {
        let root = state.selected_workspace().map(|w| w.path.as_str());
        if root != state.xcode_root.as_deref() {
            // Drop the old receiver so a slow check cannot affect another checkout.
            state.xcode_root = root.map(str::to_owned);
            state.xcode_available = false;
            state.xcode_probe = state.xcode_root.clone().map(|path| {
                background(move || editors::xcode_project(std::path::Path::new(&path)).is_some())
            });
            changed = true;
        }
        if let Some(available) = completed(&mut state.xcode_probe) {
            state.xcode_available = available;
            changed = true;
        }
    }
    if state.editor_detection.is_some() || state.xcode_probe.is_some() {
        tx.wake_after(Duration::from_millis(50));
    }
    changed
}

/// Redraw elapsed time for the visible timeline or background work popover.
pub(crate) fn tick_running_elapsed(state: &mut State, tx: &mut Tx) -> bool {
    let has_prompt_time = |rows: &[crate::state::TimelineEntry]| {
        rows.iter()
            .rev()
            .find(|row| row.kind == crate::state::TimelineKind::User)
            .is_some_and(|row| row.timestamp.is_some())
    };
    let timed = (state.open_menu == Some(crate::state::ShellMenu::BackgroundWork)
        && state.work_count() > 0)
        || state
            .visible_children()
            .any(|child| child.status == "running" && has_prompt_time(&child.entries))
        || state
            .selected_agent()
            .is_some_and(|agent| agent.turn_running() && has_prompt_time(&agent.timeline));
    if !timed {
        return false;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    let until_next = u64::try_from(1_000 - now_ms.rem_euclid(1_000)).unwrap_or(1_000);
    tx.wake_after(Duration::from_millis(until_next));
    let second = now_ms.div_euclid(1_000);
    if second == state.elapsed_second {
        return false;
    }
    state.elapsed_second = second;
    true
}

/// Closing an individual window does not run Rune's application quit cleanup.
pub(crate) fn disconnect_bridge(state: &mut State, _tx: &mut Tx) {
    if let Some(commands) = state.bridge_commands.take() {
        let _ = commands.send(BridgeCommand::Shutdown);
    }
    state.bridge_events.take();
}

/// Bounded application-quit cleanup. The wait itself happens on a short-lived waiter thread, not
/// the Rune UI thread; Rune also enforces the outer cleanup deadline.
pub(crate) fn quit_cleanup(state: &mut State, cleanup: QuitCleanup, tx: &mut Tx) {
    state.flush_composer();
    state.flush_layout();
    state.flush_saved_timelines();
    disconnect_bridge(state, tx);
    let bridge = state.bridge_done.take();
    let update = crate::updates::flow::unfinished(state);
    if bridge.is_none() && update.is_none() {
        cleanup.finish();
        return;
    }
    std::thread::spawn(move || {
        if let Some(done) = bridge {
            let _ = done.recv_timeout(QUIT_WAIT);
        }
        if let Some(update) = update {
            update.finish();
        }
        cleanup.finish();
    });
}

#[cfg(test)]
mod host_tests {
    use super::*;
    use crate::state::{
        ServerInfoRole, ServerInfoView, request_daemon_restart, request_host_providers,
    };
    use rune::{Env, Runtime};

    #[test]
    fn only_the_primary_window_registers_the_click_waker() {
        assert!(registers_click_waker(WindowRole::Primary));
        assert!(!registers_click_waker(WindowRole::Project));
    }

    #[test]
    fn every_window_saves_its_settings_and_only_the_primary_its_layout() {
        let home = tempfile::tempdir().unwrap();
        let path = PreferenceStore::default_path(home.path());
        let layout = home.path().join("desktop-layout.json");
        let mut primary = State::default();
        load_window_stores(&mut primary, home.path(), WindowRole::Primary);
        primary.set_sidebar_width(312.);
        primary.connect_layout("host", "local");
        primary.replace_live_workspaces(primary.workspaces.clone());
        crate::state::select_workspace(&mut primary, "ws-archlinux");
        primary.flush_layout();
        let saved = std::fs::read(&layout).unwrap();

        let mut project = State::for_project_window("proj-awayuki".into(), None);
        project.enter_live_mode();
        load_window_stores(&mut project, home.path(), WindowRole::Project);
        assert_eq!(project.sidebar_layout.width, 312.);
        // Neither window undoes what the other one saves.
        primary.set_sidebar_width(401.);
        crate::state::update_settings(&mut project, |s| s.set_language("ja"));
        assert!(crate::state::sync_preferences(&mut primary));
        assert_eq!(primary.settings.language, "ja");
        project.set_sidebar_sort(crate::sidebar_layout::Sort::Manual);
        assert!(crate::state::sync_preferences(&mut primary));
        assert_eq!(
            primary.sidebar_layout.sort,
            crate::sidebar_layout::Sort::Manual
        );
        crate::state::update_settings(&mut primary, |s| s.chat_outline_enabled = false);
        assert!(crate::state::sync_preferences(&mut project));
        assert_eq!(project.settings, primary.settings);
        project.connect_layout("host", "local");
        project.replace_live_workspaces(primary.workspaces.clone());
        assert_eq!(project.selected_workspace, "ws-plugins");
        crate::state::select_workspace(&mut project, "ws-paseo");
        project.flush_layout();
        assert_eq!(std::fs::read(layout).unwrap(), saved);
        let saved = PreferenceStore::load(path);
        assert_eq!(saved.sidebar_layout().width, 401.);
        assert_eq!(saved.app_settings(), primary.settings);
    }

    #[test]
    fn sidebar_closing_project_window_disconnects_only_its_bridge() {
        let primary = State::default();
        let window = || {
            crate::project_window(
                crate::app(crate::spec()),
                primary.quit_guard.project(),
                "proj-awayuki".into(),
                None,
            )
        };
        let first = window();
        assert_ne!(first.key, window().key);
        let mut rt = first.app.headless_runtime((1280., 800.), Env::default());
        assert_eq!(
            rt.state
                .initial_project
                .as_ref()
                .map(|target| target.project_id.as_str()),
            Some("proj-awayuki")
        );
        let (commands, rx) = std::sync::mpsc::channel();
        rt.state.bridge_commands = Some(commands);
        rt.request_close();
        assert!(rt.window_closed());
        assert!(!rt.quitted());
        assert_eq!(rx.try_recv().unwrap(), BridgeCommand::Shutdown);
    }

    #[test]
    fn plugin_browser_routes_only_valid_requests_to_known_workspaces() {
        let mut state = State::default();
        crate::scenes::live_plugin_panel_scene(&mut state);
        let original = state.selected_workspace.clone();
        let target = state
            .workspaces
            .iter()
            .find(|ws| ws.id != original)
            .unwrap()
            .id
            .clone();
        let host = crate::state::host_id(&state).unwrap().to_owned();
        let (events, incoming) = std::sync::mpsc::channel();
        state.bridge_events = Some(incoming);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        let request = |rt: &mut Runtime<State>, server_id: &str, workspace_id: &str, url: &str| {
            events
                .send(BridgeEvent::OpenPluginBrowser {
                    plugin_id: "local-example".into(),
                    server_id: server_id.into(),
                    workspace_id: workspace_id.into(),
                    url: url.into(),
                })
                .unwrap();
            rt.update(|state, tx| {
                poll(state, 0.0, tx);
            });
        };
        let url = "http://localhost:3000/";
        request(&mut rt, "unknown", &target, url);
        request(&mut rt, &host, "missing", url);
        request(&mut rt, &host, &target, "file:///tmp");
        assert_eq!(rt.state.selected_workspace, original);
        assert!(rt.state.browsers.is_empty());
        request(&mut rt, &host, &target, url);
        assert_eq!(rt.state.selected_workspace, target);
        assert_eq!(rt.state.browsers.len(), 1);
        assert_eq!(rt.state.browsers.values().next().unwrap().url, url);
    }

    #[test]
    fn plugin_navigation_opens_agents_and_workspaces() {
        use crate::state::Page;
        let mut state = State::default();
        crate::scenes::live_plugin_panel_scene(&mut state);
        let (target, agent) = state
            .workspaces
            .iter()
            .filter(|ws| ws.id != state.selected_workspace)
            .find_map(|ws| Some((ws.id.clone(), ws.agents.first()?.id.clone())))
            .unwrap();
        let original = state.selected_workspace.clone();
        let host = crate::state::displayed_host_id(&state);
        let (events, incoming) = std::sync::mpsc::channel();
        state.bridge_events = Some(incoming);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        let send = |rt: &mut Runtime<State>, event: BridgeEvent| {
            rt.state.page = Page::History;
            events.send(event).unwrap();
            rt.update(|state, tx| {
                poll(state, 0.0, tx);
            });
        };
        let open_agent = |server_id: &str, agent_id: &str| BridgeEvent::OpenPluginAgent {
            agent_id: agent_id.into(),
            server_id: server_id.into(),
            focus_host: false,
        };
        rt.state.set_sidebar_project_filters(vec!["project".into()]);
        send(&mut rt, open_agent(&host, &agent));
        assert_eq!(rt.state.sidebar_layout.project_filters, ["project"]);
        assert_eq!(rt.state.page, Page::Workspace);
        assert_eq!(rt.state.selected_workspace, target);
        assert_eq!(rt.state.selected_agent, agent);

        send(
            &mut rt,
            BridgeEvent::OpenPluginWorkspace {
                workspace_id: original.clone(),
                server_id: host.clone(),
                focus_host: true,
            },
        );
        assert_eq!(rt.state.sidebar_layout.host_filters, [host.as_str()]);
        assert!(rt.state.sidebar_layout.project_filters.is_empty());
        assert_eq!(rt.state.page, Page::Workspace);
        assert_eq!(rt.state.selected_workspace, original);

        let mut workspaces = rt.state.workspaces.iter_mut();
        workspaces.find(|ws| ws.id == target).unwrap().background = true;
        assert!(!rt.state.sidebar_layout.show_background);
        send(&mut rt, open_agent(&host, &agent));
        assert_eq!(rt.state.selected_workspace, target);
        rt.state.selected_workspace = original.clone();

        // The app was just launched.
        rt.state.directory_loaded = false;
        let late = BridgeEvent::OpenPluginWorkspace {
            workspace_id: "late".into(),
            server_id: host.clone(),
            focus_host: false,
        };
        send(&mut rt, late);
        let mut workspace = rt.state.workspaces[0].clone();
        workspace.id = "late".into();
        rt.state.workspaces.push(workspace);
        rt.state.directory_loaded = true;
        rt.state.resolve_pending_host_workspace();
        assert_eq!(rt.state.selected_workspace, "late");
        rt.state.selected_workspace = original.clone();

        send(&mut rt, open_agent(&host, "missing"));
        assert!(rt.state.pending_agent_link.is_none());
        assert_eq!(rt.state.page, Page::History);
        assert_eq!(rt.state.selected_workspace, original);
        let archived = crate::state::HistoryEntry {
            archive: None,
            has_workspace_placement: true,
            agent_id: "archived".into(),
            workspace_id: Some(original.clone()),
            title: "Archived".into(),
            provider: "claude".into(),
            status_label: String::new(),
            archived: true,
            cwd: "/repo".into(),
            updated: "2026-12-01T00:00:00Z".into(),
        };
        rt.state.history = crate::state::HistoryState::Loaded(vec![archived]);
        send(&mut rt, open_agent(&host, "archived"));
        assert_eq!(rt.state.page, Page::Workspace);
        let tabs = &rt.state.history_controls.archived_tabs;
        assert!(tabs.contains_key("archived"));

        let mut peer: paseo_protocol::ConnectedHost = serde_json::from_value(serde_json::json!({
            "registrationId": "r", "serverId": "peer", "label": "Peer",
            "source": {"id": "test", "key": "test"}, "metadata": {}, "enabled": true,
            "status": "offline", "targetDescription": "peer", "lastOnlineAt": null,
            "nextRetryAt": null, "error": null
        }))
        .unwrap();
        rt.state.connected_hosts = vec![peer.clone()];
        send(&mut rt, open_agent("peer", "agent-review"));
        assert_eq!(rt.state.page, Page::Workspace);
        let remote = rt.state.remote_agent.as_ref().unwrap();
        assert!(remote.is("peer", "agent-review"));

        // So does one that is online while a file is being edited.
        peer.status = paseo_protocol::HostStatus::Online;
        rt.state.connected_hosts = vec![peer];
        rt.state.close_remote_agent();
        crate::state::file_tab::open_dirty_file(&mut rt.state, "src/main.rs");
        send(&mut rt, open_agent("peer", "agent-review"));
        assert!(rt.state.remote_agent.is_some());
        assert!(rt.state.pending_agent_link.is_none());
        assert!(rt.state.visible_error.is_none());
        assert_eq!(crate::state::displayed_host_id(&rt.state), host);
        rt.state.files.clear();

        // A host that is online is shown instead, with the agent in its workspace.
        let mut there = rt.state.workspaces[0].clone();
        there.id = "ws-peer".into();
        there.agents.truncate(1);
        there.agents[0].id = "agent-far".into();
        send(&mut rt, open_agent("peer", "agent-far"));
        assert_eq!(rt.state.page, Page::Workspace);
        assert_eq!(crate::state::displayed_host_id(&rt.state), "peer");
        assert!(rt.state.remote_agent.is_none());
        rt.state.workspaces = vec![there];
        rt.state.directory_loaded = true;
        crate::internal_link::resolve(&mut rt.state);
        assert_eq!(rt.state.selected_workspace, "ws-peer");
        assert_eq!(rt.state.selected_agent, "agent-far");
        assert!(rt.state.remote_agent.is_none());
    }

    #[test]
    fn connected_refreshes_open_manager_daemon_settings() {
        let (events, incoming) = std::sync::mpsc::channel();
        let (commands, requests) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.page = crate::state::Page::Settings;
        state.settings_section = crate::state::SettingsSection::Daemon;
        state.connection = ConnectionStatus::Connecting {
            endpoint: "local".into(),
        };
        state.bridge_events = Some(incoming);
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        events
            .send(BridgeEvent::ServerInfo(
                ServerInfoView {
                    server_id: "manager".into(),
                    ..Default::default()
                },
                ServerInfoRole::Manager,
            ))
            .unwrap();
        events
            .send(BridgeEvent::ConnectionChanged(
                ConnectionStatus::Connected {
                    endpoint: "local".into(),
                },
            ))
            .unwrap();
        rt.update(|state, tx| {
            poll(state, 0.0, tx);
        });
        assert!(requests.try_iter().any(|command| matches!(
            command, BridgeCommand::FetchRemoteSettings { server_id } if server_id == "manager"
        )));
        assert!(rt.state.remote_settings.daemon_config_error.is_none());
    }

    #[test]
    fn a_refusing_host_offers_a_way_in_until_it_connects() {
        let (events, incoming) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = ConnectionStatus::Disconnected {
            reason: "refused".into(),
        };
        state.bridge_events = Some(incoming);
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        let deliver = |rt: &mut Runtime<State>, event| {
            events.send(event).unwrap();
            rt.update(|state, tx| {
                poll(state, 0.0, tx);
            });
            rt.frame(0.);
        };
        let url = "https://sso.example.com/";
        let refused = |label: Option<&str>| {
            BridgeEvent::Refused(crate::bridge::HostRefusal {
                reason: "plugin".into(),
                message: "Sign in first".into(),
                action: Some(paseo_client::RejectionAction {
                    url: url.into(),
                    label: label.map(str::to_owned),
                }),
                password: false,
                invite: false,
            })
        };
        deliver(&mut rt, refused(Some("Open SSO")));
        assert!(rt.find("host-refusal").is_some());
        // Record the link instead of opening it.
        rt.state.live_mode = false;
        rt.click("refusal-action");
        rt.state.live_mode = true;
        assert!(
            rt.state.outgoing_actions.contains(
                &crate::state::MockOutgoingAction::ExternalUrlRequested { url: url.into() }
            )
        );
        // Nothing else would bring it back while the host keeps refusing.
        assert!(rt.find("dismiss-error").is_none());

        deliver(&mut rt, refused(None));
        assert!(rt.find("host-refusal").is_some());
        let endpoint = "local".into();
        deliver(
            &mut rt,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected { endpoint }),
        );
        assert!(rt.find("host-refusal").is_none());
    }

    #[test]
    fn a_refused_user_signs_in_with_a_password_or_an_invitation() {
        let (events, incoming) = std::sync::mpsc::channel();
        let (commands, sent) = std::sync::mpsc::channel();
        let disconnected = || ConnectionStatus::Disconnected {
            reason: "refused".into(),
        };
        let mut state = State::default();
        state.live_mode = true;
        state.connection = disconnected();
        state.bridge_events = Some(incoming);
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        let deliver = |rt: &mut Runtime<State>, event| {
            events.send(event).unwrap();
            rt.update(|state, tx| {
                poll(state, 0.0, tx);
            });
            rt.frame(0.);
        };
        let refused = |reason: &str, invite| {
            BridgeEvent::Refused(crate::bridge::HostRefusal {
                reason: reason.into(),
                message: "refused".into(),
                action: None,
                password: true,
                invite,
            })
        };
        let entered = |sent: &std::sync::mpsc::Receiver<BridgeCommand>| {
            sent.try_iter().find_map(|command| match command {
                BridgeCommand::SignIn(paseo_client::Entered::Password(text)) => Some((true, text)),
                BridgeCommand::SignIn(paseo_client::Entered::Invite(text)) => Some((false, text)),
                _ => None,
            })
        };
        let type_in = |rt: &mut Runtime<State>, text: &str| {
            rt.state.refusal.as_mut().unwrap().entry.insert(text);
            rt.frame(0.);
            rt.click("refusal-connect");
            rt.frame(0.);
        };

        deliver(&mut rt, refused("auth_required", true));
        type_in(&mut rt, "not a link");
        assert!(rt.state.refusal.as_ref().unwrap().error.is_some());
        assert_eq!(entered(&sent), None);

        // What was typed for one way is not carried over to the other.
        rt.click("refusal-switch");
        rt.frame(0.);
        type_in(&mut rt, "wrong");
        assert_eq!(entered(&sent), Some((true, "wrong".into())));
        assert!(rt.state.refusal.as_ref().unwrap().connecting);
        rt.click("refusal-connect");
        assert_eq!(entered(&sent), None);

        deliver(&mut rt, refused("incorrect_password", true));
        deliver(&mut rt, BridgeEvent::ConnectionChanged(disconnected()));
        let link = paseo_client::direct_invite_link("192.0.2.4:6767", "token").unwrap();
        type_in(&mut rt, &link);
        assert_eq!(entered(&sent), Some((false, "token".into())));

        // The host is away: the same words can be sent again.
        deliver(&mut rt, BridgeEvent::ConnectionChanged(disconnected()));
        rt.click("refusal-connect");
        assert_eq!(entered(&sent), Some((false, "token".into())));
    }

    #[test]
    fn routed_host_keeps_the_manager_online_for_diagnostics() {
        let (events, incoming) = std::sync::mpsc::channel();
        let (commands, requests) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = ConnectionStatus::Connecting {
            endpoint: "local".into(),
        };
        state.bridge_events = Some(incoming);
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        let deliver = |rt: &mut Runtime<State>, event| {
            events.send(event).unwrap();
            rt.update(|state, tx| {
                poll(state, 0.0, tx);
            });
        };
        let info = |id: &str| ServerInfoView {
            server_id: id.into(),
            features: ["daemonDiagnostics".into()].into(),
            ..Default::default()
        };
        deliver(
            &mut rt,
            BridgeEvent::ServerInfo(info("manager"), ServerInfoRole::Manager),
        );
        deliver(
            &mut rt,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Disconnected {
                reason: "switching".into(),
            }),
        );
        rt.state.active_host = Some("remote".into());
        deliver(
            &mut rt,
            BridgeEvent::ConnectionChanged(ConnectionStatus::Connected {
                endpoint: "local".into(),
            }),
        );
        deliver(
            &mut rt,
            BridgeEvent::ServerInfo(info("remote"), ServerInfoRole::Routed("remote".into())),
        );
        crate::diagnostics::collect(&mut rt.state);
        let mut servers = requests
            .try_iter()
            .filter_map(|command| match command {
                BridgeCommand::CollectDiagnostics { server_id, .. } => Some(server_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        servers.sort();
        assert_eq!(servers, ["manager", "remote"]);
    }

    #[test]
    fn connected_refreshes_providers_without_losing_model_draft() {
        let (events, incoming) = std::sync::mpsc::channel();
        let (commands, requests) = std::sync::mpsc::channel();
        let mut state = State::default();
        request_host_providers(&mut state);
        state.live_mode = true;
        state.page = crate::state::Page::Settings;
        state.settings_section = crate::state::SettingsSection::Providers;
        state.connection = ConnectionStatus::Connecting {
            endpoint: "local".into(),
        };
        state.bridge_events = Some(incoming);
        state.bridge_commands = Some(commands);
        state.server_info = Some(ServerInfoView {
            server_id: "manager".into(),
            ..Default::default()
        });
        state.provider_settings.select(Some("claude".into()));
        state.provider_settings.model_id = rune::TextEdit::new("studio/preview");
        state.provider_settings.model_label = rune::TextEdit::new("Preview");
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        events
            .send(BridgeEvent::ConnectionChanged(
                ConnectionStatus::Connected {
                    endpoint: "local".into(),
                },
            ))
            .unwrap();
        rt.update(|state, tx| {
            poll(state, 0.0, tx);
        });
        assert!(requests.try_iter().any(|command| matches!(
            command, BridgeCommand::FetchHostProviders { server_id, .. } if server_id == "manager"
        )));
        let providers = rt.state.host_providers.as_ref().unwrap().as_ref().unwrap();
        assert!(providers.iter().any(|provider| provider.id == "claude"));
        let editor = &rt.state.provider_settings;
        assert_eq!(editor.selected.as_deref(), Some("claude"));
        assert_eq!(editor.model_id.text, "studio/preview");
        assert_eq!(editor.model_label.text, "Preview");
    }

    #[test]
    fn daemon_update_waits_for_same_host_and_installed_version() {
        use paseo_protocol::DaemonUpdatePhase;
        let (events, incoming) = std::sync::mpsc::channel();
        let (commands, _requests) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.bridge_events = Some(incoming);
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        let deliver = |rt: &mut Runtime<State>, event| {
            events.send(event).unwrap();
            rt.update(|state, tx| {
                poll(state, 0.0, tx);
            });
        };
        let handshake = |id: &str, version: &str| {
            BridgeEvent::ServerInfo(
                ServerInfoView {
                    server_id: id.into(),
                    version: Some(version.into()),
                    features: ["daemonSelfUpdate".into()].into(),
                    ..Default::default()
                },
                ServerInfoRole::Manager,
            )
        };
        for (host, version) in [
            ("server", "2"),
            ("server", "1"),
            ("other", "2"),
            ("server", "timeout"),
        ] {
            deliver(&mut rt, handshake("server", "1"));
            rt.update(|state, _| crate::state::request_daemon_update(state));
            deliver(
                &mut rt,
                BridgeEvent::DaemonUpdateProgress {
                    server_id: "server".into(),
                    phase: DaemonUpdatePhase::Installing,
                },
            );
            deliver(&mut rt, handshake("server", "1"));
            assert_eq!(
                rt.state.daemon_action,
                DaemonAction::Updating(DaemonUpdatePhase::Installing)
            );
            deliver(
                &mut rt,
                BridgeEvent::DaemonUpdate {
                    server_id: "server".into(),
                    result: Ok("2".into()),
                },
            );
            assert_eq!(
                rt.state.daemon_action,
                DaemonAction::AwaitingUpdateRestart("2".into())
            );
            assert!(rt.state.daemon_action.busy());
            assert!(
                rt.state
                    .restart_deadline
                    .unwrap()
                    .saturating_duration_since(std::time::Instant::now())
                    > Duration::from_secs(590)
            );
            if version == "timeout" {
                rt.update(|state, tx| {
                    state.restart_deadline =
                        Some(std::time::Instant::now() - Duration::from_secs(1));
                    poll(state, 0.0, tx);
                });
            } else {
                deliver(&mut rt, handshake(host, version));
            }
            if host == "server" && version == "2" {
                assert_eq!(rt.state.daemon_action, DaemonAction::Updated("2".into()));
            } else {
                assert!(matches!(rt.state.daemon_action, DaemonAction::Error(_)));
            }
            assert!(rt.state.restart_deadline.is_none());
        }
    }

    #[test]
    fn t5_provider_update_refetches_loading_host() {
        let mut state = State::default();
        request_host_providers(&mut state);
        let entries = state.host_providers.as_mut().unwrap().as_mut().unwrap();
        entries[0].status = "loading".into();
        let (events, incoming) = std::sync::mpsc::channel();
        let (commands, requests) = std::sync::mpsc::channel();
        state.live_mode = true;
        state.bridge_events = Some(incoming);
        state.bridge_commands = Some(commands);
        state.server_info = Some(ServerInfoView {
            server_id: "server".into(),
            ..Default::default()
        });
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        events
            .send(BridgeEvent::ProvidersUpdated {
                server_id: "server".into(),
                payload: Box::new(paseo_protocol::ProvidersSnapshotUpdatePayload {
                    subscription_id: None,
                    cwd: None,
                    entries: vec![],
                    compact_snapshot: None,
                    snapshot_hash: Some("ready".into()),
                    fetched_at: None,
                    generated_at: "now".into(),
                }),
            })
            .unwrap();
        rt.update(|state, tx| {
            poll(state, 0.0, tx);
        });
        assert!(requests.try_iter().any(|command| matches!(
            command, BridgeCommand::FetchHostProviders { server_id, .. } if server_id == "server"
        )));
    }

    #[test]
    fn host_providers_event_and_daemon_restart_require_fresh_handshake() {
        let mut state = State::default();
        request_host_providers(&mut state);
        let snapshot = state.host_providers.take().unwrap();
        let (events, incoming) = std::sync::mpsc::channel();
        let (commands, requests) = std::sync::mpsc::channel();
        state.live_mode = true;
        state.bridge_events = Some(incoming);
        state.bridge_commands = Some(commands);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        let deliver = |rt: &mut Runtime<State>, event| {
            events.send(event).unwrap();
            rt.update(|state, tx| {
                poll(state, 0.0, tx);
            });
        };
        let info = ServerInfoView {
            server_id: "server".to_owned(),
            ..Default::default()
        };
        deliver(
            &mut rt,
            BridgeEvent::ServerInfo(info.clone(), ServerInfoRole::Manager),
        );
        let response = |id: &str| BridgeEvent::HostProviders {
            generation: 0,
            server_id: id.into(),
            entries: snapshot.clone(),
            config: Ok(serde_json::json!({})),
        };
        deliver(&mut rt, response("other"));
        assert!(rt.state.host_providers.is_none());
        assert!(rt.state.provider_settings.config.is_none());
        deliver(
            &mut rt,
            BridgeEvent::HostProviderChange {
                server_id: "other".into(),
                result: Ok(Some(serde_json::json!({"other":{}}))),
                removed: true,
            },
        );
        assert!(rt.state.provider_settings.config.is_none());
        deliver(&mut rt, response("server"));
        assert_eq!(rt.state.host_providers, Some(snapshot));
        rt.update(|state, _| request_daemon_restart(state, false));
        deliver(
            &mut rt,
            BridgeEvent::ServerInfo(info.clone(), ServerInfoRole::Manager),
        );
        assert!(matches!(
            rt.state.daemon_action,
            DaemonAction::Restarting(_)
        ));
        deliver(
            &mut rt,
            BridgeEvent::DaemonRestart {
                server_id: "server".into(),
                result: Ok(()),
            },
        );
        assert!(matches!(
            rt.state.daemon_action,
            DaemonAction::Restarting(_)
        ));
        deliver(
            &mut rt,
            BridgeEvent::ServerInfo(info.clone(), ServerInfoRole::Manager),
        );
        assert_eq!(rt.state.daemon_action, DaemonAction::Restarted);

        // The new daemon also has to say that the terminals ended.
        for (result, expected) in [
            (Ok(()), DaemonAction::Restarted),
            (Err("left".to_owned()), DaemonAction::Error("left".into())),
        ] {
            rt.update(|state, _| request_daemon_restart(state, true));
            deliver(
                &mut rt,
                BridgeEvent::DaemonRestart {
                    server_id: "server".into(),
                    result: Ok(()),
                },
            );
            let connection = |status| BridgeEvent::ConnectionChanged(status);
            deliver(
                &mut rt,
                connection(ConnectionStatus::Disconnected {
                    reason: "restarting".into(),
                }),
            );
            let _ = requests.try_iter().count();
            deliver(
                &mut rt,
                BridgeEvent::ServerInfo(info.clone(), ServerInfoRole::Manager),
            );
            deliver(
                &mut rt,
                connection(ConnectionStatus::Connected {
                    endpoint: "test".into(),
                }),
            );
            assert!(requests.try_iter().any(|command| matches!(
                command, BridgeCommand::ConfirmRestart { server_id } if server_id == "server"
            )));
            assert!(rt.state.daemon_action.busy());
            deliver(
                &mut rt,
                BridgeEvent::RestartConfirmed {
                    server_id: "server".into(),
                    result,
                },
            );
            assert_eq!(rt.state.daemon_action, expected);
            assert!(rt.state.restart_deadline.is_none());
        }

        rt.update(|state, _| request_daemon_restart(state, false));
        deliver(
            &mut rt,
            BridgeEvent::ServerInfo(
                ServerInfoView {
                    server_id: "other".into(),
                    ..Default::default()
                },
                ServerInfoRole::Manager,
            ),
        );
        assert!(matches!(rt.state.daemon_action, DaemonAction::Error(_)));
        assert!(rt.state.host_providers.is_none());
    }
}
