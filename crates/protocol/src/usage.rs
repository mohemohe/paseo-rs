//! Usage report wire types (the sidebar footer meters).
//!
//! Upstream: `packages/protocol/src/messages.ts` (v0.20.3)
//! `UsageListReportsRequestMessageSchema`, `UsageReportEntrySchema`,
//! `UsageListReportsUpdateMessageSchema`, `UsageListReportsResponseMessageSchema`
//! and `UsageReportChangedStatusPayloadSchema`.
//!
//! A `usage.list_reports.request` is answered by zero or more
//! `usage.list_reports.update` frames (one report each) and then a
//! `usage.list_reports.response` carrying only `error`. Sources subscribed to
//! `status.usage_report_changed` also receive
//! `{"type":"status","payload":{"status":"usage_report_changed","report":…}}`,
//! which decodes as [`crate::SessionOutboundMessage::OtherStatus`]; see
//! [`crate::OtherStatusPayload::usage_report_changed`].

use crate::json::OptionalNullable;
use crate::validated::IsoDateTimeString;
use serde::{Deserialize, Deserializer, Serialize};

fn opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    crate::json::deserialize_optional_nonnull(deserializer)
}

/// The `status` string of the usage push.
pub const USAGE_REPORT_CHANGED_STATUS: &str = "usage_report_changed";

/// `usage.list_reports.request`. `agentId` and `reportIds` are mutually
/// exclusive on upstream's client.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsageListReportsRequestPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_id: Option<String>,
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub report_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub force_refresh: Option<bool>,
}

open_string_enum! {
    /// `ProviderUsageToneSchema`.
    pub enum UsageTone {
        Default => "default",
        Ok => "ok",
        Warning => "warning",
        Danger => "danger",
    }
}

open_string_enum! {
    /// `ProviderUsageBalanceSchema.unit`.
    pub enum UsageBalanceUnit {
        Usd => "usd",
        Credits => "credits",
        Requests => "requests",
        Tokens => "tokens",
    }
}

open_string_enum! {
    /// `UsageRefreshSchema`; absent means automatic.
    pub enum UsageRefresh {
        Automatic => "automatic",
        Manual => "manual",
    }
}

/// `ProviderUsageWindowSchema`: one limit window such as `5h` or `wk`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub id: String,
    pub label: String,
    /// Short label (`"5h"`, `"wk"`); empty shows the percent alone, absent shows `label`.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub short_label: Option<String>,
    /// Shown in the usage summary until the user pins windows.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub summary: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub used_pct: OptionalNullable<f64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub remaining_pct: OptionalNullable<f64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub resets_at: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub duration_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub runs_out_at: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub shortfall_pct: OptionalNullable<f64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub tone: Option<UsageTone>,
}

/// `ProviderUsageBalanceSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageBalance {
    pub id: String,
    pub label: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub short_label: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub used: OptionalNullable<f64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub remaining: OptionalNullable<f64>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub limit: OptionalNullable<f64>,
    pub unit: UsageBalanceUnit,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub resets_at: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub tone: Option<UsageTone>,
}

/// `ProviderUsageDetailSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageDetail {
    pub id: String,
    pub label: String,
    pub value: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub tone: Option<UsageTone>,
}

/// The fields of `AvailableUsageReportSchema` besides its `status` tag.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AvailableUsageReport {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub plan_label: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub observed_at: Option<String>,
    pub windows: Vec<UsageWindow>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub balances: Option<Vec<UsageBalance>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub details: Option<Vec<UsageDetail>>,
}

/// `UsageErrorReportSchema` besides its `status` tag.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsageErrorReport {
    pub error: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub retry_at: Option<IsoDateTimeString>,
}

/// `UsageProblemSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum UsageProblem {
    #[serde(rename = "expired")]
    Expired {
        expires_at: IsoDateTimeString,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        refreshed_by: Option<String>,
    },
    #[serde(rename = "rejected")]
    Rejected {
        status: i64,
        #[serde(
            default,
            deserialize_with = "opt",
            skip_serializing_if = "Option::is_none"
        )]
        refreshed_by: Option<String>,
    },
    #[serde(rename = "no_quota")]
    NoQuota { detail: String },
}

/// `UsageEntryReportSchema`: a report's latest outcome.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status")]
pub enum UsageEntryReport {
    #[serde(rename = "available")]
    Available(AvailableUsageReport),
    #[serde(rename = "unavailable")]
    Unavailable { problem: UsageProblem },
    #[serde(rename = "error")]
    Error(UsageErrorReport),
    /// A manual source the user has not refreshed since the daemon started.
    #[serde(rename = "not_fetched")]
    NotFetched,
}

/// A login error's report: unavailable or error only.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status")]
pub enum UsageLoginErrorReport {
    #[serde(rename = "unavailable")]
    Unavailable { problem: UsageProblem },
    #[serde(rename = "error")]
    Error(UsageErrorReport),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsageLoginError {
    pub harness: String,
    pub report: UsageLoginErrorReport,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsageAccount {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsageRefreshDeferred {
    pub reason: String,
    pub retry_at: IsoDateTimeString,
}

wire_literal!(
    /// The `status: "available"` tag of a last successful report.
    AvailableStatusLiteral,
    "available"
);

/// `AvailableUsageReportSchema` with its `status` tag, as `lastSuccessful.report`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TaggedAvailableUsageReport {
    pub status: AvailableStatusLiteral,
    #[serde(flatten)]
    pub report: AvailableUsageReport,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageLastSuccessful {
    pub fetched_at: String,
    pub report: TaggedAvailableUsageReport,
}

/// `UsageReportEntrySchema`: one usage source/account report.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageReportEntry {
    pub id: String,
    pub account: UsageAccount,
    /// The attempt timestamp, used for ordering.
    pub fetched_at: String,
    pub source_id: String,
    pub source_label: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<String>,
    /// Absent means true.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh: Option<UsageRefresh>,
    pub report: UsageEntryReport,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub successful_at: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_deferred: Option<UsageRefreshDeferred>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_successful: Option<UsageLastSuccessful>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub login_errors: Option<Vec<UsageLoginError>>,
}

/// `usage.list_reports.update` payload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageListReportsUpdatePayload {
    pub request_id: String,
    pub report: Box<UsageReportEntry>,
}

/// `usage.list_reports.response` payload; ends a list request.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsageListReportsResponsePayload {
    pub request_id: String,
    pub error: crate::json::RequiredNullable<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderUsageStatus {
    Available,
    Unavailable,
    Error,
}

/// Legacy provider meter returned by daemons with `providerUsageList`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsage {
    pub provider_id: String,
    pub display_name: String,
    pub status: ProviderUsageStatus,
    pub plan_label: crate::json::RequiredNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub source_label: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub fetched_at: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub next_refresh_at: OptionalNullable<String>,
    pub windows: Vec<UsageWindow>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub balances: Option<Vec<UsageBalance>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub details: Option<Vec<UsageDetail>>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsageListResponse {
    pub request_id: String,
    pub fetched_at: String,
    pub providers: Vec<ProviderUsage>,
}
