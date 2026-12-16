//! Compatibility requests retained by v0.20.3 after chat rooms and agent loops were removed.

use crate::{PositiveU64, TrimmedNonEmptyString};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatCreateRequestPayload {
    pub request_id: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub purpose: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatListRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatInspectRequestPayload {
    pub request_id: String,
    pub room: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatDeleteRequestPayload {
    pub request_id: String,
    pub room: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPostRequestPayload {
    pub request_id: String,
    pub room: String,
    pub body: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub author_agent_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub reply_to_message_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatReadRequestPayload {
    pub request_id: String,
    pub room: String,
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
    pub since: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub author_agent_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatWaitRequestPayload {
    pub request_id: String,
    pub room: String,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub after_message_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopRunRequestPayload {
    pub request_id: String,
    pub prompt: TrimmedNonEmptyString,
    pub cwd: String,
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
    pub model: Option<TrimmedNonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode_id: Option<TrimmedNonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub worker_provider: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub worker_model: Option<TrimmedNonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub verifier_provider: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub verifier_model: Option<TrimmedNonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub verifier_mode_id: Option<TrimmedNonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub verify_prompt: Option<TrimmedNonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub verify_checks: Option<Vec<TrimmedNonEmptyString>>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub archive: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<TrimmedNonEmptyString>,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub sleep_ms: Option<u64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_iterations: Option<PositiveU64>,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_time_ms: Option<PositiveU64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopListRequestPayload {
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopInspectRequestPayload {
    pub request_id: String,
    pub id: TrimmedNonEmptyString,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopLogsRequestPayload {
    pub request_id: String,
    pub id: TrimmedNonEmptyString,
    #[serde(
        default,
        deserialize_with = "crate::session::deserialize_optional_nonnegative_js_safe_u64",
        serialize_with = "crate::session::serialize_optional_nonnegative_js_safe_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub after_seq: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopStopRequestPayload {
    pub request_id: String,
    pub id: TrimmedNonEmptyString,
}
