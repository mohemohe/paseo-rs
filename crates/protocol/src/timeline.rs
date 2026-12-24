//! Agent timeline subscription, history and rewind wire types.
//!
//! Upstream: `packages/protocol/src/messages.ts` (v0.20.3)
//! `SetAgentTimelineSubscriptionRequestMessageSchema`,
//! `SetAgentTimelineSubscriptionResponseMessageSchema`,
//! `FetchAgentTimelineRequestMessageSchema`, `FetchAgentTimelineResponseMessageSchema`,
//! `AgentTimelineReplacementMessageSchema` and `AgentTimelineRewindMessageSchema`.

use crate::agent::{AgentMetric, AgentSnapshot, AgentTimelineItem, TextAttachment};
use crate::json::{OptionalNullable, RequiredNullable};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Upstream `AgentTimelineCursorSchema`: `{ epoch: string, seq: int >= 0 }`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineCursor {
    pub epoch: String,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentForkContextResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub attachment: RequiredNullable<TextAttachment>,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub item_count: u64,
    pub boundary_message_id: RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub boundary_cursor: OptionalNullable<AgentTimelineCursor>,
    pub error: RequiredNullable<String>,
}

/// Upstream `TimelineFreshnessSchema`. `current` means the daemon has the agent
/// loaded and the cursor is at its head; anything else is `behind`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TimelineFreshness {
    Current,
    Behind,
}

/// Upstream `fetch_agent_timeline_*` `direction` enum.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTimelineDirection {
    Tail,
    Before,
    After,
}

/// Upstream `fetch_agent_timeline_*` `projection` enum.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTimelineProjection {
    Projected,
    Canonical,
}

/// `agent.timeline.set_subscription.request` (without the `type` tag).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetAgentTimelineSubscriptionRequestPayload {
    pub request_id: String,
    pub agent_ids: Vec<String>,
    /// COMPAT(timelineFreshnessCheck): sent only when the host advertises it.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursors: Option<BTreeMap<String, AgentTimelineCursor>>,
}

/// `agent.timeline.set_subscription.response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetAgentTimelineSubscriptionResponsePayload {
    /// Host-assigned owned-subscription id. Stripped for legacy sockets.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub agent_ids: Vec<String>,
    pub request_id: String,
    /// Freshness per agent, present only when the request carried cursors.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub timelines: Option<BTreeMap<String, TimelineFreshness>>,
    /// The agent row for each agent answered `current`.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub agents: Option<BTreeMap<String, AgentSnapshot>>,
}

/// Upstream accepts only plugin items. The daemon supplies the stored pluginId.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AgentTimelineAppendItem {
    #[serde(rename = "plugin")]
    Plugin {
        id: String,
        kind: String,
        version: crate::PositiveU64,
        data: serde_json::Value,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineAppendRequestPayload {
    pub request_id: String,
    pub agent_id: String,
    pub item: AgentTimelineAppendItem,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineAppendResponsePayload {
    pub request_id: String,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq: u64,
    pub epoch: String,
}

/// `agent.timeline.search.request` (without the `type` tag).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineSearchRequestPayload {
    pub request_id: String,
    pub agent_id: String,
    pub query: String,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTimelineSearchRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTimelineSearchLocation {
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq: u64,
    pub role: AgentTimelineSearchRole,
    /// Estimated occurrences. Older daemons omit this field.
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_positive_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_positive_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub count: Option<u64>,
}

fn deserialize_next_cursor<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<RequiredNullable<u64>, D::Error> {
    #[derive(Deserialize)]
    struct Seq(#[serde(deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64")] u64);
    Ok(RequiredNullable::<Seq>::deserialize(deserializer)?
        .0
        .map(|seq| seq.0)
        .into())
}

fn serialize_next_cursor<S: serde::Serializer>(
    cursor: &RequiredNullable<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    crate::session::serialize_optional_nonnegative_js_safe_u64(&cursor.0, serializer)
}

/// `agent.timeline.search.response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineSearchResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub epoch: String,
    pub locations: Vec<AgentTimelineSearchLocation>,
    #[serde(
        deserialize_with = "deserialize_next_cursor",
        serialize_with = "serialize_next_cursor"
    )]
    pub next_cursor: RequiredNullable<u64>,
    pub error: RequiredNullable<String>,
}

