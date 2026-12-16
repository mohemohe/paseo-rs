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
        Err(ClientError::Rpc { code: Some(code), .. }) if code == "mvp_unsupported" => Ok(None),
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
