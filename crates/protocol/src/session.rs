//! Session and WebSocket envelopes plus codec entry points.

use crate::access::*;
use crate::agent::*;
use crate::agent_queue::*;
use crate::authentication::*;
use crate::branch_queries::*;
use crate::browser::*;
use crate::checkout::*;
use crate::events::*;
use crate::forge::CheckoutPrStatusPayload;
use crate::hosts::*;
use crate::hub::*;
use crate::json::{OptionalNullable, RequiredNullable, parse_wire_json};
use crate::mcp_server::*;
use crate::paseo_worktree::*;
use crate::plugin::*;
use crate::project_add::*;
use crate::project_config::*;
use crate::timeline::*;
use crate::tunnels::*;
use crate::usage::*;
use crate::validated::{MaxUtf16String, NonEmptyString, TrimmedNonEmptyString};
use crate::workspace::*;
use crate::workspace_recovery::*;
use crate::workspace_scripts::*;
use crate::workspace_setup::*;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

/// Wire request types for plugin source update RPCs. The daemon accepts the same
/// shapes through `SessionInboundMessage::PluginSourceUpdatePreview/Apply`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum PluginUpdateRequest {
    #[serde(
        rename = "plugin.source.update.preview.request",
        rename_all = "camelCase"
    )]
    Preview {
        request_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        plugin_id: Option<crate::PluginId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<Value>,
    },
    #[serde(
        rename = "plugin.source.update.apply.request",
        rename_all = "camelCase"
    )]
    Apply {
        request_id: String,
        proposals: Vec<Value>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginUpdateResponse<T> {
    pub request_id: String,
    pub plugins: Vec<T>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PluginUpdatePreviewOutcome {
    Update,
    Current,
    InstalledNewer,
    Local,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUpdatePreview {
    pub id: crate::PluginId,
    pub outcome: PluginUpdatePreviewOutcome,
    pub links: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PluginUpdateApplyOutcome {
    Updated,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUpdateApply {
    pub id: crate::PluginId,
    pub outcome: PluginUpdateApplyOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

pub const WS_PROTOCOL_VERSION: i64 = 1;
pub const PLUGIN_REGISTRY_FEATURE: &str = "pluginRegistry";
pub const PLUGIN_REGISTRY_SCORECARDS_FEATURE: &str = "pluginRegistryScorecards";
pub const WORKSPACE_LABELS_FEATURE: &str = "workspaceLabels";
pub const WORKSPACE_MARK_UNREAD_FEATURE: &str = "workspaceMarkUnread";
pub const WORKSPACE_ARCHIVE_LIST_FEATURE: &str = "workspaceArchiveList";
pub const WORKSPACE_ARCHIVE_UNDO_FEATURE: &str = "workspaceArchiveUndo";
pub const WORKSPACE_ARCHIVE_WARNINGS_FEATURE: &str = "workspaceArchiveWarnings";
/// A client with this handles an archive that is refused with warnings.
pub const PROJECTLESS_WORKSPACES_FEATURE: &str = "projectlessWorkspaces";
/// Hosts omit workspaces without a project from clients that do not advertise this.
pub const PROJECTLESS_WORKSPACES_CAPABILITY: &str = "projectless_workspaces";
pub const WORKSPACE_ARCHIVE_WARNINGS_CAPABILITY: &str = "workspace_archive_warnings";
pub const AGENT_FORK_CONTEXT_FEATURE: &str = "agentForkContext";
pub const AGENT_FORK_CONTEXT_CURSOR_FEATURE: &str = "agentForkContextCursor";
pub const AGENT_MESSAGE_QUEUE_FEATURE: &str = "agentMessageQueue";

pub const REWIND_FEATURE: &str = "rewind";
pub const PROVIDER_SWITCHING_FEATURE: &str = "providerSwitching";
pub const TIMELINE_REWIND_OPERATIONS_FEATURE: &str = "timelineRewindOperations";
pub const IMPORT_SESSION_WORKSPACE_TARGET_FEATURE: &str = "importSessionWorkspaceTarget";
pub const IMPORT_SESSION_SEARCH_FEATURE: &str = "importSessionSearch";
pub const PUSH_TOKEN_REVOCATION_FEATURE: &str = "pushTokenRevocation";
pub const PUSH_NOTIFICATION_PREFERENCES_FEATURE: &str = "pushNotificationPreferences";

#[derive(Clone, Copy, Eq, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum AgentRewindMode {
    Conversation,
    Files,
    Both,
}

#[derive(Clone, Copy, Eq, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ClientDeviceType {
    Web,
    Mobile,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum AgentIds {
    One(String),
    Many(Vec<String>),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentRewindResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub ok: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchRecentProviderSessionsOptions {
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
    pub providers: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub since: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<crate::validated::PageLimit>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub query: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchRecentProviderSessionsRequestPayload {
    pub request_id: String,
    #[serde(flatten)]
    pub options: FetchRecentProviderSessionsOptions,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImportAgentOptions {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_handle_id: Option<String>,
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
    pub workspace_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub new_workspace: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub labels: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImportAgentRequestPayload {
    pub request_id: String,
    #[serde(flatten)]
    pub options: ImportAgentOptions,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecentProviderSessionDescriptor {
    pub provider_id: String,
    pub provider_label: String,
    pub provider_handle_id: String,
    pub cwd: String,
    pub title: RequiredNullable<String>,
    pub first_prompt_preview: RequiredNullable<String>,
    pub last_prompt_preview: RequiredNullable<String>,
    pub last_activity_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecentProviderSessionError {
    pub provider: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchRecentProviderSessionsResponsePayload {
    pub request_id: String,
    pub entries: Vec<RecentProviderSessionDescriptor>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub filtered_already_imported_count: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_errors: Option<Vec<RecentProviderSessionError>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClientHeartbeatPayload {
    pub device_type: ClientDeviceType,
    pub focused_agent_id: RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub focused_terminal_id: OptionalNullable<String>,
    pub last_activity_at: String,
    pub app_visible: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub app_visibility_changed_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClearAgentAttentionResponsePayload {
    pub request_id: String,
    pub agent_id: AgentIds,
    pub agents: Vec<AgentSnapshot>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPreferences {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub hide_previews: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub events: Option<NotificationEventsPreferences>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugins: Option<NotificationPluginsPreferences>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEventsPreferences {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_permission: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_error: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_finished: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal_needs_input: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal_finished: Option<bool>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationPluginsPreferences {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub muted: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PushUnregisterResponsePayload {
    pub request_id: String,
}

const MIN_SAFE_INTEGER: i64 = -9_007_199_254_740_991;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

fn safe_integer_error<E: serde::de::Error>() -> E {
    E::custom("expected a JSON safe integer")
}

fn parse_safe_integer<E: serde::de::Error>(number: serde_json::Number) -> Result<i64, E> {
    if let Some(value) = number.as_i64() {
        if (MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
            return Ok(value);
        }
        return Err(safe_integer_error());
    }
    if let Some(value) = number.as_u64() {
        if value <= MAX_SAFE_INTEGER as u64 {
            return Ok(value as i64);
        }
        return Err(safe_integer_error());
    }
    let value = number.as_f64().ok_or_else(safe_integer_error::<E>)?;
    if value.fract().abs().to_bits() == 0
        && value >= MIN_SAFE_INTEGER as f64
        && value <= MAX_SAFE_INTEGER as f64
    {
        Ok(value as i64)
    } else {
        Err(safe_integer_error())
    }
}

fn deserialize_safe_integer<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    parse_safe_integer(serde_json::Number::deserialize(deserializer)?)
}

fn deserialize_optional_safe_integer<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<i64>, D::Error> {
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        Some(number) => parse_safe_integer(number).map(Some),
        None => Err(serde::de::Error::custom("expected a non-null value")),
    }
}

pub(crate) fn deserialize_optional_nonnegative_js_safe_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        Some(number) => crate::json::nonnegative_js_safe_u64(&number)
            .map(Some)
            .ok_or_else(|| {
                serde::de::Error::custom("expected a nonnegative JavaScript-safe integer")
            }),
        None => Err(serde::de::Error::custom("expected a non-null value")),
    }
}

pub(crate) fn serialize_optional_nonnegative_js_safe_u64<S: serde::Serializer>(
    value: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) if *value <= crate::json::MAX_JS_SAFE_INTEGER_U64 => {
            serializer.serialize_some(value)
        }
        Some(_) => Err(<S::Error as serde::ser::Error>::custom(
            "expected a nonnegative JavaScript-safe integer",
        )),
        None => serializer.serialize_none(),
    }
}

pub(crate) fn deserialize_optional_positive_js_safe_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        Some(number) => crate::json::positive_js_safe_u64(&number)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("expected a positive JavaScript-safe integer")),
        None => Err(serde::de::Error::custom("expected a non-null value")),
    }
}

pub(crate) fn serialize_optional_positive_js_safe_u64<S: serde::Serializer>(
    value: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) if (1..=crate::json::MAX_JS_SAFE_INTEGER_U64).contains(value) => {
            serializer.serialize_some(value)
        }
        Some(_) => Err(<S::Error as serde::ser::Error>::custom(
            "expected a positive JavaScript-safe integer",
        )),
        None => serializer.serialize_none(),
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientType {
    Mobile,
    Browser,
    Cli,
    Mcp,
    Hub,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum DaemonPermission {
    #[serde(rename = "daemon.read")]
    DaemonRead,
    #[serde(rename = "daemon.manage")]
    DaemonManage,
    #[serde(rename = "tunnel.manage")]
    TunnelManage,
    #[serde(rename = "access.manage")]
    AccessManage,
    #[serde(rename = "workspace.read")]
    WorkspaceRead,
    #[serde(rename = "workspace.write")]
    WorkspaceWrite,
    #[serde(rename = "workspace.manage")]
    WorkspaceManage,
    #[serde(rename = "automation.manage")]
    AutomationManage,
    #[serde(rename = "hub.execute")]
    HubExecute,
}

impl DaemonPermission {
    /// What the owner of a daemon may do.
    pub const ALL: [Self; 9] = [
        Self::DaemonRead,
        Self::DaemonManage,
        Self::TunnelManage,
        Self::AccessManage,
        Self::WorkspaceRead,
        Self::WorkspaceWrite,
        Self::WorkspaceManage,
        Self::AutomationManage,
        Self::HubExecute,
    ];
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HelloProducer {
    pub server_id: NonEmptyString,
    pub source_id: NonEmptyString,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HelloClientPlatform {
    Macos,
    Linux,
    Windows,
    Ios,
    Android,
    Web,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HelloClientInfo {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<MaxUtf16String<128>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub platform: Option<HelloClientPlatform>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub app_kind: Option<MaxUtf16String<32>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub os_name: Option<MaxUtf16String<48>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub os_version: Option<MaxUtf16String<48>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_model: Option<MaxUtf16String<96>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub browser_name: Option<MaxUtf16String<48>>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DaemonSessionTransport {
    LocalIpc,
    Local,
    Tailscale,
    Direct,
    Relay,
    Via,
    Hub,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DaemonSessionIpSource {
    Direct,
    Relay,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSessionSummary {
    pub session_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_key: Option<String>,
    pub principal_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub account_label: Option<String>,
    /// The device the session proved the key of.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub credential_id: OptionalNullable<String>,
    pub is_current_session: bool,
    pub name: RequiredNullable<String>,
    pub platform: RequiredNullable<String>,
    pub client_type: ClientType,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub app_kind: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub os_name: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub os_version: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub device_model: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub browser_name: OptionalNullable<String>,
    pub app_version: RequiredNullable<String>,
    pub transport: DaemonSessionTransport,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub remote_ip: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub ip_source: OptionalNullable<DaemonSessionIpSource>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub auth_method: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub via_session_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub serves_host_link: Option<bool>,
    pub permissions: Vec<DaemonPermission>,
    pub connected_at: String,
    pub socket_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonClientsListRequest {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub observe: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_internal: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonClientsListResponsePayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub sessions: Vec<DaemonSessionSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonClientsChangedPayload {
    pub subscription_id: String,
    pub sessions: Vec<DaemonSessionSummary>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonAuthPasswordSetRequest {
    pub request_id: String,
    pub password: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub current_password: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonAuthPasswordSetResponsePayload {
    pub request_id: String,
    pub password_configured: bool,
    pub disconnected_session_count: u64,
}

impl std::fmt::Debug for DaemonAuthPasswordSetRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonAuthPasswordSetRequest")
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for HelloAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Password { .. } => "Password([REDACTED])",
            Self::LocalCredential { .. } => "LocalCredential([REDACTED])",
            Self::Plugin { .. } => "Plugin([REDACTED])",
        })
    }
}

fn deserialize_frame_codecs<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<NonEmptyString>::deserialize(d)
        .map(|items| Some(items.into_iter().map(String::from).collect()))
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum HelloAuth {
    #[serde(rename = "password")]
    Password { password: String },
    #[serde(rename = "localCredential")]
    LocalCredential { token: String },
    /// Whatever the plugins of the host sign people in with.
    #[serde(rename = "plugin", rename_all = "camelCase")]
    Plugin {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        plugin_id: Option<MaxUtf16String<128>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        payload: Option<serde_json::Map<String, Value>>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HelloDevice {
    pub alg: DeviceKeyAlgorithm,
    pub public_key_b64: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<MaxUtf16String<128>>,
}

/// Whoever holds it can sign in, so it never shows up in a log.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct InviteToken(pub String);

impl std::fmt::Debug for InviteToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Hello capability object. Named booleans are validated while unknown/future
/// capability keys are preserved because upstream uses `.passthrough()`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct HelloCapabilities {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub hello_rejection: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub evolvable_hello_rejection: Option<bool>,
    #[serde(
        rename = "pushNotifications",
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub push_notifications: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub explicit_event_subscriptions: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub all_providers: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_merge_enum: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub selective_agent_timeline: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub custom_mode_icons: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal_reflowable_snapshot: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_subagents: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_updates: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub compact_provider_snapshots: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_snapshot_references: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeline_replacement_invalidation: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeline_rewind_operations: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeline_notifications: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugin_timeline_items: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeline_provider_switches: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub background_agents: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub browser_host: Option<Value>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub binary_chunking_v1: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_frame_codecs",
        skip_serializing_if = "Option::is_none"
    )]
    pub frame_codecs: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum WSInboundMessage {
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "hello")]
    Hello {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        session_permissions: Option<Vec<DaemonPermission>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        routed: Option<bool>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        host_link: Option<bool>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        producer: Option<HelloProducer>,
        client_id: NonEmptyString,
        client_type: ClientType,
        #[serde(deserialize_with = "deserialize_safe_integer")]
        protocol_version: i64,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        auth: Option<HelloAuth>,
        /// The key of the device. The daemon asks it to prove it.
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        device: Option<Box<HelloDevice>>,
        /// The token of an invitation, for the device to redeem.
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        invite: Option<InviteToken>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        app_version: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_object",
            skip_serializing_if = "Option::is_none"
        )]
        client_info: Option<Box<HelloClientInfo>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_object",
            skip_serializing_if = "Option::is_none"
        )]
        capabilities: Option<Box<HelloCapabilities>>,
    },
    /// The answer to `hello.challenge`.
    #[serde(rename = "hello.proof")]
    HelloProof {
        alg: DeviceKeyAlgorithm,
        signature_b64: String,
    },
    #[serde(rename = "recording_state")]
    RecordingState { is_recording: bool },
    #[serde(rename = "session")]
    Session { message: SessionInboundMessage },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum WSOutboundMessage {
    #[serde(rename = "pong")]
    Pong,
    /// Asks the device to prove that it holds the key its hello named.
    #[serde(rename = "hello.challenge")]
    HelloChallenge {
        nonce: String,
        daemon_public_key_b64: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        server_id: Option<String>,
    },
    #[serde(rename = "hello.rejected")]
    HelloRejected {
        reason: NonEmptyString,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        accepts: Option<Vec<NonEmptyString>>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        message: Option<String>,
        /// What the client can offer instead, like a page to sign in on. Its kinds may grow.
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        action: Option<Value>,
    },
    #[serde(rename = "session")]
    Session { message: SessionOutboundMessage },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum AgentSkillSelection {
    All,
    Custom { skills: Vec<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentSkillsState {
    NotInstalled,
    UpToDate,
    Drift,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentSkillOperationKind {
    Add,
    Update,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSkillOperation {
    pub kind: AgentSkillOperationKind,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkillsStatusPayload {
    pub request_id: String,
    pub state: AgentSkillsState,
    pub ops: Vec<AgentSkillOperation>,
    pub available: Vec<String>,
    pub installed: Vec<String>,
    pub selection: AgentSkillSelection,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSkillsConfirmation {
    pub removals: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkillsSavePayload {
    #[serde(flatten)]
    pub status: AgentSkillsStatusPayload,
    pub confirmation_required: RequiredNullable<AgentSkillsConfirmation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkillsImportPayload {
    pub request_id: String,
    pub imported: bool,
    pub selection: AgentSkillSelection,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsResponsePayload {
    pub request_id: String,
    pub diagnostic: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DirectorySuggestionMatchMode {
    Fuzzy,
    Suffix,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DirectorySuggestionKind {
    File,
    Directory,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionEntry {
    pub path: String,
    pub kind: DirectorySuggestionKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionsRequestPayload {
    pub request_id: String,
    pub query: String,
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
    pub include_files: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_directories: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub match_mode: Option<DirectorySuggestionMatchMode>,
    #[serde(
        default,
        deserialize_with = "suggestion_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u8>,
}

fn suggestion_limit<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
    let n = deserialize_safe_integer(d)?;
    if (1..=100).contains(&n) {
        Ok(Some(n as u8))
    } else {
        Err(serde::de::Error::custom("expected limit between 1 and 100"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DirectorySuggestionsResponsePayload {
    pub request_id: String,
    pub directories: Vec<String>,
    #[serde(default)]
    pub entries: Vec<DirectorySuggestionEntry>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GetDaemonConfigRequestPayload {
    pub request_id: String,
}

// Validate the wire schema while retaining the original JSON for config consumers.
fn deserialize_daemon_config<'de, T, D>(deserializer: D) -> Result<Value, D::Error>
where
    T: serde::de::DeserializeOwned,
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    T::deserialize(&value).map_err(serde::de::Error::custom)?;
    Ok(value)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GetDaemonConfigResponsePayload {
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_daemon_config::<MutableDaemonConfig, _>")]
    pub config: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetDaemonConfigRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_daemon_config::<MutableDaemonConfigPatch, _>")]
    pub config: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetDaemonConfigResponsePayload {
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_daemon_config::<MutableDaemonConfig, _>")]
    pub config: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonConfigReloadRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonConfigReloadResponsePayload {
    pub request_id: String,
    pub applied_paths: Vec<String>,
    pub restart_required_paths: Vec<String>,
    pub override_controlled_paths: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonGetPairingOfferRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonGetPairingOfferResponsePayload {
    pub request_id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub qr: OptionalNullable<String>,
    pub relay_enabled: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonGetStatusRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_providers: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub force_refresh: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonGetStatusResponsePayload {
    pub request_id: String,
    pub server_id: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub version: OptionalNullable<String>,
    pub pid: u32,
    pub node_path: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub started_at: OptionalNullable<String>,
    pub listen: RequiredNullable<String>,
    pub providers: Vec<DaemonStatusProvider>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub tailscale: Option<Value>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra_listeners: Option<Value>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal_cleanup_unconfirmed: Option<Value>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminals_unavailable: Option<Value>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub password_configured: Option<Value>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub password_managed_by_env: Option<Value>,
    #[serde(
        default,
        deserialize_with = "deserialize_relay",
        skip_serializing_if = "Option::is_none"
    )]
    pub relay: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownServerRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub keep_terminals: Option<bool>,
}

// Preserve an explicit null relay separately from an omitted field.
fn deserialize_relay<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusProvider {
    pub provider: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum SessionInboundMessage {
    #[serde(rename = "ping")]
    Ping {
        request_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        client_sent_at: Option<i64>,
    },
    #[serde(rename = "browser.host.register.request")]
    BrowserHostRegisterRequest(Box<BrowserHostRegisterRequestPayload>),
    #[serde(rename = "browser.automation.execute.response")]
    BrowserAutomationExecuteResponse {
        payload: Box<BrowserAutomationExecuteResponsePayload>,
    },
    #[serde(rename = "daemon.clients.list.request")]
    DaemonClientsListRequest(Box<DaemonClientsListRequest>),
    #[serde(rename = "access.status.get.request")]
    AccessStatusGet(Box<AccessStatusGetRequest>),
    #[serde(rename = "access.policy.set.request")]
    AccessPolicySet(Box<AccessPolicySetRequest>),
    #[serde(rename = "access.accounts.list.request")]
    AccessAccountsList(Box<AccessAccountsListRequest>),
    #[serde(rename = "access.account.update.request")]
    AccessAccountUpdate(Box<AccessAccountUpdateRequest>),
    #[serde(rename = "access.account.avatar.set.request")]
    AccessAccountAvatarSet(Box<AccessAccountAvatarSetRequest>),
    #[serde(rename = "access.account.avatar.get.request")]
    AccessAccountAvatarGet(Box<AccessAccountAvatarGetRequest>),
    #[serde(rename = "access.account.revoke.request")]
    AccessAccountRevoke(Box<AccessAccountRevokeRequest>),
    #[serde(rename = "access.account.upsert_external.request")]
    AccessAccountUpsertExternal(Box<AccessAccountUpsertExternalRequest>),
    #[serde(rename = "access.credential.revoke.request")]
    AccessCredentialRevoke(Box<AccessCredentialRevokeRequest>),
    #[serde(rename = "access.invitation.create.request")]
    AccessInvitationCreate(Box<AccessInvitationCreateRequest>),
    #[serde(rename = "access.invitation.list.request")]
    AccessInvitationList(Box<AccessInvitationListRequest>),
    #[serde(rename = "access.invitation.revoke.request")]
    AccessInvitationRevoke(Box<AccessInvitationRevokeRequest>),
    #[serde(rename = "access.session.evict.request")]
    AccessSessionEvict(Box<AccessSessionEvictRequest>),
    #[serde(rename = "access.session.set_scope.request")]
    AccessSessionSetScope(Box<AccessSessionSetScopeRequest>),
    #[serde(rename = "daemon.auth.password.set.request")]
    DaemonAuthPasswordSetRequest(Box<DaemonAuthPasswordSetRequest>),
    #[serde(rename = "hub.management.daemon.connect.request")]
    HubConnect(Box<HubConnectRequest>),
    #[serde(rename = "hub.management.daemon.get_status.request")]
    HubGetStatus(Box<HubGetStatusRequest>),
    #[serde(rename = "hub.management.daemon.disconnect.request")]
    HubDisconnect(Box<HubDisconnectRequest>),
    #[serde(rename = "hub.management.daemon.permissions.update.request")]
    HubPermissionsUpdate(Box<HubPermissionsUpdateRequest>),
    #[serde(rename = "hub.execution.agent.create.request")]
    HubExecutionAgentCreate(Box<crate::hub::HubExecutionAgentCreateRequest>),
    #[serde(rename = "hub.execution.agent.validate.request")]
    HubExecutionAgentValidate(Box<crate::hub::HubExecutionAgentValidateRequest>),
    #[serde(rename = "hub.execution.control.request")]
    HubExecutionControl(Box<crate::hub::HubExecutionControlRequest>),
    #[serde(rename = "subscription.release.request")]
    SubscriptionRelease {
        request_id: String,
        subscription_id: String,
    },
    #[serde(rename = "create_agent_request")]
    LegacyAgentCreate(Box<AgentCreateRequest>),
    #[serde(rename = "agent.create.request")]
    AgentCreate(Box<AgentCreateRequest>),
    #[serde(rename = "validate_branch_request")]
    ValidateBranch(Box<ValidateBranchRequestPayload>),
    #[serde(rename = "branch_suggestions_request")]
    BranchSuggestions(Box<BranchSuggestionsRequestPayload>),
    #[serde(rename = "project.suggestions.request")]
    ProjectSuggestions(Box<ProjectSuggestionsRequestPayload>),
    #[serde(rename = "open_project_request")]
    OpenProject(Box<OpenProjectRequestPayload>),
    #[serde(rename = "project.add.request")]
    ProjectAdd(Box<ProjectAddRequestPayload>),
    #[serde(rename = "project.create_directory.request")]
    ProjectCreateDirectory(Box<ProjectCreateDirectoryRequestPayload>),
    #[serde(rename = "workspace.github.search_repositories.request")]
    WorkspaceGithubSearchRepositories(Box<WorkspaceGithubSearchRepositoriesRequestPayload>),
    #[serde(rename = "project.github.clone.request")]
    ProjectGithubClone(Box<ProjectGithubCloneRequestPayload>),
    #[serde(rename = "read_project_config_request")]
    ReadProjectConfig(Box<ReadProjectConfigRequestPayload>),
    #[serde(rename = "write_project_config_request")]
    WriteProjectConfig(Box<WriteProjectConfigRequestPayload>),
    #[serde(rename = "workspace_setup_status_request")]
    WorkspaceSetupStatus(Box<WorkspaceSetupStatusRequestPayload>),
    #[serde(rename = "workspace.setup.subscribe.request")]
    WorkspaceSetupSubscribe(Box<WorkspaceSetupSubscribeRequestPayload>),
    #[serde(rename = "workspace.setup.run.request")]
    WorkspaceSetupRun(Box<WorkspaceSetupRunRequestPayload>),
    #[serde(rename = "workspace.script.list.request")]
    WorkspaceScriptList(Box<WorkspaceScriptListRequestPayload>),
    #[serde(rename = "workspace.script.start.request")]
    WorkspaceScriptStart(Box<WorkspaceScriptStartRequestPayload>),
    #[serde(rename = "workspace.script.stop.request")]
    WorkspaceScriptStop(Box<WorkspaceScriptStopRequestPayload>),
    #[serde(rename = "start_workspace_script_request")]
    StartWorkspaceScript(Box<StartWorkspaceScriptRequestPayload>),
    #[serde(rename = "list_terminals_request")]
    ListTerminals(Box<crate::ListTerminalsRequestPayload>),
    #[serde(rename = "subscribe_terminals_request")]
    SubscribeTerminals(Box<crate::SubscribeTerminalsRequestPayload>),
    #[serde(rename = "unsubscribe_terminals_request")]
    UnsubscribeTerminals(Box<crate::UnsubscribeTerminalsRequestPayload>),
    #[serde(rename = "create_terminal_request")]
    CreateTerminal(Box<crate::CreateTerminalRequestPayload>),
    #[serde(rename = "terminal.rename.request")]
    RenameTerminal(Box<crate::RenameTerminalRequestPayload>),
    #[serde(rename = "subscribe_terminal_request")]
    SubscribeTerminal(Box<crate::SubscribeTerminalRequestPayload>),
    #[serde(rename = "unsubscribe_terminal_request")]
    UnsubscribeTerminal(Box<crate::UnsubscribeTerminalRequestPayload>),
    #[serde(rename = "terminal_input")]
    TerminalInput(Box<crate::TerminalInputPayload>),
    #[serde(rename = "kill_terminal_request")]
    KillTerminal(Box<crate::KillTerminalRequestPayload>),
    #[serde(rename = "capture_terminal_request")]
    CaptureTerminal(Box<crate::CaptureTerminalRequestPayload>),
    #[serde(rename = "paseo_worktree_list_request")]
    PaseoWorktreeList(Box<PaseoWorktreeListRequestPayload>),
    #[serde(rename = "create_paseo_worktree_request")]
    CreatePaseoWorktree(Box<CreatePaseoWorktreeRequestPayload>),
    #[serde(rename = "paseo_worktree_archive_request")]
    PaseoWorktreeArchive(Box<PaseoWorktreeArchiveRequestPayload>),
    #[serde(rename = "workspace.archive.list.request")]
    WorkspaceArchiveList(Box<WorkspaceArchiveListRequestPayload>),
    #[serde(rename = "workspace.recovery.inspect.request")]
    WorkspaceRecoveryInspect(Box<WorkspaceRecoveryInspectRequestPayload>),
    #[serde(rename = "workspace.recovery.restore.request")]
    WorkspaceRecoveryRestore(Box<WorkspaceRecoveryRestoreRequestPayload>),
    #[serde(rename = "workspace.create.request")]
    WorkspaceCreate(Box<WorkspaceCreateRequestPayload>),
    #[serde(rename = "fetch_agent_history_request")]
    FetchAgentHistory(Box<FetchAgentHistoryRequestPayload>),
    #[serde(rename = "fetch_agents_request")]
    FetchAgents(Box<FetchAgentsRequestPayload>),
    #[serde(rename = "fetch_workspaces_request")]
    FetchWorkspaces(Box<FetchWorkspacesRequestPayload>),
    #[serde(rename = "fetch_agent_request")]
    FetchAgent {
        request_id: String,
        agent_id: String,
    },
    #[serde(rename = "send_agent_message_request")]
    SendAgentMessage(Box<SendAgentMessageRequestPayload>),
    #[serde(rename = "agent.queue.sync.request")]
    AgentQueueSync(Box<AgentQueueSyncRequestPayload>),
    #[serde(rename = "agent.queue.withdraw.request")]
    AgentQueueWithdraw(Box<AgentQueueWithdrawRequestPayload>),
    #[serde(rename = "agent.queue.promote.request")]
    AgentQueuePromote(Box<AgentQueuePromoteRequestPayload>),
    #[serde(rename = "resume_agent_request")]
    ResumeAgent(Box<ResumeAgentRequestPayload>),
    #[serde(rename = "refresh_agent_request")]
    RefreshAgent(Box<RefreshAgentRequestPayload>),
    #[serde(rename = "agent.provider_subagents.list.request")]
    ListProviderSubagents {
        request_id: String,
        parent_agent_id: String,
    },
    #[serde(rename = "agent.provider_subagents.timeline.get.request")]
    FetchProviderSubagentTimeline {
        request_id: String,
        parent_agent_id: String,
        subagent_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        direction: Option<AgentTimelineDirection>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        cursor: Option<AgentTimelineCursor>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        limit: Option<u64>,
    },
    #[serde(rename = "agent.detach.request")]
    DetachAgent {
        request_id: String,
        agent_id: String,
    },
    #[serde(rename = "agent.background_work.list.request")]
    ListBackgroundWork {
        request_id: String,
        agent_id: String,
    },
    #[serde(rename = "agent.background_work.stop.request")]
    StopBackgroundWork {
        request_id: String,
        agent_id: String,
        item_id: String,
        stop_token: String,
    },
    #[serde(rename = "delete_agent_request")]
    DeleteAgent {
        request_id: String,
        agent_id: String,
    },
    #[serde(rename = "archive_agent_request")]
    ArchiveAgent {
        request_id: String,
        agent_id: String,
    },
    #[serde(rename = "update_agent_request")]
    UpdateAgent {
        request_id: String,
        agent_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        name: Option<String>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        labels: Option<BTreeMap<String, String>>,
    },
    #[serde(rename = "cancel_agent_request")]
    CancelAgent {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        request_id: Option<String>,
        agent_id: String,
    },
    #[serde(rename = "agent_permission_response")]
    AgentPermissionResponse {
        agent_id: String,
        request_id: String,
        response: AgentPermissionResponse,
    },
    #[serde(rename = "agent.timeline.set_subscription.request")]
    AgentTimelineSetSubscription(Box<SetAgentTimelineSubscriptionRequestPayload>),
    #[serde(rename = "session.events.set_subscription.request")]
    SessionEventsSetSubscription(Box<SessionEventsSetSubscriptionRequestPayload>),
    #[serde(rename = "fetch_agent_timeline_request")]
    FetchAgentTimeline(Box<FetchAgentTimelineRequestPayload>),
    #[serde(rename = "agent.timeline.append.request")]
    AgentTimelineAppend(Box<AgentTimelineAppendRequestPayload>),
    #[serde(rename = "agent.timeline.search.request")]
    AgentTimelineSearch(Box<AgentTimelineSearchRequestPayload>),
    #[serde(rename = "agent.timeline.list_prompts.request")]
    AgentTimelineListPrompts(Box<AgentTimelineListPromptsRequestPayload>),
    #[serde(rename = "agent.provider.switch.request")]
    AgentProviderSwitch(Box<AgentProviderSwitchRequestPayload>),
    #[serde(rename = "agent.rewind.request")]
    AgentRewind {
        agent_id: String,
        message_id: String,
        mode: AgentRewindMode,
        request_id: String,
    },
    #[serde(rename = "fetch_recent_provider_sessions_request")]
    FetchRecentProviderSessions(Box<FetchRecentProviderSessionsRequestPayload>),
    #[serde(rename = "import_agent_request")]
    ImportAgent(Box<ImportAgentRequestPayload>),
    #[serde(rename = "client_heartbeat")]
    ClientHeartbeat(Box<ClientHeartbeatPayload>),
    #[serde(rename = "clear_agent_attention")]
    ClearAgentAttention {
        agent_id: AgentIds,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        request_id: Option<String>,
    },
    #[serde(rename = "register_push_token")]
    RegisterPushToken {
        token: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        preferences: Option<NotificationPreferences>,
    },
    #[serde(rename = "push.unregister.request")]
    PushUnregister { token: String, request_id: String },
    #[serde(rename = "agent.fork_context.request")]
    AgentForkContext {
        agent_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        boundary_cursor: Option<AgentTimelineCursor>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        boundary_message_id: Option<String>,
        request_id: String,
    },
    #[serde(rename = "wait_for_finish_request")]
    WaitForFinish(Box<WaitForFinishRequestPayload>),
    #[serde(rename = "plugin.catalog.get.request")]
    PluginCatalogGet(Box<PluginCatalogGetRequestPayload>),
    #[serde(rename = "plugin.registry.list.request")]
    PluginRegistryList(Box<PluginRegistryListRequestPayload>),
    #[serde(rename = "plugin.registry.get.request")]
    PluginRegistryGet(Box<PluginRegistryGetRequestPayload>),
    #[serde(rename = "plugin.list.request")]
    PluginList(Box<PluginListRequestPayload>),
    #[serde(rename = "plugin.logs.get.request")]
    PluginLogsGet(Box<PluginLogsGetRequestPayload>),
    #[serde(rename = "plugin.directory.install.request")]
    PluginDirectoryInstall(Box<PluginDirectoryInstallRequestPayload>),
    #[serde(rename = "plugin.directory.inspect.request")]
    PluginDirectoryInspect(Box<PluginDirectoryInspectRequestPayload>),
    #[serde(rename = "plugin.source.install.request")]
    PluginSourceInstall(Box<PluginSourceInstallRequestPayload>),
    #[serde(rename = "plugin.source.update.preview.request")]
    PluginSourceUpdatePreview(Box<PluginSourceUpdatePreviewRequestPayload>),
    #[serde(rename = "plugin.source.update.apply.request")]
    PluginSourceUpdateApply(Box<PluginSourceUpdateApplyRequestPayload>),
    #[serde(rename = "plugin.rpc.invoke.request")]
    PluginRpcInvoke(Box<PluginRpcInvokeRequestPayload>),
    #[serde(rename = "plugin.rpc.subscribe.request")]
    PluginRpcSubscribe(Box<PluginRpcSubscribeRequestPayload>),
    #[serde(rename = "plugin.reload.request")]
    PluginReload(Box<PluginIdRequestPayload>),
    #[serde(rename = "plugin.enable.request")]
    PluginEnable(Box<PluginIdRequestPayload>),
    #[serde(rename = "plugin.set_required.request")]
    PluginSetRequired(Box<PluginSetRequiredRequestPayload>),
    #[serde(rename = "plugin.disable.request")]
    PluginDisable(Box<PluginIdRequestPayload>),
    #[serde(rename = "plugin.remove.request")]
    PluginRemove(Box<PluginIdRequestPayload>),
    #[serde(rename = "fetch_workspace_request")]
    FetchWorkspace(Box<FetchWorkspaceRequest>),
    #[serde(rename = "agent.metadata.update.request")]
    AgentMetadataUpdate(Box<AgentMetadataUpdateRequest>),
    #[serde(rename = "workspace.metadata.update.request")]
    WorkspaceMetadataUpdate(Box<WorkspaceMetadataUpdateRequest>),
    #[serde(rename = "workspace.label.update.request")]
    WorkspaceLabelUpdate(Box<WorkspaceLabelUpdateRequest>),
    #[serde(rename = "workspace.label.delete.request")]
    WorkspaceLabelDelete(Box<WorkspaceLabelDeleteRequest>),
    #[serde(rename = "workspace.label.delete.inspect.request")]
    WorkspaceLabelDeleteInspect(Box<WorkspaceLabelDeleteInspectRequest>),
    #[serde(rename = "project.rename.request")]
    ProjectRename(Box<ProjectRenameRequest>),
    #[serde(rename = "project.remove.request")]
    ProjectRemove(Box<ProjectRemoveRequest>),
    #[serde(rename = "project.icon.set.request")]
    ProjectIconSet(Box<ProjectIconSetRequest>),
    #[serde(rename = "project.icon.get.request")]
    ProjectIconGet(Box<ProjectIconGetRequest>),
    #[serde(rename = "project_icon_request")]
    ProjectIcon(Box<ProjectIconRequest>),
    #[serde(rename = "creation.subscribe.request")]
    CreationSubscribe(Box<CreationSubscribeRequest>),
    #[serde(rename = "workspace.title.set.request")]
    WorkspaceTitleSet {
        workspace_id: String,
        title: RequiredNullable<String>,
        request_id: String,
    },
    #[serde(rename = "workspace.clear_attention.request")]
    WorkspaceClearAttention {
        workspace_id: WorkspaceIds,
        request_id: String,
    },
    #[serde(rename = "workspace.mark_unread.request")]
    WorkspaceMarkUnread {
        workspace_id: String,
        request_id: String,
    },
    #[serde(rename = "workspace.label.list.request")]
    WorkspaceLabelList {
        request_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        subscribe: Option<SubscribeRequest>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        sync: Option<WorkspaceLabelSyncCursor>,
    },
    #[serde(rename = "workspace.label.assignment.set.request")]
    WorkspaceLabelAssignmentSet {
        request_id: String,
        workspace_id: String,
        label: WorkspaceLabelDefinition,
        assigned: bool,
    },
    #[serde(rename = "archive_workspace_request")]
    ArchiveWorkspace {
        workspace_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        force: Option<bool>,
        request_id: String,
    },
    #[serde(rename = "workspace.archive.inspect.request")]
    WorkspaceArchiveInspect {
        workspace_ids: Vec<String>,
        request_id: String,
    },
    #[serde(rename = "workspace.archive.undo.request")]
    WorkspaceArchiveUndo {
        workspace_id: String,
        request_id: String,
    },
    #[serde(rename = "workspace.pin.set.request")]
    WorkspacePinSet {
        workspace_id: String,
        pinned: bool,
        request_id: String,
    },
    #[serde(rename = "project.list.request")]
    ProjectList {
        request_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        sync: Option<DirectorySyncRequest>,
    },
    #[serde(rename = "restart_server_request")]
    RestartServer {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        reason: Option<String>,
        request_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        kill_terminals: Option<bool>,
    },
    #[serde(rename = "daemon.update.request")]
    DaemonUpdate { request_id: String },
    #[serde(rename = "provider.usage.list.request")]
    ProviderUsageList { request_id: String },
    #[serde(rename = "usage.list_reports.request")]
    UsageListReports(Box<UsageListReportsRequestPayload>),
    #[serde(rename = "checkout_status_request")]
    CheckoutStatus { cwd: String, request_id: String },
    #[serde(rename = "forge.search.request")]
    ForgeSearch(Box<crate::forge::ForgeSearchRequest>),
    #[serde(rename = "github_search_request")]
    GithubSearch(Box<crate::forge::ForgeSearchRequest>),
    #[serde(rename = "checkout.forge.get_check_details.request")]
    CheckoutForgeGetCheckDetails(Box<crate::forge::CheckoutForgeGetCheckDetailsRequest>),
    #[serde(rename = "checkout.github.get_check_details.request")]
    CheckoutGithubGetCheckDetails(Box<crate::forge::CheckoutForgeGetCheckDetailsRequest>),
    #[serde(rename = "pull_request_timeline_request")]
    PullRequestTimeline(Box<crate::forge::PullRequestTimelineRequest>),
    #[serde(rename = "checkout_pr_status_request")]
    CheckoutPrStatus { cwd: String, request_id: String },
    #[serde(rename = "checkout_pr_create_request")]
    CheckoutPrCreate(Box<CheckoutPrCreateRequestPayload>),
    #[serde(rename = "checkout_pr_merge_request")]
    CheckoutPrMerge(Box<CheckoutPrMergeRequestPayload>),
    #[serde(rename = "checkout_commit_request")]
    CheckoutCommit(Box<CheckoutCommitRequestPayload>),
    #[serde(rename = "checkout.refresh.request")]
    CheckoutRefresh { cwd: String, request_id: String },
    #[serde(rename = "checkout.discard_changes.request")]
    CheckoutDiscardChanges(Box<CheckoutDiscardChangesRequestPayload>),
    #[serde(rename = "checkout_switch_branch_request")]
    CheckoutSwitchBranch(Box<CheckoutSwitchBranchRequestPayload>),
    #[serde(rename = "stash_save_request")]
    StashSave(Box<StashSaveRequestPayload>),
    #[serde(rename = "stash_pop_request")]
    StashPop(Box<StashPopRequestPayload>),
    #[serde(rename = "stash_list_request")]
    StashList(Box<StashListRequestPayload>),
    #[serde(rename = "checkout_merge_request")]
    CheckoutMerge(Box<CheckoutMergeRequestPayload>),
    #[serde(rename = "checkout_merge_from_base_request")]
    CheckoutMergeFromBase(Box<CheckoutMergeFromBaseRequestPayload>),
    #[serde(rename = "workspace.base_branch.set.request")]
    WorkspaceBaseBranchSet(Box<WorkspaceBaseBranchSetRequestPayload>),
    #[serde(rename = "checkout.diff.get.request")]
    CheckoutDiffGet(Box<CheckoutDiffGetRequestPayload>),
    #[serde(rename = "subscribe_checkout_diff_request")]
    SubscribeCheckoutDiffRequest(Box<SubscribeCheckoutDiffRequestPayload>),
    #[serde(rename = "unsubscribe_checkout_diff_request")]
    UnsubscribeCheckoutDiffRequest(Box<UnsubscribeCheckoutDiffRequestPayload>),
    #[serde(rename = "diff.subscribe.request")]
    DiffSubscribe(Box<DiffSubscribeRequestPayload>),
    #[serde(rename = "diff.unsubscribe.request")]
    DiffUnsubscribe(Box<DiffUnsubscribeRequestPayload>),
    #[serde(rename = "checkout_pull_request")]
    CheckoutPull { cwd: String, request_id: String },
    #[serde(rename = "checkout_push_request")]
    CheckoutPush { cwd: String, request_id: String },
    #[serde(rename = "set_agent_mode_request")]
    SetAgentMode(Box<crate::provider::SetAgentModeRequestPayload>),
    #[serde(rename = "set_agent_model_request")]
    SetAgentModel(Box<crate::provider::SetAgentModelRequestPayload>),
    #[serde(rename = "set_agent_thinking_request")]
    SetAgentThinking(Box<crate::provider::SetAgentThinkingRequestPayload>),
    #[serde(rename = "set_agent_feature_request")]
    SetAgentFeature(Box<crate::provider::SetAgentFeatureRequestPayload>),
    #[serde(rename = "agent.config.apply.request")]
    AgentConfigApply(Box<crate::provider::AgentConfigApplyRequestPayload>),
    #[serde(rename = "agent.skills.get_status.request")]
    AgentSkillsGetStatus { request_id: String },
    #[serde(rename = "agent.skills.reconcile.request")]
    AgentSkillsReconcile { request_id: String },
    #[serde(rename = "agent.skills.uninstall.request")]
    AgentSkillsUninstall { request_id: String },
    #[serde(rename = "agent.skills.save_selection.request")]
    AgentSkillsSaveSelection {
        request_id: String,
        selection: AgentSkillSelection,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        confirmed_removals: Option<Vec<String>>,
    },
    #[serde(rename = "agent.skills.import_legacy_selection.request")]
    AgentSkillsImportLegacySelection {
        request_id: String,
        selection: AgentSkillSelection,
    },
    #[serde(rename = "get_daemon_config_request")]
    GetDaemonConfig(Box<GetDaemonConfigRequestPayload>),
    #[serde(rename = "hosts.list.request")]
    HostsList(Box<HostsListRequestPayload>),
    #[serde(rename = "hosts.add.request")]
    HostsAdd(Box<HostsAddRequestPayload>),
    #[serde(rename = "hosts.update.request")]
    HostsUpdate(Box<HostsUpdateRequestPayload>),
    #[serde(rename = "hosts.remove.request")]
    HostsRemove(Box<HostsRemoveRequestPayload>),
    #[serde(rename = "hosts.route.open.request")]
    HostsRouteOpen(Box<HostsRouteOpenRequestPayload>),
    #[serde(rename = "hosts.link.open.request")]
    HostsLinkOpen(Box<HostsLinkOpenRequestPayload>),
    #[serde(rename = "hosts.route.frame.request")]
    HostsRouteFrame(Box<HostsRouteFrameRequestPayload>),
    #[serde(rename = "hosts.route.close.request")]
    HostsRouteClose(Box<HostsRouteCloseRequestPayload>),
    #[serde(rename = "hosts.link.ack.request")]
    HostsLinkAck(Box<HostsLinkAckRequestPayload>),
    #[serde(rename = "mcp_server.get_status.request")]
    McpServerGetStatus(Box<McpServerObserveRequestPayload>),
    #[serde(rename = "mcp_server.configure.request")]
    McpServerConfigure(Box<McpServerConfigureRequestPayload>),
    #[serde(rename = "mcp_server.access.list.request")]
    McpServerAccessList(Box<McpServerObserveRequestPayload>),
    #[serde(rename = "mcp_server.tokens.create.request")]
    McpServerTokensCreate(Box<McpServerTokensCreateRequestPayload>),
    #[serde(rename = "mcp_server.credentials.revoke.request")]
    McpServerCredentialsRevoke(Box<McpServerCredentialsRevokeRequestPayload>),
    #[serde(rename = "mcp_server.approvals.decide.request")]
    McpServerApprovalsDecide(Box<McpServerApprovalsDecideRequestPayload>),
    #[serde(rename = "mcp_server.approval_codes.create.request")]
    McpServerApprovalCodesCreate(Box<McpServerApprovalCodesCreateRequestPayload>),
    #[serde(rename = "authentication.list_sources.request")]
    AuthenticationListSources(Box<AuthenticationListSourcesRequestPayload>),
    #[serde(rename = "authentication.start.request")]
    AuthenticationStart(Box<AuthenticationStartRequestPayload>),
    #[serde(rename = "authentication.observe_attempt.request")]
    AuthenticationObserveAttempt(Box<AuthenticationAttemptRequestPayload>),
    #[serde(rename = "authentication.input.request")]
    AuthenticationInput(Box<AuthenticationInputRequestPayload>),
    #[serde(rename = "authentication.cancel.request")]
    AuthenticationCancel(Box<AuthenticationAttemptRequestPayload>),
    #[serde(rename = "authentication.disconnect.request")]
    AuthenticationDisconnect(Box<AuthenticationSourceRequestPayload>),
    #[serde(rename = "authentication.revoke.request")]
    AuthenticationRevoke(Box<AuthenticationSourceRequestPayload>),
    #[serde(rename = "tunnel.providers.list.request")]
    TunnelProvidersList(Box<TunnelProvidersListRequestPayload>),
    #[serde(rename = "tunnel.exposures.list.request")]
    TunnelExposuresList(Box<TunnelExposuresListRequestPayload>),
    #[serde(rename = "tunnel.exposure.open.request")]
    TunnelExposureOpen(Box<TunnelExposureOpenRequestPayload>),
    #[serde(rename = "tunnel.exposure.close.request")]
    TunnelExposureClose(Box<TunnelExposureCloseRequestPayload>),
    #[serde(rename = "workspace.script.tunnel.open.request")]
    WorkspaceScriptTunnelOpen(Box<WorkspaceScriptTunnelOpenRequestPayload>),
    #[serde(rename = "workspace.script.tunnel.close.request")]
    WorkspaceScriptTunnelClose(Box<WorkspaceScriptTunnelCloseRequestPayload>),
    #[serde(rename = "network.tunnel.create_ticket.request")]
    NetworkTunnelCreateTicket(Box<NetworkTunnelCreateTicketRequestPayload>),
    #[serde(rename = "daemon.tailscale.set.request")]
    DaemonTailscaleSet(Box<DaemonTailscaleSetRequestPayload>),
    #[serde(rename = "set_daemon_config_request")]
    SetDaemonConfig(Box<SetDaemonConfigRequestPayload>),
    #[serde(rename = "daemon.config.reload.request")]
    DaemonConfigReload(Box<DaemonConfigReloadRequestPayload>),
    #[serde(rename = "daemon.get_pairing_offer.request")]
    DaemonGetPairingOffer(Box<DaemonGetPairingOfferRequestPayload>),
    #[serde(rename = "daemon.get_status.request")]
    DaemonGetStatus(Box<DaemonGetStatusRequestPayload>),
    #[serde(rename = "shutdown_server_request")]
    ShutdownServer(Box<ShutdownServerRequestPayload>),
    #[serde(rename = "list_provider_features_request")]
    ListProviderFeatures(Box<crate::provider::ListProviderFeaturesRequestPayload>),
    #[serde(rename = "list_available_providers_request")]
    ListAvailableProviders(Box<crate::provider::ListAvailableProvidersRequestPayload>),
    #[serde(rename = "refresh_providers_snapshot_request")]
    RefreshProvidersSnapshot(Box<crate::provider::RefreshProvidersSnapshotRequestPayload>),
    #[serde(rename = "get_providers_snapshot_request")]
    GetProvidersSnapshot(Box<crate::provider::GetProvidersSnapshotRequestPayload>),
    #[serde(rename = "provider.controls.list.request")]
    ProviderControlsList(Box<crate::provider::ProviderControlsListRequestPayload>),
    #[serde(rename = "diagnostics.request")]
    Diagnostics { request_id: String },
    #[serde(rename = "directory_suggestions_request")]
    DirectorySuggestions(Box<DirectorySuggestionsRequestPayload>),
    #[serde(rename = "provider_diagnostic_request")]
    ProviderDiagnostic(Box<crate::provider::ProviderDiagnosticRequestPayload>),
    #[serde(rename = "provider.installation.inspect.request")]
    ProviderInstallationInspect(Box<crate::provider::ProviderInstallationInspectRequestPayload>),
    #[serde(rename = "provider.installation.check_updates.request")]
    ProviderInstallationCheckUpdates(
        Box<crate::provider::ProviderInstallationCheckUpdatesRequestPayload>,
    ),
    #[serde(rename = "provider.instance.secrets.set.request")]
    ProviderInstanceSecretsSet(Box<crate::provider::ProviderInstanceSecretsSetRequestPayload>),
    #[serde(rename = "provider.installation.update.request")]
    ProviderInstallationUpdate(Box<crate::provider::ProviderInstallationUpdateRequestPayload>),
    #[serde(rename = "provider.installation.update.subscribe.request")]
    ProviderInstallationUpdateSubscribe(
        Box<crate::provider::ProviderInstallationUpdateSubscribeRequestPayload>,
    ),
    #[serde(rename = "list_commands_request")]
    ListCommands(Box<crate::ListCommandsRequest>),
    #[serde(rename = "list_provider_models_request")]
    ListProviderModels(Box<crate::provider::ListProviderCatalogRequestPayload>),
    #[serde(rename = "list_provider_modes_request")]
    ListProviderModes(Box<crate::provider::ListProviderCatalogRequestPayload>),
    #[serde(rename = "file_explorer_request")]
    FileExplorer(Box<crate::FileExplorerRequest>),
    #[serde(rename = "fs.file.subscribe.request")]
    FsFileSubscribe(Box<crate::FsFileSubscribeRequestPayload>),
    #[serde(rename = "fs.file.unsubscribe.request")]
    FsFileUnsubscribe(Box<crate::FsFileUnsubscribeRequestPayload>),
    #[serde(rename = "fs.file.write.request")]
    FsFileWrite(Box<crate::FsFileWriteRequestPayload>),
    #[serde(rename = "fs.entry.create.request")]
    FsEntryCreate(Box<crate::FsEntryCreateRequestPayload>),
    #[serde(rename = "fs.entry.rename.request")]
    FsEntryRename(Box<crate::FsEntryRenameRequestPayload>),
    #[serde(rename = "fs.entry.duplicate.request")]
    FsEntryDuplicate(Box<crate::FsEntryDuplicateRequestPayload>),
    #[serde(rename = "fs.entry.delete.request")]
    FsEntryDelete(Box<crate::FsEntryDeleteRequestPayload>),
    #[serde(rename = "file_download_token_request")]
    FileDownloadToken(Box<crate::FileDownloadTokenRequestPayload>),
    #[serde(rename = "chat/create")]
    ChatCreate(Box<crate::ChatCreateRequestPayload>),
    #[serde(rename = "chat/list")]
    ChatList(Box<crate::ChatListRequestPayload>),
    #[serde(rename = "chat/inspect")]
    ChatInspect(Box<crate::ChatInspectRequestPayload>),
    #[serde(rename = "chat/delete")]
    ChatDelete(Box<crate::ChatDeleteRequestPayload>),
    #[serde(rename = "chat/post")]
    ChatPost(Box<crate::ChatPostRequestPayload>),
    #[serde(rename = "chat/read")]
    ChatRead(Box<crate::ChatReadRequestPayload>),
    #[serde(rename = "chat/wait")]
    ChatWait(Box<crate::ChatWaitRequestPayload>),
    #[serde(rename = "loop/run")]
    LoopRun(Box<crate::LoopRunRequestPayload>),
    #[serde(rename = "loop/list")]
    LoopList(Box<crate::LoopListRequestPayload>),
    #[serde(rename = "loop/inspect")]
    LoopInspect(Box<crate::LoopInspectRequestPayload>),
    #[serde(rename = "loop/logs")]
    LoopLogs(Box<crate::LoopLogsRequestPayload>),
    #[serde(rename = "loop/stop")]
    LoopStop(Box<crate::LoopStopRequestPayload>),
    #[serde(rename = "schedule/list")]
    ScheduleList(Box<crate::ScheduleListRequestPayload>),
    #[serde(rename = "schedule/create")]
    ScheduleCreate(Box<crate::ScheduleCreateRequestPayload>),
    #[serde(rename = "schedule/inspect")]
    ScheduleInspect(Box<crate::ScheduleInspectRequestPayload>),
    #[serde(rename = "schedule/logs")]
    ScheduleLogs(Box<crate::ScheduleLogsRequestPayload>),
    #[serde(rename = "schedule/pause")]
    SchedulePause(Box<crate::SchedulePauseRequestPayload>),
    #[serde(rename = "schedule/resume")]
    ScheduleResume(Box<crate::ScheduleResumeRequestPayload>),
    #[serde(rename = "schedule/delete")]
    ScheduleDelete(Box<crate::ScheduleDeleteRequestPayload>),
    #[serde(rename = "schedule/run-once")]
    ScheduleRunOnce(Box<crate::ScheduleRunOnceRequestPayload>),
    #[serde(rename = "schedule/update")]
    ScheduleUpdate(Box<crate::ScheduleUpdateRequestPayload>),
    #[serde(rename = "file.upload.request")]
    FileUpload(Box<crate::provider::FileUploadRequestPayload>),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum SessionOutboundMessage {
    #[serde(rename = "pong")]
    Pong { payload: Box<SessionPongPayload> },
    /// A `server_info` status (the first frame after hello, and later updates).
    #[serde(rename = "status")]
    Status { payload: Box<StatusPayload> },
    /// Any non-`server_info` status. Upstream's wire schema accepts every status
    /// string with passthrough fields (`StatusMessageSchema`), so these frames are
    /// representable instead of decode failures. [`decode_ws_outbound`] produces
    /// this variant; serde's derived reader never does.
    #[serde(rename = "status", skip_deserializing)]
    OtherStatus { payload: Box<OtherStatusPayload> },
    #[serde(rename = "rpc_error")]
    RpcError { payload: Box<RpcErrorPayload> },
    #[serde(rename = "activity_log")]
    ActivityLog { payload: Box<ActivityLogPayload> },
    #[serde(rename = "browser.host.register.response")]
    BrowserHostRegisterResponse {
        payload: Box<BrowserHostRegisterResponsePayload>,
    },
    #[serde(rename = "browser.automation.execute.request")]
    BrowserAutomationExecuteRequest(Box<BrowserAutomationExecuteRequest>),
    #[serde(rename = "daemon.clients.list.response")]
    DaemonClientsListResponse {
        payload: Box<DaemonClientsListResponsePayload>,
    },
    #[serde(rename = "access.status.get.response")]
    AccessStatusGetResponse {
        payload: Box<AccessStatusGetResponsePayload>,
    },
    #[serde(rename = "access.policy.set.response")]
    AccessPolicySetResponse {
        payload: Box<AccessPolicySetResponsePayload>,
    },
    #[serde(rename = "access.accounts.list.response")]
    AccessAccountsListResponse {
        payload: Box<AccessAccountsListResponsePayload>,
    },
    #[serde(rename = "access.account.update.response")]
    AccessAccountUpdateResponse {
        payload: Box<AccessAccountUpdateResponsePayload>,
    },
    #[serde(rename = "access.account.avatar.set.response")]
    AccessAccountAvatarSetResponse {
        payload: Box<AccessAccountAvatarSetResponsePayload>,
    },
    #[serde(rename = "access.account.avatar.get.response")]
    AccessAccountAvatarGetResponse {
        payload: Box<AccessAccountAvatarGetResponsePayload>,
    },
    #[serde(rename = "access.account.revoke.response")]
    AccessAccountRevokeResponse {
        payload: Box<AccessAccountRevokeResponsePayload>,
    },
    #[serde(rename = "access.account.upsert_external.response")]
    AccessAccountUpsertExternalResponse {
        payload: Box<AccessAccountUpsertExternalResponsePayload>,
    },
    #[serde(rename = "access.credential.revoke.response")]
    AccessCredentialRevokeResponse {
        payload: Box<AccessCredentialRevokeResponsePayload>,
    },
    #[serde(rename = "access.invitation.create.response")]
    AccessInvitationCreateResponse {
        payload: Box<AccessInvitationCreateResponsePayload>,
    },
    #[serde(rename = "access.invitation.list.response")]
    AccessInvitationListResponse {
        payload: Box<AccessInvitationListResponsePayload>,
    },
    #[serde(rename = "access.invitation.revoke.response")]
    AccessInvitationRevokeResponse {
        payload: Box<AccessInvitationRevokeResponsePayload>,
    },
    #[serde(rename = "access.session.evict.response")]
    AccessSessionEvictResponse {
        payload: Box<AccessSessionEvictResponsePayload>,
    },
    #[serde(rename = "access.session.set_scope.response")]
    AccessSessionSetScopeResponse {
        payload: Box<AccessSessionSetScopeResponsePayload>,
    },
    #[serde(rename = "access.accounts.changed")]
    AccessAccountsChanged {
        payload: Box<AccessAccountsChangedPayload>,
    },
    #[serde(rename = "daemon.auth.password.set.response")]
    DaemonAuthPasswordSetResponse {
        payload: Box<DaemonAuthPasswordSetResponsePayload>,
    },
    #[serde(rename = "hub.management.daemon.connect.response")]
    HubConnectResponse {
        payload: Box<HubStatusResponsePayload>,
    },
    #[serde(rename = "hub.management.daemon.get_status.response")]
    HubGetStatusResponse {
        payload: Box<HubStatusResponsePayload>,
    },
    #[serde(rename = "hub.management.daemon.disconnect.response")]
    HubDisconnectResponse {
        payload: Box<HubDisconnectResponsePayload>,
    },
    #[serde(rename = "hub.management.daemon.permissions.update.response")]
    HubPermissionsUpdateResponse {
        payload: Box<HubStatusResponsePayload>,
    },
    #[serde(rename = "hub.execution.agent.create.response")]
    HubExecutionAgentCreateResponse {
        payload: Box<crate::hub::HubExecutionAgentCreateResponsePayload>,
    },
    #[serde(rename = "hub.execution.agent.validate.response")]
    HubExecutionAgentValidateResponse {
        payload: Box<crate::hub::HubExecutionAgentValidateResponsePayload>,
    },
    #[serde(rename = "hub.execution.control.response")]
    HubExecutionControlResponse {
        payload: Box<crate::hub::HubExecutionControlResponsePayload>,
    },
    #[serde(rename = "hub.execution.agent.update")]
    HubExecutionAgentUpdate {
        payload: Box<crate::hub::HubExecutionAgentUpdatePayload>,
    },
    #[serde(rename = "hub.execution.agent.stream")]
    HubExecutionAgentStream {
        payload: Box<crate::hub::HubExecutionAgentStreamPayload>,
    },
    #[serde(rename = "daemon.clients.changed")]
    DaemonClientsChanged {
        payload: Box<DaemonClientsChangedPayload>,
    },
    #[serde(rename = "subscription.release.response")]
    SubscriptionReleaseResponse {
        payload: Box<SubscriptionReleaseResponsePayload>,
    },
    #[serde(rename = "agent.create.response")]
    AgentCreateResponse {
        payload: Box<AgentCreateResponsePayload>,
    },
    #[serde(rename = "validate_branch_response")]
    ValidateBranchResponse {
        payload: Box<ValidateBranchResponsePayload>,
    },
    #[serde(rename = "branch_suggestions_response")]
    BranchSuggestionsResponse {
        payload: Box<BranchSuggestionsResponsePayload>,
    },
    #[serde(rename = "project.suggestions.response")]
    ProjectSuggestionsResponse {
        payload: Box<ProjectSuggestionsResponsePayload>,
    },
    #[serde(rename = "open_project_response")]
    OpenProjectResponse {
        payload: Box<OpenProjectResponsePayload>,
    },
    #[serde(rename = "project.add.response")]
    ProjectAddResponse {
        payload: Box<ProjectAddResponsePayload>,
    },
    #[serde(rename = "project.create_directory.response")]
    ProjectCreateDirectoryResponse {
        payload: Box<ProjectCreateDirectoryResponsePayload>,
    },
    #[serde(rename = "workspace.github.search_repositories.response")]
    WorkspaceGithubSearchRepositoriesResponse {
        payload: Box<WorkspaceGithubSearchRepositoriesResponsePayload>,
    },
    #[serde(rename = "project.github.clone.response")]
    ProjectGithubCloneResponse {
        payload: Box<ProjectGithubCloneResponsePayload>,
    },
    #[serde(rename = "read_project_config_response")]
    ReadProjectConfigResponse {
        payload: Box<ReadProjectConfigResponsePayload>,
    },
    #[serde(rename = "write_project_config_response")]
    WriteProjectConfigResponse {
        payload: Box<WriteProjectConfigResponsePayload>,
    },
    #[serde(rename = "workspace_setup_status_response")]
    WorkspaceSetupStatusResponse {
        payload: Box<WorkspaceSetupStatusResponsePayload>,
    },
    #[serde(rename = "workspace.setup.subscribe.response")]
    WorkspaceSetupSubscribeResponse {
        payload: Box<WorkspaceSetupSubscribeResponsePayload>,
    },
    #[serde(rename = "workspace.setup.run.response")]
    WorkspaceSetupRunResponse {
        payload: Box<WorkspaceSetupRunResponsePayload>,
    },
    #[serde(rename = "workspace.script.list.response")]
    WorkspaceScriptListResponse {
        payload: Box<WorkspaceScriptListResponsePayload>,
    },
    #[serde(rename = "workspace.script.start.response")]
    WorkspaceScriptStartResponse {
        payload: Box<WorkspaceScriptStartResponsePayload>,
    },
    #[serde(rename = "workspace.script.stop.response")]
    WorkspaceScriptStopResponse {
        payload: Box<WorkspaceScriptStopResponsePayload>,
    },
    #[serde(rename = "start_workspace_script_response")]
    StartWorkspaceScriptResponse {
        payload: Box<StartWorkspaceScriptResponsePayload>,
    },
    #[serde(rename = "list_terminals_response")]
    ListTerminalsResponse {
        payload: Box<crate::ListTerminalsResponsePayload>,
    },
    #[serde(rename = "terminals_changed")]
    TerminalsChanged {
        payload: Box<crate::TerminalsChangedPayload>,
    },
    #[serde(rename = "create_terminal_response")]
    CreateTerminalResponse {
        payload: Box<crate::CreateTerminalResponsePayload>,
    },
    #[serde(rename = "terminal.rename.response")]
    RenameTerminalResponse {
        payload: Box<crate::RenameTerminalResponsePayload>,
    },
    #[serde(rename = "subscribe_terminal_response")]
    SubscribeTerminalResponse {
        payload: Box<crate::SubscribeTerminalResponsePayload>,
    },
    #[serde(rename = "kill_terminal_response")]
    KillTerminalResponse {
        payload: Box<crate::KillTerminalResponsePayload>,
    },
    #[serde(rename = "capture_terminal_response")]
    CaptureTerminalResponse {
        payload: Box<crate::CaptureTerminalResponsePayload>,
    },
    #[serde(rename = "terminal_stream_exit")]
    TerminalStreamExit {
        payload: Box<crate::TerminalStreamExitPayload>,
    },
    #[serde(rename = "paseo_worktree_list_response")]
    PaseoWorktreeListResponse {
        payload: Box<PaseoWorktreeListResponsePayload>,
    },
    #[serde(rename = "create_paseo_worktree_response")]
    CreatePaseoWorktreeResponse {
        payload: Box<CreatePaseoWorktreeResponsePayload>,
    },
    #[serde(rename = "paseo_worktree_archive_response")]
    PaseoWorktreeArchiveResponse {
        payload: Box<PaseoWorktreeArchiveResponsePayload>,
    },
    #[serde(rename = "workspace.archive.list.response")]
    WorkspaceArchiveListResponse {
        payload: Box<WorkspaceArchiveListResponsePayload>,
    },
    #[serde(rename = "workspace.recovery.inspect.response")]
    WorkspaceRecoveryInspectResponse {
        payload: Box<WorkspaceRecoveryInspectResponsePayload>,
    },
    #[serde(rename = "workspace.recovery.restore.response")]
    WorkspaceRecoveryRestoreResponse {
        payload: Box<WorkspaceRecoveryRestoreResponsePayload>,
    },
    #[serde(rename = "workspace_setup_progress")]
    WorkspaceSetupProgress {
        payload: Box<WorkspaceSetupProgressPayload>,
    },
    #[serde(rename = "script_status_update")]
    ScriptStatusUpdate {
        payload: Box<ScriptStatusUpdatePayload>,
    },
    #[serde(rename = "workspace.create.response")]
    WorkspaceCreateResponse {
        payload: Box<WorkspaceCreateResponsePayload>,
    },
    #[serde(rename = "fetch_agent_response")]
    FetchAgentResponse {
        payload: Box<FetchAgentResponsePayload>,
    },
    #[serde(rename = "fetch_agent_history_response")]
    FetchAgentHistoryResponse {
        payload: Box<FetchAgentHistoryResponsePayload>,
    },
    #[serde(rename = "fetch_agents_response")]
    FetchAgentsResponse {
        payload: Box<FetchAgentsResponsePayload>,
    },
    #[serde(rename = "fetch_workspaces_response")]
    FetchWorkspacesResponse {
        payload: Box<FetchWorkspacesResponsePayload>,
    },
    #[serde(rename = "send_agent_message_response")]
    SendAgentMessageResponse {
        payload: Box<SendAgentMessageResponsePayload>,
    },
    #[serde(rename = "agent.queue.sync.response")]
    AgentQueueSyncResponse {
        payload: Box<AgentQueueSyncResponsePayload>,
    },
    #[serde(rename = "agent.queue.update")]
    AgentQueueUpdate {
        payload: Box<AgentQueueUpdatePayload>,
    },
    #[serde(rename = "agent.queue.withdraw.response")]
    AgentQueueWithdrawResponse {
        payload: Box<AgentQueueWithdrawResponsePayload>,
    },
    #[serde(rename = "agent.queue.promote.response")]
    AgentQueuePromoteResponse {
        payload: Box<AgentQueuePromoteResponsePayload>,
    },
    #[serde(rename = "cancel_agent_response")]
    CancelAgentResponse {
        payload: Box<CancelAgentResponsePayload>,
    },
    #[serde(rename = "set_agent_mode_response")]
    SetAgentModeResponse { payload: Box<AgentActionAck> },
    #[serde(rename = "set_agent_model_response")]
    SetAgentModelResponse { payload: Box<AgentActionAck> },
    #[serde(rename = "set_agent_thinking_response")]
    SetAgentThinkingResponse { payload: Box<AgentActionAck> },
    #[serde(rename = "set_agent_feature_response")]
    SetAgentFeatureResponse { payload: Box<AgentActionAck> },
    #[serde(rename = "agent.config.apply.response")]
    AgentConfigApplyResponse { payload: Box<AgentActionAck> },
    #[serde(rename = "agent.provider_subagents.list.response")]
    ProviderSubagentListResponse {
        payload: Box<ProviderSubagentListResponsePayload>,
    },
    #[serde(rename = "agent.provider_subagents.timeline.get.response")]
    ProviderSubagentTimelineResponse {
        payload: Box<ProviderSubagentTimelineResponsePayload>,
    },
    #[serde(rename = "agent.background_work.list.response")]
    AgentBackgroundWorkListResponse {
        payload: Box<AgentBackgroundWorkListResponsePayload>,
    },
    #[serde(rename = "agent.background_work.stop.response")]
    AgentBackgroundWorkStopResponse {
        payload: Box<AgentBackgroundWorkStopResponsePayload>,
    },
    #[serde(rename = "agent.provider_subagents.update")]
    ProviderSubagentUpdate {
        payload: Box<ProviderSubagentUpdatePayload>,
    },
    #[serde(rename = "agent.background_work.update")]
    AgentBackgroundWorkUpdate {
        payload: Box<AgentBackgroundWorkUpdatePayload>,
    },
    #[serde(rename = "agent.detach.response")]
    AgentDetachResponse { payload: Box<AgentActionAck> },
    #[serde(rename = "agent_deleted")]
    AgentDeleted { payload: Box<AgentDeletedPayload> },
    #[serde(rename = "agent_archived")]
    AgentArchived { payload: Box<AgentArchivedPayload> },
    #[serde(rename = "update_agent_response")]
    UpdateAgentResponse { payload: Box<AgentActionAck> },
    #[serde(rename = "agent_update")]
    AgentUpdate { payload: Box<AgentUpdatePayload> },
    #[serde(rename = "agent_stream")]
    AgentStream { payload: Box<AgentStreamPayload> },
    #[serde(rename = "agent_permission_request")]
    AgentPermissionRequest {
        payload: Box<AgentPermissionRequestPayload>,
    },
    #[serde(rename = "agent_permission_resolved")]
    AgentPermissionResolved {
        payload: Box<AgentPermissionResolvedPayload>,
    },
    #[serde(rename = "agent_status")]
    AgentStatus { payload: Box<AgentStatusPayload> },
    #[serde(rename = "workspace_update")]
    WorkspaceUpdate { payload: Box<WorkspaceUpdateKind> },
    #[serde(rename = "agent.timeline.set_subscription.response")]
    AgentTimelineSetSubscriptionResponse {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<SetAgentTimelineSubscriptionResponsePayload>,
    },
    #[serde(rename = "session.events.set_subscription.response")]
    SessionEventsSetSubscriptionResponse {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<SessionEventsSetSubscriptionResponsePayload>,
    },
    #[serde(rename = "fetch_agent_timeline_response")]
    FetchAgentTimelineResponse {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<FetchAgentTimelineResponsePayload>,
    },
    #[serde(rename = "agent.timeline.append.response")]
    AgentTimelineAppendResponse {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<AgentTimelineAppendResponsePayload>,
    },
    #[serde(rename = "agent.timeline.search.response")]
    AgentTimelineSearchResponse {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<AgentTimelineSearchResponsePayload>,
    },
    #[serde(rename = "agent.timeline.list_prompts.response")]
    AgentTimelineListPromptsResponse {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<AgentTimelineListPromptsResponsePayload>,
    },
    #[serde(rename = "agent.timeline.replacement")]
    AgentTimelineReplacement {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<AgentTimelineReplacementPayload>,
    },
    #[serde(rename = "agent.timeline.rewind")]
    AgentTimelineRewind {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<AgentTimelineRewindPayload>,
    },
    #[serde(rename = "agent_attention_required")]
    AgentAttentionRequired {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<AgentAttentionRequiredPayload>,
    },
    #[serde(rename = "terminal_attention_required")]
    TerminalAttentionRequired {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<TerminalAttentionRequiredPayload>,
    },
    #[serde(rename = "wait_for_finish_response")]
    WaitForFinishResponse {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<WaitForFinishResponsePayload>,
    },
    #[serde(rename = "plugin.notification")]
    PluginNotification {
        #[serde(deserialize_with = "crate::json::deserialize_object")]
        payload: Box<PluginNotificationPayload>,
    },
    #[serde(rename = "plugin.catalog.get.response")]
    PluginCatalogGetResponse {
        payload: Box<PluginCatalogGetResponsePayload>,
    },
    #[serde(rename = "plugin.registry.list.response")]
    PluginRegistryListResponse {
        payload: Box<PluginRegistryListResponsePayload>,
    },
    #[serde(rename = "plugin.registry.get.response")]
    PluginRegistryGetResponse {
        payload: Box<PluginRegistryGetResponsePayload>,
    },
    #[serde(rename = "plugin.list.response")]
    PluginListResponse {
        payload: Box<PluginListResponsePayload>,
    },
    #[serde(rename = "plugin.logs.get.response")]
    PluginLogsGetResponse {
        payload: Box<PluginLogsGetResponsePayload>,
    },
    #[serde(rename = "plugin.directory.install.response")]
    PluginDirectoryInstallResponse {
        payload: Box<PluginMutationResponsePayload>,
    },
    #[serde(rename = "plugin.directory.inspect.response")]
    PluginDirectoryInspectResponse {
        payload: Box<PluginDirectoryInspectResponsePayload>,
    },
    #[serde(rename = "plugin.source.update.preview.response")]
    PluginUpdatePreviewResponse {
        payload: Box<PluginUpdateResponse<PluginUpdatePreview>>,
    },
    #[serde(rename = "plugin.source.update.apply.response")]
    PluginUpdateApplyResponse {
        payload: Box<PluginUpdateResponse<PluginUpdateApply>>,
    },
    #[serde(rename = "plugin.source.install.response")]
    PluginSourceInstallResponse {
        payload: Box<PluginMutationResponsePayload>,
    },
    #[serde(rename = "plugin.rpc.invoke.response")]
    PluginRpcInvokeResponse {
        payload: Box<PluginRpcInvokeResponsePayload>,
    },
    #[serde(rename = "plugin.rpc.subscribe.response")]
    PluginRpcSubscribeResponse {
        payload: Box<PluginRpcSubscribeResponsePayload>,
    },
    #[serde(rename = "plugin.rpc.event")]
    PluginRpcEvent { payload: Box<PluginRpcEventPayload> },
    #[serde(rename = "plugin.rpc.closed")]
    PluginRpcClosed {
        payload: Box<PluginRpcClosedPayload>,
    },
    #[serde(rename = "plugin.reload.response")]
    PluginReloadResponse {
        payload: Box<PluginMutationResponsePayload>,
    },
    #[serde(rename = "plugin.enable.response")]
    PluginEnableResponse {
        payload: Box<PluginMutationResponsePayload>,
    },
    #[serde(rename = "plugin.set_required.response")]
    PluginSetRequiredResponse {
        payload: Box<PluginMutationResponsePayload>,
    },
    #[serde(rename = "plugin.disable.response")]
    PluginDisableResponse {
        payload: Box<PluginMutationResponsePayload>,
    },
    #[serde(rename = "plugin.remove.response")]
    PluginRemoveResponse {
        payload: Box<PluginRemoveResponsePayload>,
    },
    #[serde(rename = "agent.provider.switch.response")]
    AgentProviderSwitchResponse {
        payload: Box<AgentProviderSwitchResponsePayload>,
    },
    #[serde(rename = "agent.rewind.response")]
    AgentRewindResponse {
        payload: Box<AgentRewindResponsePayload>,
    },
    #[serde(rename = "fetch_recent_provider_sessions_response")]
    FetchRecentProviderSessionsResponse {
        payload: Box<FetchRecentProviderSessionsResponsePayload>,
    },
    #[serde(rename = "clear_agent_attention_response")]
    ClearAgentAttentionResponse {
        payload: Box<ClearAgentAttentionResponsePayload>,
    },
    #[serde(rename = "push.unregister.response")]
    PushUnregisterResponse {
        payload: Box<PushUnregisterResponsePayload>,
    },
    #[serde(rename = "agent.fork_context.response")]
    AgentForkContextResponse {
        payload: Box<AgentForkContextResponsePayload>,
    },
    #[serde(rename = "fetch_workspace_response")]
    FetchWorkspaceResponse {
        payload: Box<FetchWorkspaceResponsePayload>,
    },
    #[serde(rename = "agent.metadata.update.response")]
    AgentMetadataUpdateResponse {
        payload: Box<AgentMetadataUpdateResponsePayload>,
    },
    #[serde(rename = "workspace.metadata.update.response")]
    WorkspaceMetadataUpdateResponse {
        payload: Box<WorkspaceMetadataUpdateResponsePayload>,
    },
    #[serde(rename = "workspace.label.update.response")]
    WorkspaceLabelUpdateResponse {
        payload: Box<WorkspaceLabelUpdateResponsePayload>,
    },
    #[serde(rename = "workspace.label.delete.response")]
    WorkspaceLabelDeleteResponse {
        payload: Box<WorkspaceLabelDeleteResponsePayload>,
    },
    #[serde(rename = "workspace.label.delete.inspect.response")]
    WorkspaceLabelDeleteInspectResponse {
        payload: Box<WorkspaceLabelDeleteInspectResponsePayload>,
    },
    #[serde(rename = "project.rename.response")]
    ProjectRenameResponse {
        payload: Box<ProjectRenameResponsePayload>,
    },
    #[serde(rename = "project.remove.response")]
    ProjectRemoveResponse {
        payload: Box<ProjectRemoveResponsePayload>,
    },
    #[serde(rename = "project.icon.set.response")]
    ProjectIconSetResponse {
        payload: Box<ProjectIconSetResponsePayload>,
    },
    #[serde(rename = "project.icon.get.response")]
    ProjectIconGetResponse {
        payload: Box<ProjectIconGetResponsePayload>,
    },
    #[serde(rename = "project_icon_response")]
    ProjectIconResponse {
        payload: Box<ProjectIconResponsePayload>,
    },
    #[serde(rename = "creation.subscribe.response")]
    CreationSubscribeResponse {
        payload: Box<CreationSubscribeResponsePayload>,
    },
    #[serde(rename = "workspace.create.update")]
    WorkspaceCreateUpdate { payload: Box<CreationUpdatePayload> },
    #[serde(rename = "agent.create.update")]
    AgentCreateUpdate { payload: Box<CreationUpdatePayload> },
    #[serde(rename = "workspace.title.set.response")]
    WorkspaceTitleSetResponse {
        payload: Box<WorkspaceTitleSetResponsePayload>,
    },
    #[serde(rename = "workspace.clear_attention.response")]
    WorkspaceClearAttentionResponse {
        payload: Box<WorkspaceClearAttentionResponsePayload>,
    },
    #[serde(rename = "workspace.mark_unread.response")]
    WorkspaceMarkUnreadResponse {
        payload: Box<WorkspaceMarkUnreadResponsePayload>,
    },
    #[serde(rename = "workspace.label.list.response")]
    WorkspaceLabelListResponse {
        payload: Box<WorkspaceLabelListResponsePayload>,
    },
    #[serde(rename = "workspace.label.update")]
    WorkspaceLabelUpdate {
        payload: Box<WorkspaceLabelUpdateKind>,
    },
    #[serde(rename = "workspace.label.assignment.set.response")]
    WorkspaceLabelAssignmentSetResponse {
        payload: Box<WorkspaceLabelAssignmentSetResponsePayload>,
    },
    #[serde(rename = "archive_workspace_response")]
    ArchiveWorkspaceResponse {
        payload: Box<ArchiveWorkspaceResponsePayload>,
    },
    #[serde(rename = "workspace.archive.inspect.response")]
    WorkspaceArchiveInspectResponse {
        payload: Box<WorkspaceArchiveInspectResponsePayload>,
    },
    #[serde(rename = "workspace.archive.undo.response")]
    WorkspaceArchiveUndoResponse {
        payload: Box<WorkspaceArchiveUndoResponsePayload>,
    },
    #[serde(rename = "workspace.pin.set.response")]
    WorkspacePinSetResponse {
        payload: Box<WorkspacePinSetResponsePayload>,
    },
    #[serde(rename = "project.list.response")]
    ProjectListResponse {
        payload: Box<ProjectListResponsePayload>,
    },
    /// Session event `project.update`.
    #[serde(rename = "project.update")]
    ProjectUpdate { payload: Box<ProjectUpdatePayload> },
    #[serde(rename = "daemon.update.progress")]
    DaemonUpdateProgress {
        payload: Box<DaemonUpdateProgressPayload>,
    },
    #[serde(rename = "daemon.update.response")]
    DaemonUpdateResponse { payload: Box<DaemonUpdateResult> },
    #[serde(rename = "provider.usage.list.response")]
    ProviderUsageListResponse {
        payload: Box<ProviderUsageListResponse>,
    },
    /// One report of a pending `usage.list_reports.request`.
    #[serde(rename = "usage.list_reports.update")]
    UsageListReportsUpdate {
        payload: Box<UsageListReportsUpdatePayload>,
    },
    #[serde(rename = "usage.list_reports.response")]
    UsageListReportsResponse {
        payload: Box<UsageListReportsResponsePayload>,
    },
    #[serde(rename = "checkout_status_response")]
    CheckoutStatusResponse { payload: Box<CheckoutStatusPayload> },
    /// Session event `checkout_status_update`.
    #[serde(rename = "checkout_status_update")]
    CheckoutStatusUpdate {
        payload: Box<CheckoutStatusUpdatePayload>,
    },
    #[serde(rename = "forge.search.response")]
    ForgeSearchResponse {
        payload: Box<crate::forge::ForgeSearchResponse>,
    },
    #[serde(rename = "github_search_response")]
    GithubSearchResponse {
        payload: Box<crate::forge::GithubSearchResponse>,
    },
    #[serde(rename = "checkout.forge.get_check_details.response")]
    CheckoutForgeGetCheckDetailsResponse {
        payload: Box<crate::forge::CheckoutForgeGetCheckDetailsResponse>,
    },
    #[serde(rename = "checkout.github.get_check_details.response")]
    CheckoutGithubGetCheckDetailsResponse {
        payload: Box<crate::forge::CheckoutForgeGetCheckDetailsResponse>,
    },
    #[serde(rename = "pull_request_timeline_response")]
    PullRequestTimelineResponse {
        payload: Box<crate::forge::PullRequestTimelineResponse>,
    },
    #[serde(rename = "checkout_pr_status_response")]
    CheckoutPrStatusResponse {
        payload: Box<CheckoutPrStatusPayload>,
    },
    #[serde(rename = "checkout_pr_create_response")]
    CheckoutPrCreateResponse {
        payload: Box<CheckoutPrCreateResponsePayload>,
    },
    #[serde(rename = "checkout_pr_merge_response")]
    CheckoutPrMergeResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "checkout_commit_response")]
    CheckoutCommitResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "checkout.refresh.response")]
    CheckoutRefreshResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "checkout.discard_changes.response")]
    CheckoutDiscardChangesResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "checkout_switch_branch_response")]
    CheckoutSwitchBranchResponse {
        payload: Box<CheckoutSwitchBranchResponsePayload>,
    },
    #[serde(rename = "stash_save_response")]
    StashSaveResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "stash_pop_response")]
    StashPopResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "stash_list_response")]
    StashListResponse {
        payload: Box<StashListResponsePayload>,
    },
    #[serde(rename = "checkout_merge_response")]
    CheckoutMergeResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "checkout_merge_from_base_response")]
    CheckoutMergeFromBaseResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "workspace.base_branch.set.response")]
    WorkspaceBaseBranchSetResponse {
        payload: Box<WorkspaceBaseBranchSetResponsePayload>,
    },
    #[serde(rename = "checkout.diff.get.response")]
    CheckoutDiffGetResponse {
        payload: Box<CheckoutDiffGetResponsePayload>,
    },
    #[serde(rename = "subscribe_checkout_diff_response")]
    SubscribeCheckoutDiffResponse {
        payload: Box<SubscribeCheckoutDiffResponsePayload>,
    },
    #[serde(rename = "checkout_diff_update")]
    CheckoutDiffUpdate {
        payload: Box<CheckoutDiffSubscriptionPayload>,
    },
    #[serde(rename = "diff.subscribe.response")]
    DiffSubscribeResponse {
        payload: Box<DiffSubscribeResponsePayload>,
    },
    #[serde(rename = "checkout_pull_response")]
    CheckoutPullResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "checkout_push_response")]
    CheckoutPushResponse {
        payload: Box<CheckoutMutationResponsePayload>,
    },
    #[serde(rename = "agent.skills.get_status.response")]
    AgentSkillsGetStatusResponse {
        payload: Box<AgentSkillsStatusPayload>,
    },
    #[serde(rename = "agent.skills.reconcile.response")]
    AgentSkillsReconcileResponse {
        payload: Box<AgentSkillsStatusPayload>,
    },
    #[serde(rename = "agent.skills.uninstall.response")]
    AgentSkillsUninstallResponse {
        payload: Box<AgentSkillsStatusPayload>,
    },
    #[serde(rename = "agent.skills.save_selection.response")]
    AgentSkillsSaveSelectionResponse {
        payload: Box<AgentSkillsSavePayload>,
    },
    #[serde(rename = "agent.skills.import_legacy_selection.response")]
    AgentSkillsImportLegacySelectionResponse {
        payload: Box<AgentSkillsImportPayload>,
    },
    #[serde(rename = "get_daemon_config_response")]
    GetDaemonConfigResponse {
        payload: Box<GetDaemonConfigResponsePayload>,
    },
    #[serde(rename = "hosts.list.response")]
    HostsListResponse {
        payload: Box<HostsListResponsePayload>,
    },
    #[serde(rename = "hosts.add.response")]
    HostsAddResponse {
        payload: Box<HostsAddResponsePayload>,
    },
    #[serde(rename = "hosts.update.response")]
    HostsUpdateResponse {
        payload: Box<HostsUpdateResponsePayload>,
    },
    #[serde(rename = "hosts.remove.response")]
    HostsRemoveResponse {
        payload: Box<HostsRemoveResponsePayload>,
    },
    #[serde(rename = "hosts.route.open.response")]
    HostsRouteOpenResponse {
        payload: Box<HostsRouteOpenResponsePayload>,
    },
    #[serde(rename = "hosts.link.open.response")]
    HostsLinkOpenResponse {
        payload: Box<HostsLinkOpenResponsePayload>,
    },
    #[serde(rename = "mcp_server.get_status.response")]
    McpServerGetStatusResponse {
        payload: Box<McpServerGetStatusResponsePayload>,
    },
    #[serde(rename = "mcp_server.configure.response")]
    McpServerConfigureResponse {
        payload: Box<McpServerConfigureResponsePayload>,
    },
    #[serde(rename = "mcp_server.access.list.response")]
    McpServerAccessListResponse {
        payload: Box<McpServerAccessListResponsePayload>,
    },
    #[serde(rename = "mcp_server.tokens.create.response")]
    McpServerTokensCreateResponse {
        payload: Box<McpServerTokensCreateResponsePayload>,
    },
    #[serde(rename = "mcp_server.credentials.revoke.response")]
    McpServerCredentialsRevokeResponse {
        payload: Box<McpServerCredentialsRevokeResponsePayload>,
    },
    #[serde(rename = "mcp_server.approvals.decide.response")]
    McpServerApprovalsDecideResponse {
        payload: Box<McpServerApprovalsDecideResponsePayload>,
    },
    #[serde(rename = "mcp_server.approval_codes.create.response")]
    McpServerApprovalCodesCreateResponse {
        payload: Box<McpServerApprovalCodesCreateResponsePayload>,
    },
    #[serde(rename = "mcp_server.status.changed")]
    McpServerStatusChanged {
        payload: Box<McpServerStatusChangedPayload>,
    },
    #[serde(rename = "mcp_server.access.changed")]
    McpServerAccessChanged {
        payload: Box<McpServerAccessChangedPayload>,
    },
    #[serde(rename = "authentication.list_sources.response")]
    AuthenticationListSourcesResponse {
        payload: Box<AuthenticationListSourcesResponsePayload>,
    },
    #[serde(rename = "authentication.start.response")]
    AuthenticationStartResponse {
        payload: Box<AuthenticationAttemptResponsePayload>,
    },
    #[serde(rename = "authentication.observe_attempt.response")]
    AuthenticationObserveAttemptResponse {
        payload: Box<AuthenticationObserveAttemptResponsePayload>,
    },
    #[serde(rename = "authentication.input.response")]
    AuthenticationInputResponse {
        payload: Box<AuthenticationAttemptResponsePayload>,
    },
    #[serde(rename = "authentication.cancel.response")]
    AuthenticationCancelResponse {
        payload: Box<AuthenticationCancelResponsePayload>,
    },
    #[serde(rename = "authentication.disconnect.response")]
    AuthenticationDisconnectResponse {
        payload: Box<AuthenticationDoneResponsePayload>,
    },
    #[serde(rename = "authentication.revoke.response")]
    AuthenticationRevokeResponse {
        payload: Box<AuthenticationDoneResponsePayload>,
    },
    #[serde(rename = "authentication.sources.update")]
    AuthenticationSourcesUpdate {
        payload: Box<AuthenticationSourcesUpdatePayload>,
    },
    #[serde(rename = "authentication.attempt.update")]
    AuthenticationAttemptUpdate {
        payload: Box<AuthenticationAttemptUpdatePayload>,
    },
    #[serde(rename = "tunnel.providers.list.response")]
    TunnelProvidersListResponse {
        payload: Box<TunnelProvidersListResponsePayload>,
    },
    #[serde(rename = "tunnel.exposures.list.response")]
    TunnelExposuresListResponse {
        payload: Box<TunnelExposuresListResponsePayload>,
    },
    #[serde(rename = "tunnel.exposure.open.response")]
    TunnelExposureOpenResponse {
        payload: Box<TunnelExposureOpenResponsePayload>,
    },
    #[serde(rename = "tunnel.exposure.close.response")]
    TunnelExposureCloseResponse {
        payload: Box<TunnelExposureCloseResponsePayload>,
    },
    #[serde(rename = "workspace.script.tunnel.open.response")]
    WorkspaceScriptTunnelOpenResponse {
        payload: Box<WorkspaceScriptTunnelResponsePayload>,
    },
    #[serde(rename = "workspace.script.tunnel.close.response")]
    WorkspaceScriptTunnelCloseResponse {
        payload: Box<WorkspaceScriptTunnelResponsePayload>,
    },
    #[serde(rename = "network.tunnel.create_ticket.response")]
    NetworkTunnelCreateTicketResponse {
        payload: Box<NetworkTunnelCreateTicketResponsePayload>,
    },
    #[serde(rename = "daemon.tailscale.set.response")]
    DaemonTailscaleSetResponse {
        payload: Box<DaemonTailscaleSetResponsePayload>,
    },
    #[serde(rename = "hosts.changed")]
    HostsChanged { payload: Box<HostsChangedPayload> },
    #[serde(rename = "hosts.route.frame")]
    HostsRouteFrame {
        payload: Box<HostsRouteFramePayload>,
    },
    #[serde(rename = "hosts.route.closed")]
    HostsRouteClosed {
        payload: Box<HostsRouteClosedPayload>,
    },
    #[serde(rename = "tunnel.exposure.changed")]
    TunnelExposureChanged {
        payload: Box<TunnelExposureChangedPayload>,
    },
    #[serde(rename = "set_daemon_config_response")]
    SetDaemonConfigResponse {
        payload: Box<SetDaemonConfigResponsePayload>,
    },
    #[serde(rename = "daemon.config.reload.response")]
    DaemonConfigReloadResponse {
        payload: Box<DaemonConfigReloadResponsePayload>,
    },
    #[serde(rename = "daemon.get_pairing_offer.response")]
    DaemonGetPairingOfferResponse {
        payload: Box<DaemonGetPairingOfferResponsePayload>,
    },
    #[serde(rename = "daemon.get_status.response")]
    DaemonGetStatusResponse {
        payload: Box<DaemonGetStatusResponsePayload>,
    },
    #[serde(rename = "list_provider_features_response")]
    ListProviderFeaturesResponse {
        payload: Box<crate::provider::ListProviderFeaturesResponsePayload>,
    },
    #[serde(rename = "list_available_providers_response")]
    ListAvailableProvidersResponse {
        payload: Box<crate::provider::ListAvailableProvidersResponsePayload>,
    },
    #[serde(rename = "refresh_providers_snapshot_response")]
    RefreshProvidersSnapshotResponse {
        payload: Box<crate::provider::RefreshProvidersSnapshotResponsePayload>,
    },
    #[serde(rename = "get_providers_snapshot_response")]
    GetProvidersSnapshotResponse {
        payload: Box<crate::provider::GetProvidersSnapshotResponsePayload>,
    },
    /// Session event `providers_snapshot_update`.
    #[serde(rename = "providers_snapshot_update")]
    ProvidersSnapshotUpdate {
        payload: Box<crate::provider::ProvidersSnapshotUpdatePayload>,
    },
    #[serde(rename = "provider.controls.list.response")]
    ProviderControlsListResponse {
        payload: Box<crate::provider::ProviderControlsListResponsePayload>,
    },
    #[serde(rename = "diagnostics.response")]
    DiagnosticsResponse {
        payload: Box<DiagnosticsResponsePayload>,
    },
    #[serde(rename = "directory_suggestions_response")]
    DirectorySuggestionsResponse {
        payload: Box<DirectorySuggestionsResponsePayload>,
    },
    #[serde(rename = "provider_diagnostic_response")]
    ProviderDiagnosticResponse {
        payload: Box<crate::provider::ProviderDiagnosticResponsePayload>,
    },
    #[serde(rename = "provider.installation.inspect.response")]
    ProviderInstallationInspectResponse {
        payload: Box<crate::provider::ProviderInstallationInspectResponsePayload>,
    },
    #[serde(rename = "provider.installation.check_updates.response")]
    ProviderInstallationCheckUpdatesResponse {
        payload: Box<crate::provider::ProviderInstallationCheckUpdatesResponsePayload>,
    },
    #[serde(rename = "provider.instance.secrets.set.response")]
    ProviderInstanceSecretsSetResponse {
        payload: Box<crate::provider::ProviderInstanceSecretsSetResponsePayload>,
    },
    #[serde(rename = "provider.installation.update.response")]
    ProviderInstallationUpdateResponse {
        payload: Box<crate::provider::ProviderInstallationUpdateResponsePayload>,
    },
    #[serde(rename = "provider.installation.update.subscribe.response")]
    ProviderInstallationUpdateSubscribeResponse {
        payload: Box<crate::provider::ProviderInstallationUpdateSubscribeResponsePayload>,
    },
    #[serde(rename = "provider.installation.update.progress")]
    ProviderInstallationUpdateProgress {
        payload: Box<crate::provider::ProviderInstallationUpdateProgressPayload>,
    },
    #[serde(rename = "provider.installation.update.cleared")]
    ProviderInstallationUpdateCleared {
        payload: Box<crate::provider::ProviderInstallationUpdateClearedPayload>,
    },
    #[serde(rename = "list_commands_response")]
    ListCommandsResponse {
        payload: Box<crate::ListCommandsResponse>,
    },
    #[serde(rename = "list_provider_models_response")]
    ListProviderModelsResponse {
        payload: Box<crate::provider::ListProviderModelsResponsePayload>,
    },
    #[serde(rename = "list_provider_modes_response")]
    ListProviderModesResponse {
        payload: Box<crate::provider::ListProviderModesResponsePayload>,
    },
    #[serde(rename = "file_explorer_response")]
    FileExplorerResponse {
        payload: Box<crate::FileExplorerResponsePayload>,
    },
    #[serde(rename = "fs.file.subscribe.response")]
    FsFileSubscribeResponse {
        payload: Box<crate::FsFileSubscribeResponsePayload>,
    },
    #[serde(rename = "fs.file.unsubscribe.response")]
    FsFileUnsubscribeResponse {
        payload: Box<crate::FsFileUnsubscribeResponsePayload>,
    },
    #[serde(rename = "fs.file.write.response")]
    FsFileWriteResponse {
        payload: Box<crate::FsFileWriteResponsePayload>,
    },
    #[serde(rename = "fs.entry.create.response")]
    FsEntryCreateResponse {
        payload: Box<crate::FsEntryCreateResponsePayload>,
    },
    #[serde(rename = "fs.entry.rename.response")]
    FsEntryRenameResponse {
        payload: Box<crate::FsEntryRenameResponsePayload>,
    },
    #[serde(rename = "fs.entry.duplicate.response")]
    FsEntryDuplicateResponse {
        payload: Box<crate::FsEntryDuplicateResponsePayload>,
    },
    #[serde(rename = "fs.entry.delete.response")]
    FsEntryDeleteResponse {
        payload: Box<crate::FsEntryDeleteResponsePayload>,
    },
    #[serde(rename = "file_download_token_response")]
    FileDownloadTokenResponse {
        payload: Box<crate::FileDownloadTokenResponsePayload>,
    },
    #[serde(rename = "schedule/list/response")]
    ScheduleListResponse {
        payload: Box<crate::ScheduleListResponsePayload>,
    },
    #[serde(rename = "schedule/create/response")]
    ScheduleCreateResponse {
        payload: Box<crate::ScheduleCreateResponsePayload>,
    },
    #[serde(rename = "schedule/inspect/response")]
    ScheduleInspectResponse {
        payload: Box<crate::ScheduleInspectResponsePayload>,
    },
    #[serde(rename = "schedule/logs/response")]
    ScheduleLogsResponse {
        payload: Box<crate::ScheduleLogsResponsePayload>,
    },
    #[serde(rename = "schedule/pause/response")]
    SchedulePauseResponse {
        payload: Box<crate::SchedulePauseResponsePayload>,
    },
    #[serde(rename = "schedule/resume/response")]
    ScheduleResumeResponse {
        payload: Box<crate::ScheduleResumeResponsePayload>,
    },
    #[serde(rename = "schedule/delete/response")]
    ScheduleDeleteResponse {
        payload: Box<crate::ScheduleDeleteResponsePayload>,
    },
    #[serde(rename = "schedule/run-once/response")]
    ScheduleRunOnceResponse {
        payload: Box<crate::ScheduleRunOnceResponsePayload>,
    },
    #[serde(rename = "schedule/update/response")]
    ScheduleUpdateResponse {
        payload: Box<crate::ScheduleUpdateResponsePayload>,
    },
    #[serde(rename = "fs.file.update")]
    FsFileUpdate {
        payload: Box<crate::FsFileUpdatePayload>,
    },
    #[serde(rename = "file.upload.response")]
    FileUploadResponse {
        payload: Box<crate::provider::FileUploadResponsePayload>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionPongPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_sent_at: Option<i64>,
    pub server_received_at: i64,
    pub server_sent_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionReleaseResponsePayload {
    pub request_id: String,
    pub subscription_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCreateResponsePayload {
    pub request_id: String,
    pub agent: RequiredNullable<Box<AgentSnapshot>>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub creation: Option<crate::workspace::CreationSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum AgentUpdatePayload {
    #[serde(rename = "upsert")]
    Upsert {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        agent: Box<AgentSnapshot>,
        #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
        project: OptionalNullable<crate::workspace::ProjectPlacement>,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        generation: Option<String>,
        #[serde(
            default,
            deserialize_with = "deserialize_optional_positive_js_safe_u64",
            serialize_with = "serialize_optional_positive_js_safe_u64",
            skip_serializing_if = "Option::is_none"
        )]
        seq: Option<u64>,
    },
    #[serde(rename = "remove")]
    Remove {
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        subscription_id: Option<String>,
        agent_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        generation: Option<String>,
        #[serde(
            default,
            deserialize_with = "deserialize_optional_positive_js_safe_u64",
            serialize_with = "serialize_optional_positive_js_safe_u64",
            skip_serializing_if = "Option::is_none"
        )]
        seq: Option<u64>,
    },
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentStreamPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    pub agent_id: String,
    pub event: AgentStreamEvent,
    pub timestamp: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_nonnegative_js_safe_u64"
    )]
    pub seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch: Option<String>,
}

impl<'de> Deserialize<'de> for AgentStreamPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AgentStreamPayloadObject {
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            subscription_id: Option<String>,
            agent_id: String,
            event: AgentStreamEvent,
            timestamp: String,
            #[serde(
                default,
                deserialize_with = "deserialize_optional_nonnegative_js_safe_u64"
            )]
            seq: Option<u64>,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            epoch: Option<String>,
        }

        let wire: AgentStreamPayloadObject = crate::json::deserialize_object(deserializer)?;
        Ok(Self {
            subscription_id: wire.subscription_id,
            agent_id: wire.agent_id,
            event: wire.event,
            timestamp: wire.timestamp,
            seq: wire.seq,
            epoch: wire.epoch,
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPermissionRequestPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    pub agent_id: String,
    pub request: AgentPermissionRequest,
}

impl<'de> Deserialize<'de> for AgentPermissionRequestPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AgentPermissionRequestPayloadObject {
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            subscription_id: Option<String>,
            agent_id: String,
            #[serde(deserialize_with = "crate::json::deserialize_object")]
            request: AgentPermissionRequest,
        }

        let wire: AgentPermissionRequestPayloadObject =
            crate::json::deserialize_object(deserializer)?;
        Ok(Self {
            subscription_id: wire.subscription_id,
            agent_id: wire.agent_id,
            request: wire.request,
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPermissionResolvedPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    pub agent_id: String,
    pub request_id: String,
    pub resolution: AgentPermissionResponse,
}

impl<'de> Deserialize<'de> for AgentPermissionResolvedPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct AgentPermissionResolvedPayloadObject {
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            subscription_id: Option<String>,
            agent_id: String,
            request_id: String,
            resolution: AgentPermissionResponse,
        }

        let wire: AgentPermissionResolvedPayloadObject =
            crate::json::deserialize_object(deserializer)?;
        Ok(Self {
            subscription_id: wire.subscription_id,
            agent_id: wire.agent_id,
            request_id: wire.request_id,
            resolution: wire.resolution,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatusPayload {
    pub agent_id: String,
    pub status: String,
    pub info: Box<AgentSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RpcErrorPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub request_type: Option<String>,
    pub error: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<String>,
}

/// Upstream `ActivityLogPayloadSchema.type`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivityLogEntryType {
    Transcript,
    Assistant,
    ToolCall,
    ToolResult,
    Error,
    System,
}

/// Upstream `ActivityLogPayloadSchema` (`packages/protocol/src/messages.ts`).
///
/// Upstream uses `z.coerce.date()`. Normalize epoch milliseconds and date-only
/// strings to UTC while preserving validated ISO timestamps.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActivityLogPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    pub id: String,
    pub timestamp: String,
    #[serde(rename = "type")]
    pub kind: ActivityLogEntryType,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, Value>>,
}

fn deserialize_activity_timestamp<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    use serde::de::Error;

    let timestamp = match Value::deserialize(deserializer)? {
        Value::String(date) if date.len() == 10 => format!("{date}T00:00:00.000Z"),
        Value::String(timestamp) => timestamp,
        Value::Number(number) => {
            let millis = number
                .as_f64()
                .ok_or_else(|| D::Error::custom("invalid epoch millis"))?;
            if millis.abs() > 8_640_000_000_000_000.0 {
                return Err(D::Error::custom("epoch millis outside JS Date range"));
            }
            return Ok(iso8601_utc_from_unix_ms(millis as i64));
        }
        _ => {
            return Err(D::Error::custom(
                "expected a date string or epoch milliseconds",
            ));
        }
    };
    if timestamp.starts_with(['+', '-']) {
        let bytes = timestamp.as_bytes();
        if !matches!(bytes.len(), 23 | 27)
            || !bytes[1..7].iter().all(u8::is_ascii_digit)
            || timestamp.starts_with("-000000")
        {
            return Err(D::Error::custom("invalid extended ISO timestamp"));
        }
        // The last four digits preserve the Gregorian 400-year leap cycle for either sign.
        crate::validated::IsoDateTimeString::new(&timestamp[3..]).map_err(D::Error::custom)?;
        return Ok(timestamp);
    }
    crate::validated::IsoDateTimeString::new(timestamp)
        .map(String::from)
        .map_err(D::Error::custom)
}

// Same UTC conversion as the daemon router.
fn iso8601_utc_from_unix_ms(milliseconds: i64) -> String {
    let seconds = milliseconds.div_euclid(1_000);
    let milliseconds = milliseconds.rem_euclid(1_000);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day % 3_600 / 60;
    let second = seconds_of_day % 60;
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{year:+07}")
    };
    format!(
        "{}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hour, minute, second, milliseconds
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let days = days_since_epoch + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + if month <= 2 { 1 } else { 0 }, month, day)
}

impl<'de> Deserialize<'de> for ActivityLogPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ActivityLogPayloadObject {
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            subscription_id: Option<String>,
            id: String,
            #[serde(deserialize_with = "deserialize_activity_timestamp")]
            timestamp: String,
            #[serde(rename = "type")]
            kind: ActivityLogEntryType,
            content: String,
            #[serde(
                default,
                deserialize_with = "crate::json::deserialize_optional_nonnull"
            )]
            metadata: Option<BTreeMap<String, Value>>,
        }

        let wire: ActivityLogPayloadObject = crate::json::deserialize_object(deserializer)?;
        Ok(Self {
            subscription_id: wire.subscription_id,
            id: wire.id,
            timestamp: wire.timestamp,
            kind: wire.kind,
            content: wire.content,
            metadata: wire.metadata,
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ServerCapabilityState {
    pub enabled: bool,
    pub reason: String,
}

#[derive(Deserialize)]
struct ServerCapabilityStateWire {
    enabled: bool,
    reason: String,
}

impl<'de> Deserialize<'de> for ServerCapabilityState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom("expected an object"));
        }
        let wire =
            ServerCapabilityStateWire::deserialize(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            enabled: wire.enabled,
            reason: wire.reason,
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ServerVoiceCapabilities {
    pub dictation: ServerCapabilityState,
    pub voice: ServerCapabilityState,
}

#[derive(Deserialize)]
struct ServerVoiceCapabilitiesWire {
    dictation: ServerCapabilityState,
    voice: ServerCapabilityState,
}

impl<'de> Deserialize<'de> for ServerVoiceCapabilities {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom("expected an object"));
        }
        let wire =
            ServerVoiceCapabilitiesWire::deserialize(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            dictation: wire.dictation,
            voice: wire.voice,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice: Option<ServerVoiceCapabilities>,
    /// Only an explicit false disables PR creation and merge for a forge.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub pull_request_writes: Option<BTreeMap<String, bool>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentCreatedStatusLiteral;
impl Serialize for AgentCreatedStatusLiteral {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("agent_created")
    }
}
impl<'de> Deserialize<'de> for AgentCreatedStatusLiteral {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "agent_created" {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("expected agent_created"))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentCreateFailedStatusLiteral;
impl Serialize for AgentCreateFailedStatusLiteral {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("agent_create_failed")
    }
}
impl<'de> Deserialize<'de> for AgentCreateFailedStatusLiteral {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "agent_create_failed" {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("expected agent_create_failed"))
        }
    }
}

// Status forwarding retains the raw fields. Apply the same snapshot pruning
// as the wire reader when a caller asks for a typed status.
fn deserialize_status_agent<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Box<AgentSnapshot>, D::Error> {
    let mut agent = Value::deserialize(deserializer)?;
    prune_agent_snapshot(&mut agent, &WirePath::new(), &mut Vec::new());
    serde_json::from_value(agent).map_err(serde::de::Error::custom)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCreatedStatusPayload {
    pub status: AgentCreatedStatusLiteral,
    pub agent_id: String,
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_status_agent")]
    pub agent: Box<AgentSnapshot>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentResumedStatusLiteral;
impl Serialize for AgentResumedStatusLiteral {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("agent_resumed")
    }
}
impl<'de> Deserialize<'de> for AgentResumedStatusLiteral {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "agent_resumed" {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("expected agent_resumed"))
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[serde(bound(deserialize = "Size: Deserialize<'de>"))]
pub struct AgentResumedStatusPayload<Size = u64> {
    pub status: AgentResumedStatusLiteral,
    pub agent_id: String,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeline_size: Option<Size>,
    #[serde(deserialize_with = "deserialize_status_agent")]
    pub agent: Box<AgentSnapshot>,
}

impl AgentResumedStatusPayload {
    pub fn from_status_value(value: &Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentRefreshedStatusLiteral;
impl Serialize for AgentRefreshedStatusLiteral {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("agent_refreshed")
    }
}
impl<'de> Deserialize<'de> for AgentRefreshedStatusLiteral {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "agent_refreshed" {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("expected agent_refreshed"))
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[serde(bound(deserialize = "Size: Deserialize<'de>"))]
pub struct AgentRefreshedStatusPayload<Size = u64> {
    pub status: AgentRefreshedStatusLiteral,
    pub agent_id: String,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeline_size: Option<Size>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub history_diverged: Option<bool>,
}

impl AgentRefreshedStatusPayload {
    pub fn from_status_value(value: &Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCreateFailedStatusPayload {
    pub status: AgentCreateFailedStatusLiteral,
    pub request_id: String,
    pub error: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_code: Option<String>,
}

/// The server-info payload is intentionally passthrough in upstream. Core fields
/// are typed here; every additional current/future field is retained in `extra`.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfoStatusPayload {
    pub status: ServerInfoStatusLiteral,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub protocol_version: Option<i64>,
    pub server_id: TrimmedNonEmptyString,
    pub hostname: Option<String>,
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub machine_kind: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub permissions: Option<Vec<DaemonPermission>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub desktop_managed: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub password_configured: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub password_managed_by_env: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub local_credential_auth: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ServerCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<ServerFeatures>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerInfoStatusLiteral;
impl Serialize for ServerInfoStatusLiteral {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("server_info")
    }
}
impl<'de> Deserialize<'de> for ServerInfoStatusLiteral {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "server_info" {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("expected server_info"))
        }
    }
}

fn is_known_boolean_server_feature(key: &str) -> bool {
    matches!(
        key,
        "agentRequestReceipts"
            | "workspaceRequestReceipts"
            | "creationLifecycle"
            | "hubAgentRpc"
            | "internalAgents"
            | "internalWorkspaces"
            | "backgroundWorkspaces"
            | "backgroundAgents"
            | "discoveryQuery"
            | "toolPolicyEvaluation"
            | "providersSnapshot"
            | "connectedHosts"
            | "hostMultiplexing"
            | "usageSetting"
            | "usageSources"
            | "daemonToolsConfig"
            | "providerInstallation"
            | "providersSnapshotCwd"
            | "directorySync"
            | WORKSPACE_LABELS_FEATURE
            | "terminalCollection"
            | "workspaceBaseBranch"
            | "checkoutWorktreeList"
            | "worktreeRefActions"
            | "workspaceSetupRun"
            | "workspaceTerminals"
            | "checkoutForgeSetAutoMerge"
            | "checkoutGithubSetAutoMerge"
            | "githubCheckDetails"
            | "forgeCheckDetails"
            | "forgeSearch"
            | "daemonStatusRpc"
            | "tailscale"
            | "connectedClients"
            | "daemonConfigReload"
            | "speechSettings"
            | "relayConfig"
            | PUSH_TOKEN_REVOCATION_FEATURE
            | PUSH_NOTIFICATION_PREFERENCES_FEATURE
            | "plugins"
            | "pluginManagement"
            | "pluginLogs"
            | "pluginRequired"
            | "pluginGitManagement"
            | "pluginSourceInstallation"
            | "pluginSourceUpdates"
            | PLUGIN_REGISTRY_FEATURE
            | PLUGIN_REGISTRY_SCORECARDS_FEATURE
            | "pluginThemes"
            | "pluginSettings"
            | "pluginTimelineItems"
            | "pluginSubscriptions"
            | "pluginNotifications"
            | "tunnelProviders"
            | "mcpServer"
            | "mcpServerOAuth"
            | "workspaceScriptTunnels"
            | "usageReportUpdates"
            | "skillManagement"
            | "idleRuntimeCleanupSetting"
            | "resumeOnStartupSetting"
            | "metadataGenerationInstructions"
            | "terminal-restore-modes"
            | "terminal-input-mode-replay"
            | "terminal-size-ownership"
            | "terminal-palette-ownership"
            | "terminal-grapheme-widths"
            | REWIND_FEATURE
            | TIMELINE_REWIND_OPERATIONS_FEATURE
            | "providerSwitching"
            | "agentTimelinePromptIndex"
            | "agentHistorySearch"
            | "archivedAgentsFilter"
            | "checkoutRefresh"
            | "checkoutCommitPaths"
            | "workspaceMultiplicity"
            | "projectRemove"
            | "projectAdd"
            | "worktreeRestore"
            | "workspaceRecovery"
            | WORKSPACE_ARCHIVE_LIST_FEATURE
            | WORKSPACE_ARCHIVE_UNDO_FEATURE
            | WORKSPACE_ARCHIVE_WARNINGS_FEATURE
            | PROJECTLESS_WORKSPACES_FEATURE
            | "workspaceFileEditing"
            | "fileByteWrites"
            | "providerUsageList"
            | "pluginAuthentication"
            | "agentDetach"
            | "agentThinkingUpdate"
            | "daemonAccounts"
            | "daemonDiagnostics"
            | "daemonSelfUpdate"
            | "terminalsSurviveRestart"
            | AGENT_FORK_CONTEXT_FEATURE
            | AGENT_FORK_CONTEXT_CURSOR_FEATURE
            | "providerSubagents"
            | "agentBackgroundWork"
            | "agentBackgroundWorkStop"
            | "projectedSubagentTimeline"
            | "wholeTurnTimeline"
            | "providerSubagentNesting"
            | "workspacePinning"
            | WORKSPACE_MARK_UNREAD_FEATURE
            | "hubRelationship"
            | "relayProtectedSecurity"
            | "projectGithubClone"
            | "workspaceGithubRepositorySearch"
            | "projectCreateDirectory"
            | "projectList"
            | "projectSuggestions"
            | "commitsList"
            | "commitBaseClassification"
            | "providerRemoval"
            | "hopliteProvider"
            | "fxProvider"
            | "gooseProvider"
            | "hermesProvider"
            | IMPORT_SESSION_WORKSPACE_TARGET_FEATURE
            | IMPORT_SESSION_SEARCH_FEATURE
            | "forgeProviders"
            | "selectiveAgentTimeline"
            | "timelineFreshnessCheck"
            | "explicitEventSubscriptions"
            | "ownedSubscriptions"
            | "providerOptionControls"
            | "entityMetadata"
            | "diffSubscription"
            | "workspaceSetupObservation"
            | "workspaceSortTimes"
            | "canonicalSubmittedPrompts"
            | "agentMessageProvenance"
            | "agentMessageBatching"
            | "agentActiveTurnBehaviors"
            | "nonAgentMessageQueue"
            | AGENT_MESSAGE_QUEUE_FEATURE
            | "agentTurnIdentity"
            | "stableProjectIdentity"
            | "workspaceScriptManagement"
            | "projectCustomIcon"
            | "fsEntryOps"
            | "fsEntryDuplicate"
            | "checkoutDiscardChanges"
            | "checkoutDiffAll"
            | "agentProfiles"
            | "agentConfigApply"
            | "networkTunnel"
            | "routedNetworkTunnel"
            | "providerShownModels"
            | "uploadedImageAttachments"
    )
}

/// Named transport flags plus the recognized boolean flags used by existing
/// clients. Future keys round-trip without being advertised to those clients.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerFeatures {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_chunking_v1: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_codecs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_password_management: Option<bool>,
    #[serde(flatten)]
    pub flags: BTreeMap<String, Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ServerFeatures {
    pub fn from_flags(flags: BTreeMap<String, Value>) -> Self {
        Self {
            flags,
            ..Self::default()
        }
    }
}

impl std::ops::Deref for ServerFeatures {
    type Target = BTreeMap<String, Value>;
    fn deref(&self) -> &Self::Target {
        &self.flags
    }
}

impl<'a> IntoIterator for &'a ServerFeatures {
    type Item = (&'a String, &'a Value);
    type IntoIter = std::collections::btree_map::Iter<'a, String, Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.flags.iter()
    }
}

impl<'de> Deserialize<'de> for ServerFeatures {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut features = Self::default();
        for (key, value) in BTreeMap::<String, Value>::deserialize(d)? {
            match key.as_str() {
                "frameCodecs" => {
                    features.frame_codecs =
                        deserialize_frame_codecs(value).map_err(D::Error::custom)?
                }
                "binaryChunkingV1" => {
                    features.binary_chunking_v1 =
                        Some(bool::deserialize(value).map_err(D::Error::custom)?)
                }
                "daemonPasswordManagement" => {
                    features.daemon_password_management =
                        Some(bool::deserialize(value).map_err(D::Error::custom)?)
                }
                _ if is_known_boolean_server_feature(&key) => {
                    if !value.is_boolean() {
                        return Err(D::Error::custom("expected a boolean server feature value"));
                    }
                    features.flags.insert(key, value);
                }
                _ => {
                    features.extra.insert(key, value);
                }
            }
        }
        Ok(features)
    }
}

fn normalize_server_capabilities(value: Option<Value>) -> Option<ServerCapabilities> {
    serde_json::from_value(value?).ok()
}

#[cfg(test)]
mod pr_write_capabilities {
    use super::*;
    use serde_json::json;

    #[test]
    fn pull_request_writes_round_trip() {
        let wire = json!({"pullRequestWrites":{"gitea":false,"github":true}});
        let info: ServerInfoStatusPayload = serde_json::from_value(json!({
            "status":"server_info", "serverId":"test", "capabilities":wire
        }))
        .unwrap();
        let caps = info.capabilities.unwrap();
        assert_eq!(
            caps.pull_request_writes,
            Some(BTreeMap::from([
                ("gitea".into(), false),
                ("github".into(), true)
            ]))
        );
        assert_eq!(serde_json::to_value(caps).unwrap(), wire);
    }

    #[test]
    fn legacy_capabilities_omit_pull_request_writes() {
        let wire = json!({"other":true});
        let caps: ServerCapabilities = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(caps.pull_request_writes, None);
        assert_eq!(serde_json::to_value(caps).unwrap(), wire);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerInfoWire {
    status: ServerInfoStatusLiteral,
    #[serde(default, deserialize_with = "deserialize_optional_safe_integer")]
    protocol_version: Option<i64>,
    server_id: TrimmedNonEmptyString,
    #[serde(default)]
    hostname: Option<Value>,
    #[serde(default)]
    version: Option<Value>,
    #[serde(default)]
    machine_kind: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull"
    )]
    source_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull"
    )]
    permissions: Option<Vec<DaemonPermission>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull"
    )]
    desktop_managed: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull"
    )]
    password_configured: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull"
    )]
    password_managed_by_env: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull"
    )]
    local_credential_auth: Option<bool>,
    #[serde(default)]
    capabilities: Option<Value>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull"
    )]
    features: Option<ServerFeatures>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl<'de> Deserialize<'de> for ServerInfoStatusPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ServerInfoWire::deserialize(deserializer)?;
        fn nullable_trimmed_string(value: Option<Value>) -> Option<String> {
            match value {
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                _ => None,
            }
        }
        Ok(Self {
            status: wire.status,
            protocol_version: wire.protocol_version,
            server_id: wire.server_id,
            hostname: nullable_trimmed_string(wire.hostname),
            version: nullable_trimmed_string(wire.version),
            machine_kind: wire.machine_kind,
            source_id: wire.source_id,
            permissions: wire.permissions,
            desktop_managed: wire.desktop_managed,
            password_configured: wire.password_configured,
            password_managed_by_env: wire.password_managed_by_env,
            local_credential_auth: wire.local_credential_auth,
            capabilities: normalize_server_capabilities(wire.capabilities),
            features: wire.features,
            extra: wire.extra,
        })
    }
}

