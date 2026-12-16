//! Session event subscriptions, attention events and daemon-side wait wire types.
//!
//! Upstream: `packages/protocol/src/messages.ts` (v0.20.3)
//! `SessionEventSubscriptionSchema`, `SessionEventsSetSubscriptionRequestSchema`,
//! `SessionEventsSetSubscriptionResponseSchema`, `AgentAttentionRequiredMessageSchema`,
//! `PluginNotificationMessageSchema`, `WaitForFinishRequestSchema` and `WaitForFinishResponseMessageSchema`.

use crate::agent::{AgentSnapshot, AttentionNotification, AttentionReason};
use crate::json::RequiredNullable;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Upstream `SessionEventSubscriptionSchema`: connection event streams a client
/// can own through `session.events.set_subscription.request`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SessionEventSubscription {
    #[serde(rename = "project.update")]
    ProjectUpdate,
    #[serde(rename = "providers_snapshot_update")]
    ProvidersSnapshotUpdate,
    #[serde(rename = "agent_attention_required")]
    AgentAttentionRequired,
    #[serde(rename = "agent_permission_request")]
    AgentPermissionRequest,
    #[serde(rename = "agent_permission_resolved")]
    AgentPermissionResolved,
    #[serde(rename = "checkout_status_update")]
    CheckoutStatusUpdate,
    #[serde(rename = "script_status_update")]
    ScriptStatusUpdate,
    #[serde(rename = "workspace_setup_progress")]
    WorkspaceSetupProgress,
    #[serde(rename = "agent.provider_subagents.update")]
    AgentProviderSubagentsUpdate,
    #[serde(rename = "agent.background_work.update")]
    AgentBackgroundWorkUpdate,
    #[serde(rename = "terminal_attention_required")]
    TerminalAttentionRequired,
    #[serde(rename = "plugin.notification")]
    PluginNotification,
    #[serde(rename = "status.server_info")]
    StatusServerInfo,
    #[serde(rename = "status.daemon_config_changed")]
    StatusDaemonConfigChanged,
    #[serde(rename = "status.plugin_catalog_changed")]
    StatusPluginCatalogChanged,
    #[serde(rename = "status.plugin_settings_changed")]
    StatusPluginSettingsChanged,
    /// COMPAT(usageReportUpdates): subscribe only when the host advertises it.
    #[serde(rename = "status.usage_report_changed")]
    StatusUsageReportChanged,
    #[serde(rename = "activity_log")]
    ActivityLog,
    #[serde(rename = "hub.execution.agent.update")]
    HubExecutionAgentUpdate,
    #[serde(rename = "hub.execution.agent.stream")]
    HubExecutionAgentStream,
}

/// Wire spellings of every [`SessionEventSubscription`], in upstream order.
pub const SESSION_EVENT_SUBSCRIPTION_VALUES: &[&str] = &[
    "project.update",
    "providers_snapshot_update",
    "agent_attention_required",
    "agent_permission_request",
    "agent_permission_resolved",
    "checkout_status_update",
    "script_status_update",
    "workspace_setup_progress",
    "agent.provider_subagents.update",
    "agent.background_work.update",
    "terminal_attention_required",
    "plugin.notification",
    "status.server_info",
    "status.daemon_config_changed",
    "status.plugin_catalog_changed",
    "status.plugin_settings_changed",
    "status.usage_report_changed",
    "activity_log",
    "hub.execution.agent.update",
    "hub.execution.agent.stream",
];

impl SessionEventSubscription {
    /// Every subscription value, in upstream order.
    pub const ALL: [Self; 20] = [
        Self::ProjectUpdate,
        Self::ProvidersSnapshotUpdate,
        Self::AgentAttentionRequired,
        Self::AgentPermissionRequest,
        Self::AgentPermissionResolved,
        Self::CheckoutStatusUpdate,
        Self::ScriptStatusUpdate,
        Self::WorkspaceSetupProgress,
        Self::AgentProviderSubagentsUpdate,
        Self::AgentBackgroundWorkUpdate,
        Self::TerminalAttentionRequired,
        Self::PluginNotification,
        Self::StatusServerInfo,
        Self::StatusDaemonConfigChanged,
        Self::StatusPluginCatalogChanged,
        Self::StatusPluginSettingsChanged,
        Self::StatusUsageReportChanged,
        Self::ActivityLog,
        Self::HubExecutionAgentUpdate,
        Self::HubExecutionAgentStream,
    ];

