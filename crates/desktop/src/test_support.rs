//! Unstable support for this crate's own integration tests.

use crate::{
    State,
    bridge::{
        self, BridgeCommand, BridgeEvent, BridgeHandle, BridgeOptions, BridgeWaker, ExplorerReply,
    },
    i18n::LangHandle,
    state::{self, ComposerDraftKey, SettingsSection},
};
use paseo_client::{ClientIdentity, DaemonClient};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{Receiver, Sender},
    },
};

pub use crate::{live::WindowRole, preferences::SidebarWorkspaceTrailing, state::DaemonAction};

/// Maximum size accepted by the explorer's streaming download.
pub const EXPLORER_DOWNLOAD_LIMIT: u64 = bridge::EXPLORER_DOWNLOAD_LIMIT;

/// Use the desktop client identity for a direct RPC connection.
pub fn desktop_identity() -> ClientIdentity {
    bridge::desktop_identity()
}

/// Execute an explorer request on an existing session.
pub async fn execute_explorer(
    client: &mut DaemonClient,
    command: &BridgeCommand,
    lang: &LangHandle,
) -> Result<ExplorerReply, String> {
    bridge::execute_explorer(client, command, lang).await
}

/// Start a window bridge with the specified daemon ownership role.
pub fn spawn_for_window(
    options: BridgeOptions,
    waker: BridgeWaker,
    role: WindowRole,
    lang: LangHandle,
) -> std::io::Result<BridgeHandle> {
    bridge::spawn_for_window(options, waker, role, lang)
}

/// Connect the runtime to an existing bridge.
pub fn attach_bridge(
    state: &mut State,
    commands: Sender<BridgeCommand>,
    events: Receiver<BridgeEvent>,
) {
    state.bridge_commands = Some(commands);
    state.bridge_events = Some(events);
}

/// Process live events for one frame.
pub fn poll(state: &mut State, seconds: f64, tx: &mut rune::Tx) -> bool {
    crate::live::poll(state, seconds, tx)
}

/// Prepare the desktop for live data with Japanese UI labels.
pub fn enter_live_mode(state: &mut State) {
    state.settings.set_language("ja");
    state.enter_live_mode()
}

/// Restore and save the tab layouts in `path`.
pub fn set_layout_store_path(state: &mut State, path: &std::path::Path) {
    state.set_layout_store_path(path);
}

/// Return the selected agent's queue notice.
pub fn selected_notice(state: &State) -> Option<&str> {
    crate::composer::selected_notice(state)
}

/// Return the active composer draft key.
pub fn selected_composer_key(state: &State) -> Option<ComposerDraftKey> {
    state.selected_composer_key()
}

/// Supply file picker results without opening a native dialog.
pub fn set_picker(
    state: &mut State,
    picker: Arc<dyn Fn(bool) -> Option<Vec<PathBuf>> + Send + Sync>,
) {
    state.compose.picker_override = Some(picker);
}

/// Return the active host ID.
pub fn host_id(state: &State) -> Option<&str> {
    state::host_id(state)
}

/// Switch the displayed session to a connected host (empty or the manager id returns to the manager).
pub fn select_host(state: &mut State, server_id: &str) {
    state::select_host(state, server_id)
}

/// Seed an unanswered live composer send for an agent.
#[cfg(debug_assertions)]
pub fn seed_pending_send(state: &mut State, workspace_id: &str, agent_id: &str, text: &str) {
    crate::composer::seed_pending_send_for_test(state, workspace_id, agent_id, text);
}

/// Read the stored composer draft text for an agent.
#[cfg(debug_assertions)]
pub fn composer_draft_text(state: &State, workspace_id: &str, agent_id: &str) -> String {
    state
        .composer_text(&ComposerDraftKey::new(workspace_id, agent_id))
        .to_owned()
}

/// Read a persisted agent draft for a host (as saved by a failed or interrupted send).
#[cfg(debug_assertions)]
pub fn saved_agent_draft(state: &State, server_id: &str, agent_id: &str) -> Option<String> {
    state
        .prefs
        .agent_draft(&format!("agent:{server_id}:{agent_id}"))
}

/// The host whose session the window displays.
pub fn displayed_host_id(state: &State) -> String {
    state::displayed_host_id(state)
}

/// Whether the displayed host's workspace directory has arrived.
pub fn directory_loaded(state: &State) -> bool {
    state.directory_loaded
}