/// `agent.timeline.list_prompts.request` (without the `type` tag).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineListPromptsRequestPayload {
    pub request_id: String,
    pub agent_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTimelinePrompt {
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq: u64,
    pub timestamp: String,
    pub preview: String,
    /// The turn the prompt belongs to. Upstream hosts leave it out.
    #[serde(rename = "turnId", default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

/// `agent.timeline.list_prompts.response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineListPromptsResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub epoch: String,
    pub prompts: Vec<AgentTimelinePrompt>,
    pub error: RequiredNullable<String>,
}

/// `fetch_agent_timeline_request` (without the `type` tag).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FetchAgentTimelineRequestPayload {
    pub request_id: String,
    pub agent_id: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub direction: Option<AgentTimelineDirection>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<AgentTimelineCursor>,
    /// `0` means every matching row for the query window.
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub projection: Option<AgentTimelineProjection>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub merge_window: Option<bool>,
    /// Sent only when the host advertises `features.wholeTurnTimeline`.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub whole_turns: Option<bool>,
}

/// Upstream `AgentTimelineSeqRangeSchema`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineSeqRange {
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub start_seq: u64,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub end_seq: u64,
}

/// Upstream `AgentTimelineEntryPayloadSchema.collapsed` element.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTimelineCollapse {
    AssistantMerge,
    ReasoningMerge,
    ToolLifecycle,
    Identity,
}

pub(crate) const AGENT_TIMELINE_COLLAPSE_VALUES: &[&str] = &[
    "assistant_merge",
    "reasoning_merge",
    "tool_lifecycle",
    "identity",
];

/// Upstream `AgentTimelineEntryPayloadSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineEntry<Item = AgentTimelineItem> {
    pub provider: String,
    pub item: Item,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub turn_id: Option<String>,
    pub timestamp: String,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq_start: u64,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq_end: u64,
    pub source_seq_ranges: Vec<AgentTimelineSeqRange>,
    pub collapsed: Vec<AgentTimelineCollapse>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub turn_metrics: Option<Vec<AgentMetric>>,
}

/// Upstream `AgentTimelineRetirementSchema`: active rows anchored in
/// `[retireFromSeq, seq)` left the conversation.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineRetirement {
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq: u64,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub retire_from_seq: u64,
}

/// `fetch_agent_timeline_response.payload.window`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineWindow {
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub min_seq: u64,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub max_seq: u64,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub next_seq: u64,
}

/// `fetch_agent_timeline_response` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FetchAgentTimelineResponsePayload<Item = AgentTimelineItem> {
    pub request_id: String,
    pub agent_id: String,
    pub agent: RequiredNullable<Box<AgentSnapshot>>,
    pub direction: AgentTimelineDirection,
    pub projection: AgentTimelineProjection,
    pub epoch: String,
    pub reset: bool,
    pub stale_cursor: bool,
    pub gap: bool,
    pub window: AgentTimelineWindow,
    pub start_cursor: RequiredNullable<AgentTimelineCursor>,
    pub end_cursor: RequiredNullable<AgentTimelineCursor>,
    pub has_older: bool,
    pub has_newer: bool,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub merge_window: Option<bool>,
    pub entries: Vec<AgentTimelineEntry<Item>>,
    /// COMPAT(timelineRewindOperations): sent only to clients with the capability.
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub retirements: Option<Vec<AgentTimelineRetirement>>,
    /// Seq of the latest active provider_switch marker, or 0 if never switched.
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_segment_start_seq: Option<u64>,
    pub error: RequiredNullable<String>,
}

/// `agent.timeline.replacement` payload: the timeline was replaced and must be refetched.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineReplacementPayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub agent_id: String,
    pub epoch: String,
}

/// `agent.timeline.rewind` payload: a conversation rewind retired active rows.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentTimelineRewindPayload {
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub agent_id: String,
    pub epoch: String,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub seq: u64,
    #[serde(
        deserialize_with = "crate::json::deserialize_nonnegative_js_safe_u64",
        serialize_with = "crate::json::serialize_nonnegative_js_safe_u64"
    )]
    pub retire_from_seq: u64,
}
