//! file explorer messages shared by Paseo 0.20.3 and 0.21.1.
use crate::RequiredNullable;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileExplorerRequest {
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub mode: String,
    pub request_id: String,
    /// Upstream clients also accept the inline response when this is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accept_binary: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileExplorerResponsePayload {
    pub cwd: String,
    pub path: String,
    pub mode: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub directory: Option<FileExplorerDirectory>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub file: Option<FileExplorerFile>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub error: Option<String>,
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileExplorerFile {
    pub path: String,
    pub kind: String,
    pub encoding: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub size: u64,
    pub modified_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileExplorerEntryKind {
    File,
    Directory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileExplorerDirectory {
    pub path: String,
    pub entries: Vec<FileExplorerEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileExplorerEntry {
    pub name: String,
    pub path: String,
    pub kind: FileExplorerEntryKind,
    pub size: u64,
    pub modified_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileVersionKind {
    Text,
    Image,
    Binary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileContentEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    Base64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all_fields = "camelCase",
    rename_all = "kebab-case"
)]
pub enum FileVersion {
    Ready {
        cwd: String,
        path: String,
        size: u64,
        modified_at: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<FileVersionKind>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    Missing {
        cwd: String,
        path: String,
    },
    Error {
        cwd: String,
        path: String,
        error: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all_fields = "camelCase",
    rename_all = "kebab-case"
)]
pub enum FileWriteResult {
    Written {
        modified_at: String,
        size: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
    },
    Conflict {
        version: FileVersion,
    },
    Error {
        error: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsFileUpdatePayload {
    pub subscription_id: String,
    pub version: FileVersion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsFileSubscribeRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsFileSubscribeResponsePayload {
    pub request_id: String,
    pub subscription_id: String,
    pub initial: FileVersion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsFileUnsubscribeRequestPayload {
    pub request_id: String,
    pub subscription_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsFileUnsubscribeResponsePayload {
    pub request_id: String,
    pub subscription_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsFileWriteRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_encoding: Option<FileContentEncoding>,
    pub expected_modified_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsFileWriteResponsePayload {
    pub request_id: String,
    pub result: FileWriteResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryCreateRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub parent_path: String,
    pub name: String,
    pub kind: FileExplorerEntryKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryCreateResponsePayload {
    pub request_id: String,
    pub cwd: String,
    pub parent_path: String,
    pub path: RequiredNullable<String>,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryRenameRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryRenameResponsePayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
    pub renamed_path: RequiredNullable<String>,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryDuplicateRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryDuplicateResponsePayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
    pub duplicated_path: RequiredNullable<String>,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryDeleteRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsEntryDeleteResponsePayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
    pub success: bool,
    pub error: RequiredNullable<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDownloadTokenRequestPayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDownloadTokenResponsePayload {
    pub request_id: String,
    pub cwd: String,
    pub path: String,
    pub token: RequiredNullable<String>,
    pub file_name: RequiredNullable<String>,
    pub mime_type: RequiredNullable<String>,
    pub size: RequiredNullable<u64>,
    pub error: RequiredNullable<String>,
}

#[cfg(test)]
mod tests {
    use crate::{SessionInboundMessage, SessionOutboundMessage};
    use serde_json::{from_value, json, to_value};

    #[test]
    fn file_explorer_round_trip() {
        for request in [
            json!({"type":"file_explorer_request","cwd":"/","path":"/a.png","mode":"file",
                "requestId":"r","acceptBinary":true,"maxBytes":16}),
            json!({"type":"file_explorer_request","cwd":"/","mode":"list","requestId":"l"}),
        ] {
            let message = from_value::<SessionInboundMessage>(request.clone()).unwrap();
            assert_eq!(to_value(message).unwrap(), request);
        }
        let response = json!({"type":"file_explorer_response","payload":{
            "cwd":"/","path":"a.png","mode":"file","directory":null,"file":{
                "path":"a.png","kind":"image","encoding":"base64","content":"iVBORw==",
                "mimeType":"image/png","size":4,"modifiedAt":"2026-01-01T00:00:00.000Z",
                "revision":"1:2:4:1767225600000000000"
            },"error":null,"requestId":"r"}});
        let message = from_value::<SessionOutboundMessage>(response.clone()).unwrap();
        assert_eq!(to_value(message).unwrap(), response);
    }
}
