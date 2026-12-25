use super::*;
use paseo_protocol::{ConnectedHost, HostDirectory};

/// The dropdowns of a host's Appearance settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostAppearanceMenu {
    Icon,
    Color,
    Badge,
}

#[derive(Default)]
pub(crate) struct HostManagement {
    pub appearance_menu: Option<HostAppearanceMenu>,
    pub picker_open: bool,
    pub adding: bool,
    pub connection: TextEdit,
    pub label: TextEdit,
    pub removing: Option<String>,
    pub pending: bool,
    pub error: Option<String>,
}

impl HostManagement {
    pub(super) fn close_dialog(&mut self) {
        self.adding = false;
        self.removing = None;
        self.connection = TextEdit::new("");
        self.label = TextEdit::new("");
    }
}

#[derive(Default)]
pub(crate) struct PasswordEditor {
    pub open: bool,
    pub confirm_remove: bool,
    pub saving: bool,
    pub current: TextEdit,
    pub new_password: TextEdit,
    pub confirm: TextEdit,
    pub error: Option<String>,
}

#[derive(Default)]
pub(crate) struct ProjectEditor {
    pub icon_picker: Option<crate::project_icons::Picker>,
    pub icon_response: Option<std::sync::mpsc::Receiver<crate::bridge::HostIconResult>>,
    pub icon: Option<rune::Image>,
    pub decoding_icon: Option<rune::Image>,
    pub custom_icon: bool,
    pub id: String,
    pub root: String,
    pub original_name: String,
    pub name: TextEdit,
    pub pending: bool,
    /// The host is checking what a removal would lose.
    pub checking_remove: bool,
    pub confirm_remove: bool,
    /// What the host said the removal would lose. Confirming again forces it.
    pub remove_warnings: String,
    pub error: Option<String>,
    pub config_pending: bool,
    pub config_error: Option<String>,
    pub config: Option<serde_json::Value>,
    pub revision: Option<paseo_protocol::ProjectConfigRevision>,
    pub hooks: [TextEdit; 2],
    pub metadata: [TextEdit; 3],
    pub scripts: Vec<ProjectScriptEdit>,
}

#[derive(Default)]
pub(crate) struct ProjectScriptEdit {
    pub original_name: Option<String>,
    pub name: TextEdit,
    pub command: TextEdit,
    pub port: TextEdit,
    pub service: bool,
    pub raw: serde_json::Value,
}

/// Never mix routed capabilities or plugin config with the workspace runtime.
#[derive(Default)]
pub(crate) struct RemoteSettings {
    pub project: ProjectEditor,
    pub devices: HostDevices,
    pub mcp: super::mcp_server::McpPage,
    pub pairing_qr: crate::qr::PairingQr,
    pub password_configured: Option<bool>,
    pub password_managed_by_env: bool,
    pub password_editor: PasswordEditor,
    pub info: Option<ServerInfoView>,
    pub data: host_remote_data::HostRemoteData,
    pub plugins_enabled: Option<bool>,
    pub plugin_source: TextEdit,
    pub plugin_pending: bool,
    pub plugin_preview_pending: bool,
    pub plugin_updates: std::collections::HashMap<String, paseo_protocol::PluginUpdatePreview>,
    pub plugin_error: Option<String>,
    pub plugin_preview_error: Option<String>,
    pub plugin_confirm_remove: Option<String>,
    pub busy: bool,
    pub error: Option<String>,
    pub confirm_update: bool,
    pub kill_terminals: bool,
    pub daemon_config: Option<serde_json::Value>,
    pub daemon_config_error: Option<String>,
    pub daemon_config_saving: bool,
    pub metadata_manual_pending: bool,
    pub metadata_picker_open: bool,
    pub metadata_instructions: TextEdit,
    pub resume_prompt: TextEdit,
    pub append_system_prompt: TextEdit,
    pub agent_profile: crate::view::settings::agent_profiles::AgentProfileEdit,
    pub profile_controls_request: Option<String>,
    pub terminal_profile: crate::view::settings::terminals::TerminalProfileEdit,
}

