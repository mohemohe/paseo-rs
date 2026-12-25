//! The relationship of a daemon with a Paseo Hub (upstream `hub.management.daemon.*`).
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::DaemonPermission;
use crate::agent::{
    AgentSnapshot, AgentStreamEvent, CreateAgentWorktreeTarget, McpServerConfig, ProviderOptions,
    ToolPolicy,
};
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

/// Runs an agent for a Hub that predates its use of the requests that other clients send
/// (upstream `hub.execution.*`).
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionAgentCreateRequest {
    pub request_id: String,
    /// Another request for the same execution gets the same agent.
    pub execution_id: String,
    pub provider: String,
    pub cwd: String,
    pub prompt: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_option_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub feature_values: Option<BTreeMap<String, Value>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_options: Option<ProviderOptions>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_policy: Option<ToolPolicy>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mcp_servers: Option<BTreeMap<String, McpServerConfig>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree: Option<CreateAgentWorktreeTarget>,
}

impl std::fmt::Debug for HubExecutionAgentCreateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubExecutionAgentCreateRequest")
            .field("request_id", &self.request_id)
            .field("execution_id", &self.execution_id)
            .field("provider", &self.provider)
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionAgentValidateRequest {
    pub request_id: String,
    pub provider: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_option_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_options: Option<ProviderOptions>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HubExecutionControlAction {
    Interrupt,
    /// Archives the workspace of the execution.
    Archive,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionControlRequest {
    pub request_id: String,
    pub execution_id: String,
    pub action: HubExecutionControlAction,
}

/// What is wrong with one field of a request.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HubExecutionIssue {
    /// Keys and indexes.
    pub path: Vec<Value>,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum HubExecutionAgentCreateError {
    ProviderOptionsInvalid {
        provider: String,
        issues: Vec<HubExecutionIssue>,
        message: String,
    },
    /// Older daemons only.
    ToolPolicyUnsupported {
        provider: String,
        message: String,
    },
    CreateFailed {
        message: String,
    },
}

impl HubExecutionAgentCreateError {
    pub fn into_message(self) -> String {
        match self {
            Self::ProviderOptionsInvalid { message, .. }
            | Self::ToolPolicyUnsupported { message, .. }
            | Self::CreateFailed { message } => message,
        }
    }
}

impl From<String> for HubExecutionAgentCreateError {
    fn from(message: String) -> Self {
        Self::CreateFailed { message }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionAgentCreateResponsePayload {
    pub request_id: String,
    pub execution_id: String,
    pub agent_id: RequiredNullable<String>,
    pub agent: RequiredNullable<Box<AgentSnapshot>>,
    pub success: bool,
    /// `true` when the request had a tool policy.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_policy_applied: Option<bool>,
    pub error: RequiredNullable<HubExecutionAgentCreateError>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionAgentValidateResponsePayload {
    pub request_id: String,
    pub valid: bool,
    pub issues: Vec<HubExecutionIssue>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionControlResponsePayload {
    pub request_id: String,
    pub execution_id: String,
    pub action: HubExecutionControlAction,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionAgentUpdatePayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub execution_id: String,
    pub agent_id: String,
    pub agent: Box<AgentSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HubExecutionAgentStreamPayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub execution_id: String,
    pub agent_id: String,
    pub event: AgentStreamEvent,
}
