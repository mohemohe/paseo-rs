use crate::{
    ChangeRequestKind, PositiveU64, RequiredNullable, WorktreeSetupCommandSnapshot,
    json::deserialize_optional_nonnull as opt,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSetupStatus {
    Running,
    Completed,
    Failed,
    Blocked,
}

wire_literal!(WorktreeSetupKind, "worktree_setup");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSetupDetail {
    #[serde(rename = "type")]
    pub kind: WorktreeSetupKind,
    pub worktree_path: String,
    pub branch_name: String,
    pub log: String,
    pub commands: Vec<WorktreeSetupCommandSnapshot>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub truncated: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupBlockedSource {
    pub kind: ChangeRequestKind,
    pub forge: String,
    pub number: PositiveU64,
    pub head_repository: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupSnapshot {
    pub status: WorkspaceSetupStatus,
    pub detail: WorktreeSetupDetail,
    pub error: RequiredNullable<String>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub blocked_source: Option<WorkspaceSetupBlockedSource>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupStatusRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupStatusResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub snapshot: RequiredNullable<WorkspaceSetupSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupSubscribeRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupSubscribeResponsePayload {
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub workspace_id: String,
    pub snapshot: RequiredNullable<WorkspaceSetupSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupRunRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupRunResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub started: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSetupProgressPayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub workspace_id: String,
    #[serde(flatten)]
    pub snapshot: WorkspaceSetupSnapshot,
}