/// Whether the connected-host directory has arrived for the displayed session.
pub fn connected_hosts_loaded(state: &State) -> bool {
    state.connected_hosts_loaded
}

/// Check a negotiated host feature.
pub fn host_supports(state: &State, feature: &str) -> bool {
    state.host_supports(feature)
}

/// Select a workspace by ID.
pub fn select_workspace(state: &mut State, id: &str) {
    state::select_workspace(state, id)
}

pub fn select_agent(state: &mut State, workspace_id: &str, agent_id: &str) {
    crate::state::select_agent(state, workspace_id, agent_id);
}

/// Open a plugin's panel in a tab.
pub fn open_plugin_panel_tab(state: &mut State, plugin: &str, panel: &str) {
    state::open_plugin_panel_tab(state, plugin, panel)
}

/// Dismiss onboarding and open settings.
pub fn open_settings(state: &mut State) {
    state.onboarding = state::Onboarding::Hidden;
    state::open_settings(state);
}

/// Route settings to the selected host.
pub fn select_settings_host(state: &mut State, id: Option<String>) {
    state.select_settings_host(id)
}

/// Navigate to a settings section.
pub fn select_settings_section(state: &mut State, section: SettingsSection) {
    state::select_settings_section(state, section)
}

/// Read a string from the selected host's configuration.
pub fn host_config_str<'a>(state: &'a State, pointer: &str) -> Option<&'a str> {
    state.host_config_str(pointer)
}

/// Read a flag from the selected host's configuration.
pub fn host_config_bool(state: &State, pointer: &str) -> Option<bool> {
    state.host_config_bool(pointer)
}

/// Return the provider settings document.
pub fn provider_config(state: &State) -> Option<&serde_json::Value> {
    state.provider_settings.config.as_ref()
}

/// Return the routed server identity.
pub fn remote_server_id(state: &State) -> Option<&str> {
    state
        .remote_settings
        .info
        .as_ref()
        .map(|info| info.server_id.as_str())
}

/// Return the remote device status.
pub fn devices(state: &State) -> &state::HostDevices {
    &state.remote_settings.devices
}

/// Rename the signed-in account of the host on the Devices page, and give it an image.
pub fn save_profile(state: &mut State, name: &str, image: Vec<u8>) {
    state.edit_profile();
    if let Some(form) = &mut state.remote_settings.devices.access.profile {
        form.name = rune::TextEdit::new(name);
    }
    state.take_profile_image(image);
    state.save_profile();
}

/// The name of the signed-in account on the Devices page once its image can be drawn. The
/// connection of the workspace must agree about the name.
pub fn drawn_profile(state: &State) -> Option<&str> {
    let server_id = state.settings_target_server_id()?;
    let access = &state.remote_settings.devices.access;
    let account = &access.snapshot.as_ref()?.current_account;
    crate::accounts::listed(state, server_id)?
        .iter()
        .find(|own| own.id == account.id && own.label == account.label)?;
    let revision = account.avatar_revision.0.as_deref();
    crate::accounts::avatar(state, server_id, &account.id, revision)?;
    access.profile.is_none().then_some(account.label.as_str())
}

/// Whether the accounts of this host are known.
pub fn knows_accounts(state: &State, server_id: &str) -> bool {
    crate::accounts::listed(state, server_id).is_some()
}

/// Return the remote host's data snapshots.
pub fn remote_data(state: &State) -> &state::host_remote_data::HostRemoteData {
    &state.remote_settings.data
}

/// Progress and errors for the selected host's settings.
pub struct RemoteConfig<'a> {
    /// Whether the daemon configuration has arrived.
    pub loaded: bool,
    /// Whether a settings request is pending.
    pub busy: bool,
    /// Whether the daemon configuration is being saved.
    pub daemon_config_saving: bool,
    /// Latest configuration error.
    pub daemon_config_error: Option<&'a str>,
    /// Latest settings error.
    pub error: Option<&'a str>,
    /// Global plugin switch.
    pub plugins_enabled: Option<bool>,
}

/// Read the current settings request status.
pub fn remote_config(state: &State) -> RemoteConfig<'_> {
    let s = &state.remote_settings;
    RemoteConfig {
        loaded: s.daemon_config.is_some(),
        busy: s.busy,
        daemon_config_saving: s.daemon_config_saving,
        daemon_config_error: s.daemon_config_error.as_deref(),
        error: s.error.as_deref(),
        plugins_enabled: s.plugins_enabled,
    }
}