    /// The upstream wire spelling, which is also the upstream `sessionEventCategory`
    /// of the messages this subscription selects.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectUpdate => "project.update",
            Self::ProvidersSnapshotUpdate => "providers_snapshot_update",
            Self::AgentAttentionRequired => "agent_attention_required",
            Self::AgentPermissionRequest => "agent_permission_request",
            Self::AgentPermissionResolved => "agent_permission_resolved",
            Self::CheckoutStatusUpdate => "checkout_status_update",
            Self::ScriptStatusUpdate => "script_status_update",
            Self::WorkspaceSetupProgress => "workspace_setup_progress",
            Self::AgentProviderSubagentsUpdate => "agent.provider_subagents.update",
            Self::AgentBackgroundWorkUpdate => "agent.background_work.update",
            Self::TerminalAttentionRequired => "terminal_attention_required",
            Self::PluginNotification => "plugin.notification",
            Self::StatusServerInfo => "status.server_info",
            Self::StatusDaemonConfigChanged => "status.daemon_config_changed",
            Self::StatusPluginCatalogChanged => "status.plugin_catalog_changed",
            Self::StatusPluginSettingsChanged => "status.plugin_settings_changed",
            Self::StatusUsageReportChanged => "status.usage_report_changed",
            Self::ActivityLog => "activity_log",
            Self::HubExecutionAgentUpdate => "hub.execution.agent.update",
            Self::HubExecutionAgentStream => "hub.execution.agent.stream",
        }
    }
}

/// `session.events.set_subscription.request` (without the `type` tag).
///
/// Unknown values inside `events` are array-element unknown variants: the wire
/// readers drop them and report their paths in `skipped`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventsSetSubscriptionRequestPayload {
    pub request_id: String,
    pub events: Vec<SessionEventSubscription>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub notifications: Option<bool>,
}

/// `session.events.set_subscription.response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventsSetSubscriptionResponsePayload {
    pub request_id: String,
    /// Host-assigned owned-subscription id. Stripped for legacy sockets.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
}

/// `agent_attention_required` payload, delivered on the session events channel.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentAttentionRequiredPayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub agent_id: String,
    pub reason: AttentionReason,
    pub timestamp: String,
    pub should_notify: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub notification: Option<AttentionNotification>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerminalAttentionReason {
    Finished,
    NeedsInput,
}

/// `terminal_attention_required` payload on the session events channel.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalAttentionRequiredPayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub server_id: Option<String>,
    pub terminal_id: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    pub reason: TerminalAttentionReason,
    pub title: String,
    pub body: String,
    pub should_notify: bool,
}

/// Navigation requested when a plugin notification is opened.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PluginNotificationOpen {
    Agent {
        agent_id: String,
    },
    Workspace {
        workspace_id: String,
    },
    Screen {
        screen_id: String,
        #[serde(
            default,
            deserialize_with = "crate::json::deserialize_optional_nonnull",
            skip_serializing_if = "Option::is_none"
        )]
        params: Option<BTreeMap<String, String>>,
    },
}

/// `plugin.notification` payload for one session event subscription.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginNotificationPayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub server_id: Option<String>,
    pub plugin_id: String,
    pub notification_id: String,
    pub title: String,
    pub body: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub open: Option<PluginNotificationOpen>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub data: Option<BTreeMap<String, Value>>,
    pub should_notify: bool,
}

/// `wait_for_finish_request` (without the `type` tag).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WaitForFinishRequestPayload {
    pub request_id: String,
    /// Full id, unique prefix, or exact full title (resolved by the daemon).
    pub agent_id: String,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_positive_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_positive_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_ms: Option<u64>,
}

/// `wait_for_finish_response.payload.status`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WaitForFinishStatus {
    Idle,
    Error,
    Permission,
    Timeout,
}

/// `wait_for_finish_response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WaitForFinishResponsePayload {
    pub request_id: String,
    pub status: WaitForFinishStatus,
    #[serde(rename = "final")]
    pub final_agent: RequiredNullable<Box<AgentSnapshot>>,
    pub error: RequiredNullable<String>,
    pub last_message: RequiredNullable<String>,
}