/// The typed status payload: `server_info`. Every other status decodes as
/// [`SessionOutboundMessage::OtherStatus`] with an [`OtherStatusPayload`].
pub type StatusPayload = ServerInfoStatusPayload;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DaemonUpdatePhase {
    Starting,
    Downloading,
    Installing,
    Complete,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonUpdateProgressPayload {
    pub request_id: String,
    pub phase: DaemonUpdatePhase,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonUpdateResult {
    pub request_id: String,
    pub success: bool,
    pub error: RequiredNullable<String>,
    pub previous_version: RequiredNullable<String>,
    pub new_version: RequiredNullable<String>,
}

wire_literal!(ShutdownRequestedStatusLiteral, "shutdown_requested");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownRequestedAck {
    pub status: ShutdownRequestedStatusLiteral,
    pub client_id: String,
    pub request_id: String,
}

impl From<ShutdownRequestedAck> for OtherStatusPayload {
    fn from(payload: ShutdownRequestedAck) -> Self {
        Self {
            status: "shutdown_requested".to_owned(),
            fields: BTreeMap::from([
                ("clientId".to_owned(), Value::String(payload.client_id)),
                ("requestId".to_owned(), Value::String(payload.request_id)),
            ]),
        }
    }
}

wire_literal!(DaemonConfigChangedStatusLiteral, "daemon_config_changed");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonConfigChangedStatusPayload<Config = Value> {
    pub status: DaemonConfigChangedStatusLiteral,
    pub config: Config,
}

impl From<DaemonConfigChangedStatusPayload> for OtherStatusPayload {
    fn from(payload: DaemonConfigChangedStatusPayload) -> Self {
        Self {
            status: "daemon_config_changed".to_owned(),
            fields: BTreeMap::from([("config".to_owned(), payload.config)]),
        }
    }
}

wire_literal!(RestartRequestedStatusLiteral, "restart_requested");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RestartRequestedAck {
    pub status: RestartRequestedStatusLiteral,
    pub client_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<String>,
    pub request_id: String,
}

impl From<RestartRequestedAck> for OtherStatusPayload {
    fn from(ack: RestartRequestedAck) -> Self {
        let mut fields = BTreeMap::from([
            ("clientId".to_owned(), Value::String(ack.client_id)),
            ("requestId".to_owned(), Value::String(ack.request_id)),
        ]);
        if let Some(reason) = ack.reason {
            fields.insert("reason".to_owned(), Value::String(reason));
        }
        Self {
            status: "restart_requested".to_owned(),
            fields,
        }
    }
}

wire_literal!(PluginCatalogChangedStatusLiteral, "plugin_catalog_changed");
wire_literal!(
    PluginSettingsChangedStatusLiteral,
    "plugin_settings_changed"
);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCatalogChangedStatusPayload {
    pub status: PluginCatalogChangedStatusLiteral,
    pub plugin_id: crate::validated::PluginId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginSettingsChangedStatusPayload {
    pub status: PluginSettingsChangedStatusLiteral,
    pub plugin_id: crate::validated::PluginId,
    pub settings_id: String,
}

/// Typed views of the v1 statuses. The schema accepts any number for
/// `timelineSize`, while existing daemon producers use integer counts.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(untagged)]
pub enum KnownStatusPayload {
    AgentCreated(AgentCreatedStatusPayload),
    AgentCreateFailed(AgentCreateFailedStatusPayload),
    AgentResumed(AgentResumedStatusPayload<serde_json::Number>),
    AgentRefreshed(AgentRefreshedStatusPayload<serde_json::Number>),
    RestartRequested(RestartRequestedAck),
    ShutdownRequested(ShutdownRequestedAck),
    DaemonConfigChanged(DaemonConfigChangedStatusPayload<MutableDaemonConfig>),
    PluginCatalogChanged(PluginCatalogChangedStatusPayload),
    PluginSettingsChanged(PluginSettingsChangedStatusPayload),
}

impl<'de> Deserialize<'de> for KnownStatusPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        OtherStatusPayload::deserialize(deserializer)?
            .known()
            .ok_or_else(|| <D::Error as serde::de::Error>::custom("unknown status"))?
            .map_err(serde::de::Error::custom)
    }
}

/// A non-`server_info` status payload, kept verbatim.
///
/// Upstream `StatusMessageSchema` is `{ status: string }.passthrough()`: every
/// status string is valid on the wire (`error`, `agent_created`,
/// `agent_create_failed`, `daemon_config_changed`, `plugin_catalog_changed`,
/// future values, ...). Typed views such as [`AgentCreatedStatusPayload`] can be
/// parsed from [`OtherStatusPayload::to_value`] when a caller needs one.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct OtherStatusPayload {
    pub status: String,
    #[serde(flatten)]
    pub fields: BTreeMap<String, Value>,
}

