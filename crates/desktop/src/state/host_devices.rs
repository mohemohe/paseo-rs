use super::host_access::{AccessSnapshot, HostAccess};
use super::*;
use paseo_protocol::{
    AccessInvitationCreateResponsePayload, DaemonGetPairingOfferResponsePayload,
    DaemonSessionSummary, DaemonTailscaleSetResponsePayload, ExtraListener, TailscaleStatus,
};

#[derive(Default)]
#[doc(hidden)]
pub struct HostDevices {
    pub tailscale: Option<TailscaleStatus>,
    pub extra_listeners: Vec<ExtraListener>,
    /// The main addresses of the host, separated by commas.
    pub listen: Option<String>,
    pub clients: Vec<DaemonSessionSummary>,
    /// The host has listed its sessions at least once.
    pub clients_known: bool,
    pub access: HostAccess,
    /// The host reports changes while the page is shown.
    pub watching: bool,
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

/// Where a host listens.
#[derive(Clone, Debug, PartialEq)]
pub struct HostReach {
    pub tailscale: TailscaleStatus,
    pub extra_listeners: Vec<ExtraListener>,
    pub listen: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DevicePart {
    Status(Result<HostReach, String>),
    Access(Result<AccessSnapshot, String>),
    AccessChanged(Result<(), String>),
    Profile(ProfileSaved),
    Invited {
        request_id: String,
        result: Result<Box<AccessInvitationCreateResponsePayload>, String>,
    },
    Clients(Result<Vec<DaemonSessionSummary>, String>),
    Pairing(Result<Option<DaemonGetPairingOfferResponsePayload>, String>),
    Changed(bool, Result<DaemonTailscaleSetResponsePayload, String>),
    /// The host no longer reports changes.
    Unwatched,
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
        devices.watching = sent;
        devices.status_error = error.clone();
        devices.clients_error = error.clone();
        devices.pairing_error = error.clone();
        devices.access.error = error;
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
                let reach = result.ok();
                devices.tailscale = reach.as_ref().map(|reach| reach.tailscale.clone());
                devices.listen = reach.as_ref().and_then(|reach| reach.listen.clone());
                devices.extra_listeners =
                    reach.map(|reach| reach.extra_listeners).unwrap_or_default();
            }
            DevicePart::Access(result) => {
                devices.access.error = result.as_ref().err().cloned();
                if let Ok(snapshot) = result {
                    devices.access.snapshot = Some(snapshot);
                }
            }
            DevicePart::AccessChanged(result) => self.apply_access_change(result),
            DevicePart::Profile(saved) => self.apply_profile(saved),
            DevicePart::Unwatched => devices.watching = false,
            DevicePart::Invited { request_id, result } => {
                self.apply_invitation(&request_id, result.map(|created| *created));
            }
            DevicePart::Clients(result) => {
                devices.clients_error = result.as_ref().err().cloned();
                devices.clients_known = result.is_ok();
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
        self.remote_settings.devices.note_invite_way();
    }
}
