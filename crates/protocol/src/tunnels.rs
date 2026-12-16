//! Tunnel providers, exposures, workspace script tunnels and network handshakes.

use crate::{
    RequiredNullable, WorkspaceScriptOperationPayload, json::deserialize_optional_nonnull as opt,
};
use serde::{Deserialize, Deserializer, Serialize, de::Error};

fn nonempty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    if value.is_empty() {
        return Err(D::Error::custom("expected a nonempty string"));
    }
    Ok(value)
}

fn short_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    if value.encode_utf16().count() > 256 {
        return Err(D::Error::custom("string exceeds 256 UTF-16 code units"));
    }
    Ok(value)
}

fn identifier<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = short_string(d)?;
    if value.is_empty() {
        return Err(D::Error::custom("expected a nonempty identifier"));
    }
    Ok(value)
}

fn optional_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    identifier(d).map(Some)
}

fn optional_short_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    short_string(d).map(Some)
}

fn port<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    std::num::NonZeroU16::deserialize(d).map(std::num::NonZeroU16::get)
}

fn optional_true<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    if bool::deserialize(d)? {
        Ok(Some(true))
    } else {
        Err(D::Error::custom("mainIsSocket must be true if present"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "status",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum TunnelAvailability {
    Available {
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        detail: Option<String>,
    },
    Unavailable {
        reason: String,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        install_url: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        fix_hint: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TunnelState {
    Connecting,
    Ready,
    Reconnecting,
    Error,
    Closed,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TunnelStability {
    Ephemeral,
    Stable,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelProviderInfo {
    pub id: String,
    pub plugin_id: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub docs_url: Option<String>,
    pub availability: TunnelAvailability,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelTarget {
    pub host: String,
    #[serde(deserialize_with = "port")]
    pub port: u16,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub slug: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposure {
    pub id: String,
    pub provider_id: String,
    pub target: TunnelTarget,
    pub state: TunnelState,
    pub url: RequiredNullable<String>,
    pub stability: RequiredNullable<TunnelStability>,
    pub detail: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScriptTunnel {
    pub exposure_id: String,
    pub provider_id: String,
    pub state: TunnelState,
    pub url: RequiredNullable<String>,
    pub stability: RequiredNullable<TunnelStability>,
    pub detail: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelProvidersListRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelProvidersListResponsePayload {
    pub request_id: String,
    pub providers: Vec<TunnelProviderInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposuresListRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub observe: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposuresListResponsePayload {
    pub request_id: String,
    pub exposures: Vec<TunnelExposure>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposureChangedPayload {
    pub subscription_id: String,
    pub exposure: TunnelExposure,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposureOpenRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "identifier")]
    pub provider_id: String,
    #[serde(deserialize_with = "identifier")]
    pub host: String,
    #[serde(deserialize_with = "port")]
    pub port: u16,
    #[serde(
        default,
        deserialize_with = "optional_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_short_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_short_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub slug: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposureOpenResponsePayload {
    pub request_id: String,
    pub exposure: TunnelExposure,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposureCloseRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "identifier")]
    pub exposure_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TunnelExposureCloseResponsePayload {
    pub request_id: String,
    pub exposure_id: String,
    pub closed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScriptTunnelOpenRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
    pub script_name: String,
    #[serde(deserialize_with = "identifier")]
    pub provider_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScriptTunnelCloseRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
    pub script_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkTunnelCreateTicketRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkTunnelCreateTicketResponsePayload {
    pub request_id: String,
    #[serde(deserialize_with = "nonempty")]
    pub ticket: String,
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonTailscaleSetRequestPayload {
    pub request_id: String,
    pub enabled: bool,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub confirmed: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonTailscaleSetResponsePayload {
    pub request_id: String,
    pub confirmation_required: bool,
    pub tailscale: TailscaleStatus,
    pub extra_listeners: Vec<ExtraListener>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TailscaleState {
    Unavailable,
    Off,
    Waiting,
    On,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TailscaleLockedBy {
    Main,
    Launch,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleStatus {
    pub ip: RequiredNullable<String>,
    pub address: RequiredNullable<String>,
    pub state: TailscaleState,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub locked_by: Option<TailscaleLockedBy>,
    #[serde(
        default,
        deserialize_with = "optional_true",
        skip_serializing_if = "Option::is_none"
    )]
    pub main_is_socket: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub disconnects_current_connection: Option<bool>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ExtraListenerState {
    Waiting,
    Listening,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtraListener {
    pub address: String,
    pub state: ExtraListenerState,
}

pub type WorkspaceScriptTunnelResponsePayload = WorkspaceScriptOperationPayload;

/// Dedicated socket handshake, decoded separately from ordinary session traffic.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum TunnelMessage {
    #[serde(rename = "tunnel_hello")]
    Hello {
        #[serde(deserialize_with = "nonempty")]
        ticket: String,
    },
    #[serde(rename = "tunnel_ready")]
    Ready {
        max_frame_payload_bytes: std::num::NonZeroU64,
        initial_stream_window_bytes: std::num::NonZeroU64,
        initial_connection_window_bytes: std::num::NonZeroU64,
    },
    #[serde(rename = "tunnel_error")]
    Error {
        #[serde(deserialize_with = "nonempty")]
        code: String,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_ws_inbound, decode_ws_outbound};
    use serde_json::json;

    #[test]
    fn tunnel_requests() {
        for message in [
            json!({"type":"tunnel.providers.list.request","requestId":"r"}),
            json!({"type":"tunnel.exposures.list.request","requestId":"r"}),
            json!({"type":"tunnel.exposures.list.request","requestId":"r","observe":true}),
            json!({"type":"tunnel.exposure.open.request","requestId":"r","providerId":"p","host":"localhost","port":8080}),
            json!({"type":"tunnel.exposure.open.request","requestId":"r","providerId":"p","host":"localhost","port":8080,"id":"e","label":"Web","slug":"web"}),
            json!({"type":"tunnel.exposure.close.request","requestId":"r","exposureId":"e"}),
            json!({"type":"workspace.script.tunnel.open.request","requestId":"r","workspaceId":"w","scriptName":"web","providerId":"p"}),
            json!({"type":"workspace.script.tunnel.close.request","requestId":"r","workspaceId":"w","scriptName":"web"}),
            json!({"type":"network.tunnel.create_ticket.request","requestId":"r"}),
            json!({"type":"daemon.tailscale.set.request","requestId":"r","enabled":true}),
            json!({"type":"daemon.tailscale.set.request","requestId":"r","enabled":false,"confirmed":true}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_inbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn tunnel_responses_and_events() {
        let exposure = json!({
            "id":"e","providerId":"p","target":{"host":"localhost","port":8080},
            "state":"connecting","url":null,"stability":null,"detail":null,"error":null,
            "createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"
        });
        for message in [
            json!({"type":"tunnel.providers.list.response","payload":{"requestId":"r","providers":[
                {"id":"p","pluginId":"plugin","label":"Provider","availability":{"status":"available"}},
                {"id":"q","pluginId":"other","label":"Other","availability":{"status":"unavailable","reason":"missing","installUrl":"https://example.org","fixHint":"Install"}}
            ]}}),
            json!({"type":"tunnel.exposures.list.response","payload":{"requestId":"r","exposures":[exposure],"subscriptionId":"s"}}),
            json!({"type":"tunnel.exposure.changed","payload":{"subscriptionId":"s","exposure":exposure}}),
            json!({"type":"tunnel.exposure.open.response","payload":{"requestId":"r","exposure":exposure}}),
            json!({"type":"tunnel.exposure.close.response","payload":{"requestId":"r","exposureId":"e","closed":true}}),
            json!({"type":"workspace.script.tunnel.open.response","payload":{"requestId":"r","workspaceId":"w","scriptName":"web","script":null,"error":"Failed to open tunnel"}}),
            json!({"type":"workspace.script.tunnel.close.response","payload":{"requestId":"r","workspaceId":"w","scripts":[],"error":null}}),
            json!({"type":"network.tunnel.create_ticket.response","payload":{"requestId":"r","ticket":"ticket","expiresAtMs":1767225600000_i64}}),
            json!({"type":"daemon.tailscale.set.response","payload":{"requestId":"r","confirmationRequired":false,
                "tailscale":{"ip":null,"address":null,"state":"unavailable","lockedBy":"main","mainIsSocket":true},
                "extraListeners":[{"address":"localhost:8080","state":"waiting"}]}}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_outbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn handshake_and_script_tunnel() {
        for wire in [
            json!({"type":"tunnel_hello","ticket":"t"}),
            json!({"type":"tunnel_ready","maxFramePayloadBytes":65536,"initialStreamWindowBytes":524288,"initialConnectionWindowBytes":4194304}),
            json!({"type":"tunnel_error","code":"invalid_ticket","message":"Invalid ticket"}),
        ] {
            let decoded: TunnelMessage = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
        let script = json!({"exposureId":"e","providerId":"p","state":"ready","url":"https://example.org","stability":"ephemeral","detail":null,"error":null});
        let decoded: ScriptTunnel = serde_json::from_value(script.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), script);
    }

    #[test]
    fn rejects_invalid_exposure_fields() {
        for (key, value) in [
            ("port", json!(0)),
            ("id", json!("")),
            ("host", json!("x".repeat(257))),
            ("label", json!(null)),
        ] {
            let mut wire = json!({"requestId":"r","providerId":"p","host":"localhost","port":8080});
            wire[key] = value;
            assert!(serde_json::from_value::<TunnelExposureOpenRequestPayload>(wire).is_err());
        }
    }
}