impl RemoteSettings {
    pub(crate) fn apply_config(&mut self, config: serde_json::Value) {
        let prompt = config["resumePrompt"].as_str().unwrap_or_default();
        if self
            .daemon_config
            .as_ref()
            .and_then(|c| c["resumePrompt"].as_str())
            != Some(prompt)
        {
            self.resume_prompt = TextEdit::new(prompt);
        }
        let instructions = config["metadataGeneration"]["instructions"]
            .as_str()
            .unwrap_or_default();
        if self.daemon_config.as_ref().is_none_or(|old| {
            old["metadataGeneration"]["instructions"]
                .as_str()
                .unwrap_or_default()
                != instructions
        }) {
            self.metadata_instructions = TextEdit::new(instructions);
        }
        if config.pointer("/metadataGeneration/providers/0").is_some() {
            self.metadata_manual_pending = false;
        }
        let appended = config["appendSystemPrompt"].as_str().unwrap_or_default();
        if self
            .daemon_config
            .as_ref()
            .is_none_or(|old| old["appendSystemPrompt"].as_str().unwrap_or_default() != appended)
        {
            self.append_system_prompt = TextEdit::new(appended);
        }
        self.plugins_enabled = Some(config["pluginsEnabled"].as_bool().unwrap_or(false));
        self.daemon_config = Some(config);
        self.daemon_config_error = None;
    }
}

impl ServerInfoView {
    pub(crate) fn version_mismatch(&self) -> bool {
        self.version
            .as_deref()
            .is_some_and(|version| !version.is_empty() && version != env!("CARGO_PKG_VERSION"))
    }
}

impl State {
    pub(crate) fn host_config_bool(&self, pointer: &str) -> Option<bool> {
        self.remote_settings
            .daemon_config
            .as_ref()?
            .pointer(pointer)?
            .as_bool()
    }

    pub(crate) fn host_config_str(&self, pointer: &str) -> Option<&str> {
        self.remote_settings
            .daemon_config
            .as_ref()?
            .pointer(pointer)?
            .as_str()
    }

    pub(crate) fn fetch_host_provider_controls(
        &mut self,
        draft_config: paseo_protocol::ProviderDraftConfig,
    ) {
        self.remote_settings.profile_controls_request = None;
        let Some(server_id) = self.settings_target_server_id().map(str::to_owned) else {
            return;
        };
        let request_id = paseo_client::new_request_id();
        if self.settings_online()
            && send_host_command(
                self,
                BridgeCommand::FetchHostProviderControls {
                    server_id,
                    request_id: request_id.clone(),
                    draft_config,
                },
            )
        {
            self.remote_settings.profile_controls_request = Some(request_id);
        }
    }

    pub(crate) fn finish_host_provider_controls(
        &mut self,
        server_id: &str,
        request_id: &str,
        result: crate::bridge::HostControlsResult,
    ) {
        if self.settings_target_server_id() == Some(server_id)
            && self.remote_settings.profile_controls_request.as_deref() == Some(request_id)
        {
            self.remote_settings.profile_controls_request = None;
            if let Ok((controls, options)) = result {
                self.remote_settings
                    .agent_profile
                    .apply_controls(controls, options);
            }
        }
    }

    pub(crate) fn set_host_daemon_config(&mut self, patch: serde_json::Value) {
        let Some(server_id) = self.settings_target_server_id().map(str::to_owned) else {
            return;
        };
        if self.remote_settings.daemon_config_saving || self.remote_settings.busy {
            return;
        }
        let relay = patch.pointer("/relay/enabled").is_some();
        let sent = self.settings_online()
            && send_host_command(
                self,
                BridgeCommand::SetHostDaemonConfig { server_id, patch },
            );
        self.remote_settings.daemon_config_saving = sent;
        self.remote_settings.devices.relay_pending = sent && relay;
        self.remote_settings.daemon_config_error =
            (!sent).then(|| tr(self.settings.lang(), "ホストが利用できません").into());
    }

    pub(crate) fn daemon_config_changed(&mut self, server_id: &str) {
        self.daemon_config_changed_at
            .insert(server_id.to_owned(), std::time::Instant::now());
    }

    pub fn settings_target_server_id(&self) -> Option<&str> {
        self.managed_host.as_deref().or_else(|| host_id(self))
    }

