//! Forge (GitHub) pull-request and CI wire types.
//!
//! Upstream: `packages/protocol/src/messages.ts` (v0.20.3)
//! `WorkspaceGitHubRuntimePayloadSchema` (the descriptor's `githubRuntime`),
//! `CheckoutPrStatusSchema` and `CheckoutPrStatusPayloadSchema`
//! (`checkout_pr_status_response` and `checkout_status_update.prStatus`).
//!
//! The upstream server writes its forge snapshot verbatim, so pull-request and
//! check objects carry keys beyond the schema (`headSha`, `projectPath`,
//! `forgeSpecific`, `checkRunId`, ...). Those keys are kept in `extra` maps and
//! value enums that upstream leaves open (`state`, `checksStatus`, check
//! `status`, `reviewDecision`) keep unknown spellings instead of failing the
//! whole workspace descriptor.

use crate::json::{JsonObject, OptionalNullable, RequiredNullable};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

fn opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    crate::json::deserialize_optional_nonnull(deserializer)
}

open_string_enum! {
    /// `pullRequest.state`. Upstream sends lower-case `open`/`closed`/`merged`
    /// (`merged` when `mergedAt` is set) but types it as `z.string()`.
    pub enum PullRequestState {
        Open => "open",
        Closed => "closed",
        Merged => "merged",
    }
}

open_string_enum! {
    /// A check's `status` (`success|failure|pending|skipped|cancelled`).
    pub enum PullRequestCheckStatus {
        Success => "success",
        Failure => "failure",
        Pending => "pending",
        Skipped => "skipped",
        Cancelled => "cancelled",
    }
}

open_string_enum! {
    /// Aggregate `checksStatus` (`none|pending|success|failure`).
    pub enum PullRequestChecksStatus {
        None => "none",
        Pending => "pending",
        Success => "success",
        Failure => "failure",
    }
}

open_string_enum! {
    /// `reviewDecision` (`approved|changes_requested|pending`).
    pub enum PullRequestReviewDecision {
        Approved => "approved",
        ChangesRequested => "changes_requested",
        Pending => "pending",
    }
}

/// `mergeable`: `z.enum(["MERGEABLE","CONFLICTING","UNKNOWN"]).catch("UNKNOWN")`.
/// Any other present value, including non-strings and null, reads as `Unknown`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PullRequestMergeable {
    Mergeable,
    Conflicting,
    #[default]
    Unknown,
}

impl PullRequestMergeable {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mergeable => "MERGEABLE",
            Self::Conflicting => "CONFLICTING",
            Self::Unknown => "UNKNOWN",
        }
    }
}

impl Serialize for PullRequestMergeable {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PullRequestMergeable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Value::deserialize(deserializer)? {
            Value::String(value) if value == "MERGEABLE" => Self::Mergeable,
            Value::String(value) if value == "CONFLICTING" => Self::Conflicting,
            _ => Self::Unknown,
        })
    }
}

/// Present `mergeable` keys always decode (zod `.catch`), so an explicit null
/// is `Some(Unknown)` rather than a decode failure.
fn deserialize_caught_mergeable<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PullRequestMergeable>, D::Error> {
    PullRequestMergeable::deserialize(deserializer).map(Some)
}

/// One CI check of a pull request.
///
/// The workspace runtime schema strips `checkRunId`/`workflowRunId`, but the
/// checkout PR status schema keeps them and the upstream server sends them in
/// both places, so they are typed here.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCheck {
    pub name: String,
    pub status: PullRequestCheckStatus,
    pub url: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workflow: Option<String>,
    /// Formatted by the forge adapter, e.g. `"3m 12s"`.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub duration: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub check_run_id: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workflow_run_id: Option<u64>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub traits: Option<Vec<String>>,
    /// Keys this protocol version does not model, kept verbatim.
    #[serde(flatten)]
    pub extra: JsonObject,
}

/// `githubRuntime.pullRequest`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePullRequest {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub number: Option<u64>,
    pub url: String,
    pub title: String,
    pub state: PullRequestState,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub is_merged: bool,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_draft: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_caught_mergeable",
        skip_serializing_if = "Option::is_none"
    )]
    pub mergeable: Option<PullRequestMergeable>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub checks: Option<Vec<PullRequestCheck>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub checks_status: Option<PullRequestChecksStatus>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub review_decision: OptionalNullable<PullRequestReviewDecision>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo_owner: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo_name: Option<String>,
    /// `z.unknown().optional()`: any JSON, null included.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub github: OptionalNullable<Value>,
    /// Keys beyond the schema the upstream server sends (`headSha`,
    /// `projectPath`, `forgeSpecific`, ...), kept verbatim.
    #[serde(flatten)]
    pub extra: JsonObject,
}

impl WorkspacePullRequest {
    /// Whether the pull request is merged, as upstream's `selectPrHintFromStatus`
    /// decides it: `isMerged` or a `merged` state.
    pub fn merged(&self) -> bool {
        self.is_merged || self.state == PullRequestState::Merged
    }
}

/// `githubRuntime.error`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceForgeError {
    pub message: String,
}

/// The descriptor's `githubRuntime` (a legacy name that carries forge-neutral
/// data): PR, CI checks and forge errors for the workspace's branch.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGitHubRuntime {
    /// True only when the forge CLI is authenticated.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub features_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub pull_request: OptionalNullable<WorkspacePullRequest>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub error: OptionalNullable<WorkspaceForgeError>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub refreshed_at: OptionalNullable<String>,
    /// Keys this protocol version does not model, kept verbatim.
    #[serde(flatten)]
    pub extra: JsonObject,
}

