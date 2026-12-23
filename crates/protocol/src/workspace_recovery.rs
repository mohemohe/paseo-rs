use crate::RequiredNullable;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WorkspaceRecoveryState {
    Recoverable {
        workspace_id: String,
        workspace_name: String,
        action: String,
        branch: RequiredNullable<String>,
    },
    Unavailable {
        workspace_id: String,
        reason: String,
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecoveryInspectRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecoveryInspectResponsePayload {
    pub request_id: String,
    pub state: WorkspaceRecoveryState,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecoveryRestoreRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecoveryRestoreResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub accepted: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceArchiveListRequestPayload {
    pub request_id: String,
    pub limit: crate::PageLimit,
    #[serde(
        default,
        deserialize_with = "crate::json::deserialize_optional_nonnull",
        skip_serializing_if = "Option::is_none"
    )]
    pub query: Option<String>,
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
    pub include_background: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ArchivedWorkspaceAgent {
    pub id: String,
    pub title: RequiredNullable<String>,
    pub provider: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedWorkspacePayload {
    pub workspace_id: String,
    pub project_id: RequiredNullable<String>,
    pub project_name: RequiredNullable<String>,
    pub name: String,
    pub branch: RequiredNullable<String>,
    pub archived_at: String,
    pub agents: Vec<ArchivedWorkspaceAgent>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceArchiveListResponsePayload {
    pub request_id: String,
    pub workspaces: Vec<ArchivedWorkspacePayload>,
    pub has_more: bool,
}
