use crate::{
    ArchiveWorkspaceDirectoryLeftBehind, ChangeRequestCheckoutSource, CheckoutError,
    FirstAgentContext, NonEmptyString, NormalizedAttachments, OptionalNullable, PositiveU64,
    RequiredNullable, WorkspaceDescriptor, WorktreeAction,
    json::deserialize_optional_nonnull as opt,
};
use serde::{Deserialize, Serialize};

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PaseoWorktreeArchiveScope {
    #[default]
    Workspace,
    Worktree,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PaseoWorktree {
    pub worktree_path: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub branch_name: OptionalNullable<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub head: OptionalNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PaseoWorktreeListRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo_root: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PaseoWorktreeListResponsePayload {
    pub request_id: String,
    pub worktrees: Vec<PaseoWorktree>,
    pub error: RequiredNullable<CheckoutError>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreatePaseoWorktreeRequestPayload {
    pub request_id: String,
    pub cwd: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_slug: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub name_context: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::agent::deserialize_normalized_attachments",
        skip_serializing_if = "Option::is_none"
    )]
    pub attachments: Option<NormalizedAttachments>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub first_agent_context: Option<FirstAgentContext>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub ref_name: Option<NonEmptyString>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub action: Option<WorktreeAction>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub checkout_source: Option<ChangeRequestCheckoutSource>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub github_pr_number: Option<PositiveU64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreatePaseoWorktreeResponsePayload {
    pub request_id: String,
    pub workspace: RequiredNullable<WorkspaceDescriptor>,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_code: Option<String>,
    pub setup_terminal_id: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub setup_skipped_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PaseoWorktreeArchiveRequestPayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_path: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo_root: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub scope: PaseoWorktreeArchiveScope,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub force: Option<bool>,
    #[serde(default)]
    pub delete_worktree_from_disk: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PaseoWorktreeArchiveResponsePayload {
    pub request_id: String,
    pub success: bool,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub removed_agents: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub removed_directory: Option<bool>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub directory_left_behind: Option<ArchiveWorkspaceDirectoryLeftBehind>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub warnings: Option<Vec<crate::WorkspaceArchiveWarning>>,
    pub error: RequiredNullable<CheckoutError>,
}
