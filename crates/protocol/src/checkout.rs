//! Checkout (git working copy) status and mutation wire types.
//!
//! Upstream: `packages/protocol/src/messages.ts` (v0.20.3)
//! `CheckoutStatusRequestSchema`, `CheckoutStatusResponseSchema` (the
//! NotGit / GitNonPaseo / GitPaseo union), `CheckoutStatusUpdateSchema`,
//! `CheckoutPrStatusRequestSchema`, `CheckoutCommitRequestSchema`,
//! `CheckoutPullRequestSchema`, `CheckoutPushRequestSchema` and their
//! `{cwd, success, error, requestId}` responses.
//!
//! The workspace header's split button ("プッシュ" / "コミット" / "プルしてプッシュ")
//! sends `checkout_commit_request {addAll: true}`, `checkout_pull_request` and
//! `checkout_push_request` (pull-and-push is a pull followed by a push). The
//! header's "open in editor" button is not a wire request: upstream's desktop
//! app opens editors through its Electron main process
//! (`packages/desktop/src/features/editor-targets`); the daemon's legacy
//! `open_in_editor_request` is deprecated (COMPAT(desktopEditorBridge)).

use crate::forge::{CheckoutError, CheckoutPrStatusPayload};
use crate::json::{OptionalNullable, RequiredNullable};
use crate::workspace::{AheadBehind, ForgeWeb};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

fn opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    crate::json::deserialize_optional_nonnull(deserializer)
}

open_string_enum! {
    /// How `currentBranch` relates to its upstream.
    pub enum CheckoutUpstreamState {
        Tracked => "tracked",
        None => "none",
        Gone => "gone",
        Unknown => "unknown",
    }
}

/// `baseRefBranch`: the branch `baseRefExact` stands for.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutBaseRefBranch {
    pub branch: String,
    pub remote: RequiredNullable<String>,
    pub is_current: bool,
}

/// One checkout status, normalized from upstream's three-way union
/// (`isGit:false`, `isGit:true,isPaseoOwnedWorktree:false`,
/// `isGit:true,isPaseoOwnedWorktree:true`). Deserialization enforces each
/// branch's null/non-null invariants and applies upstream's parse transforms:
/// a non-git status drops `mainRepoRoot`, and a non-Paseo git status defaults a
/// missing `mainRepoRoot` to null.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutStatusPayload {
    pub cwd: String,
    pub error: RequiredNullable<CheckoutError>,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub base_ref_exact: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub comparison_base_ref: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub default_base_ref: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub base_ref_branch: OptionalNullable<CheckoutBaseRefBranch>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub upstream_ref: OptionalNullable<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_state: Option<CheckoutUpstreamState>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub pull_remote: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub push_remote: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub first_push_remote: OptionalNullable<String>,
    /// `/`-separated path from `repoRoot` to `cwd`, resolving symlinks: empty at the root, null
    /// outside it. Missing from daemons that predate it.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub worktree_relative_cwd: OptionalNullable<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge_web: Option<ForgeWeb>,
    pub is_git: bool,
    pub is_paseo_owned_worktree: bool,
    pub repo_root: RequiredNullable<String>,
    /// Missing for non-git statuses; null or a path for git statuses.
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub main_repo_root: OptionalNullable<String>,
    pub current_branch: RequiredNullable<String>,
    pub is_dirty: RequiredNullable<bool>,
    pub base_ref: RequiredNullable<String>,
    pub ahead_behind: RequiredNullable<AheadBehind>,
    pub ahead_of_origin: RequiredNullable<f64>,
    pub behind_of_origin: RequiredNullable<f64>,
    pub has_remote: bool,
    pub remote_url: RequiredNullable<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckoutStatusWire {
    cwd: String,
    error: RequiredNullable<CheckoutError>,
    request_id: String,
    #[serde(default)]
    base_ref_exact: OptionalNullable<String>,
    #[serde(default)]
    comparison_base_ref: OptionalNullable<String>,
    #[serde(default)]
    default_base_ref: OptionalNullable<String>,
    #[serde(default)]
    base_ref_branch: OptionalNullable<CheckoutBaseRefBranch>,
    #[serde(default)]
    upstream_ref: OptionalNullable<String>,
    #[serde(default, deserialize_with = "opt")]
    upstream_state: Option<CheckoutUpstreamState>,
    #[serde(default)]
    pull_remote: OptionalNullable<String>,
    #[serde(default)]
    push_remote: OptionalNullable<String>,
    #[serde(default)]
    first_push_remote: OptionalNullable<String>,
    #[serde(default)]
    worktree_relative_cwd: OptionalNullable<String>,
    #[serde(default, deserialize_with = "opt")]
    forge_web: Option<ForgeWeb>,
    is_git: bool,
    is_paseo_owned_worktree: bool,
    repo_root: RequiredNullable<String>,
    #[serde(default)]
    main_repo_root: OptionalNullable<String>,
    current_branch: RequiredNullable<String>,
    is_dirty: RequiredNullable<bool>,
    base_ref: RequiredNullable<String>,
    ahead_behind: RequiredNullable<AheadBehind>,
    ahead_of_origin: RequiredNullable<f64>,
    behind_of_origin: RequiredNullable<f64>,
    has_remote: bool,
    remote_url: RequiredNullable<String>,
}

