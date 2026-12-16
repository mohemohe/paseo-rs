use super::*;
use paseo_protocol::{ConnectedHost, HostDirectory};

#[derive(Default)]
pub(crate) struct HostManagement {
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

impl State {
    /// T08: route through hosts.route when this differs from the connected daemon.
    pub fn settings_target_server_id(&self) -> Option<&str> {
        self.managed_host.as_deref().or_else(|| host_id(self))
    }
}

pub(crate) fn apply_connected_hosts(
    state: &mut State,
    server_id: String,
    result: Result<HostDirectory, String>,
) {
    if host_id(state) != Some(&server_id) || !state.host_supports("connectedHosts") {
        return;
    }
    match result {
        Ok(directory) => {
            state.connected_hosts = directory.hosts;
            if let Some(id) = &state.host_management.removing
                && !state
                    .connected_hosts
                    .iter()
                    .any(|h| &h.registration_id == id)
            {
                state.host_management.removing = None;
            }
            if let Some(id) = &state.managed_host
                && !state
                    .connected_hosts
                    .iter()
                    .any(|h| h.enabled && h.server_id.as_option() == Some(id))
            {
                state.managed_host = None;
            }
        }
        Err(error) => state.host_management.error = Some(error),
    }
}

pub(crate) fn apply_connected_host_change(
    state: &mut State,
    server_id: String,
    result: Result<(), String>,
) {
    if host_id(state) != Some(&server_id) || !state.host_supports("connectedHosts") {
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
    if state.host_management.pending || !state.host_supports("connectedHosts") {
        return;
    }
    let Some(id) = host_id(state) else {
        return;
    };
    let sent = send_host_command(state, command(id.to_owned()));
    state.host_management.pending = sent;
    state.host_management.error = (!sent).then(|| "ホストが利用できません".into());
}

pub(crate) fn open_add_host(state: &mut State) {
    if !state.host_management.pending {
        state.host_management = HostManagement {
            adding: true,
            ..Default::default()
        };
    }
}

pub(crate) fn submit_connected_host(state: &mut State) {
    let form = &state.host_management;
    let connection = form.connection.text.trim().to_owned();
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