    pub(crate) fn settings_supports(&self, feature: &str) -> bool {
        if self.managed_host.is_some() {
            self.remote_settings
                .info
                .as_ref()
                .is_some_and(|info| info.features.contains(feature))
        } else {
            self.manager_supports(feature)
        }
    }

    pub(crate) fn selected_remote(&self) -> Option<&ConnectedHost> {
        let id = self.managed_host.as_ref()?;
        self.connected_hosts
            .iter()
            .filter(|h| h.server_id.as_option() == Some(id))
            .max_by_key(|h| h.enabled && h.status == paseo_protocol::HostStatus::Online)
    }

    pub(crate) fn settings_online(&self) -> bool {
        self.is_connected()
            && (self.managed_host.is_none()
                || self
                    .selected_remote()
                    .is_some_and(|h| h.enabled && h.status == paseo_protocol::HostStatus::Online))
    }

    pub(super) fn reset_settings_name(&mut self) {
        let name = self
            .settings_target_server_id()
            .and_then(|id| custom_host_label(self, id))
            .unwrap_or_default();
        self.host_name = TextEdit::new(name);
    }

    pub(crate) fn select_settings_host(&mut self, id: Option<String>) {
        self.host_management.picker_open = false;
        self.host_management.appearance_menu = None;
        if id == self.managed_host {
            return;
        }
        self.managed_host = id;
        self.plugin_page = false;
        self.remote_settings = RemoteSettings::default();
        self.daemon_action = DaemonAction::Idle;
        self.restart_deadline = None;
        self.confirm_restart = false;
        self.pending_plugin_removal = None;
        self.reset_settings_name();
        self.host_providers = None;
        self.provider_settings = ProviderSettings::default();
        self.sync_settings_screen();
        self.refresh_settings_host();
    }

    pub(crate) fn refresh_settings_host(&mut self) {
        if self.settings_section == SettingsSection::Devices {
            self.fetch_host_devices();
        }
        if self.managed_host.is_some() || self.settings_section.uses_daemon_config() {
            self.request_remote_settings(None);
        } else if self.settings_section == SettingsSection::Plugins {
            send_host_command(self, BridgeCommand::RefreshPlugins);
        }
        self.fetch_host_remote_data();
        if matches!(
            self.settings_section,
            SettingsSection::Providers
                | SettingsSection::AgentProfiles
                | SettingsSection::Workspaces
        ) {
            request_host_providers(self);
        }
    }

    pub(super) fn request_remote_settings(&mut self, enabled: Option<bool>) {
        let Some(server_id) = self.settings_target_server_id().map(str::to_owned) else {
            return;
        };
        if self.remote_settings.busy || self.remote_settings.daemon_config_saving {
            return;
        }
        let command = match enabled {
            Some(enabled) => BridgeCommand::SetRemotePluginsEnabled { server_id, enabled },
            None => BridgeCommand::FetchRemoteSettings { server_id },
        };
        let sent = self.settings_online() && send_host_command(self, command);
        self.remote_settings.busy = sent;
        let error = (!sent).then(|| tr(self.settings.lang(), "ホストが利用できません").to_owned());
        self.remote_settings.daemon_config_error = error.clone();
        self.remote_settings.error = error;
    }
}

pub(crate) fn apply_connected_hosts(
    state: &mut State,
    server_id: String,
    result: Result<HostDirectory, String>,
) {
    if host_id(state) != Some(&server_id) || !state.manager_supports("connectedHosts") {
        return;
    }
    state.connected_hosts_loaded = true;
    match result {
        Ok(directory) => {
            let was_online = state.settings_online();
            state.connected_hosts = directory.hosts;
            let manager = host_id(state).map(str::to_owned);
            let connected = state.connected_hosts.clone();
            state.host_directories.retain(|id, _| {
                manager.as_deref() == Some(id.as_str())
                    || connected.iter().any(|host| {
                        host.server_id
                            .as_option()
                            .is_some_and(|server| server == id)
                    })
            });
            state.reconcile_schedules(false);
            crate::plugin_themes::forget_removed_host(state);
            if let Some(id) = &state.host_management.removing
                && !state
                    .connected_hosts
                    .iter()
                    .any(|h| &h.registration_id == id)
            {
                state.host_management.removing = None;
            }
            if state.managed_host.is_some() {
                if state.selected_remote().is_none() {
                    state.select_settings_host(None);
                } else if !state.settings_online() {
                    // Keep the last known version and capabilities for the disabled update card.
                    state.remote_settings = RemoteSettings {
                        info: state.remote_settings.info.take(),
                        ..Default::default()
                    };
                } else if !was_online {
                    state.refresh_settings_host();
                }
            }
            state.fetch_host_workspace_directories();
            // A host that just came online can now proxy its restored browser tabs (#652).
            state.retry_pending_browser_proxies();
        }
        Err(error) => state.host_management.error = Some(error),
    }
}

