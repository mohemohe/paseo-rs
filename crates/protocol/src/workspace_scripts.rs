use crate::{
    OptionalNullable, RequiredNullable, WorkspaceScript, json::deserialize_optional_nonnull as opt,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScriptOperationPayload {
    pub request_id: String,
    pub workspace_id: String,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub script_name: Option<String>,
    #[serde(default, skip_serializing_if = "OptionalNullable::is_missing")]
    pub script: OptionalNullable<WorkspaceScript>,
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub scripts: Option<Vec<WorkspaceScript>>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScriptListRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
}

pub type WorkspaceScriptListResponsePayload = WorkspaceScriptOperationPayload;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScriptStartRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
    pub script_name: String,
}

pub type WorkspaceScriptStartResponsePayload = WorkspaceScriptOperationPayload;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScriptStopRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
    pub script_name: String,
}

pub type WorkspaceScriptStopResponsePayload = WorkspaceScriptOperationPayload;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StartWorkspaceScriptRequestPayload {
    pub request_id: String,
    pub workspace_id: String,
    pub script_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StartWorkspaceScriptResponsePayload {
    pub request_id: String,
    pub workspace_id: String,
    pub script_name: String,
    pub terminal_id: RequiredNullable<String>,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScriptStatusUpdatePayload {
    #[serde(
        default,
        deserialize_with = "opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub subscription_id: Option<String>,
    pub workspace_id: String,
    pub scripts: Vec<WorkspaceScript>,
}
