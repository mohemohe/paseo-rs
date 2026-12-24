//! The relationship of a daemon with a Paseo Hub (upstream `hub.management.daemon.*`).
use serde::{Deserialize, Serialize};

use crate::DaemonPermission;
use crate::json::RequiredNullable;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubConnectRequest {
    pub request_id: String,
    pub hub_url: String,
    /// Enrolls this daemon once.
    pub token: String,
    #[serde(default)]
    pub permissions: Vec<DaemonPermission>,
}

impl std::fmt::Debug for HubConnectRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubConnectRequest")
            .field("request_id", &self.request_id)
            .field("hub_url", &self.hub_url)
            .field("permissions", &self.permissions)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubGetStatusRequest {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubDisconnectRequest {
    pub request_id: String,
    /// Leaves the Hub without telling it.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub force: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubPermissionsUpdateRequest {
    pub request_id: String,
    #[serde(default)]
    pub grant: Vec<DaemonPermission>,
    #[serde(default)]
    pub revoke: Vec<DaemonPermission>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HubConnectionState {
    #[default]
    NotConnected,
    Connecting,
    Connected,
    Reconnecting,
    Disconnecting,
    Revoked,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubRelationshipStatus {
    pub state: HubConnectionState,
    pub daemon_id: RequiredNullable<String>,
    pub hub_origin: RequiredNullable<String>,
    pub permissions: Vec<DaemonPermission>,
    pub connected_at: RequiredNullable<String>,
    pub last_error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubStatusResponsePayload {
    pub request_id: String,
    pub status: HubRelationshipStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubDisconnectResponsePayload {
    pub request_id: String,
    pub status: HubRelationshipStatus,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub warning: Option<String>,
}