impl OtherStatusPayload {
    /// Unknown statuses return `None`. Invalid known payloads return a schema
    /// error without changing the original fields used for wire forwarding.
    pub fn known(&self) -> Option<Result<KnownStatusPayload, serde_json::Error>> {
        use KnownStatusPayload::*;
        Some(match self.status.as_str() {
            "agent_created" => serde_json::from_value(self.to_value()).map(AgentCreated),
            "agent_create_failed" => serde_json::from_value(self.to_value()).map(AgentCreateFailed),
            "agent_resumed" => serde_json::from_value(self.to_value()).map(AgentResumed),
            "agent_refreshed" => serde_json::from_value(self.to_value()).map(AgentRefreshed),
            "restart_requested" => serde_json::from_value(self.to_value()).map(RestartRequested),
            "shutdown_requested" => serde_json::from_value(self.to_value()).map(ShutdownRequested),
            "daemon_config_changed" => {
                serde_json::from_value(self.to_value()).map(DaemonConfigChanged)
            }
            "plugin_catalog_changed" => {
                serde_json::from_value(self.to_value()).map(PluginCatalogChanged)
            }
            "plugin_settings_changed" => {
                serde_json::from_value(self.to_value()).map(PluginSettingsChanged)
            }
            _ => return None,
        })
    }