impl CheckoutStatusPayload {
    fn from_wire(wire: CheckoutStatusWire) -> Result<Self, &'static str> {
        let main_repo_root = if !wire.is_git {
            if wire.is_paseo_owned_worktree
                || !wire.repo_root.is_null()
                || !wire.current_branch.is_null()
                || !wire.is_dirty.is_null()
                || !wire.base_ref.is_null()
                || !wire.ahead_behind.is_null()
                || !wire.ahead_of_origin.is_null()
                || !wire.behind_of_origin.is_null()
                || !wire.remote_url.is_null()
            {
                return Err("invalid non-git checkout status");
            }
            OptionalNullable::Missing
        } else {
            if wire.repo_root.is_null() || wire.is_dirty.is_null() {
                return Err("git checkout statuses require repoRoot and isDirty");
            }
            if wire.is_paseo_owned_worktree {
                if !matches!(wire.main_repo_root, OptionalNullable::Value(_))
                    || wire.base_ref.is_null()
                {
                    return Err("Paseo-owned worktree statuses require mainRepoRoot and baseRef");
                }
                wire.main_repo_root
            } else {
                match wire.main_repo_root {
                    OptionalNullable::Value(root) => OptionalNullable::Value(root),
                    OptionalNullable::Missing | OptionalNullable::Null => OptionalNullable::Null,
                }
            }
        };
        Ok(Self {
            cwd: wire.cwd,
            error: wire.error,
            request_id: wire.request_id,
            base_ref_exact: wire.base_ref_exact,
            comparison_base_ref: wire.comparison_base_ref,
            default_base_ref: wire.default_base_ref,
            base_ref_branch: wire.base_ref_branch,
            upstream_ref: wire.upstream_ref,
            upstream_state: wire.upstream_state,
            pull_remote: wire.pull_remote,
            push_remote: wire.push_remote,
            first_push_remote: wire.first_push_remote,
            worktree_relative_cwd: wire.worktree_relative_cwd,
            forge_web: wire.forge_web,
            is_git: wire.is_git,
            is_paseo_owned_worktree: wire.is_paseo_owned_worktree,
            repo_root: wire.repo_root,
            main_repo_root,
            current_branch: wire.current_branch,
            is_dirty: wire.is_dirty,
            base_ref: wire.base_ref,
            ahead_behind: wire.ahead_behind,
            ahead_of_origin: wire.ahead_of_origin,
            behind_of_origin: wire.behind_of_origin,
            has_remote: wire.has_remote,
            remote_url: wire.remote_url,
        })
    }
}

impl<'de> Deserialize<'de> for CheckoutStatusPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire: CheckoutStatusWire = crate::json::deserialize_object(deserializer)?;
        Self::from_wire(wire).map_err(serde::de::Error::custom)
    }
}

/// `checkout_status_update`: a checkout status plus `{subscriptionId?, prStatus?}`.
/// Upstream builds it with `requestId: "subscription:<cwd>"`.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutStatusUpdatePayload {
    #[serde(flatten)]
    pub status: CheckoutStatusPayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_status: Option<CheckoutPrStatusPayload>,
}

impl<'de> Deserialize<'de> for CheckoutStatusUpdatePayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Value::Object(mut object) = Value::deserialize(deserializer)? else {
            return Err(serde::de::Error::custom(
                "expected a checkout status update object",
            ));
        };
        let subscription_id = match object.remove("subscriptionId") {
            None => None,
            Some(Value::String(id)) => Some(id),
            Some(_) => {
                return Err(serde::de::Error::custom("expected a string subscriptionId"));
            }
        };
        let pr_status = match object.remove("prStatus") {
            None => None,
            Some(value) => Some(
                CheckoutPrStatusPayload::deserialize(value).map_err(serde::de::Error::custom)?,
            ),
        };
        let status = CheckoutStatusPayload::deserialize(Value::Object(object))
            .map_err(serde::de::Error::custom)?;
        Ok(Self {
            status,
            subscription_id,
            pr_status,
        })
    }
}

