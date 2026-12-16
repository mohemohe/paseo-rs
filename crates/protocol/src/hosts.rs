//! Connected host management and multiplexed route frames.

use std::collections::BTreeMap;

use crate::{
    DaemonPermission, OptionalNullable, RequiredNullable,
    binary_frames::MAX_WEBSOCKET_MESSAGE_BYTES, json::deserialize_optional_nonnull as opt,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

pub type HostMetadata = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostStatus {
    Connecting,
    Online,
    Offline,
    Error,
    Disabled,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostSource {
    pub id: String,
    pub key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostErrorInfo {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedHost {
    pub registration_id: String,
    pub server_id: RequiredNullable<String>,
    pub label: RequiredNullable<String>,
    pub source: HostSource,
    #[serde(deserialize_with = "metadata")]
    pub metadata: HostMetadata,
    pub enabled: bool,
    pub status: HostStatus,
    pub target_description: String,
    pub last_online_at: RequiredNullable<String>,
    pub next_retry_at: RequiredNullable<String>,
    pub error: RequiredNullable<HostErrorInfo>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub version: OptionalNullable<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub permissions: Option<Vec<DaemonPermission>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub connected_at: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostDirectorySelf {
    pub server_id: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostDirectory {
    #[serde(rename = "self")]
    pub self_host: HostDirectorySelf,
    pub hosts: Vec<ConnectedHost>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsAddInput {
    #[serde(deserialize_with = "bounded::<_, 1, 16384>")]
    pub connection: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_bounded::<_, 0, 256>"
    )]
    pub label: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_metadata"
    )]
    pub metadata: Option<HostMetadata>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_bounded::<_, 1, 256>"
    )]
    pub source_key: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsUpdatePatch {
    #[serde(
        default,
        skip_serializing_if = "OptionalNullable::is_missing",
        deserialize_with = "patch_label"
    )]
    pub label: OptionalNullable<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_metadata"
    )]
    pub metadata: Option<HostMetadata>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_bounded::<_, 1, 16384>"
    )]
    pub connection: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub replace_identity: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsListRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub observe: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsListResponsePayload {
    pub request_id: String,
    pub directory: HostDirectory,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsChangedPayload {
    pub subscription_id: String,
    pub directory: HostDirectory,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsAddRequestPayload {
    pub request_id: String,
    pub input: HostsAddInput,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsAddResponsePayload {
    pub request_id: String,
    pub host: ConnectedHost,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsUpdateRequestPayload {
    pub request_id: String,
    pub registration_id: String,
    pub patch: HostsUpdatePatch,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsUpdateResponsePayload {
    pub request_id: String,
    pub host: ConnectedHost,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRemoveRequestPayload {
    pub request_id: String,
    pub registration_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRemoveResponsePayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRouteOpenRequestPayload {
    pub request_id: String,
    pub server_id: String,
    #[serde(deserialize_with = "bounded::<_, 1, 256>")]
    pub scope_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRouteOpenResponsePayload {
    pub request_id: String,
    pub route_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsLinkOpenRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "bounded::<_, 1, 256>")]
    pub channel_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub flow_control: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsLinkOpenResponsePayload {
    pub request_id: String,
    pub route_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub flow_control: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRouteFrameRequestPayload {
    pub route_id: String,
    #[serde(deserialize_with = "bounded::<_, 0, MAX_WEBSOCKET_MESSAGE_BYTES>")]
    pub data: String,
    #[serde(deserialize_with = "literal_false", serialize_with = "serialize_false")]
    pub binary: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRouteFramePayload {
    pub subscription_id: String,
    pub data: String,
    #[serde(deserialize_with = "literal_false", serialize_with = "serialize_false")]
    pub binary: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRouteCloseRequestPayload {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub route_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt"
    )]
    pub scope_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsRouteClosedPayload {
    pub subscription_id: String,
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostsLinkAckRequestPayload {
    pub route_id: String,
    #[serde(deserialize_with = "positive_sequence")]
    pub sequence: u64,
}

// Zod string lengths count UTF-16 code units. Binary headers count UTF-8 bytes.
fn bounded<'de, D: Deserializer<'de>, const MIN: usize, const MAX: usize>(
    d: D,
) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    if !(MIN..=MAX).contains(&value.encode_utf16().count()) {
        return Err(D::Error::custom("invalid host field length"));
    }
    Ok(value)
}

fn optional_bounded<'de, D: Deserializer<'de>, const MIN: usize, const MAX: usize>(
    d: D,
) -> Result<Option<String>, D::Error> {
    bounded::<D, MIN, MAX>(d).map(Some)
}

fn patch_label<'de, D: Deserializer<'de>>(d: D) -> Result<OptionalNullable<String>, D::Error> {
    let label = OptionalNullable::<String>::deserialize(d)?;
    if label
        .as_value()
        .is_some_and(|s| s.encode_utf16().count() > 256)
    {
        return Err(D::Error::custom("host label too long"));
    }
    Ok(label)
}

fn metadata<'de, D: Deserializer<'de>>(d: D) -> Result<HostMetadata, D::Error> {
    let map = HostMetadata::deserialize(d)?;
    if map
        .iter()
        .any(|(k, v)| k.encode_utf16().count() > 256 || v.encode_utf16().count() > 4096)
    {
        return Err(D::Error::custom("host metadata key or value too long"));
    }
    Ok(map)
}

fn optional_metadata<'de, D: Deserializer<'de>>(d: D) -> Result<Option<HostMetadata>, D::Error> {
    metadata(d).map(Some)
}

fn positive_sequence<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    crate::PositiveU64::deserialize(d).map(|sequence| sequence.0)
}

fn literal_false<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    if bool::deserialize(d)? {
        return Err(D::Error::custom("binary host data requires a binary frame"));
    }
    Ok(false)
}

fn serialize_false<S: Serializer>(binary: &bool, s: S) -> Result<S::Ok, S::Error> {
    if *binary {
        return Err(serde::ser::Error::custom(
            "binary host data requires a binary frame",
        ));
    }
    s.serialize_bool(false)
}

const HOST_ROUTE_OPCODE: u8 = 0x30;
const MAX_HOST_ROUTE_ID_BYTES: usize = 256;
const MAX_ROUTED_PAYLOAD_BYTES: usize = MAX_WEBSOCKET_MESSAGE_BYTES - (3 + MAX_HOST_ROUTE_ID_BYTES);

pub fn encode_host_route_frame(route_id: &str, payload: &[u8]) -> Option<Vec<u8>> {
    if !(1..=MAX_HOST_ROUTE_ID_BYTES).contains(&route_id.len())
        || payload.len() > MAX_ROUTED_PAYLOAD_BYTES
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(3 + route_id.len() + payload.len());
    bytes.push(HOST_ROUTE_OPCODE);
    bytes.extend_from_slice(&(route_id.len() as u16).to_be_bytes());
    bytes.extend_from_slice(route_id.as_bytes());
    bytes.extend_from_slice(payload);
    Some(bytes)
}

pub fn decode_host_route_frame(bytes: &[u8]) -> Option<(String, &[u8])> {
    let [HOST_ROUTE_OPCODE, hi, lo, body @ ..] = bytes else {
        return None;
    };
    let len = usize::from(u16::from_be_bytes([*hi, *lo]));
    if !(1..=MAX_HOST_ROUTE_ID_BYTES).contains(&len) {
        return None;
    }
    let (id, payload) = body.split_at_checked(len)?;
    if payload.len() > MAX_ROUTED_PAYLOAD_BYTES {
        return None;
    }
    Some((std::str::from_utf8(id).ok()?.to_owned(), payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WSInboundMessage, decode_ws_inbound, decode_ws_outbound, request_id};
    use serde_json::json;

    #[test]
    fn hello_routing_fields_are_optional() {
        for wire in [
            json!({"type":"hello","clientId":"c","clientType":"cli","protocolVersion":1}),
            json!({"type":"hello","clientId":"link","clientType":"cli","protocolVersion":1,"hostLink":true}),
            json!({"type":"hello","clientId":"route","clientType":"cli","protocolVersion":1,"routed":true,"producer":{"serverId":"s","sourceId":"owner"}}),
        ] {
            let decoded = decode_ws_inbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn requests_round_trip() {
        for message in [
            json!({"type":"hosts.list.request","requestId":"r"}),
            json!({"type":"hosts.list.request","requestId":"r","observe":true}),
            json!({"type":"hosts.add.request","requestId":"r","input":{"connection":"localhost:80"}}),
            json!({"type":"hosts.add.request","requestId":"r","input":{"connection":"localhost:80","label":"test","metadata":{"a":"b"},"sourceKey":"k"}}),
            json!({"type":"hosts.update.request","requestId":"r","registrationId":"h","patch":{"label":null,"metadata":{},"enabled":true,"connection":"localhost:81","replaceIdentity":true}}),
            json!({"type":"hosts.update.request","requestId":"r","registrationId":"h","patch":{}}),
            json!({"type":"hosts.remove.request","requestId":"r","registrationId":"h"}),
            json!({"type":"hosts.route.open.request","requestId":"r","serverId":"s","scopeId":"a"}),
            json!({"type":"hosts.link.open.request","requestId":"r","channelId":"c","flowControl":true}),
            json!({"type":"hosts.route.frame.request","routeId":"t","data":"{}","binary":false}),
            json!({"type":"hosts.route.close.request","routeId":"t"}),
            json!({"type":"hosts.link.ack.request","routeId":"t","sequence":1}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_inbound(&wire.to_string()).unwrap();
            let WSInboundMessage::Session { message: request } = &decoded else {
                panic!("expected session")
            };
            assert_eq!(request_id(request), message["requestId"].as_str());
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn responses_and_events_round_trip() {
        let host = json!({"registrationId":"h","serverId":null,"label":null,"source":{"id":"s","key":"k"},"metadata":{},"enabled":true,"status":"connecting","targetDescription":"localhost","lastOnlineAt":null,"nextRetryAt":null,"error":null});
        let directory = json!({"self":{"serverId":"s","label":"local"},"hosts":[host]});
        let mut online = host.clone();
        online["version"] = json!(null);
        online["connectedAt"] = json!("2026-12-16T00:00:00Z");
        online["permissions"] = json!(["daemon.read"]);
        online["status"] = json!("online");
        for message in [
            json!({"type":"hosts.list.response","payload":{"requestId":"r","directory":directory,"subscriptionId":"a"}}),
            json!({"type":"hosts.changed","payload":{"subscriptionId":"a","directory":directory}}),
            json!({"type":"hosts.add.response","payload":{"requestId":"r","host":host}}),
            json!({"type":"hosts.update.response","payload":{"requestId":"r","host":online}}),
            json!({"type":"hosts.remove.response","payload":{"requestId":"r"}}),
            json!({"type":"hosts.route.open.response","payload":{"requestId":"r","routeId":"t"}}),
            json!({"type":"hosts.link.open.response","payload":{"requestId":"r","routeId":"t","flowControl":true}}),
            json!({"type":"hosts.route.frame","payload":{"subscriptionId":"t","data":"{}","binary":false}}),
            json!({"type":"hosts.route.closed","payload":{"subscriptionId":"t","code":"host_offline","message":"Disconnected"}}),
        ] {
            let wire = json!({"type":"session","message":message});
            let decoded = decode_ws_outbound(&wire.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn rejects_invalid_host_fields() {
        for message in [
            json!({"type":"hosts.list.request","requestId":"r","observe":null}),
            json!({"type":"hosts.add.request","requestId":"r","input":{"connection":""}}),
            json!({"type":"hosts.update.request","requestId":"r","registrationId":"h","patch":{"label":"😀".repeat(129)}}),
            json!({"type":"hosts.route.frame.request","routeId":"t","data":"{}","binary":true}),
            json!({"type":"hosts.link.ack.request","routeId":"t","sequence":0}),
        ] {
            let wire = json!({"type":"session","message":message});
            assert!(decode_ws_inbound(&wire.to_string()).is_err());
        }
    }

    #[test]
    fn host_route_binary_frames() {
        let frame = encode_host_route_frame("é", &[0, 255]).unwrap();
        assert_eq!(frame, [0x30, 0, 2, 0xc3, 0xa9, 0, 255]);
        assert_eq!(
            decode_host_route_frame(&frame),
            Some(("é".to_owned(), &frame[5..]))
        );
        let id = "é".repeat(128);
        let frame = encode_host_route_frame(&id, &[]).unwrap();
        assert_eq!(decode_host_route_frame(&frame), Some((id, &[][..])));
        assert!(encode_host_route_frame("", &[]).is_none());
        assert!(encode_host_route_frame(&"x".repeat(257), &[]).is_none());
        for bytes in [
            &[0x30, 0][..],
            &[0x30, 0, 0],
            &[0x30, 0, 2, 65],
            &[0x31, 0, 1, 65],
            &[0x30, 0, 1, 255],
            &[0x30, 1, 1, 65],
        ] {
            assert_eq!(decode_host_route_frame(bytes), None);
        }
    }
}