    /// The payload as one JSON object, `status` included.
    pub fn to_value(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("status".to_owned(), Value::String(self.status.clone()));
        for (key, value) in &self.fields {
            object.insert(key.clone(), value.clone());
        }
        Value::Object(object)
    }

    /// A string field such as `message` on `status/error`.
    pub fn str_field(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(Value::as_str)
    }

    pub fn shutdown_requested(&self) -> Option<Result<ShutdownRequestedAck, serde_json::Error>> {
        (self.status == "shutdown_requested").then(|| serde_json::from_value(self.to_value()))
    }

    pub fn daemon_config_changed(
        &self,
    ) -> Option<Result<DaemonConfigChangedStatusPayload, serde_json::Error>> {
        (self.status == "daemon_config_changed").then(|| serde_json::from_value(self.to_value()))
    }

    /// Typed view of a restart acknowledgement, if this is one.
    pub fn restart_requested(&self) -> Option<Result<RestartRequestedAck, serde_json::Error>> {
        (self.status == "restart_requested").then(|| serde_json::from_value(self.to_value()))
    }

    /// The `usage_report_changed` status for `report` (upstream
    /// `UsageReportChangedStatusPayloadSchema`).
    pub fn usage_report_changed(report: &UsageReportEntry) -> Result<Self, serde_json::Error> {
        let mut fields = BTreeMap::new();
        fields.insert("report".to_owned(), serde_json::to_value(report)?);
        Ok(Self {
            status: USAGE_REPORT_CHANGED_STATUS.to_owned(),
            fields,
        })
    }

