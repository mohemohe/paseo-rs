//! Agent queue RPCs and collection sync from v0.20.3 `messages.ts` and `sync/schemas.ts`.

use crate::agent::{
    AgentAttachment, AgentSnapshot, ImageAttachment, NormalizedAttachments, ProviderOptions,
    QueuedDeliveryStatus, deserialize_normalized_attachments,
};
use crate::json::{
    OptionalNullable, RequiredNullable, deserialize_object, deserialize_optional_nonnull as opt,
    deserialize_optional_object as opt_object,
};
use crate::validated::NonEmptyString;
use serde::{Deserialize, Serialize};

// A collection version may be zero. Delivery order always starts at one.
mod sequence {
    pub(super) use crate::json::{
        deserialize_nonnegative_js_safe_u64 as deserialize,
        serialize_nonnegative_js_safe_u64 as serialize,
    };
}

mod delivery_order {
    use serde::{Deserializer, Serializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        let seq = super::sequence::deserialize(d)?;
        if seq == 0 {
            return Err(serde::de::Error::custom(
                "expected a positive queue sequence",
            ));
        }
        Ok(seq)
    }

    pub fn serialize<S: Serializer>(seq: &u64, s: S) -> Result<S::Ok, S::Error> {
        if *seq == 0 {
            return Err(serde::ser::Error::custom(
                "expected a positive queue sequence",
            ));
        }
        super::sequence::serialize(seq, s)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueuedNotificationEvent {
    Finished,
    Errored,
    PermissionRequired,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum QueuedMessageSender {
    User,
    AgentMessage {
        agent_id: String,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        server_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        title: Option<String>,
    },
    AgentNotification {
        agent_id: String,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        server_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        title: Option<String>,
        event: QueuedNotificationEvent,
    },
    ChangeRequestUpdate {
        url: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedProviderSwitch {
    pub provider: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub model: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub mode_id: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub thinking_option_id: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_options: Option<ProviderOptions>,
}

/// The one behavior a provider switch takes: wait for the running turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSwitchTurnBehavior {
    Queue,
}

/// Moves an agent to another provider and sends `text` as its first prompt there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProviderSwitchRequestPayload {
    pub request_id: String,
    pub agent_id: String,
    #[serde(flatten)]
    pub target: QueuedProviderSwitch,
    pub text: String,
    pub message_id: NonEmptyString,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub images: Option<Vec<ImageAttachment>>,
    #[serde(
        default,
        deserialize_with = "deserialize_normalized_attachments",
        skip_serializing_if = "Option::is_none"
    )]
    pub attachments: Option<NormalizedAttachments>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_turn_behavior: Option<ProviderSwitchTurnBehavior>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProviderSwitchResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub accepted: bool,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent: Option<Box<AgentSnapshot>>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_status: Option<QueuedDeliveryStatus>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedMessageState {
    Queued,
    Dispatching,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedItem {
    pub id: String,
    /// Stable delivery order within this agent's queue.
    #[serde(with = "delivery_order")]
    pub seq: u64,
    pub enqueued_at: String,
    pub text: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub attachments: Option<Vec<AgentAttachment>>,
    pub sender: QueuedMessageSender,
    pub held: bool,
    pub state: QueuedMessageState,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_switch: Option<QueuedProviderSwitch>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCursor {
    pub epoch: String,
    #[serde(with = "sequence")]
    pub after_seq: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSubscribe {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPageDirection {
    Tail,
    After,
    Before,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPageRequest {
    pub direction: SyncPageDirection,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub cursor: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_positive_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_positive_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub whole_turns: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueueSyncArgs {
    pub agent_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueueSyncRequestPayload {
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_object")]
    pub args: AgentQueueSyncArgs,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscribe: Option<SyncSubscribe>,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync: Option<SyncCursor>,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub page: Option<SyncPageRequest>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    Snapshot,
    Changes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncReason {
    NoCursor,
    EpochChanged,
    CursorExpired,
    ChangesTooLarge,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResponseMeta {
    pub mode: SyncMode,
    pub epoch: String,
    #[serde(with = "sequence")]
    pub head_seq: u64,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub start_seq: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub has_older: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub has_newer: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<SyncReason>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VersionedQueuedItem {
    /// Collection version at the item's last change.
    #[serde(with = "sequence")]
    pub seq: u64,
    pub value: QueuedItem,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionedRemoval {
    pub id: String,
    #[serde(with = "sequence")]
    pub seq: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQueueMeta {
    pub held: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentQueueSnapshot {
    pub items: Vec<VersionedQueuedItem>,
    pub meta: AgentQueueMeta,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentQueueDelta {
    pub upserts: Vec<VersionedQueuedItem>,
    pub removals: Vec<VersionedRemoval>,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub meta: Option<AgentQueueMeta>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueueSyncResponsePayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub sync: Option<SyncResponseMeta>,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub snapshot: Option<AgentQueueSnapshot>,
    #[serde(
        default,
        deserialize_with = "opt_object",
        skip_serializing_if = "Option::is_none"
    )]
    pub delta: Option<AgentQueueDelta>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueueUpdatePayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub epoch: String,
    #[serde(with = "sequence")]
    pub prev_seq: u64,
    #[serde(with = "sequence")]
    pub seq: u64,
    pub event: AgentQueueDelta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentQueueMissReason {
    NotFound,
    AlreadyDispatching,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueueWithdrawRequestPayload {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueueWithdrawResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
    pub withdrawn: bool,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub item: OptionalNullable<QueuedItem>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub reason: OptionalNullable<AgentQueueMissReason>,
    pub error: RequiredNullable<String>,
}

/// Promotion only permits immediate delivery, unlike `AgentActiveTurnBehavior`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveTurnBehavior {
    Interrupt,
    Steer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueuePromoteRequestPayload {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
    pub active_turn_behavior: ActiveTurnBehavior,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQueuePromoteResponsePayload {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
    pub promoted: bool,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub reason: OptionalNullable<AgentQueueMissReason>,
    /// Newer hosts may include the promoted prefix. Absent in v0.20.3.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub dispatched_ids: Option<Vec<String>>,
    pub error: RequiredNullable<String>,
}