open_string_enum! {
    /// Upstream `CheckoutErrorCodeSchema`.
    pub enum CheckoutErrorCode {
        NotGitRepo => "NOT_GIT_REPO",
        NotAllowed => "NOT_ALLOWED",
        MergeConflict => "MERGE_CONFLICT",
        Unknown => "UNKNOWN",
    }
}

/// Upstream `CheckoutErrorSchema`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutError {
    pub code: CheckoutErrorCode,
    pub message: String,
}

fn default_forge() -> String {
    "github".to_owned()
}

/// `github.autoMergeRequest` (every key `.nullable().optional().default(null)`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrAutoMergeRequest {
    #[serde(default)]
    pub enabled_at: Option<String>,
    #[serde(default)]
    pub merge_method: Option<String>,
    #[serde(default)]
    pub enabled_by: Option<String>,
}

/// `github.repository` merge policy; absent decodes as all-false.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrRepositoryPolicy {
    #[serde(default)]
    pub auto_merge_allowed: bool,
    #[serde(default)]
    pub merge_commit_allowed: bool,
    #[serde(default)]
    pub squash_merge_allowed: bool,
    #[serde(default)]
    pub rebase_merge_allowed: bool,
    #[serde(default)]
    pub viewer_default_merge_method: Option<String>,
}

/// `CheckoutPrStatus.github`: GitHub merge facts, defaults applied as upstream
/// parses them.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrGithubStatus {
    #[serde(default)]
    pub merge_state_status: Option<String>,
    #[serde(default)]
    pub auto_merge_request: Option<CheckoutPrAutoMergeRequest>,
    #[serde(default)]
    pub viewer_can_enable_auto_merge: bool,
    #[serde(default)]
    pub viewer_can_disable_auto_merge: bool,
    #[serde(default)]
    pub viewer_can_merge_as_admin: bool,
    #[serde(default)]
    pub viewer_can_update_branch: bool,
    #[serde(default)]
    pub repository: CheckoutPrRepositoryPolicy,
    #[serde(default)]
    pub is_merge_queue_enabled: bool,
    #[serde(default)]
    pub is_in_merge_queue: bool,
}

/// Upstream `CheckoutPrStatusSchema`, defaults applied as upstream parses it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrStatus {
    #[serde(default = "default_forge")]
    pub forge: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_path: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub number: Option<u64>,
    pub url: String,
    pub title: String,
    pub state: PullRequestState,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub is_merged: bool,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default, deserialize_with = "deserialize_mergeable_with_default")]
    pub mergeable: PullRequestMergeable,
    #[serde(default)]
    pub checks: Vec<PullRequestCheck>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub checks_status: Option<PullRequestChecksStatus>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub review_decision: OptionalNullable<PullRequestReviewDecision>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo_owner: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub github: Option<CheckoutPrGithubStatus>,
    /// `z.unknown().optional()`: forge-specific facts, any JSON.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub forge_specific: OptionalNullable<Value>,
}

fn deserialize_mergeable_with_default<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<PullRequestMergeable, D::Error> {
    PullRequestMergeable::deserialize(deserializer)
}

/// Upstream `CheckoutPrStatusPayloadSchema`: the `checkout_pr_status_response`
/// payload and `checkout_status_update.prStatus`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrStatusPayload {
    pub cwd: String,
    pub status: RequiredNullable<CheckoutPrStatus>,
    pub github_features_enabled: bool,
    /// `ForgeAuthStateSchema = z.unknown().optional()`; upstream sends
    /// `authenticated|unauthenticated|cli_missing|no_remote|error`.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub auth_state: OptionalNullable<Value>,
    #[serde(default = "default_forge")]
    pub forge: String,
    pub error: RequiredNullable<CheckoutError>,
    pub request_id: String,
}

impl CheckoutPrStatusPayload {
    /// `authState` when it is a string.
    pub fn auth_state(&self) -> Option<&str> {
        self.auth_state.as_value().and_then(Value::as_str)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgeSearchKind {
    Issue,
    ChangeRequest,
    #[serde(rename = "github-issue")]
    GithubIssue,
    #[serde(rename = "github-pr")]
    GithubPr,
    Pr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgeSearchItemKind {
    Issue,
    ChangeRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeSearchRequest {
    pub cwd: String,
    pub query: String,
    #[serde(
        default,
        deserialize_with = "search_limit",
        serialize_with = "serialize_search_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<u8>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub kinds: Option<Vec<ForgeSearchKind>>,
    pub request_id: String,
}

fn serialize_search_limit<S: Serializer>(
    limit: &Option<u8>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if limit.is_some_and(|n| !(1..=50).contains(&n)) {
        return Err(serde::ser::Error::custom("expected limit between 1 and 50"));
    }
    limit.serialize(serializer)
}

fn search_limit<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
    match u8::deserialize(d)? {
        n @ 1..=50 => Ok(Some(n)),
        _ => Err(serde::de::Error::custom("expected limit between 1 and 50")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeSearchItem {
    pub kind: ForgeSearchItemKind,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub forge: Option<String>,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub body: RequiredNullable<String>,
    pub labels: Vec<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_path: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub base_ref_name: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub head_ref_name: OptionalNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeSearchResponse {
    pub items: Vec<ForgeSearchItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_state: Option<String>,
    pub error: RequiredNullable<String>,
    pub request_id: String,
}

/// Legacy GitHub responses use "pr" instead of "change_request".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubSearchResponse {
    pub items: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub features_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_features_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_state: Option<String>,
    pub error: RequiredNullable<String>,
    pub request_id: String,
}