    /// The report of a `usage_report_changed` status: `None` for other
    /// statuses, an error when the report does not match the upstream schema.
    pub fn usage_report(&self) -> Option<Result<UsageReportEntry, serde_json::Error>> {
        if self.status != USAGE_REPORT_CHANGED_STATUS {
            return None;
        }
        let report = self.fields.get("report").cloned().unwrap_or(Value::Null);
        Some(serde_json::from_value(report))
    }
}

impl<'de> Deserialize<'de> for OtherStatusPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Value::Object(mut object) = Value::deserialize(deserializer)? else {
            return Err(serde::de::Error::custom("expected a status payload object"));
        };
        let Some(Value::String(status)) = object.remove("status") else {
            return Err(serde::de::Error::custom(
                "expected a string status in the status payload",
            ));
        };
        if status == "server_info" {
            return Err(serde::de::Error::custom(
                "server_info statuses decode as ServerInfoStatusPayload",
            ));
        }
        Ok(Self {
            status,
            fields: object.into_iter().collect(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WireDecodeError {
    pub message: String,
    pub unknown_variant: bool,
    pub skipped: Vec<WirePath>,
}

pub type WirePath = Vec<WirePathSegment>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WirePathSegment {
    Key(String),
    Index(usize),
}

impl fmt::Display for WireDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WireDecodeError {}

impl WireDecodeError {
    fn malformed(error: impl fmt::Display) -> Self {
        Self {
            message: error.to_string(),
            unknown_variant: false,
            skipped: Vec::new(),
        }
    }

    fn unknown(type_name: impl Into<String>) -> Self {
        Self {
            message: format!("unknown message variant `{}`", type_name.into()),
            unknown_variant: true,
            skipped: Vec::new(),
        }
    }

    fn unknown_enum_value(enum_name: &str, value: &Value) -> Self {
        let value = value.as_str().unwrap_or("<non-string>");
        Self {
            message: format!("unknown {enum_name} `{value}`"),
            unknown_variant: true,
            skipped: Vec::new(),
        }
    }
}

pub type WireDecodeResult<T> = Result<T, WireDecodeError>;

/// Successful wire read plus original paths of skipped array elements, including
/// unknown variants and malformed attachments discarded during normalization.
#[derive(Clone, Debug, PartialEq)]
pub struct WireRead<T> {
    pub data: T,
    pub skipped: Vec<WirePath>,
}

fn wire_key(key: &str) -> WirePathSegment {
    WirePathSegment::Key(key.to_owned())
}

fn wire_child(path: &WirePath, key: &str) -> WirePath {
    let mut child = path.clone();
    child.push(wire_key(key));
    child
}

fn wire_segment_text<'a>(segment: &'a WirePathSegment) -> Cow<'a, str> {
    match segment {
        WirePathSegment::Key(key) => Cow::Borrowed(key.as_str()),
        WirePathSegment::Index(index) => Cow::Owned(index.to_string()),
    }
}

fn compare_wire_path_segments(left: &WirePathSegment, right: &WirePathSegment) -> Ordering {
    if left == right {
        return Ordering::Equal;
    }
    if let (WirePathSegment::Index(left), WirePathSegment::Index(right)) = (left, right) {
        return left.cmp(right);
    }
    let left_text = wire_segment_text(left);
    let right_text = wire_segment_text(right);
    left_text
        .as_ref()
        .cmp(right_text.as_ref())
        .then_with(|| match (left, right) {
            (WirePathSegment::Key(_), WirePathSegment::Index(_)) => Ordering::Less,
            (WirePathSegment::Index(_), WirePathSegment::Key(_)) => Ordering::Greater,
            _ => Ordering::Equal,
        })
}

fn compare_wire_paths(left: &WirePath, right: &WirePath) -> Ordering {
    for (left_segment, right_segment) in left.iter().zip(right) {
        let ordering = compare_wire_path_segments(left_segment, right_segment);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn is_wire_path_prefix(prefix: &WirePath, path: &WirePath) -> bool {
    prefix.len() <= path.len() && prefix.iter().zip(path).all(|(left, right)| left == right)
}

fn outermost_wire_paths(mut elements: Vec<WirePath>) -> Vec<WirePath> {
    elements.sort_by(compare_wire_paths);
    let mut kept: Vec<WirePath> = Vec::new();
    for element in elements {
        if kept
            .last()
            .is_some_and(|previous| is_wire_path_prefix(previous, &element))
        {
            continue;
        }
        kept.push(element);
    }
    kept
}

fn prune_array_elements(
    items: &mut Vec<Value>,
    path: &WirePath,
    output: &mut Vec<WirePath>,
    mut should_prune: impl FnMut(&Value) -> bool,
) {
    let indexes: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| should_prune(item).then_some(index))
        .collect();
    for index in indexes.iter().rev() {
        items.remove(*index);
    }
    for index in indexes {
        let mut skipped = path.clone();
        skipped.push(WirePathSegment::Index(index));
        output.push(skipped);
    }
}

fn prune_array_field(
    value: &mut Value,
    key: &str,
    path: &WirePath,
    output: &mut Vec<WirePath>,
    should_prune: impl FnMut(&Value) -> bool,
) {
    if let Some(items) = value.get_mut(key).and_then(Value::as_array_mut) {
        prune_array_elements(items, &wire_child(path, key), output, should_prune);
    }
}

fn has_unknown_enum_value(value: &Value, known_values: &[&str]) -> bool {
    !value
        .as_str()
        .is_some_and(|value| known_values.contains(&value))
}

fn prune_enum_array_field(
    value: &mut Value,
    key: &str,
    path: &WirePath,
    output: &mut Vec<WirePath>,
    known_values: &'static [&'static str],
) {
    prune_array_field(value, key, path, output, |item| {
        has_unknown_enum_value(item, known_values)
    });
}

fn prune_variant_array_field(
    value: &mut Value,
    key: &str,
    discriminator: &str,
    path: &WirePath,
    output: &mut Vec<WirePath>,
    known_tags: &'static [&'static str],
) {
    prune_array_field(value, key, path, output, |item| {
        crate::json::has_unknown_variant_discriminator(item, discriminator, known_tags)
    });
}

fn prune_agent_session_config(value: &mut Value, path: &WirePath, output: &mut Vec<WirePath>) {
    let tool_policy_path = wire_child(path, "toolPolicy");
    if let Some(tool_policy) = value.get_mut("toolPolicy") {
        prune_variant_array_field(
            tool_policy,
            "preapproved",
            "kind",
            &tool_policy_path,
            output,
            &["mcp", "tool"],
        );
    }
}

fn prune_agent_create_fields(value: &mut Value, path: &WirePath, output: &mut Vec<WirePath>) {
    if let Some(config) = value.get_mut("config") {
        prune_agent_session_config(config, &wire_child(path, "config"), output);
    }
    prune_variant_array_field(
        value,
        "attachments",
        "type",
        path,
        output,
        &[
            "forge_change_request",
            "forge_issue",
            "github_pr",
            "github_issue",
            "text",
            "review",
            "uploaded_file",
        ],
    );
}

fn prune_permission_request_actions(
    permission: &mut Value,
    permission_path: &WirePath,
    output: &mut Vec<WirePath>,
) {
    prune_array_field(
        permission,
        "actions",
        permission_path,
        output,
        permission_action_has_prunable_unknown_enum,
    );
}

fn prune_permission_request_detail_commands(
    permission: &mut Value,
    permission_path: &WirePath,
    output: &mut Vec<WirePath>,
) {
    let detail_path = wire_child(permission_path, "detail");
    let Some(detail) = permission.get_mut("detail") else {
        return;
    };
    if detail.get("type").and_then(Value::as_str) != Some("worktree_setup") {
        return;
    }
    prune_array_field(
        detail,
        "commands",
        &detail_path,
        output,
        worktree_setup_command_has_prunable_unknown_status,
    );
}