/// Submit a connection through the add-host dialog.
pub fn add_host(state: &mut State, address: String, label: &str) {
    state::choose_add_host_step(state, state::AddHostStep::Direct);
    let form = state::edit_add_host(state);
    form.uri = true;
    form.connection = rune::TextEdit::new(address);
    form.label = rune::TextEdit::new(label);
    state::submit_connected_host(state);
}

/// Return the host dialog's error.
pub fn host_error(state: &State) -> Option<&str> {
    state.host_management.error.as_deref()
}

/// Check whether the add-host dialog is active.
pub fn adding_host(state: &State) -> bool {
    state.host_management.adding.is_some()
}

/// Request a restart of the selected daemon.
pub fn request_daemon_restart(state: &mut State, kill_terminals: bool) {
    state::request_daemon_restart(state, kill_terminals)
}

/// Read the current daemon operation.
pub fn daemon_action(state: &State) -> &DaemonAction {
    &state.daemon_action
}

/// Apply a daemon configuration patch to the selected host.
pub fn set_host_daemon_config(state: &mut State, patch: serde_json::Value) {
    state.set_host_daemon_config(patch)
}

/// A snapshot of the open remote agent view for integration tests.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteAgentTestView {
    pub server_id: String,
    pub agent_id: String,
    pub live: bool,
    pub timeline: Vec<crate::state::TimelineEntry>,
    pub pending_permissions: usize,
}

/// Open an agent on another host in the remote view.
pub fn open_remote_agent(state: &mut State, server_id: &str, agent_id: &str) {
    state.open_remote_agent(server_id, agent_id);
}

/// Open a timeline reply link from an agent on `server_id` with its `cwd`.
pub fn open_timeline_link_at(
    state: &mut State,
    server_id: Option<&str>,
    target: &str,
    cwd: Option<&std::path::Path>,
) {
    crate::sidebar_actions::open_timeline_link_at(state, server_id, target, cwd);
}

/// Opens a file of the selected workspace, as a click on it does.
pub fn open_file_tab(state: &mut State, path: &str) {
    state.open_file_tab(path);
}

/// The loaded text of the selected workspace's open file tab, when it has loaded.
pub fn file_tab_text(state: &State, path: &str) -> Option<String> {
    state
        .file_tab(path)
        .filter(|file| file.loaded())
        .map(|file| file.edit.text.clone())
}

/// The status of the open remote agent view, if any.
pub fn remote_agent_status(state: &State) -> Option<crate::state::AgentStatus> {
    state.remote_agent.as_ref().map(|view| view.session.status)
}

/// The host-held queue rows for an agent on another host.
pub fn remote_queued_items(
    state: &State,
    server_id: &str,
    agent_id: &str,
) -> Vec<paseo_protocol::QueuedItem> {
    state
        .queued_items(&state::queue_key(Some(server_id), agent_id))
        .to_vec()
}

/// Read the open remote agent view, if any.
pub fn remote_agent(state: &State) -> Option<RemoteAgentTestView> {
    state.remote_agent.as_ref().map(|view| RemoteAgentTestView {
        server_id: view.server_id.clone(),
        agent_id: view.agent_id.clone(),
        live: view.live,
        timeline: view.session.timeline.clone(),
        pending_permissions: view.pending_permissions.len(),
    })
}

/// Open a browser with a test sink standing in for the native window's event queue.
pub fn open_fake_browser(
    state: &mut State,
    fake: &crate::browser_webview::fake::FakeWebviews,
    url: &str,
    sink: crate::browser_webview::WebviewEventSink,
) -> String {
    state
        .browser_tabs
        .borrow_mut()
        .set_factory(Some(fake.factory()));
    state.browser_webview_available = true;
    state.open_browser_tab(Some(url.into()));
    let state::ActiveTab::Other(state::WorkspaceTab::Browser { browser_id }) = &state.active_tab
    else {
        panic!("expected a selected browser tab")
    };
    let server_id = state.browsers[browser_id].server_id.clone();
    state
        .browser_tabs
        .borrow_mut()
        .ensure(browser_id, &server_id, Some(url.into()), sink)
        .unwrap();
    browser_id.clone()
}

/// Deliver a callback from a headless webview to the UI thread.
pub fn apply_browser_event(
    state: &mut State,
    id: &str,
    event: crate::browser_webview::WebviewEvent,
) {
    state.apply_browser_event(id, event);
}
