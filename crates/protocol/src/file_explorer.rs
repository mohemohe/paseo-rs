//! Inline file explorer messages shared by Paseo 0.20.3 and 0.21.1.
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
    /// Preserve upstream list replies without modelling directory entries.
    pub directory: Option<serde_json::Value>,
    pub file: Option<FileExplorerFile>,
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
