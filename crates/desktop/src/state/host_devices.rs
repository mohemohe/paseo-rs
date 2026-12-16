use super::*;
use paseo_protocol::{
    DaemonGetPairingOfferResponsePayload, DaemonSessionSummary, DaemonTailscaleSetResponsePayload,
    ExtraListener, TailscaleStatus,
};

#[derive(Default)]
#[doc(hidden)]
pub struct HostDevices {
    pub tailscale: Option<TailscaleStatus>,
    pub extra_listeners: Vec<ExtraListener>,
    pub clients: Vec<DaemonSessionSummary>,
    pub pairing: Option<DaemonGetPairingOfferResponsePayload>,
    pub unsupported: bool,
    pub status_error: Option<String>,
    pub clients_error: Option<String>,
    pub pairing_error: Option<String>,
    pub change_error: Option<String>,
    pub confirm: Option<bool>,
    pub saving: bool,
    pub relay_pending: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DevicePart {
    Status(Result<(TailscaleStatus, Vec<ExtraListener>), String>),
    Clients(Result<Vec<DaemonSessionSummary>, String>),
    Pairing(Result<Option<DaemonGetPairingOfferResponsePayload>, String>),
    Changed(bool, Result<DaemonTailscaleSetResponsePayload, String>),
}

impl State {
    pub(crate) fn fetch_host_devices(&mut self) {
        let sent = self.settings_online()
            && self.settings_target_server_id().is_some_and(|id| {
                send_host_command(
                    self,
                    BridgeCommand::FetchHostDevices {
                        server_id: id.to_owned(),
                    },
                )
            });
        let error = (!sent)
            .then(|| crate::i18n::tr(self.settings.lang(), "ホストが利用できません").to_owned());
        let devices = &mut self.remote_settings.devices;
        devices.status_error = error.clone();
        devices.clients_error = error.clone();
        devices.pairing_error = error;
        devices.pairing = None;
        devices.unsupported = false;
    }

    pub(crate) fn set_host_tailscale(&mut self, enabled: bool, confirmed: Option<bool>) {
        if self.remote_settings.devices.saving {
            return;
        }
        let sent = self.settings_online()
            && self.settings_target_server_id().is_some_and(|id| {
                send_host_command(
                    self,
                    BridgeCommand::SetHostTailscale {
                        server_id: id.to_owned(),
                        enabled,
                        confirmed,
                    },
                )
            });
        let devices = &mut self.remote_settings.devices;
        devices.confirm = None;
        devices.saving = sent;
        devices.change_error = (!sent)
            .then(|| crate::i18n::tr(self.settings.lang(), "ホストが利用できません").to_owned());
    }

    pub(crate) fn apply_device_part(&mut self, server_id: String, part: DevicePart) {
        if self.settings_target_server_id() != Some(&server_id) {
            return;
        }
        let devices = &mut self.remote_settings.devices;
        match part {
            DevicePart::Status(result) => {
                devices.status_error = result.as_ref().err().cloned();
                let (status, listeners) = result.ok().unzip();
                devices.tailscale = status;
                devices.extra_listeners = listeners.unwrap_or_default();
            }
            DevicePart::Clients(result) => {
                devices.clients_error = result.as_ref().err().cloned();
                devices.clients = result.unwrap_or_default();
            }
            DevicePart::Pairing(result) => {
                devices.unsupported = matches!(result, Ok(None));
                devices.pairing_error = result.as_ref().err().cloned();
                devices.pairing = result.ok().flatten();
            }
            DevicePart::Changed(enabled, result) => {
                devices.saving = false;
                match result {
                    Err(error) => devices.change_error = Some(error),
                    Ok(response) if response.confirmation_required => {
                        devices.confirm = Some(enabled);
                    }
                    Ok(response) => {
                        devices.tailscale = Some(response.tailscale);
                        devices.extra_listeners = response.extra_listeners;
                        self.fetch_host_devices();
                    }
                }
            }
        }
    }
}