fn prune_agent_pending_permissions(value: &mut Value, path: &WirePath, output: &mut Vec<WirePath>) {
    let permissions_path = wire_child(path, "pendingPermissions");
    let Some(permissions) = value
        .get_mut("pendingPermissions")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for (index, permission) in permissions.iter_mut().enumerate() {
        let mut permission_path = permissions_path.clone();
        permission_path.push(WirePathSegment::Index(index));
        prune_permission_request_actions(permission, &permission_path, output);
        prune_permission_request_detail_commands(permission, &permission_path, output);
    }
    prune_array_elements(
        permissions,
        &permissions_path,
        output,
        permission_request_has_prunable_unknown_kind,
    );
}

fn prune_agent_snapshot(value: &mut Value, path: &WirePath, output: &mut Vec<WirePath>) {
    prune_array_field(value, "features", path, output, |item| {
        crate::json::has_unknown_variant_discriminator(item, "type", &["toggle", "select"])
            || feature_select_has_prunable_unknown_desktop_trigger(item)
    });
    prune_array_field(value, "controls", path, output, |item| {
        crate::json::has_unknown_variant_discriminator(item, "type", &["toggle", "select"])
            || control_select_has_prunable_unknown_desktop_trigger(item)
    });
    prune_agent_pending_permissions(value, path, output);
    prune_array_field(
        value,
        "sessionMetrics",
        path,
        output,
        metric_has_prunable_unknown_tone,
    );
}

fn prune_agent_snapshot_field(
    value: &mut Value,
    key: &str,
    path: &WirePath,
    output: &mut Vec<WirePath>,
) {
    if let Some(snapshot) = value.get_mut(key).filter(|snapshot| snapshot.is_object()) {
        prune_agent_snapshot(snapshot, &wire_child(path, key), output);
    }
}

const AGENT_STATUS_VALUES: &[&str] = &["initializing", "idle", "running", "error", "closed"];
const ATTENTION_REASON_VALUES: &[&str] = &["finished", "error", "permission"];
const AGENT_SEARCH_MATCH_FIELD_VALUES: &[&str] = &["workspace", "title", "branch", "project"];
const AGENT_METRIC_TONE_VALUES: &[&str] = &["default", "ok", "warning", "danger"];

fn search_match_has_prunable_unknown_field(item: &Value) -> bool {
    if !item.is_object()
        || !has_unknown_present_enum_value(item.get("field"), AGENT_SEARCH_MATCH_FIELD_VALUES)
    {
        return false;
    }
    let Some(ranges) = item.get("ranges").and_then(Value::as_array) else {
        return true;
    };
    ranges
        .iter()
        .all(|range| serde_json::from_value::<AgentSearchMatchRange>((*range).clone()).is_ok())
}

fn search_match_is_malformed(item: &Value) -> bool {
    if search_match_has_prunable_unknown_field(item) {
        return false;
    }
    !item.is_object() || serde_json::from_value::<AgentSearchMatch>((*item).clone()).is_err()
}

fn entry_has_malformed_search_match_element(entry: &Value) -> bool {
    entry
        .get("searchMatches")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(search_match_is_malformed))
}

fn array_has_malformed_unprunable_object_element<T>(
    value: Option<&Value>,
    is_prunable: impl Fn(&Value) -> bool,
) -> bool
where
    T: for<'de> Deserialize<'de>,
{
    value.and_then(Value::as_array).is_some_and(|items| {
        items.iter().any(|item| {
            if is_prunable(item) {
                false
            } else {
                !item.is_object() || serde_json::from_value::<T>((*item).clone()).is_err()
            }
        })
    })
}

fn array_has_malformed_object_element<T>(value: Option<&Value>) -> bool
where
    T: for<'de> Deserialize<'de>,
{
    array_has_malformed_unprunable_object_element::<T>(value, |_| false)
}

fn variant_array_has_malformed_known_element<T>(
    value: Option<&Value>,
    known_tags: &'static [&'static str],
    has_additional_prunable_element: fn(&Value) -> bool,
) -> bool
where
    T: for<'de> Deserialize<'de>,
{
    array_has_malformed_unprunable_object_element::<T>(value, |item| {
        crate::json::has_unknown_variant_discriminator(item, "type", known_tags)
            || has_additional_prunable_element(item)
    })
}

fn metric_array_has_malformed_element(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|items| {
        items.iter().any(|item| {
            if metric_has_prunable_unknown_tone(item) {
                false
            } else {
                !item.is_object() || serde_json::from_value::<AgentMetric>((*item).clone()).is_err()
            }
        })
    })
}

fn entry_has_malformed_nested_array_element(entry: &Value) -> bool {
    if entry_has_malformed_search_match_element(entry) {
        return true;
    }
    let Some(agent) = entry.get("agent") else {
        return false;
    };
    array_has_malformed_object_element::<AgentMode>(agent.get("availableModes"))
        || array_has_malformed_unprunable_object_element::<AgentPermissionRequest>(
            agent.get("pendingPermissions"),
            permission_request_has_prunable_unknown_kind,
        )
        || metric_array_has_malformed_element(agent.get("sessionMetrics"))
        || variant_array_has_malformed_known_element::<AgentFeature>(
            agent.get("features"),
            &["toggle", "select"],
            feature_select_has_prunable_unknown_desktop_trigger,
        )
        || variant_array_has_malformed_known_element::<AgentOptionControl>(
            agent.get("controls"),
            &["toggle", "select"],
            control_select_has_prunable_unknown_desktop_trigger,
        )
}

fn metric_has_prunable_unknown_tone(item: &Value) -> bool {
    item.is_object() && has_unknown_present_enum_value(item.get("tone"), AGENT_METRIC_TONE_VALUES)
}

fn prune_agent_search_matches(
    entry: &mut Value,
    entry_path: &WirePath,
    output: &mut Vec<WirePath>,
) {
    prune_array_field(
        entry,
        "searchMatches",
        entry_path,
        output,
        search_match_has_prunable_unknown_field,
    );
}

fn has_unknown_present_enum_value(value: Option<&Value>, known_values: &[&str]) -> bool {
    value.is_some_and(|value| has_unknown_enum_value(value, known_values))
}

fn has_unknown_nullable_enum_value(value: Option<&Value>, known_values: &[&str]) -> bool {
    value.is_some_and(|value| !value.is_null() && has_unknown_enum_value(value, known_values))
}

fn fetch_agents_entry_has_unknown_enum_failure(entry: &Value) -> bool {
    let Some(agent) = entry.get("agent") else {
        return false;
    };
    has_unknown_present_enum_value(agent.get("status"), AGENT_STATUS_VALUES)
        || has_unknown_nullable_enum_value(agent.get("attentionReason"), ATTENTION_REASON_VALUES)
}

fn prune_permissions(value: &mut Value, key: &str, path: &WirePath, output: &mut Vec<WirePath>) {
    prune_array_field(value, key, path, output, |permission| {
        DaemonPermission::deserialize(permission).is_err()
    });
}

// Only these attachment arrays use NormalizedAttachments, which silently
// discards malformed known attachments as well as unknown types.
fn prune_normalized_attachments(value: &mut Value, path: &WirePath, output: &mut Vec<WirePath>) {
    prune_array_field(value, "attachments", path, output, |item| {
        AgentAttachment::deserialize(item).is_err()
    });
}

fn prune_inbound_unknown_variants(value: &mut Value) -> Vec<WirePath> {
    let mut output = Vec::new();
    if type_tag(value) == Some("hello") {
        let root = Vec::new();
        prune_permissions(value, "sessionPermissions", &root, &mut output);
        return output;
    }
    if type_tag(value) != Some("session") {
        return output;
    }
    let message_type = value.get("message").and_then(type_tag).map(str::to_owned);
    let base = vec![wire_key("message")];
    match message_type.as_deref() {
        Some("agent.create.request") | Some("create_agent_request") => {
            if let Some(message) = value.get_mut("message") {
                prune_agent_create_fields(message, &base, &mut output);
            }
        }
        Some("hub.execution.agent.create.request") => {
            if let Some(message) = value.get_mut("message") {
                prune_agent_session_config(message, &base, &mut output);
            }
        }
        Some("send_agent_message_request" | "agent.provider.switch.request") => {
            if let Some(message) = value.get_mut("message") {
                prune_normalized_attachments(message, &base, &mut output);
            }
        }
        Some("workspace.create.request" | "create_paseo_worktree_request") => {
            if let Some(message) = value.get_mut("message") {
                if message_type.as_deref() == Some("create_paseo_worktree_request") {
                    prune_normalized_attachments(message, &base, &mut output);
                } else if let Some(agent) = message.get_mut("agent") {
                    prune_agent_create_fields(agent, &wire_child(&base, "agent"), &mut output);
                }
                if let Some(context) = message.get_mut("firstAgentContext") {
                    prune_normalized_attachments(
                        context,
                        &wire_child(&base, "firstAgentContext"),
                        &mut output,
                    );
                }
            }
        }
        Some("fetch_agents_request" | "fetch_agent_history_request") => {
            if let Some(filter) = value
                .get_mut("message")
                .and_then(|message| message.get_mut("filter"))
            {
                prune_enum_array_field(
                    filter,
                    "statuses",
                    &wire_child(&base, "filter"),
                    &mut output,
                    &["initializing", "idle", "running", "error", "closed"],
                );
            }
        }
        Some("session.events.set_subscription.request") => {
            if let Some(message) = value.get_mut("message") {
                prune_unknown_string_array_field(
                    message,
                    "events",
                    &base,
                    &mut output,
                    SESSION_EVENT_SUBSCRIPTION_VALUES,
                );
            }
        }
        _ => {}
    }
    output
}

/// Drops string elements outside `known_values`. Non-string elements are
/// malformed (a Zod `invalid_type` issue, not an unknown variant) and are kept so
/// the decode fails.
fn prune_unknown_string_array_field(
    value: &mut Value,
    key: &str,
    path: &WirePath,
    output: &mut Vec<WirePath>,
    known_values: &'static [&'static str],
) {
    prune_array_field(value, key, path, output, |item| {
        item.as_str()
            .is_some_and(|item| !known_values.contains(&item))
    });
}

fn prune_stream_todo_items(message: &mut Value, base: &WirePath, output: &mut Vec<WirePath>) {
    let item_path = base
        .iter()
        .cloned()
        .chain([wire_key("payload"), wire_key("event"), wire_key("item")])
        .collect::<Vec<_>>();
    let Some(event) = message
        .get_mut("payload")
        .and_then(|payload| payload.get_mut("event"))
    else {
        return;
    };
    if event.get("type").and_then(Value::as_str) != Some("timeline") {
        return;
    }
    let Some(item) = event.get_mut("item") else {
        return;
    };
    if item.get("type").and_then(Value::as_str) != Some("todo") {
        return;
    }
    prune_array_field(item, "items", &item_path, output, |todo| {
        crate::agent::has_unknown_todo_status(todo)
    });
}

fn prune_stream_event_metrics(message: &mut Value, base: &WirePath, output: &mut Vec<WirePath>) {
    let event_path = base
        .iter()
        .cloned()
        .chain([wire_key("payload"), wire_key("event")])
        .collect::<Vec<_>>();
    let Some(event) = message
        .get_mut("payload")
        .and_then(|payload| payload.get_mut("event"))
    else {
        return;
    };
    let metrics_key = match event.get("type").and_then(Value::as_str) {
        Some("turn_completed") => "metrics",
        Some("timeline") => "turnMetrics",
        _ => return,
    };
    prune_array_field(
        event,
        metrics_key,
        &event_path,
        output,
        metric_has_prunable_unknown_tone,
    );
}

fn prune_stream_permission_requested_fields(
    message: &mut Value,
    base: &WirePath,
    output: &mut Vec<WirePath>,
) {
    let request_path = base
        .iter()
        .cloned()
        .chain([wire_key("payload"), wire_key("event"), wire_key("request")])
        .collect::<Vec<_>>();
    let Some(event) = message
        .get_mut("payload")
        .and_then(|payload| payload.get_mut("event"))
    else {
        return;
    };
    if event.get("type").and_then(Value::as_str) != Some("permission_requested") {
        return;
    }
    if let Some(request) = event.get_mut("request") {
        prune_permission_request_actions(request, &request_path, output);
        prune_permission_request_detail_commands(request, &request_path, output);
    }
}

fn prune_agent_permission_request_fields(
    message: &mut Value,
    base: &WirePath,
    output: &mut Vec<WirePath>,
) {
    let request_path = base
        .iter()
        .cloned()
        .chain([wire_key("payload"), wire_key("request")])
        .collect::<Vec<_>>();
    if let Some(request) = message
        .get_mut("payload")
        .and_then(|payload| payload.get_mut("request"))
    {
        prune_permission_request_actions(request, &request_path, output);
        prune_permission_request_detail_commands(request, &request_path, output);
    }
}

fn outbound_permission_request(frame: &Value) -> Option<&Value> {
    if type_tag(frame) != Some("session") {
        return None;
    }
    let message = frame.get("message")?;
    match type_tag(message)? {
        "agent_stream" => {
            let event = message.get("payload")?.get("event")?;
            if type_tag(event) != Some("permission_requested") {
                return None;
            }
            event.get("request")
        }
        "agent_permission_request" => message.get("payload")?.get("request"),
        _ => None,
    }
}

fn outbound_permission_request_json_pointer(frame: &Value) -> Option<&'static str> {
    if type_tag(frame) != Some("session") {
        return None;
    }
    let message = frame.get("message")?;
    match type_tag(message)? {
        "agent_stream" => {
            let event = message.get("payload")?.get("event")?;
            (type_tag(event) == Some("permission_requested"))
                .then_some("/message/payload/event/request")
        }
        "agent_permission_request" => Some("/message/payload/request"),
        _ => None,
    }
}

fn outbound_permission_request_kind_is_missing_or_nonstring(frame: &Value) -> bool {
    outbound_permission_request(frame).is_some_and(|request| {
        request.is_object() && !request.get("kind").is_some_and(Value::is_string)
    })
}

fn outbound_permission_request_unknown_kind(frame: &Value) -> Option<Value> {
    let request = outbound_permission_request(frame)?;
    if !permission_request_has_skippable_unknown_kind(request) {
        return None;
    }
    let unknown_kind = request.get("kind")?.clone();

    let mut validation_frame = frame.clone();
    let validation_request =
        validation_frame.pointer_mut(outbound_permission_request_json_pointer(frame)?)?;
    validation_request["kind"] = Value::String("other".to_owned());
    if permission_detail_has_unknown_string_type(validation_request) {
        validation_request.as_object_mut()?.remove("detail");
    }
    prune_outbound_unknown_variants(&mut validation_frame);
    serde_json::from_value::<WSOutboundMessage>(validation_frame)
        .is_ok()
        .then_some(unknown_kind)
}

fn timeline_tool_call_unknown_worktree_command_status(frame: &Value) -> Option<Value> {
    if type_tag(frame) != Some("session") {
        return None;
    }
    let message = frame.get("message")?;
    if type_tag(message) != Some("agent_stream") {
        return None;
    }
    let event = message.get("payload")?.get("event")?;
    if type_tag(event) != Some("timeline") {
        return None;
    }
    let item = event.get("item")?;
    if type_tag(item) != Some("tool_call") {
        return None;
    }
    let detail = item.get("detail")?;
    if type_tag(detail) != Some("worktree_setup") {
        return None;
    }
    let commands = detail.get("commands")?.as_array()?;
    if !commands
        .iter()
        .any(worktree_setup_command_has_unknown_string_status)
    {
        return None;
    }

    let mut validation_frame = frame.clone();
    prune_outbound_unknown_variants(&mut validation_frame);
    let mut first_unknown = None;
    if let Some(commands) = validation_frame
        .pointer_mut("/message/payload/event/item/detail/commands")
        .and_then(Value::as_array_mut)
    {
        for command in commands {
            if worktree_setup_command_has_unknown_string_status(command) {
                if first_unknown.is_none() {
                    first_unknown = command.get("status").cloned();
                }
                command["status"] = Value::String("completed".to_owned());
            }
        }
    }
    if first_unknown.is_some()
        && serde_json::from_value::<WSOutboundMessage>(validation_frame).is_ok()
    {
        first_unknown
    } else {
        None
    }
}

fn prune_daemon_sessions(message: &mut Value, base: &WirePath, output: &mut Vec<WirePath>) {
    let Some(sessions) = message
        .pointer_mut("/payload/sessions")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let path = wire_child(&wire_child(base, "payload"), "sessions");
    for (index, session) in sessions.iter_mut().enumerate() {
        let mut session_path = path.clone();
        session_path.push(WirePathSegment::Index(index));
        prune_permissions(session, "permissions", &session_path, output);
    }
    prune_array_elements(sessions, &path, output, |session| {
        session
            .get("clientType")
            .is_some_and(|v| ClientType::deserialize(v).is_err())
            || session
                .get("transport")
                .is_some_and(|v| DaemonSessionTransport::deserialize(v).is_err())
            || session
                .get("ipSource")
                .is_some_and(|v| !v.is_null() && DaemonSessionIpSource::deserialize(v).is_err())
    });
}

fn prune_outbound_unknown_variants(value: &mut Value) -> Vec<WirePath> {
    let mut output = Vec::new();
    if type_tag(value) != Some("session") {
        return output;
    }
    let message_type = value.get("message").and_then(type_tag).map(str::to_owned);
    let base = vec![wire_key("message")];
    let Some(message) = value.get_mut("message") else {
        return output;
    };
    match message_type.as_deref() {
        Some("daemon.clients.list.response" | "daemon.clients.changed") => {
            prune_daemon_sessions(message, &base, &mut output);
        }
        Some("agent.provider_subagents.update") => {
            if let Some(payload) = message.get_mut("payload")
                && payload.get("kind").and_then(Value::as_str) == Some("timeline")
                && let Some(item) = payload.get_mut("item")
            {
                prune_timeline_item_nested_arrays(
                    item,
                    &wire_child(&wire_child(&base, "payload"), "item"),
                    &mut output,
                );
            }
        }
        Some("agent.provider_subagents.timeline.get.response") => {
            if let Some(rows) = message
                .pointer_mut("/payload/rows")
                .and_then(Value::as_array_mut)
            {
                let path = wire_child(&wire_child(&base, "payload"), "rows");
                for (index, row) in rows.iter_mut().enumerate() {
                    if let Some(item) = row.get_mut("item") {
                        let mut row_path = path.clone();
                        row_path.push(WirePathSegment::Index(index));
                        prune_timeline_item_nested_arrays(
                            item,
                            &wire_child(&row_path, "item"),
                            &mut output,
                        );
                    }
                }
            }
        }
        Some("clear_agent_attention_response") => {
            if let Some(agents) = message
                .pointer_mut("/payload/agents")
                .and_then(Value::as_array_mut)
            {
                let path = wire_child(&wire_child(&base, "payload"), "agents");
                for (index, agent) in agents.iter_mut().enumerate() {
                    let mut agent_path = path.clone();
                    agent_path.push(WirePathSegment::Index(index));
                    prune_agent_snapshot(agent, &agent_path, &mut output);
                }
            }
        }
        Some("creation.subscribe.response") => {
            if let Some(snapshot) = message.pointer_mut("/payload/snapshot") {
                let path = wire_child(&wire_child(&base, "payload"), "snapshot");
                prune_agent_snapshot_field(snapshot, "agent", &path, &mut output);
            }
        }
        Some("agent_stream") => {
            prune_stream_todo_items(message, &base, &mut output);
            prune_stream_event_metrics(message, &base, &mut output);
            prune_stream_permission_requested_fields(message, &base, &mut output);
        }
        Some("agent_permission_request") => {
            prune_agent_permission_request_fields(message, &base, &mut output);
        }
        Some("agent_status") => {
            if let Some(payload) = message.get_mut("payload") {
                prune_agent_snapshot_field(
                    payload,
                    "info",
                    &wire_child(&base, "payload"),
                    &mut output,
                );
            }
        }
        Some("agent_update") => {
            if let Some(payload) = message.get_mut("payload")
                && payload.get("kind").and_then(Value::as_str) == Some("upsert")
            {
                prune_agent_snapshot_field(
                    payload,
                    "agent",
                    &wire_child(&base, "payload"),
                    &mut output,
                );
            }
        }
        Some("agent.create.response" | "workspace.create.response") => {
            if let Some(payload) = message.get_mut("payload") {
                let payload_path = wire_child(&base, "payload");
                prune_agent_snapshot_field(payload, "agent", &payload_path, &mut output);
                if let Some(creation) = payload.get_mut("creation") {
                    prune_agent_snapshot_field(
                        creation,
                        "agent",
                        &wire_child(&payload_path, "creation"),
                        &mut output,
                    );
                }
            }
        }
        Some(
            "cancel_agent_response"
            | "fetch_agent_response"
            | "workspace.create.update"
            | "agent.create.update",
        ) => {
            if let Some(payload) = message.get_mut("payload") {
                prune_agent_snapshot_field(
                    payload,
                    "agent",
                    &wire_child(&base, "payload"),
                    &mut output,
                );
            }
        }
        Some("fetch_agents_response" | "fetch_agent_history_response") => {
            if let Some(entries) = message
                .get_mut("payload")
                .and_then(|payload| payload.get_mut("entries"))
                .and_then(Value::as_array_mut)
            {
                let payload_path = wire_child(&base, "payload");
                let entries_path = wire_child(&payload_path, "entries");
                let mut skipped_indexes = Vec::new();
                for (index, entry) in entries.iter_mut().enumerate() {
                    let mut entry_path = entries_path.clone();
                    entry_path.push(WirePathSegment::Index(index));
                    let skip_entry = fetch_agents_entry_has_unknown_enum_failure(entry)
                        && !entry_has_malformed_nested_array_element(entry);
                    let mut nested_output = Vec::new();
                    prune_agent_search_matches(entry, &entry_path, &mut nested_output);
                    prune_agent_snapshot_field(entry, "agent", &entry_path, &mut nested_output);
                    if skip_entry {
                        skipped_indexes.push(index);
                        output.push(entry_path);
                    }
                    output.append(&mut nested_output);
                }
                for index in skipped_indexes.iter().rev() {
                    entries.remove(*index);
                }
            }
        }
        Some("status") => {
            if let Some(payload) = message.get_mut("payload") {
                let path = wire_child(&base, "payload");
                match type_status(payload) {
                    Some("server_info") => {
                        prune_permissions(payload, "permissions", &path, &mut output);
                    }
                    Some("agent_created" | "agent_resumed") => {
                        prune_agent_snapshot_field(payload, "agent", &path, &mut output);
                    }
                    _ => {}
                }
            }
        }
        Some("agent.timeline.set_subscription.response") => {
            let agents_path = wire_child(&wire_child(&base, "payload"), "agents");
            if let Some(agents) = message
                .get_mut("payload")
                .and_then(|payload| payload.get_mut("agents"))
                .and_then(Value::as_object_mut)
            {
                for (agent_id, snapshot) in agents.iter_mut() {
                    if snapshot.is_object() {
                        prune_agent_snapshot(
                            snapshot,
                            &wire_child(&agents_path, agent_id),
                            &mut output,
                        );
                    }
                }
            }
        }
        Some("fetch_agent_timeline_response") => {
            if let Some(payload) = message.get_mut("payload") {
                let payload_path = wire_child(&base, "payload");
                prune_agent_snapshot_field(payload, "agent", &payload_path, &mut output);
                prune_timeline_entries(payload, &payload_path, &mut output);
            }
        }
        Some("wait_for_finish_response") => {
            if let Some(payload) = message.get_mut("payload") {
                prune_agent_snapshot_field(
                    payload,
                    "final",
                    &wire_child(&base, "payload"),
                    &mut output,
                );
            }
        }
        _ => {}
    }
    outermost_wire_paths(output)
}

fn type_status(payload: &Value) -> Option<&str> {
    payload.get("status").and_then(Value::as_str)
}

/// Prunes `fetch_agent_timeline_response.payload.entries` the way upstream's
/// `safeParseSkippingUnknownVariants` does: unknown values inside nested lists
/// (`collapsed`, `turnMetrics[].tone`, todo items, worktree setup commands) drop
/// only that nested element; an unknown tag or enum value elsewhere in an entry
/// (item type, tool call detail type or status, ...) drops the whole entry.
/// Malformed known entries are kept so the decode fails.
fn prune_timeline_entries(
    payload: &mut Value,
    payload_path: &WirePath,
    output: &mut Vec<WirePath>,
) {
    let entries_path = wire_child(payload_path, "entries");
    let Some(entries) = payload.get_mut("entries").and_then(Value::as_array_mut) else {
        return;
    };
    let mut skipped_indexes = Vec::new();
    for (index, entry) in entries.iter_mut().enumerate() {
        if !entry.is_object() {
            continue;
        }
        let mut entry_path = entries_path.clone();
        entry_path.push(WirePathSegment::Index(index));
        prune_unknown_string_array_field(
            entry,
            "collapsed",
            &entry_path,
            output,
            crate::timeline::AGENT_TIMELINE_COLLAPSE_VALUES,
        );
        prune_array_field(
            entry,
            "turnMetrics",
            &entry_path,
            output,
            metric_has_prunable_unknown_tone,
        );
        let item_path = wire_child(&entry_path, "item");
        if let Some(item) = entry.get_mut("item") {
            prune_timeline_item_nested_arrays(item, &item_path, output);
        }
        if timeline_entry_is_unknown_variant(entry) {
            skipped_indexes.push(index);
            output.push(entry_path);
        }
    }
    for index in skipped_indexes.iter().rev() {
        entries.remove(*index);
    }
}

fn prune_timeline_item_nested_arrays(
    item: &mut Value,
    item_path: &WirePath,
    output: &mut Vec<WirePath>,
) {
    match type_tag(item) {
        Some("todo") => {
            prune_array_field(item, "items", item_path, output, |todo| {
                crate::agent::has_unknown_todo_status(todo)
            });
        }
        Some("tool_call") => {
            let detail_path = wire_child(item_path, "detail");
            if let Some(detail) = item
                .get_mut("detail")
                .filter(|detail| type_tag(detail) == Some("worktree_setup"))
            {
                prune_array_field(
                    detail,
                    "commands",
                    &detail_path,
                    output,
                    worktree_setup_command_has_prunable_unknown_status,
                );
            }
        }
        _ => {}
    }
}

/// An entry whose decode fails only because of a tag or enum value this reader
/// does not know. Serde reports both through `Error::unknown_variant`.
fn timeline_entry_is_unknown_variant(entry: &Value) -> bool {
    match <AgentTimelineEntry>::deserialize(entry) {
        Ok(_) => false,
        Err(error) => error.to_string().contains("unknown variant"),
    }
}

pub fn encode_ws_inbound(message: &WSInboundMessage) -> Result<String, serde_json::Error> {
    serde_json::to_string(message)
}

pub fn encode_ws_outbound(message: &WSOutboundMessage) -> Result<String, serde_json::Error> {
    serde_json::to_string(message)
}

fn type_tag(value: &Value) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

