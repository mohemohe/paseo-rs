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
