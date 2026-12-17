//! Host device RPCs share one short-lived session so the list includes only
//! one additional current session. Publish each result as soon as it arrives.
use super::*;
use crate::state::DevicePart;
use paseo_client::ClientError;
use paseo_protocol::{
    DaemonGetPairingOfferResponsePayload, DaemonGetStatusResponsePayload, ExtraListener,
    TailscaleStatus,
};

fn event(server_id: &str, part: DevicePart) -> BridgeEvent {
    BridgeEvent::HostDevices {
        server_id: server_id.to_owned(),
        part,
    }
}

pub(super) fn failed(
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    server_id: String,
    message: String,
) -> BridgeEvent {
    emit(
        events,
        waker,
        event(&server_id, DevicePart::Status(Err(message.clone()))),
    );
    emit(
        events,
        waker,
        event(&server_id, DevicePart::Clients(Err(message.clone()))),
    );
    event(&server_id, DevicePart::Pairing(Err(message)))
}

fn listeners(
    status: DaemonGetStatusResponsePayload,
) -> Result<(TailscaleStatus, Vec<ExtraListener>), String> {
    let tailscale = serde_json::from_value(status.tailscale.unwrap_or_default())
        .map_err(|error| error.to_string())?;
    let extras = status
        .extra_listeners
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    Ok((tailscale, extras))
}

async fn pairing(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Option<DaemonGetPairingOfferResponsePayload>, String> {
    match client.daemon_pairing_offer().await {
        Ok(offer) => Ok(Some(offer)),
        Err(ClientError::Rpc {
            code: Some(code), ..
        }) if code == "mvp_unsupported" => Ok(None),
        Err(error) => Err(connected_host_error(lang.get(), error)),
    }
}

pub(super) async fn fetch(
    connector: &ComposerConnector,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    server_id: String,
) -> BridgeEvent {
    let mut client = match host_client(connector, &server_id).await {
        Ok(client) => client,
        Err(message) => return failed(events, waker, server_id, message),
    };
    let info = client.server_info();
    let supported = info
        .features
        .as_ref()
        .and_then(|f| f.daemon_password_management)
        == Some(true);
    emit(
        events,
        waker,
        BridgeEvent::HostPasswordStatus {
            server_id: server_id.clone(),
            configured: supported.then_some(info.password_configured.unwrap_or(false)),
            managed_by_env: info.password_managed_by_env.unwrap_or(false),
        },
    );
    let status = host_settings::status(&connector.lang, &mut client).await;
    emit(
        events,
        waker,
        event(&server_id, DevicePart::Status(status.and_then(listeners))),
    );

    let sessions = client
        .list_daemon_clients(false)
        .await
        .map(|response| response.sessions)
        .map_err(|e| connected_host_error(connector.lang.get(), e));
    emit(
        events,
        waker,
        event(&server_id, DevicePart::Clients(sessions)),
    );

    let pairing = pairing(&connector.lang, &mut client).await;
    client.completed();
    event(&server_id, DevicePart::Pairing(pairing))
}

pub(super) async fn set_tailscale(
    connector: &ComposerConnector,
    server_id: String,
    enabled: bool,
    confirmed: Option<bool>,
) -> BridgeEvent {
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let result = client
            .daemon_tailscale_set(enabled, confirmed)
            .await
            .map_err(|e| connected_host_error(connector.lang.get(), e));
        client.completed();
        result
    }
    .await;
    event(&server_id, DevicePart::Changed(enabled, result))
}

pub(super) async fn set_password(
    connector: &ComposerConnector,
    server_id: String,
    password: Option<String>,
    current_password: Option<String>,
) -> BridgeEvent {
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let local_auth = client.server_info().local_credential_auth == Some(true);
        let result = client
            .set_daemon_password(password.clone(), current_password)
            .await
            .map(|response| {
                (
                    response.password_configured,
                    response.disconnected_session_count,
                )
            })
            .map_err(|e| connected_host_error(connector.lang.get(), e));
        client.completed();
        sync_password(
            &connector.identity,
            &connector.manager_id,
            &server_id,
            local_auth,
            password,
            &result,
        );
        result
    }
    .await;
    BridgeEvent::HostDaemonPassword { server_id, result }
}

// Routed sessions authenticate only their carrier with the manager identity.
fn sync_password(
    identity: &ManagerIdentity,
    manager_id: &str,
    server_id: &str,
    local_auth: bool,
    password: Option<String>,
    result: &Result<(bool, u64), String>,
) {
    if server_id != manager_id || result.is_err() {
        return;
    }
    let mut identity = identity.0.lock().expect("manager identity");
    // The daemon can advertise local auth even when a password took precedence.
    if identity.password.is_some() || !local_auth {
        identity.password = password;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> ManagerIdentity {
        ManagerIdentity::new(identity_with_password(Some("old".into())))
    }

    #[test]
    fn t5_password_reaches_existing_and_future_windows() {
        let store = ManagerIdentities::default();
        let open = || {
            ManagerIdentity::for_window(&store, Path::new("home"), "endpoint", || {
                identity_with_password(Some("old".into()))
            })
        };
        let first = open();
        let second = open();
        sync_password(&first, "a", "a", true, Some("new".into()), &Ok((true, 1)));
        assert_eq!(second.snapshot().password.as_deref(), Some("new"));
        assert_eq!(open().snapshot().password.as_deref(), Some("new"));
        sync_password(&second, "a", "a", true, None, &Ok((false, 0)));
        assert_eq!(first.snapshot().password, None);
        assert_eq!(open().snapshot().password, None);
    }

    #[test]
    fn t5_password_is_scoped_to_home_and_resolved_endpoint() {
        let store = ManagerIdentities::default();
        let open = |home: &str, endpoint: &str| {
            ManagerIdentity::for_window(&store, Path::new(home), endpoint, || {
                identity_with_password(Some("old".into()))
            })
        };
        let first = open("home-a", "one");
        sync_password(&first, "a", "a", true, Some("new".into()), &Ok((true, 1)));
        for other in [open("home-b", "one"), open("home-a", "two")] {
            assert_eq!(other.snapshot().password.as_deref(), Some("old"));
        }
    }

    #[test]
    fn change_reaches_existing_connector_clones() {
        let manager = manager();
        let connector = manager.clone();
        sync_password(
            &connector,
            "a",
            "a",
            true,
            Some("new".into()),
            &Ok((true, 1)),
        );
        assert_eq!(manager.snapshot().password.as_deref(), Some("new"));
    }

    #[test]
    fn removal_clears_reconnect_password() {
        let manager = manager();
        sync_password(&manager.clone(), "a", "a", true, None, &Ok((false, 0)));
        assert_eq!(manager.snapshot().password, None);
    }

    #[test]
    fn failure_preserves_password() {
        let manager = manager();
        sync_password(&manager, "a", "a", true, None, &Err("rejected".into()));
        assert_eq!(manager.snapshot().password.as_deref(), Some("old"));
    }

    #[test]
    fn routed_change_preserves_manager_password() {
        let manager = manager();
        sync_password(
            &manager,
            "a",
            "b",
            false,
            Some("remote".into()),
            &Ok((true, 0)),
        );
        assert_eq!(manager.snapshot().password.as_deref(), Some("old"));
    }
}