fn decode_json_value<T: for<'de> Deserialize<'de>>(value: Value) -> WireDecodeResult<T> {
    serde_json::from_value(value).map_err(WireDecodeError::malformed)
}

pub fn decode_ws_inbound(text: &str) -> WireDecodeResult<WSInboundMessage> {
    read_ws_inbound(text).map(|read| read.data)
}

/// Decode inbound JSON and report the original paths of dropped array elements.
pub fn read_ws_inbound(text: &str) -> WireDecodeResult<WireRead<WSInboundMessage>> {
    let value: Value = serde_json::from_str(text).map_err(WireDecodeError::malformed)?;
    match type_tag(&value) {
        Some("ping" | "hello" | "hello.proof" | "recording_state" | "session") => {
            if type_tag(&value) == Some("session")
                && let Some(message) = value.get("message")
            {
                match type_tag(message) {
                    Some(
                        "ping"
                        | "browser.host.register.request"
                        | "browser.automation.execute.response"
                        | "daemon.clients.list.request"
                        | "daemon.auth.password.set.request"
                        | "hub.management.daemon.connect.request"
                        | "hub.management.daemon.get_status.request"
                        | "hub.management.daemon.disconnect.request"
                        | "hub.management.daemon.permissions.update.request"
                        | "hub.execution.agent.create.request"
                        | "hub.execution.agent.validate.request"
                        | "hub.execution.control.request"
                        | "access.status.get.request"
                        | "access.policy.set.request"
                        | "access.accounts.list.request"
                        | "access.account.update.request"
                        | "access.account.avatar.set.request"
                        | "access.account.avatar.get.request"
                        | "access.account.revoke.request"
                        | "access.account.upsert_external.request"
                        | "access.credential.revoke.request"
                        | "access.invitation.create.request"
                        | "access.invitation.list.request"
                        | "access.invitation.revoke.request"
                        | "access.session.evict.request"
                        | "access.session.set_scope.request"
                        | "subscription.release.request"
                        | "create_agent_request"
                        | "agent.create.request"
                        | "validate_branch_request"
                        | "branch_suggestions_request"
                        | "project.suggestions.request"
                        | "open_project_request"
                        | "project.add.request"
                        | "project.create_directory.request"
                        | "workspace.github.search_repositories.request"
                        | "project.github.clone.request"
                        | "read_project_config_request"
                        | "write_project_config_request"
                        | "workspace_setup_status_request"
                        | "workspace.setup.subscribe.request"
                        | "workspace.setup.run.request"
                        | "workspace.script.list.request"
                        | "workspace.script.start.request"
                        | "workspace.script.stop.request"
                        | "start_workspace_script_request"
                        | "list_terminals_request"
                        | "subscribe_terminals_request"
                        | "unsubscribe_terminals_request"
                        | "create_terminal_request"
                        | "terminal.rename.request"
                        | "subscribe_terminal_request"
                        | "unsubscribe_terminal_request"
                        | "terminal_input"
                        | "kill_terminal_request"
                        | "capture_terminal_request"
                        | "paseo_worktree_list_request"
                        | "create_paseo_worktree_request"
                        | "paseo_worktree_archive_request"
                        | "workspace.archive.list.request"
                        | "workspace.recovery.inspect.request"
                        | "workspace.recovery.restore.request"
                        | "workspace.create.request"
                        | "fetch_agent_history_request"
                        | "fetch_agents_request"
                        | "fetch_workspaces_request"
                        | "fetch_agent_request"
                        | "send_agent_message_request"
                        | "agent.queue.sync.request"
                        | "agent.queue.withdraw.request"
                        | "agent.queue.promote.request"
                        | "resume_agent_request"
                        | "refresh_agent_request"
                        | "agent.provider_subagents.list.request"
                        | "agent.provider_subagents.timeline.get.request"
                        | "agent.detach.request"
                        | "agent.background_work.list.request"
                        | "agent.background_work.stop.request"
                        | "delete_agent_request"
                        | "archive_agent_request"
                        | "update_agent_request"
                        | "cancel_agent_request"
                        | "agent_permission_response"
                        | "agent.timeline.set_subscription.request"
                        | "session.events.set_subscription.request"
                        | "agent.timeline.append.request"
                        | "agent.timeline.search.request"
                        | "agent.timeline.list_prompts.request"
                        | "fetch_agent_timeline_request"
                        | "wait_for_finish_request"
                        | "plugin.catalog.get.request"
                        | "plugin.registry.list.request"
                        | "plugin.registry.get.request"
                        | "plugin.list.request"
                        | "plugin.logs.get.request"
                        | "plugin.directory.install.request"
                        | "plugin.directory.inspect.request"
                        | "plugin.source.install.request"
                        | "plugin.source.update.preview.request"
                        | "plugin.source.update.apply.request"
                        | "plugin.rpc.invoke.request"
                        | "plugin.rpc.subscribe.request"
                        | "plugin.reload.request"
                        | "plugin.enable.request"
                        | "plugin.set_required.request"
                        | "plugin.disable.request"
                        | "plugin.remove.request"
                        | "workspace.pin.set.request"
                        | "fetch_workspace_request"
                        | "agent.metadata.update.request"
                        | "workspace.metadata.update.request"
                        | "workspace.label.update.request"
                        | "workspace.label.delete.request"
                        | "workspace.label.delete.inspect.request"
                        | "project.rename.request"
                        | "project.remove.request"
                        | "project.icon.set.request"
                        | "project.icon.get.request"
                        | "project_icon_request"
                        | "creation.subscribe.request"
                        | "workspace.title.set.request"
                        | "workspace.clear_attention.request"
                        | "workspace.mark_unread.request"
                        | "workspace.label.list.request"
                        | "workspace.label.assignment.set.request"
                        | "archive_workspace_request"
                        | "workspace.archive.inspect.request"
                        | "workspace.archive.undo.request"
                        | "agent.provider.switch.request"
                        | "agent.rewind.request"
                        | "fetch_recent_provider_sessions_request"
                        | "import_agent_request"
                        | "client_heartbeat"
                        | "clear_agent_attention"
                        | "register_push_token"
                        | "push.unregister.request"
                        | "agent.fork_context.request"
                        | "project.list.request"
                        | "restart_server_request"
                        | "daemon.update.request"
                        | "provider.usage.list.request"
                        | "usage.list_reports.request"
                        | "checkout_status_request"
                        | "forge.search.request"
                        | "github_search_request"
                        | "checkout.forge.get_check_details.request"
                        | "checkout.github.get_check_details.request"
                        | "pull_request_timeline_request"
                        | "checkout_pr_status_request"
                        | "checkout_pr_create_request"
                        | "checkout_pr_merge_request"
                        | "checkout_commit_request"
                        | "checkout.refresh.request"
                        | "checkout.discard_changes.request"
                        | "checkout_switch_branch_request"
                        | "stash_save_request"
                        | "stash_pop_request"
                        | "stash_list_request"
                        | "checkout_merge_request"
                        | "checkout_merge_from_base_request"
                        | "workspace.base_branch.set.request"
                        | "checkout.diff.get.request"
                        | "subscribe_checkout_diff_request"
                        | "unsubscribe_checkout_diff_request"
                        | "diff.subscribe.request"
                        | "diff.unsubscribe.request"
                        | "checkout_pull_request"
                        | "checkout_push_request"
                        | "set_agent_mode_request"
                        | "set_agent_model_request"
                        | "set_agent_thinking_request"
                        | "set_agent_feature_request"
                        | "agent.config.apply.request"
                        | "agent.skills.get_status.request"
                        | "agent.skills.reconcile.request"
                        | "agent.skills.uninstall.request"
                        | "agent.skills.save_selection.request"
                        | "agent.skills.import_legacy_selection.request"
                        | "get_daemon_config_request"
                        | "hosts.list.request"
                        | "hosts.add.request"
                        | "hosts.update.request"
                        | "hosts.remove.request"
                        | "hosts.route.open.request"
                        | "hosts.link.open.request"
                        | "hosts.route.frame.request"
                        | "hosts.route.close.request"
                        | "hosts.link.ack.request"
                        | "mcp_server.get_status.request"
                        | "mcp_server.configure.request"
                        | "mcp_server.access.list.request"
                        | "mcp_server.tokens.create.request"
                        | "mcp_server.credentials.revoke.request"
                        | "mcp_server.approvals.decide.request"
                        | "mcp_server.approval_codes.create.request"
                        | "authentication.list_sources.request"
                        | "authentication.start.request"
                        | "authentication.observe_attempt.request"
                        | "authentication.input.request"
                        | "authentication.cancel.request"
                        | "authentication.disconnect.request"
                        | "authentication.revoke.request"
                        | "tunnel.providers.list.request"
                        | "tunnel.exposures.list.request"
                        | "tunnel.exposure.open.request"
                        | "tunnel.exposure.close.request"
                        | "workspace.script.tunnel.open.request"
                        | "workspace.script.tunnel.close.request"
                        | "network.tunnel.create_ticket.request"
                        | "daemon.tailscale.set.request"
                        | "set_daemon_config_request"
                        | "daemon.config.reload.request"
                        | "daemon.get_pairing_offer.request"
                        | "daemon.get_status.request"
                        | "shutdown_server_request"
                        | "list_provider_features_request"
                        | "list_available_providers_request"
                        | "refresh_providers_snapshot_request"
                        | "get_providers_snapshot_request"
                        | "provider.controls.list.request"
                        | "diagnostics.request"
                        | "directory_suggestions_request"
                        | "provider_diagnostic_request"
                        | "provider.installation.inspect.request"
                        | "provider.installation.check_updates.request"
                        | "provider.instance.secrets.set.request"
                        | "provider.installation.update.request"
                        | "provider.installation.update.subscribe.request"
                        | "list_commands_request"
                        | "list_provider_models_request"
                        | "list_provider_modes_request"
                        | "file_explorer_request"
                        | "fs.file.subscribe.request"
                        | "fs.file.unsubscribe.request"
                        | "fs.file.write.request"
                        | "fs.entry.create.request"
                        | "fs.entry.rename.request"
                        | "fs.entry.duplicate.request"
                        | "fs.entry.delete.request"
                        | "file_download_token_request"
                        | "chat/create"
                        | "chat/list"
                        | "chat/inspect"
                        | "chat/delete"
                        | "chat/post"
                        | "chat/read"
                        | "chat/wait"
                        | "loop/run"
                        | "loop/list"
                        | "loop/inspect"
                        | "loop/logs"
                        | "loop/stop"
                        | "schedule/list"
                        | "schedule/create"
                        | "schedule/inspect"
                        | "schedule/logs"
                        | "schedule/pause"
                        | "schedule/resume"
                        | "schedule/delete"
                        | "schedule/run-once"
                        | "schedule/update"
                        | "file.upload.request",
                    ) => {}
                    Some(other) => return Err(WireDecodeError::unknown(other)),
                    None => return Err(WireDecodeError::malformed("missing session message type")),
                }
            }
            let mut pruned = value;
            let skipped = prune_inbound_unknown_variants(&mut pruned);
            let data = decode_json_value(pruned)?;
            Ok(WireRead { data, skipped })
        }
        Some(other) => Err(WireDecodeError::unknown(other)),
        None => Err(WireDecodeError::malformed("missing or non-string type")),
    }
}

pub fn decode_ws_outbound(text: &str) -> WireDecodeResult<WSOutboundMessage> {
    read_ws_outbound(text).map(|read| read.data)
}

/// Decode outbound JSON and report the original paths of dropped array elements.
pub fn read_ws_outbound(text: &str) -> WireDecodeResult<WireRead<WSOutboundMessage>> {
    let value = parse_wire_json(text).map_err(WireDecodeError::malformed)?;
    match type_tag(&value) {
        Some("pong" | "hello.challenge" | "hello.rejected") => Ok(WireRead {
            data: decode_json_value(value)?,
            skipped: Vec::new(),
        }),
        Some("session") => {
            let Some(message) = value.get("message") else {
                return Err(WireDecodeError::malformed("missing session message"));
            };
            match type_tag(message) {
                Some(
                    "pong"
                    | "status"
                    | "rpc_error"
                    | "activity_log"
                    | "browser.host.register.response"
                    | "browser.automation.execute.request"
                    | "daemon.clients.list.response"
                    | "daemon.auth.password.set.response"
                    | "hub.management.daemon.connect.response"
                    | "hub.management.daemon.get_status.response"
                    | "hub.management.daemon.disconnect.response"
                    | "hub.management.daemon.permissions.update.response"
                    | "hub.execution.agent.create.response"
                    | "hub.execution.agent.validate.response"
                    | "hub.execution.control.response"
                    | "hub.execution.agent.update"
                    | "hub.execution.agent.stream"
                    | "access.status.get.response"
                    | "access.policy.set.response"
                    | "access.accounts.list.response"
                    | "access.account.update.response"
                    | "access.account.avatar.set.response"
                    | "access.account.avatar.get.response"
                    | "access.account.revoke.response"
                    | "access.account.upsert_external.response"
                    | "access.credential.revoke.response"
                    | "access.invitation.create.response"
                    | "access.invitation.list.response"
                    | "access.invitation.revoke.response"
                    | "access.session.evict.response"
                    | "access.session.set_scope.response"
                    | "access.accounts.changed"
                    | "daemon.clients.changed"
                    | "subscription.release.response"
                    | "agent.create.response"
                    | "validate_branch_response"
                    | "branch_suggestions_response"
                    | "project.suggestions.response"
                    | "open_project_response"
                    | "project.add.response"
                    | "project.create_directory.response"
                    | "workspace.github.search_repositories.response"
                    | "project.github.clone.response"
                    | "read_project_config_response"
                    | "write_project_config_response"
                    | "workspace_setup_status_response"
                    | "workspace.setup.subscribe.response"
                    | "workspace.setup.run.response"
                    | "workspace.script.list.response"
                    | "workspace.script.start.response"
                    | "workspace.script.stop.response"
                    | "start_workspace_script_response"
                    | "list_terminals_response"
                    | "terminals_changed"
                    | "create_terminal_response"
                    | "terminal.rename.response"
                    | "subscribe_terminal_response"
                    | "kill_terminal_response"
                    | "capture_terminal_response"
                    | "terminal_stream_exit"
                    | "paseo_worktree_list_response"
                    | "create_paseo_worktree_response"
                    | "paseo_worktree_archive_response"
                    | "workspace.archive.list.response"
                    | "workspace.recovery.inspect.response"
                    | "workspace.recovery.restore.response"
                    | "workspace_setup_progress"
                    | "script_status_update"
                    | "workspace.create.response"
                    | "fetch_agent_response"
                    | "fetch_agent_history_response"
                    | "fetch_agents_response"
                    | "fetch_workspaces_response"
                    | "send_agent_message_response"
                    | "agent.queue.sync.response"
                    | "agent.queue.update"
                    | "agent.queue.withdraw.response"
                    | "agent.queue.promote.response"
                    | "cancel_agent_response"
                    | "set_agent_mode_response"
                    | "set_agent_model_response"
                    | "set_agent_thinking_response"
                    | "set_agent_feature_response"
                    | "agent.config.apply.response"
                    | "agent.provider_subagents.list.response"
                    | "agent.provider_subagents.timeline.get.response"
                    | "agent.background_work.list.response"
                    | "agent.background_work.stop.response"
                    | "agent.provider_subagents.update"
                    | "agent.background_work.update"
                    | "agent.detach.response"
                    | "agent_deleted"
                    | "agent_archived"
                    | "update_agent_response"
                    | "agent_update"
                    | "agent_stream"
                    | "agent_permission_request"
                    | "agent_permission_resolved"
                    | "agent_status"
                    | "workspace_update"
                    | "agent.timeline.set_subscription.response"
                    | "session.events.set_subscription.response"
                    | "agent.timeline.append.response"
                    | "agent.timeline.search.response"
                    | "agent.timeline.list_prompts.response"
                    | "fetch_agent_timeline_response"
                    | "agent.timeline.replacement"
                    | "agent.timeline.rewind"
                    | "agent_attention_required"
                    | "terminal_attention_required"
                    | "wait_for_finish_response"
                    | "plugin.notification"
                    | "plugin.catalog.get.response"
                    | "plugin.registry.list.response"
                    | "plugin.registry.get.response"
                    | "plugin.list.response"
                    | "plugin.logs.get.response"
                    | "plugin.directory.install.response"
                    | "plugin.directory.inspect.response"
                    | "plugin.source.update.preview.response"
                    | "plugin.source.update.apply.response"
                    | "plugin.source.install.response"
                    | "plugin.rpc.invoke.response"
                    | "plugin.rpc.subscribe.response"
                    | "plugin.rpc.event"
                    | "plugin.rpc.closed"
                    | "plugin.reload.response"
                    | "plugin.enable.response"
                    | "plugin.set_required.response"
                    | "plugin.disable.response"
                    | "plugin.remove.response"
                    | "workspace.pin.set.response"
                    | "fetch_workspace_response"
                    | "agent.metadata.update.response"
                    | "workspace.metadata.update.response"
                    | "workspace.label.update.response"
                    | "workspace.label.delete.response"
                    | "workspace.label.delete.inspect.response"
                    | "project.rename.response"
                    | "project.remove.response"
                    | "project.icon.set.response"
                    | "project.icon.get.response"
                    | "project_icon_response"
                    | "creation.subscribe.response"
                    | "workspace.create.update"
                    | "agent.create.update"
                    | "workspace.title.set.response"
                    | "workspace.clear_attention.response"
                    | "workspace.mark_unread.response"
                    | "workspace.label.list.response"
                    | "workspace.label.update"
                    | "workspace.label.assignment.set.response"
                    | "archive_workspace_response"
                    | "workspace.archive.inspect.response"
                    | "workspace.archive.undo.response"
                    | "agent.provider.switch.response"
                    | "agent.rewind.response"
                    | "fetch_recent_provider_sessions_response"
                    | "clear_agent_attention_response"
                    | "push.unregister.response"
                    | "agent.fork_context.response"
                    | "project.list.response"
                    | "project.update"
                    | "daemon.update.progress"
                    | "daemon.update.response"
                    | "provider.usage.list.response"
                    | "usage.list_reports.update"
                    | "usage.list_reports.response"
                    | "checkout_status_response"
                    | "checkout_status_update"
                    | "forge.search.response"
                    | "github_search_response"
                    | "checkout.forge.get_check_details.response"
                    | "checkout.github.get_check_details.response"
                    | "pull_request_timeline_response"
                    | "checkout_pr_status_response"
                    | "checkout_pr_create_response"
                    | "checkout_pr_merge_response"
                    | "checkout_commit_response"
                    | "checkout.refresh.response"
                    | "checkout.discard_changes.response"
                    | "checkout_switch_branch_response"
                    | "stash_save_response"
                    | "stash_pop_response"
                    | "stash_list_response"
                    | "checkout_merge_response"
                    | "checkout_merge_from_base_response"
                    | "workspace.base_branch.set.response"
                    | "checkout.diff.get.response"
                    | "subscribe_checkout_diff_response"
                    | "checkout_diff_update"
                    | "diff.subscribe.response"
                    | "checkout_pull_response"
                    | "checkout_push_response"
                    | "agent.skills.get_status.response"
                    | "agent.skills.reconcile.response"
                    | "agent.skills.uninstall.response"
                    | "agent.skills.save_selection.response"
                    | "agent.skills.import_legacy_selection.response"
                    | "get_daemon_config_response"
                    | "hosts.list.response"
                    | "hosts.add.response"
                    | "hosts.update.response"
                    | "hosts.remove.response"
                    | "hosts.route.open.response"
                    | "hosts.link.open.response"
                    | "mcp_server.get_status.response"
                    | "mcp_server.configure.response"
                    | "mcp_server.access.list.response"
                    | "mcp_server.tokens.create.response"
                    | "mcp_server.credentials.revoke.response"
                    | "mcp_server.approvals.decide.response"
                    | "mcp_server.approval_codes.create.response"
                    | "mcp_server.status.changed"
                    | "mcp_server.access.changed"
                    | "authentication.list_sources.response"
                    | "authentication.start.response"
                    | "authentication.observe_attempt.response"
                    | "authentication.input.response"
                    | "authentication.cancel.response"
                    | "authentication.disconnect.response"
                    | "authentication.revoke.response"
                    | "authentication.sources.update"
                    | "authentication.attempt.update"
                    | "tunnel.providers.list.response"
                    | "tunnel.exposures.list.response"
                    | "tunnel.exposure.open.response"
                    | "tunnel.exposure.close.response"
                    | "workspace.script.tunnel.open.response"
                    | "workspace.script.tunnel.close.response"
                    | "network.tunnel.create_ticket.response"
                    | "daemon.tailscale.set.response"
                    | "hosts.changed"
                    | "hosts.route.frame"
                    | "hosts.route.closed"
                    | "tunnel.exposure.changed"
                    | "set_daemon_config_response"
                    | "daemon.config.reload.response"
                    | "daemon.get_pairing_offer.response"
                    | "daemon.get_status.response"
                    | "list_provider_features_response"
                    | "list_available_providers_response"
                    | "refresh_providers_snapshot_response"
                    | "get_providers_snapshot_response"
                    | "providers_snapshot_update"
                    | "provider.controls.list.response"
                    | "diagnostics.response"
                    | "directory_suggestions_response"
                    | "provider_diagnostic_response"
                    | "provider.installation.inspect.response"
                    | "provider.installation.check_updates.response"
                    | "provider.instance.secrets.set.response"
                    | "provider.installation.update.response"
                    | "provider.installation.update.subscribe.response"
                    | "provider.installation.update.progress"
                    | "provider.installation.update.cleared"
                    | "list_commands_response"
                    | "list_provider_models_response"
                    | "list_provider_modes_response"
                    | "file_explorer_response"
                    | "fs.file.subscribe.response"
                    | "fs.file.unsubscribe.response"
                    | "fs.file.write.response"
                    | "fs.entry.create.response"
                    | "fs.entry.rename.response"
                    | "fs.entry.duplicate.response"
                    | "fs.entry.delete.response"
                    | "file_download_token_response"
                    | "schedule/list/response"
                    | "schedule/create/response"
                    | "schedule/inspect/response"
                    | "schedule/logs/response"
                    | "schedule/pause/response"
                    | "schedule/resume/response"
                    | "schedule/delete/response"
                    | "schedule/run-once/response"
                    | "schedule/update/response"
                    | "fs.file.update"
                    | "file.upload.response",
                ) => {}
                Some(other) => return Err(WireDecodeError::unknown(other)),
                None => return Err(WireDecodeError::malformed("missing session message type")),
            }
            if let Some(other_status) = decode_other_status(message)? {
                // The passthrough payload already owns the original fields. Prune
                // only the input to report what the typed view will skip.
                let mut input = value;
                let skipped = prune_outbound_unknown_variants(&mut input);
                return Ok(WireRead {
                    data: WSOutboundMessage::Session {
                        message: other_status,
                    },
                    skipped,
                });
            }
            // An unknown stream event is a variant error outside a list. Known-but-malformed
            // events remain malformed rather than being misclassified.
            if type_tag(message) == Some("agent_stream")
                && let Some(event_type) = message
                    .get("payload")
                    .and_then(|p| p.get("event"))
                    .and_then(type_tag)
            {
                const EVENTS: &[&str] = &[
                    "thread_started",
                    "turn_started",
                    "turn_completed",
                    "turn_failed",
                    "turn_canceled",
                    "timeline",
                    "permission_requested",
                    "permission_resolved",
                    "attention_required",
                ];
                if !EVENTS.contains(&event_type) {
                    return Err(WireDecodeError::unknown(event_type));
                }
            }
            if outbound_permission_request_kind_is_missing_or_nonstring(&value) {
                return Err(WireDecodeError::malformed(
                    "missing or non-string permission request kind",
                ));
            }
            if let Some(kind) = outbound_permission_request_unknown_kind(&value) {
                return Err(WireDecodeError::unknown_enum_value(
                    "permission request kind",
                    &kind,
                ));
            }
            if let Some(status) = timeline_tool_call_unknown_worktree_command_status(&value) {
                return Err(WireDecodeError::unknown_enum_value(
                    "worktree setup command status",
                    &status,
                ));
            }
            let mut pruned = value;
            let skipped = prune_outbound_unknown_variants(&mut pruned);
            let data = decode_json_value(pruned)?;
            Ok(WireRead { data, skipped })
        }
        Some(other) => Err(WireDecodeError::unknown(other)),
        None => Err(WireDecodeError::malformed("missing or non-string type")),
    }
}

/// Decodes a `status` session message whose `payload.status` is not
/// `server_info` into [`SessionOutboundMessage::OtherStatus`]. Returns `None` for
/// every other message, including `server_info` statuses, which keep the strict
/// typed path.
fn decode_other_status(message: &Value) -> WireDecodeResult<Option<SessionOutboundMessage>> {
    if type_tag(message) != Some("status") {
        return Ok(None);
    }
    let Some(payload) = message.get("payload").filter(|payload| payload.is_object()) else {
        return Err(WireDecodeError::malformed(
            "expected an object status payload",
        ));
    };
    match type_status(payload) {
        Some("server_info") => Ok(None),
        Some(_) => {
            let payload =
                OtherStatusPayload::deserialize(payload).map_err(WireDecodeError::malformed)?;
            Ok(Some(SessionOutboundMessage::OtherStatus {
                payload: Box::new(payload),
            }))
        }
        None => Err(WireDecodeError::malformed(
            "missing or non-string status in the status payload",
        )),
    }
}

/// The message-type test inside upstream `extractCorrelatedResponseIdentity`:
/// `rpc_error` and `*_response` / `*.response` / `*/response` session messages
/// answer requests.
pub fn is_response_message_type(message_type: &str) -> bool {
    message_type == "rpc_error"
        || message_type.ends_with("_response")
        || message_type.ends_with(".response")
        || message_type.ends_with("/response")
}

/// The request a response-shaped daemon frame answers (upstream
/// `extractCorrelatedResponseIdentity` in `packages/client/src/daemon-client-core.ts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorrelatedResponseIdentity {
    pub request_id: String,
    pub response_type: String,
}

/// Returns the correlation identity of a `session` envelope whose message type is
/// response-shaped and whose payload carries a string `requestId`.
pub fn correlated_response_identity(frame: &Value) -> Option<CorrelatedResponseIdentity> {
    if type_tag(frame) != Some("session") {
        return None;
    }
    let message = frame.get("message").filter(|message| message.is_object())?;
    let response_type = type_tag(message).filter(|kind| is_response_message_type(kind))?;
    let request_id = message
        .get("payload")
        .filter(|payload| payload.is_object())?
        .get("requestId")?
        .as_str()?;
    Some(CorrelatedResponseIdentity {
        request_id: request_id.to_owned(),
        response_type: response_type.to_owned(),
    })
}

/// One daemon text frame read the way upstream's client reads it.
#[derive(Clone, Debug, PartialEq)]
pub enum OutboundRead {
    /// The frame decoded; `skipped` lists list elements dropped as unknown variants.
    Decoded(WireRead<WSOutboundMessage>),
    /// The frame does not decode with this protocol version: invalid JSON, an
    /// unknown envelope or session message type, an unknown top-level tag or enum
    /// value (for example a newer agent stream event), or a known message with
    /// missing or mistyped fields.
    Unrecognized(UnrecognizedOutboundFrame),
}