pub(crate) fn apply_connected_host_change(
    state: &mut State,
    server_id: String,
    result: Result<(), String>,
) {
    if host_id(state) != Some(&server_id) || !state.manager_supports("connectedHosts") {
        return;
    }
    let form = &mut state.host_management;
    form.pending = false;
    form.error = result.err();
    if form.error.is_none() {
        form.close_dialog();
    }
}

// Registry mutations always belong to the managing daemon, even with a remote selection.
fn send_change(state: &mut State, command: impl FnOnce(String) -> BridgeCommand) {
    if state.host_management.pending || !state.manager_supports("connectedHosts") {
        return;
    }
    let Some(id) = host_id(state) else {
        return;
    };
    let sent = send_host_command(state, command(id.to_owned()));
    state.host_management.pending = sent;
    state.host_management.error =
        (!sent).then(|| tr(state.settings.lang(), "ホストが利用できません").into());
}

pub(crate) fn open_add_host(state: &mut State) {
    if !state.host_management.pending {
        state.host_management = HostManagement {
            adding: true,
            ..Default::default()
        };
    }
}

fn decode_query_component(value: &str) -> String {
    let mut bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    while let Some((&byte, rest)) = bytes.split_first() {
        if byte == b'%'
            && let [hi, lo, tail @ ..] = rest
            && let (Some(h), Some(l)) = ((*hi as char).to_digit(16), (*lo as char).to_digit(16))
        {
            decoded.push((h * 16 + l) as u8);
            bytes = tail;
        } else {
            decoded.push(if byte == b'+' { b' ' } else { byte });
            bytes = rest;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn normalize_connected_host(input: &str) -> String {
    let Some((scheme, rest)) = input.trim().split_once("://") else {
        return input.to_owned();
    };
    let (scheme, port) = if scheme.eq_ignore_ascii_case("https") {
        ("wss", 443)
    } else if scheme.eq_ignore_ascii_case("http") {
        ("ws", 80)
    } else {
        return input.to_owned();
    };
    if rest.contains(['\r', '\n', '\0']) || rest.contains("#connect=") || rest.contains("#offer=") {
        return input.to_owned();
    }

    // The direct form extracts host fields, not a custom WebSocket path.
    let rest = rest.split_once('#').map_or(rest, |(head, _)| head);
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = address.split_once('/').map_or(address, |(host, _)| host);
    let (userinfo, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    let mut target = format!("{scheme}://{host}");
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        target = format!("{scheme}://[{host}]:{port}");
    } else if host.ends_with(']') || !host.contains(':') {
        target.push_str(&format!(":{port}"));
    }

    // Match URLSearchParams.get before falling back to literal userinfo.
    let password = query
        .split('&')
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .find(|(key, _)| decode_query_component(key) == "password")
        .map(|(_, value)| decode_query_component(value))
        .filter(|value| !value.is_empty());
    if let Some(value) = password {
        target.push_str("?password=");
        use std::fmt::Write;
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"*-._".contains(&byte) {
                target.push(byte as char);
            } else {
                write!(target, "%{byte:02X}").unwrap();
            }
        }
    } else if let Some((_, value)) = userinfo.split_once(':').filter(|(_, v)| !v.is_empty()) {
        target.push_str("?password=");
        target.push_str(
            &value
                .replace('+', "%2B")
                .replace('&', "%26")
                .replace(' ', "%20"),
        );
    }
    target
}

pub(crate) fn submit_connected_host(state: &mut State) {
    let form = &state.host_management;
    let connection = normalize_connected_host(form.connection.text.trim());
    if connection.is_empty() {
        return;
    }
    let label = form.label.text.trim();
    let label = (!label.is_empty()).then(|| label.to_owned());
    send_change(state, |server_id| BridgeCommand::AddConnectedHost {
        server_id,
        connection,
        label,
    });
}

pub(crate) fn toggle_connected_host(state: &mut State, registration_id: String, enabled: bool) {
    send_change(state, |server_id| BridgeCommand::UpdateConnectedHost {
        server_id,
        registration_id,
        enabled: Some(enabled),
        label: None,
    });
}

pub(crate) fn remove_connected_host(state: &mut State) {
    if let Some(registration_id) = state.host_management.removing.clone() {
        send_change(state, |server_id| BridgeCommand::RemoveConnectedHost {
            server_id,
            registration_id,
        });
    }
}

pub(crate) fn sample_connected_hosts() -> Vec<ConnectedHost> {
    use paseo_protocol::{HostSource, HostStatus, OptionalNullable, RequiredNullable};
    [
        (
            "reg-online",
            "c72436db-3060-4b9b-94fe-f8f9c3e33388",
            "Build server",
            "build.local:6767",
            HostStatus::Online,
        ),
        (
            "reg-offline",
            "fe04c228-48f3-470b-96a8-77075faee917",
            "Studio Mac",
            "studio.local:6767",
            HostStatus::Offline,
        ),
    ]
    .into_iter()
    .map(
        |(registration_id, id, label, target, status)| ConnectedHost {
            registration_id: registration_id.into(),
            server_id: RequiredNullable::value(id.into()),
            label: RequiredNullable::value(label.into()),
            source: HostSource {
                id: "manual".into(),
                key: id.into(),
            },
            metadata: Default::default(),
            enabled: true,
            status,
            target_description: target.into(),
            last_online_at: RequiredNullable::null(),
            next_retry_at: RequiredNullable::null(),
            error: RequiredNullable::null(),
            version: OptionalNullable::Value("0.20.3".into()),
            permissions: None,
            connected_at: OptionalNullable::Missing,
        },
    )
    .collect()
}

#[cfg(test)]
mod tests {
    use super::normalize_connected_host;
    use paseo_client::parse_daemon_endpoint;

    #[test]
    fn direct_urls_use_scheme_defaults_and_ignore_paths() {
        for (input, expected) in [
            ("https://host", "wss://host:443"),
            ("http://host///", "ws://host:80"),
            ("HTTPS://host:8443/path?ssl=false#frag", "wss://host:8443"),
            ("http://[::1]:443/?ssl=true", "ws://[::1]:443"),
            ("https://[::1]/", "wss://[::1]:443"),
        ] {
            let target = normalize_connected_host(input);
            assert_eq!(target, expected);
            assert!(parse_daemon_endpoint(&target).is_ok());
        }
    }

    #[test]
    fn encoded_password_key_and_spaces_round_trip() {
        let uri = normalize_connected_host("https://host?%70assword=a b+c%2B%26%2520");
        assert_eq!(uri, "wss://host:443?password=a%20b%20c%2B%26%2520");
        assert_eq!(
            parse_daemon_endpoint(&uri).unwrap().password.as_deref(),
            Some("a b c+&%20")
        );
    }

    #[test]
    fn direct_password_round_trips_through_client() {
        for (input, expected) in [
            ("https://user:p%40ss+&:word@host/", Some("p@ss+&:word")),
            (
                "http://u:old@host/path?password=new+%26%2520",
                Some("new &%20"),
            ),
            ("https://u:fallback@host?password=", Some("fallback")),
            ("https://user@host", None),
        ] {
            let endpoint = parse_daemon_endpoint(&normalize_connected_host(input)).unwrap();
            assert_eq!(endpoint.password.as_deref(), expected);
        }
    }

    #[test]
    fn other_targets_pass_through() {
        for input in [
            "host:6767",
            "tcp://host:443?ssl=true",
            "ws://host/path",
            "https://host/#offer=x",
        ] {
            assert_eq!(normalize_connected_host(input), input);
        }
    }
}
