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

    event(
        &server_id,
        DevicePart::Pairing(pairing(&connector.lang, &mut client).await),
    )
}

pub(super) async fn set_tailscale(
    connector: &ComposerConnector,
    server_id: String,
    enabled: bool,
    confirmed: Option<bool>,
) -> BridgeEvent {
    let result = async {
        host_client(connector, &server_id)
            .await?
            .daemon_tailscale_set(enabled, confirmed)
            .await
            .map_err(|e| connected_host_error(connector.lang.get(), e))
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
        let response = host_client(connector, &server_id)
            .await?
            .set_daemon_password(password, current_password)
            .await
            .map_err(|e| connected_host_error(connector.lang.get(), e))?;
        Ok((
            response.password_configured,
            response.disconnected_session_count,
        ))
    }
    .await;
    BridgeEvent::HostDaemonPassword { server_id, result }
}