/// A daemon frame this reader could not decode.
///
/// Upstream (`handleJsonPayload` in `daemon-client-core.ts`) logs such a frame and
/// drops it without closing the connection; when it is response-shaped
/// ([`UnrecognizedOutboundFrame::correlation`]) it rejects that pending request
/// with a protocol error instead. Decoding stays strict: nothing here is
/// accepted as a typed message.
#[derive(Clone, Debug, PartialEq)]
pub struct UnrecognizedOutboundFrame {
    /// Top-level `type`, when the frame is a JSON object with a string `type`.
    pub envelope_type: Option<String>,
    /// `message.type` of a `session` envelope, when it is a string.
    pub message_type: Option<String>,
    /// Set when the frame is response-shaped and names the request it answers.
    pub correlation: Option<CorrelatedResponseIdentity>,
    pub error: WireDecodeError,
}

impl UnrecognizedOutboundFrame {
    /// Whether this frame answers the pending request `request_id`.
    pub fn answers_request(&self, request_id: &str) -> bool {
        self.correlation
            .as_ref()
            .is_some_and(|correlation| correlation.request_id == request_id)
    }

    /// The type to log: the response type when correlated, else the session
    /// message type, else the envelope type (upstream `msgType`).
    pub fn log_type(&self) -> &str {
        self.correlation
            .as_ref()
            .map(|correlation| correlation.response_type.as_str())
            .or(self.message_type.as_deref())
            .or(self.envelope_type.as_deref())
            .unwrap_or("unknown")
    }
}

/// Reads one daemon text frame without ever failing: frames that do not decode
/// are returned as [`OutboundRead::Unrecognized`] so callers can log and skip
/// them, or fail only the pending request they answer, as upstream does.
pub fn read_ws_outbound_lenient(text: &str) -> OutboundRead {
    match read_ws_outbound(text) {
        Ok(read) => OutboundRead::Decoded(read),
        Err(error) => {
            let value = parse_wire_json(text).ok();
            let envelope_type = value.as_ref().and_then(type_tag).map(str::to_owned);
            let message_type = value
                .as_ref()
                .filter(|value| type_tag(value) == Some("session"))
                .and_then(|value| value.get("message"))
                .and_then(type_tag)
                .map(str::to_owned);
            let correlation = value.as_ref().and_then(correlated_response_identity);
            OutboundRead::Unrecognized(UnrecognizedOutboundFrame {
                envelope_type,
                message_type,
                correlation,
                error,
            })
        }
    }
}

/// Returns the request-correlation id carried by an inbound session message.
///
/// Most variants use this id for client-initiated RPC correlation. Upstream's
/// `agent_permission_response` instead uses it to correlate with the permission
/// request being answered; it is not an RPC correlation id and does not by
/// itself imply a paired RPC response. The helper still exposes that wire
/// correlation id for callers matching permission responses.
pub fn request_id(message: &SessionInboundMessage) -> Option<&str> {
    match message {
        SessionInboundMessage::BrowserHostRegisterRequest(payload) => Some(&payload.request_id),
        SessionInboundMessage::BrowserAutomationExecuteResponse { payload } => {
            Some(&payload.request_id)
        }
        SessionInboundMessage::Ping { request_id, .. }
        | SessionInboundMessage::SubscriptionRelease { request_id, .. }
        | SessionInboundMessage::FetchAgent { request_id, .. }
        | SessionInboundMessage::AgentPermissionResponse { request_id, .. }
        | SessionInboundMessage::WorkspacePinSet { request_id, .. }
        | SessionInboundMessage::WorkspaceTitleSet { request_id, .. }
        | SessionInboundMessage::WorkspaceClearAttention { request_id, .. }
        | SessionInboundMessage::WorkspaceMarkUnread { request_id, .. }
        | SessionInboundMessage::WorkspaceLabelList { request_id, .. }
        | SessionInboundMessage::WorkspaceLabelAssignmentSet { request_id, .. }
        | SessionInboundMessage::ArchiveWorkspace { request_id, .. }
        | SessionInboundMessage::WorkspaceArchiveInspect { request_id, .. }
        | SessionInboundMessage::WorkspaceArchiveUndo { request_id, .. }
        | SessionInboundMessage::AgentRewind { request_id, .. }
        | SessionInboundMessage::PushUnregister { request_id, .. }
        | SessionInboundMessage::AgentForkContext { request_id, .. }
        | SessionInboundMessage::RestartServer { request_id, .. }
        | SessionInboundMessage::DaemonUpdate { request_id }
        | SessionInboundMessage::ProviderUsageList { request_id }
        | SessionInboundMessage::ProjectList { request_id, .. }
        | SessionInboundMessage::CheckoutStatus { request_id, .. }
        | SessionInboundMessage::CheckoutPrStatus { request_id, .. }
        | SessionInboundMessage::CheckoutRefresh { request_id, .. }
        | SessionInboundMessage::CheckoutPull { request_id, .. }
        | SessionInboundMessage::CheckoutPush { request_id, .. } => Some(request_id),
        SessionInboundMessage::UsageListReports(payload) => Some(&payload.request_id),
        SessionInboundMessage::ForgeSearch(payload)
        | SessionInboundMessage::GithubSearch(payload) => Some(&payload.request_id),
        SessionInboundMessage::CheckoutForgeGetCheckDetails(payload)
        | SessionInboundMessage::CheckoutGithubGetCheckDetails(payload) => {
            Some(&payload.request_id)
        }
        SessionInboundMessage::CheckoutSwitchBranch(payload) => Some(&payload.request_id),
        SessionInboundMessage::StashSave(payload) => Some(&payload.request_id),
        SessionInboundMessage::PullRequestTimeline(payload) => Some(&payload.request_id),
        SessionInboundMessage::StashPop(payload) => Some(&payload.request_id),
        SessionInboundMessage::CheckoutDiscardChanges(payload) => Some(&payload.request_id),
        SessionInboundMessage::StashList(payload) => Some(&payload.request_id),
        SessionInboundMessage::CheckoutMerge(payload) => Some(&payload.request_id),
        SessionInboundMessage::CheckoutMergeFromBase(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceBaseBranchSet(payload) => Some(&payload.request_id),
        SessionInboundMessage::CheckoutDiffGet(payload) => Some(&payload.request_id),
        SessionInboundMessage::SubscribeCheckoutDiffRequest(payload) => Some(&payload.request_id),
        SessionInboundMessage::DiffSubscribe(payload) => Some(&payload.request_id),
        SessionInboundMessage::UnsubscribeCheckoutDiffRequest(_)
        | SessionInboundMessage::DiffUnsubscribe(_) => None,
        SessionInboundMessage::CheckoutPrCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::CheckoutPrMerge(payload) => Some(&payload.request_id),
        SessionInboundMessage::CheckoutCommit(payload) => Some(&payload.request_id),
        SessionInboundMessage::ResumeAgent(payload) => Some(&payload.request_id),
        SessionInboundMessage::RefreshAgent(payload) => Some(&payload.request_id),
        SessionInboundMessage::DeleteAgent { request_id, .. }
        | SessionInboundMessage::ArchiveAgent { request_id, .. }
        | SessionInboundMessage::ListProviderSubagents { request_id, .. }
        | SessionInboundMessage::FetchProviderSubagentTimeline { request_id, .. }
        | SessionInboundMessage::DetachAgent { request_id, .. }
        | SessionInboundMessage::ListBackgroundWork { request_id, .. }
        | SessionInboundMessage::StopBackgroundWork { request_id, .. }
        | SessionInboundMessage::UpdateAgent { request_id, .. } => Some(request_id),
        SessionInboundMessage::FetchRecentProviderSessions(payload) => Some(&payload.request_id),
        SessionInboundMessage::ImportAgent(payload) => Some(&payload.request_id),
        SessionInboundMessage::ClientHeartbeat(_)
        | SessionInboundMessage::RegisterPushToken { .. } => None,
        SessionInboundMessage::ClearAgentAttention { request_id, .. }
        | SessionInboundMessage::CancelAgent { request_id, .. } => request_id.as_deref(),
        SessionInboundMessage::DaemonClientsListRequest(payload) => Some(&payload.request_id),
        SessionInboundMessage::DaemonAuthPasswordSetRequest(payload) => Some(&payload.request_id),
        SessionInboundMessage::HubConnect(payload) => Some(&payload.request_id),
        SessionInboundMessage::HubGetStatus(payload) => Some(&payload.request_id),
        SessionInboundMessage::HubDisconnect(payload) => Some(&payload.request_id),
        SessionInboundMessage::HubPermissionsUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::HubExecutionAgentCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::HubExecutionAgentValidate(payload) => Some(&payload.request_id),
        SessionInboundMessage::HubExecutionControl(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessStatusGet(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessPolicySet(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessAccountsList(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessAccountUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessAccountAvatarSet(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessAccountAvatarGet(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessAccountRevoke(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessAccountUpsertExternal(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessCredentialRevoke(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessInvitationCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessInvitationList(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessInvitationRevoke(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessSessionEvict(payload) => Some(&payload.request_id),
        SessionInboundMessage::AccessSessionSetScope(payload) => Some(&payload.request_id),
        SessionInboundMessage::LegacyAgentCreate(payload)
        | SessionInboundMessage::AgentCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::ValidateBranch(payload) => Some(&payload.request_id),
        SessionInboundMessage::BranchSuggestions(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectSuggestions(payload) => Some(&payload.request_id),
        SessionInboundMessage::OpenProject(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectAdd(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectCreateDirectory(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceGithubSearchRepositories(payload) => {
            Some(&payload.request_id)
        }
        SessionInboundMessage::ProjectGithubClone(payload) => Some(&payload.request_id),
        SessionInboundMessage::ReadProjectConfig(payload) => Some(&payload.request_id),
        SessionInboundMessage::WriteProjectConfig(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceSetupStatus(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceSetupSubscribe(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceSetupRun(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceScriptList(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceScriptStart(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceScriptStop(payload) => Some(&payload.request_id),
        SessionInboundMessage::StartWorkspaceScript(payload) => Some(&payload.request_id),
        SessionInboundMessage::ListTerminals(payload) => Some(&payload.request_id),
        SessionInboundMessage::SubscribeTerminals(payload) => payload.request_id.as_deref(),
        SessionInboundMessage::UnsubscribeTerminals(_)
        | SessionInboundMessage::UnsubscribeTerminal(_)
        | SessionInboundMessage::TerminalInput(_) => None,
        SessionInboundMessage::CreateTerminal(payload) => Some(&payload.request_id),
        SessionInboundMessage::RenameTerminal(payload) => Some(&payload.request_id),
        SessionInboundMessage::SubscribeTerminal(payload) => Some(&payload.request_id),
        SessionInboundMessage::KillTerminal(payload) => Some(&payload.request_id),
        SessionInboundMessage::CaptureTerminal(payload) => Some(&payload.request_id),
        SessionInboundMessage::PaseoWorktreeList(payload) => Some(&payload.request_id),
        SessionInboundMessage::CreatePaseoWorktree(payload) => Some(&payload.request_id),
        SessionInboundMessage::PaseoWorktreeArchive(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceArchiveList(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceRecoveryInspect(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceRecoveryRestore(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::FetchAgentHistory(payload) => Some(&payload.request_id),
        SessionInboundMessage::FetchAgents(payload) => Some(&payload.request_id),
        SessionInboundMessage::FetchWorkspace(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentMetadataUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceMetadataUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceLabelUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceLabelDelete(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceLabelDeleteInspect(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectRename(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectRemove(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectIconSet(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectIconGet(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProjectIcon(payload) => Some(&payload.request_id),
        SessionInboundMessage::CreationSubscribe(payload) => Some(&payload.request_id),
        SessionInboundMessage::FetchWorkspaces(payload) => Some(&payload.request_id),
        SessionInboundMessage::SendAgentMessage(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentProviderSwitch(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentQueueSync(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentQueueWithdraw(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentQueuePromote(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginCatalogGet(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginRegistryList(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginRegistryGet(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginList(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginLogsGet(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginDirectoryInstall(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginDirectoryInspect(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginSourceInstall(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginSourceUpdatePreview(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginSourceUpdateApply(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginRpcInvoke(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginRpcSubscribe(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginReload(payload)
        | SessionInboundMessage::PluginEnable(payload)
        | SessionInboundMessage::PluginDisable(payload)
        | SessionInboundMessage::PluginRemove(payload) => Some(&payload.request_id),
        SessionInboundMessage::PluginSetRequired(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentTimelineSetSubscription(payload) => Some(&payload.request_id),
        SessionInboundMessage::SessionEventsSetSubscription(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentTimelineAppend(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentTimelineSearch(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentTimelineListPrompts(payload) => Some(&payload.request_id),
        SessionInboundMessage::FetchAgentTimeline(payload) => Some(&payload.request_id),
        SessionInboundMessage::WaitForFinish(payload) => Some(&payload.request_id),
        SessionInboundMessage::SetAgentMode(payload) => Some(&payload.request_id),
        SessionInboundMessage::SetAgentModel(payload) => Some(&payload.request_id),
        SessionInboundMessage::SetAgentThinking(payload) => Some(&payload.request_id),
        SessionInboundMessage::SetAgentFeature(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentConfigApply(payload) => Some(&payload.request_id),
        SessionInboundMessage::AgentSkillsGetStatus { request_id, .. } => Some(request_id),
        SessionInboundMessage::AgentSkillsReconcile { request_id, .. } => Some(request_id),
        SessionInboundMessage::AgentSkillsUninstall { request_id, .. } => Some(request_id),
        SessionInboundMessage::AgentSkillsSaveSelection { request_id, .. } => Some(request_id),
        SessionInboundMessage::AgentSkillsImportLegacySelection { request_id, .. } => {
            Some(request_id)
        }
        SessionInboundMessage::GetDaemonConfig(payload) => Some(&payload.request_id),
        SessionInboundMessage::HostsList(payload) => Some(&payload.request_id),
        SessionInboundMessage::HostsAdd(payload) => Some(&payload.request_id),
        SessionInboundMessage::HostsUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::HostsRemove(payload) => Some(&payload.request_id),
        SessionInboundMessage::HostsRouteOpen(payload) => Some(&payload.request_id),
        SessionInboundMessage::HostsLinkOpen(payload) => Some(&payload.request_id),
        SessionInboundMessage::McpServerGetStatus(payload) => Some(&payload.request_id),
        SessionInboundMessage::McpServerConfigure(payload) => Some(&payload.request_id),
        SessionInboundMessage::McpServerAccessList(payload) => Some(&payload.request_id),
        SessionInboundMessage::McpServerTokensCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::McpServerCredentialsRevoke(payload) => Some(&payload.request_id),
        SessionInboundMessage::McpServerApprovalsDecide(payload) => Some(&payload.request_id),
        SessionInboundMessage::McpServerApprovalCodesCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::AuthenticationListSources(payload) => Some(&payload.request_id),
        SessionInboundMessage::AuthenticationStart(payload) => Some(&payload.request_id),
        SessionInboundMessage::AuthenticationObserveAttempt(payload) => Some(&payload.request_id),
        SessionInboundMessage::AuthenticationInput(payload) => Some(&payload.request_id),
        SessionInboundMessage::AuthenticationCancel(payload) => Some(&payload.request_id),
        SessionInboundMessage::AuthenticationDisconnect(payload) => Some(&payload.request_id),
        SessionInboundMessage::AuthenticationRevoke(payload) => Some(&payload.request_id),
        SessionInboundMessage::TunnelProvidersList(payload) => Some(&payload.request_id),
        SessionInboundMessage::TunnelExposuresList(payload) => Some(&payload.request_id),
        SessionInboundMessage::TunnelExposureOpen(payload) => Some(&payload.request_id),
        SessionInboundMessage::TunnelExposureClose(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceScriptTunnelOpen(payload) => Some(&payload.request_id),
        SessionInboundMessage::WorkspaceScriptTunnelClose(payload) => Some(&payload.request_id),
        SessionInboundMessage::NetworkTunnelCreateTicket(payload) => Some(&payload.request_id),
        SessionInboundMessage::DaemonTailscaleSet(payload) => Some(&payload.request_id),
        SessionInboundMessage::HostsRouteFrame(_)
        | SessionInboundMessage::HostsRouteClose(_)
        | SessionInboundMessage::HostsLinkAck(_) => None,
        SessionInboundMessage::SetDaemonConfig(payload) => Some(&payload.request_id),
        SessionInboundMessage::DaemonConfigReload(payload) => Some(&payload.request_id),
        SessionInboundMessage::DaemonGetPairingOffer(payload) => Some(&payload.request_id),
        SessionInboundMessage::DaemonGetStatus(payload) => Some(&payload.request_id),
        SessionInboundMessage::ShutdownServer(payload) => Some(&payload.request_id),
        SessionInboundMessage::ListProviderFeatures(payload) => Some(&payload.request_id),
        SessionInboundMessage::ListAvailableProviders(payload) => Some(&payload.request_id),
        SessionInboundMessage::RefreshProvidersSnapshot(payload) => Some(&payload.request_id),
        SessionInboundMessage::GetProvidersSnapshot(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProviderControlsList(payload) => Some(&payload.request_id),
        SessionInboundMessage::Diagnostics { request_id } => Some(request_id),
        SessionInboundMessage::DirectorySuggestions(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProviderDiagnostic(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProviderInstallationInspect(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProviderInstallationCheckUpdates(payload) => {
            Some(&payload.request_id)
        }
        SessionInboundMessage::ProviderInstanceSecretsSet(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProviderInstallationUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::ProviderInstallationUpdateSubscribe(payload) => {
            Some(&payload.request_id)
        }
        SessionInboundMessage::ListCommands(payload) => Some(&payload.request_id),
        SessionInboundMessage::ListProviderModels(payload)
        | SessionInboundMessage::ListProviderModes(payload) => Some(&payload.request_id),
        SessionInboundMessage::FsFileSubscribe(payload) => Some(&payload.request_id),
        SessionInboundMessage::FsFileUnsubscribe(payload) => Some(&payload.request_id),
        SessionInboundMessage::FsFileWrite(payload) => Some(&payload.request_id),
        SessionInboundMessage::FsEntryCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::FsEntryRename(payload) => Some(&payload.request_id),
        SessionInboundMessage::FsEntryDuplicate(payload) => Some(&payload.request_id),
        SessionInboundMessage::FsEntryDelete(payload) => Some(&payload.request_id),
        SessionInboundMessage::FileDownloadToken(payload) => Some(&payload.request_id),
        SessionInboundMessage::ChatCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::ChatList(payload) => Some(&payload.request_id),
        SessionInboundMessage::ChatInspect(payload) => Some(&payload.request_id),
        SessionInboundMessage::ChatDelete(payload) => Some(&payload.request_id),
        SessionInboundMessage::ChatPost(payload) => Some(&payload.request_id),
        SessionInboundMessage::ChatRead(payload) => Some(&payload.request_id),
        SessionInboundMessage::ChatWait(payload) => Some(&payload.request_id),
        SessionInboundMessage::LoopRun(payload) => Some(&payload.request_id),
        SessionInboundMessage::LoopList(payload) => Some(&payload.request_id),
        SessionInboundMessage::LoopInspect(payload) => Some(&payload.request_id),
        SessionInboundMessage::LoopLogs(payload) => Some(&payload.request_id),
        SessionInboundMessage::LoopStop(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleList(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleCreate(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleInspect(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleLogs(payload) => Some(&payload.request_id),
        SessionInboundMessage::SchedulePause(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleResume(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleDelete(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleRunOnce(payload) => Some(&payload.request_id),
        SessionInboundMessage::ScheduleUpdate(payload) => Some(&payload.request_id),
        SessionInboundMessage::FileExplorer(payload) => Some(&payload.request_id),
        SessionInboundMessage::FileUpload(payload) => Some(&payload.request_id),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MutableMcpConfig {
    pub inject_into_agents: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// The other mutable daemon fields (relay, providers, plugins, profiles, etc.) pass through verbatim.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MutableDaemonConfig {
    pub mcp: MutableMcpConfig,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugins_enabled: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// A partial patch may omit MCP entirely or supply only part of it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MutableDaemonConfigPatch {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub plugins_enabled: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[cfg(test)]
mod daemon_ops {
    use super::*;
    use serde_json::json;

    #[test]
    fn plugin_source_update_wire() {
        let request = PluginUpdateRequest::Preview {
            request_id: "r".into(),
            plugin_id: None,
            target: None,
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"type":"plugin.source.update.preview.request","requestId":"r"})
        );
        let target = json!({"kind":"git","commit":"a".repeat(40)});
        let identity = json!({"kind":"git","remote":"https://example.org/p","pluginPath":"."});
        let proposal = json!({"id":"example","expected":{"identity":identity,
            "installationRoot":"/plugins/example","revision":"b".repeat(40)},
            "target":target,"future":true});
        let preview = json!({"type":"plugin.source.update.preview.response","payload":{
            "requestId":"r","plugins":[{"id":"example","outcome":"update","links":[],
            "current":{"identity":identity},"target":target,"proposal":proposal}]
        }});
        let message: SessionOutboundMessage = serde_json::from_value(preview.clone()).unwrap();
        assert_eq!(serde_json::to_value(&message).unwrap(), preview);
        let SessionOutboundMessage::PluginUpdatePreviewResponse { payload } = message else {
            panic!("expected preview");
        };
        let request = PluginUpdateRequest::Apply {
            request_id: "a".into(),
            proposals: vec![payload.plugins[0].proposal.clone().unwrap()],
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"type":"plugin.source.update.apply.request","requestId":"a","proposals":[proposal]})
        );
        let response = json!({"type":"plugin.source.update.apply.response","payload":{
            "requestId":"a","plugins":[{"id":"example","outcome":"updated","plugin":{"future":1},"warning":"restart"},
            {"id":"other","outcome":"error","error":"failed"}]
        }});
        let message: SessionOutboundMessage = serde_json::from_value(response.clone()).unwrap();
        assert_eq!(serde_json::to_value(message).unwrap(), response);
    }

    #[test]
    fn requests_round_trip() {
        for message in [
            json!({"type":"get_daemon_config_request","requestId":"r"}),
            json!({"type":"set_daemon_config_request","requestId":"r","config":{"future":{"enabled":true}}}),
            json!({"type":"daemon.config.reload.request","requestId":"r"}),
            json!({"type":"daemon.get_status.request","requestId":"r"}),
            json!({"type":"daemon.get_status.request","requestId":"r","includeProviders":false,"forceRefresh":true}),
            json!({"type":"shutdown_server_request","requestId":"r"}),
            json!({"type":"shutdown_server_request","requestId":"r","keepTerminals":true}),
        ] {
            let frame = json!({"type":"session","message":message});
            let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
            let WSInboundMessage::Session { message } = &decoded else {
                panic!("expected session")
            };
            assert_eq!(request_id(message), Some("r"));
            assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
        }
    }

    #[test]
    fn config_responses_require_full_config() {
        for kind in ["get_daemon_config_response", "set_daemon_config_response"] {
            for config in [
                json!({"future":1}),
                json!({"mcp":{}}),
                json!({"mcp":{"injectIntoAgents":true},"pluginsEnabled":null}),
            ] {
                let frame = json!({"type":"session","message":{
                    "type":kind,"payload":{"requestId":"r","config":config}
                }});
                assert!(decode_ws_outbound(&frame.to_string()).is_err(), "{frame}");
            }
        }
    }

    #[test]
    fn responses_round_trip() {
        for message in [
            json!({"type":"get_daemon_config_response","payload":{"requestId":"r","config":{"mcp":{"injectIntoAgents":true},"future":1}}}),
            json!({"type":"set_daemon_config_response","payload":{"requestId":"r","config":{"mcp":{"injectIntoAgents":false},"future":false}}}),
            json!({"type":"daemon.config.reload.response","payload":{"requestId":"r","appliedPaths":["a"],"restartRequiredPaths":["b"],"overrideControlledPaths":["c"]}}),
            json!({"type":"daemon.get_status.response","payload":{
                "requestId":"r","serverId":"s","pid":1,"nodePath":"node","listen":"localhost:1234","providers":[]
            }}),
            json!({"type":"daemon.get_status.response","payload":{
                "requestId":"r","serverId":"s","version":null,"pid":42,"nodePath":"node","startedAt":null,"listen":null,
                "providers":[{"provider":"claude","available":true,"error":null},{"provider":"codex","available":false,"error":"missing"},{"provider":"other","available":true}],
                "tailscale":{"ip":null,"address":null,"state":"off"},
                "extraListeners":[{"address":"localhost:1234","state":"waiting"}],"relay":null,
                "terminalCleanupUnconfirmed":[{"pid":43,"role":"shell","reason":"timeout","detail":"waiting"}],
                "terminalsUnavailable":"worker","passwordConfigured":true,"passwordManagedByEnv":false
            }}),
        ] {
            let frame = json!({"type":"session","message":message});
            let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
        }
    }

    #[test]
    fn statuses_round_trip() {
        for payload in [
            json!({"status":"shutdown_requested","clientId":"cli","requestId":"r"}),
            json!({"status":"daemon_config_changed","config":{"future":[1,2]}}),
        ] {
            let frame = json!({"type":"session","message":{"type":"status","payload":payload}});
            let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
            let WSOutboundMessage::Session {
                message: SessionOutboundMessage::OtherStatus { payload },
            } = &decoded
            else {
                panic!("expected status")
            };
            let rebuilt = if let Some(ack) = payload.shutdown_requested() {
                OtherStatusPayload::from(ack.unwrap())
            } else {
                OtherStatusPayload::from(payload.daemon_config_changed().unwrap().unwrap())
            };
            assert_eq!(&rebuilt, payload.as_ref());
            assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
        }
    }
}

#[cfg(test)]
mod activity_log {
    use super::ActivityLogPayload;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn epoch_millis_cover_js_date_range() {
        let decode = |ms: i64| {
            from_value::<ActivityLogPayload>(json!({
                "id": "log", "timestamp": ms, "type": "system", "content": "ready"
            }))
        };
        let limit = 8_640_000_000_000_000_i64;
        for (ms, iso) in [
            (-limit, "-271821-04-20T00:00:00.000Z"),
            (-62_167_219_200_001, "-000001-12-31T23:59:59.999Z"),
            (253_402_300_800_000, "+010000-01-01T00:00:00.000Z"),
            (limit, "+275760-09-13T00:00:00.000Z"),
        ] {
            let payload = decode(ms).unwrap();
            let serialized = to_value(&payload).unwrap();
            assert_eq!(serialized["timestamp"], iso);
            assert_eq!(
                from_value::<ActivityLogPayload>(serialized).unwrap(),
                payload
            );
        }
        assert!(decode(-limit - 1).is_err());
        assert!(decode(limit + 1).is_err());
    }

    #[test]
    fn accepts_epoch_millis_and_preserves_iso_timestamp() {
        let iso = "2023-11-14T22:13:20.123Z";
        for timestamp in [json!(1700000000123_i64), json!(1700000000123.5), json!(iso)] {
            let payload: ActivityLogPayload = from_value(json!({
                "id": "log",
                "timestamp": timestamp,
                "type": "system",
                "content": "ready"
            }))
            .unwrap();
            assert_eq!(payload.timestamp.as_str(), iso);
            assert_eq!(to_value(payload).unwrap()["timestamp"], iso);
        }
    }
}