/// `checkout_commit_request`. The header's commit action sends `addAll: true`
/// without a message (the daemon generates one).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutCommitRequestPayload {
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub message: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub add_all: Option<bool>,
    /// paseo-rs extension for hosts advertising checkoutCommitPaths.
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub paths: Option<Vec<String>>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrCreateRequestPayload {
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub body: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_ref: Option<String>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrCreateResponsePayload {
    pub cwd: String,
    pub url: RequiredNullable<String>,
    pub number: RequiredNullable<u64>,
    pub error: RequiredNullable<CheckoutError>,
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CheckoutPrMergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl CheckoutPrMergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutPrMergeRequestPayload {
    pub cwd: String,
    pub merge_method: CheckoutPrMergeMethod,
    pub request_id: String,
}

/// Shared response for checkout mutations, refresh and stash save/pop.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutMutationResponsePayload {
    pub cwd: String,
    pub success: bool,
    pub error: RequiredNullable<CheckoutError>,
    pub request_id: String,
}

open_string_enum! {
    pub enum CheckoutMergeStrategy {
        Merge => "merge",
        Squash => "squash",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutSwitchBranchRequestPayload {
    pub cwd: String,
    pub branch: String,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StashSaveRequestPayload {
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch: Option<String>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutDiscardChangesRequestPayload {
    pub cwd: String,
    /// Paths relative to the worktree root.
    #[serde(deserialize_with = "at_least_one_path")]
    pub paths: Vec<String>,
    pub request_id: String,
}

fn at_least_one_path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let paths = Vec::<String>::deserialize(d)?;
    if paths.is_empty() {
        return Err(serde::de::Error::custom("expected at least one path"));
    }
    Ok(paths)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StashPopRequestPayload {
    pub cwd: String,
    pub stash_index: u32,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StashListRequestPayload {
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub paseo_only: Option<bool>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutMergeRequestPayload {
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_ref: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub strategy: Option<CheckoutMergeStrategy>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub require_clean_target: Option<bool>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutMergeFromBaseRequestPayload {
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_ref: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub require_clean_target: Option<bool>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutDiffGetRequestPayload {
    pub cwd: String,
    pub compare: CheckoutDiffCompare,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeCheckoutDiffRequestPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub cwd: String,
    pub compare: CheckoutDiffCompare,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribeCheckoutDiffRequestPayload {
    pub subscription_id: String,
}

/// One side of a comparison (upstream `DiffEndpointSchema`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DiffEndpoint {
    Rev { rev: String },
    Index,
    Worktree,
    Empty,
}

/// The order is the wire order of [`crate::binary_frames::DiffFrame::End`] errors.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DiffErrorCode {
    NotGitRepo,
    RefNotFound,
    InvalidCompare,
    TooManySubscriptions,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffError {
    pub code: DiffErrorCode,
    pub message: String,
}

/// `diff.subscribe.request`: revisions arrive as [`crate::binary_frames::DiffFrame`]s on the
/// slot of the response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffSubscribeRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub base: DiffEndpoint,
    pub head: DiffEndpoint,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub merge_base: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub ignore_whitespace: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub highlight: Option<bool>,
}

/// `diff.unsubscribe.request`: has no response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffUnsubscribeRequestPayload {
    pub subscription_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffSubscribeResponsePayload {
    pub request_id: String,
    /// Empty when the request failed.
    pub subscription_id: String,
    pub slot: u8,
    pub error: RequiredNullable<DiffError>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutSwitchBranchSource {
    Local,
    Remote,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutSwitchBranchResponsePayload {
    pub cwd: String,
    pub success: bool,
    pub branch: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub source: Option<CheckoutSwitchBranchSource>,
    pub error: RequiredNullable<CheckoutError>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StashEntry {
    pub index: u32,
    pub message: String,
    pub branch: RequiredNullable<String>,
    pub is_paseo: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StashListResponsePayload {
    pub cwd: String,
    pub entries: Vec<StashEntry>,
    pub error: RequiredNullable<CheckoutError>,
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutDiffMode {
    Uncommitted,
    Base,
    All,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutDiffCompare {
    pub mode: CheckoutDiffMode,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_ref: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub ignore_whitespace: Option<bool>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineType {
    Add,
    Remove,
    Context,
    Header,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HighlightToken {
    pub text: String,
    pub style: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffLine {
    pub r#type: DiffLineType,
    pub content: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub tokens: Option<Vec<HighlightToken>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiffHunk {
    pub old_start: f64,
    pub old_count: f64,
    pub new_start: f64,
    pub new_count: f64,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiffFileStatus {
    Ok,
    TooLarge,
    Binary,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ParsedDiffFile {
    pub path: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub old_path: Option<String>,
    pub is_new: bool,
    pub is_deleted: bool,
    pub additions: f64,
    pub deletions: f64,
    pub hunks: Vec<DiffHunk>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<DiffFileStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutDiffGetResponsePayload {
    pub cwd: String,
    pub files: Vec<ParsedDiffFile>,
    pub error: RequiredNullable<CheckoutError>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub diff_too_large: Option<bool>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeCheckoutDiffResponsePayload {
    pub subscription_id: String,
    pub cwd: String,
    pub files: Vec<ParsedDiffFile>,
    pub error: RequiredNullable<CheckoutError>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub diff_too_large: Option<bool>,
    pub request_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutDiffSubscriptionPayload {
    pub subscription_id: String,
    pub cwd: String,
    pub files: Vec<ParsedDiffFile>,
    pub error: RequiredNullable<CheckoutError>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub diff_too_large: Option<bool>,
}

#[cfg(test)]
mod checkout_pr_actions {
    use crate::{SessionInboundMessage, SessionOutboundMessage, request_id};
    use serde_json::json;

    #[test]
    fn requests_round_trip() {
        let create = json!({"type":"checkout_pr_create_request","cwd":"/repo","requestId":"r"});
        let mut full = create.clone();
        full["title"] = json!("Title");
        full["body"] = json!("Description");
        full["baseRef"] = json!("main");
        for wire in [create, full] {
            let message: SessionInboundMessage = serde_json::from_value(wire.clone()).unwrap();
            assert!(matches!(
                message,
                SessionInboundMessage::CheckoutPrCreate(_)
            ));
            assert_eq!(request_id(&message), Some("r"));
            assert_eq!(serde_json::to_value(message).unwrap(), wire);
        }
        for method in ["merge", "squash", "rebase"] {
            let wire = json!({"type":"checkout_pr_merge_request","cwd":"/repo",
                              "mergeMethod":method,"requestId":"m"});
            let message: SessionInboundMessage = serde_json::from_value(wire.clone()).unwrap();
            assert!(matches!(message, SessionInboundMessage::CheckoutPrMerge(_)));
            assert_eq!(request_id(&message), Some("m"));
            assert_eq!(serde_json::to_value(message).unwrap(), wire);
        }
    }

    #[test]
    fn rejects_invalid_pr_fields() {
        for wire in [
            json!({"type":"checkout_pr_create_request","cwd":"/repo","requestId":"r","title":null}),
            json!({"type":"checkout_pr_merge_request","cwd":"/repo","requestId":"m","mergeMethod":"fast-forward"}),
        ] {
            assert!(serde_json::from_value::<SessionInboundMessage>(wire).is_err());
        }
        let missing_number = json!({"type":"checkout_pr_create_response","payload":{
            "cwd":"/repo","url":null,"error":null,"requestId":"r"
        }});
        assert!(serde_json::from_value::<SessionOutboundMessage>(missing_number).is_err());
    }

    #[test]
    fn responses_round_trip() {
        for wire in [
            json!({"type":"checkout_pr_create_response","payload":{"cwd":"/repo",
                   "url":"https://example.org/pr/1","number":1,"error":null,"requestId":"r"}}),
            json!({"type":"checkout_pr_create_response","payload":{"cwd":"/repo",
                   "url":null,"number":null,"error":{"code":"UNKNOWN","message":"failed"},"requestId":"r"}}),
            json!({"type":"checkout_pr_merge_response","payload":{"cwd":"/repo",
                   "success":true,"error":null,"requestId":"m"}}),
        ] {
            let message: SessionOutboundMessage = serde_json::from_value(wire.clone()).unwrap();
            assert!(matches!(
                message,
                SessionOutboundMessage::CheckoutPrCreateResponse { .. }
                    | SessionOutboundMessage::CheckoutPrMergeResponse { .. }
            ));
            assert_eq!(serde_json::to_value(message).unwrap(), wire);
        }
    }
}
