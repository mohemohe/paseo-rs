use crate::error::ClaudeProtocolError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const FIXED_STREAMING_ARGV_PREFIX: [&str; 5] = [
    "--output-format",
    "stream-json",
    "--verbose",
    "--input-format",
    "stream-json",
];
pub const CLAUDE_AGENT_SDK_VERSION: &str = "0.3.326";
pub const CLAUDE_CODE_VERSION_PIN: &str = "2.1.326";
pub const DEFAULT_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

pub type JsonMap = Map<String, Value>;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClaudeInitializeRequest {
    #[serde(flatten)]
    pub extra: JsonMap,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClaudeInterruptRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_queued: Option<bool>,
    #[serde(flatten)]
    pub extra: JsonMap,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClaudeCancelAsyncMessageRequest {
    pub message_uuid: String,
    #[serde(flatten)]
    pub extra: JsonMap,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClaudeCanUseToolRequest {
    pub tool_name: String,
    pub input: BTreeMap<String, Value>,
    pub tool_use_id: String,
    #[serde(flatten)]
    pub extra: JsonMap,
}

/// SDK `Query.setPermissionMode(mode)` → `{subtype:"set_permission_mode", mode}`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClaudeSetPermissionModeRequest {
    pub mode: String,
    #[serde(flatten)]
    pub extra: JsonMap,
}

/// SDK `Query.setModel(model?)` → `{subtype:"set_model", model}`. An absent
/// model (the SDK's `undefined`) selects Claude Code's default model.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClaudeSetModelRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(flatten)]
    pub extra: JsonMap,
}

/// SDK `Query.applyFlagSettings(settings)` →
/// `{subtype:"apply_flag_settings", settings}`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClaudeApplyFlagSettingsRequest {
    pub settings: JsonMap,
    #[serde(flatten)]
    pub extra: JsonMap,
}

/// The verified control-request inner variants used by the MVP. Unknown variants
/// are preserved so the session layer can answer with an explicit unsupported error.
#[derive(Clone, Debug, PartialEq)]
pub enum ClaudeControlRequestInner {
    Initialize(ClaudeInitializeRequest),
    Interrupt(ClaudeInterruptRequest),
    CancelAsyncMessage(ClaudeCancelAsyncMessageRequest),
    CanUseTool(ClaudeCanUseToolRequest),
    SetPermissionMode(ClaudeSetPermissionModeRequest),
    SetModel(ClaudeSetModelRequest),
    ApplyFlagSettings(ClaudeApplyFlagSettingsRequest),
    Unknown { subtype: String, raw: JsonMap },
}

impl ClaudeControlRequestInner {
    pub fn subtype(&self) -> &str {
        match self {
            Self::Initialize(_) => "initialize",
            Self::Interrupt(_) => "interrupt",
            Self::CancelAsyncMessage(_) => "cancel_async_message",
            Self::CanUseTool(_) => "can_use_tool",
            Self::SetPermissionMode(_) => "set_permission_mode",
            Self::SetModel(_) => "set_model",
            Self::ApplyFlagSettings(_) => "apply_flag_settings",
            Self::Unknown { subtype, .. } => subtype,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeControlRequest {
    pub request_id: String,
    pub request: ClaudeControlRequestInner,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeControlResponseSuccess {
    pub request_id: String,
    pub response: Option<JsonMap>,
    pub pending_permission_requests: Vec<ClaudeControlRequest>,
    pub pending_user_dialog_requests: Vec<ClaudeControlRequest>,
    pub pending_elicitation_requests: Vec<ClaudeControlRequest>,
    pub extra: JsonMap,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeControlResponseError {
    pub request_id: String,
    pub error: String,
    pub error_code: Option<String>,
    pub pending_permission_requests: Vec<ClaudeControlRequest>,
    pub pending_user_dialog_requests: Vec<ClaudeControlRequest>,
    pub pending_elicitation_requests: Vec<ClaudeControlRequest>,
    pub extra: JsonMap,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ClaudeControlResponsePayload {
    Success(ClaudeControlResponseSuccess),
    Error(ClaudeControlResponseError),
}

impl ClaudeControlResponsePayload {
    pub fn request_id(&self) -> &str {
        match self {
            Self::Success(success) => &success.request_id,
            Self::Error(error) => &error.request_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeControlResponse {
    pub response: ClaudeControlResponsePayload,
}

impl ClaudeControlResponse {
    pub fn success(request_id: impl Into<String>, response: JsonMap) -> Self {
        Self {
            response: ClaudeControlResponsePayload::Success(ClaudeControlResponseSuccess {
                request_id: request_id.into(),
                response: Some(response),
                ..ClaudeControlResponseSuccess::default()
            }),
        }
    }

    pub fn error(request_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            response: ClaudeControlResponsePayload::Error(ClaudeControlResponseError {
                request_id: request_id.into(),
                error: error.into(),
                ..ClaudeControlResponseError::default()
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeUserMessage {
    pub content: Value,
    pub parent_tool_use_id: Option<String>,
    pub uuid: String,
    pub priority: Option<String>,
    pub session_id: Option<String>,
    pub client_composed: Option<bool>,
}

impl ClaudeUserMessage {
    pub fn prompt(content: impl Into<String>, uuid: impl Into<String>) -> Self {
        Self::with_content(Value::String(content.into()), uuid)
    }

    /// A user message with explicit `message.content` (a string or an array
    /// of content blocks).
    pub fn with_content(content: Value, uuid: impl Into<String>) -> Self {
        Self {
            content,
            parent_tool_use_id: None,
            uuid: uuid.into(),
            priority: None,
            session_id: None,
            client_composed: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ClaudeOutboundFrame {
    ControlRequest(ClaudeControlRequest),
    ControlResponse(ClaudeControlResponse),
    ControlCancelRequest { request_id: String },
    User(ClaudeUserMessage),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeSystemInit {
    pub raw: Value,
    pub uuid: String,
    pub session_id: String,
    pub claude_code_version: String,
    pub model: String,
    pub cwd: String,
    pub permission_mode: String,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeStreamEvent {
    pub raw: Value,
    pub event: Value,
    pub parent_tool_use_id: Option<String>,
    pub uuid: String,
    pub session_id: String,
    pub user_message_uuid: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeAssistantMessage {
    pub raw: Value,
    pub message: Value,
    pub parent_tool_use_id: Option<String>,
    pub uuid: String,
    pub session_id: String,
    pub user_message_uuid: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeUserOutputMessage {
    pub raw: Value,
    pub message: Value,
    pub parent_tool_use_id: Option<String>,
    pub uuid: Option<String>,
    pub session_id: Option<String>,
    pub tool_use_result: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeResultSubtype {
    Success,
    ErrorDuringExecution,
    ErrorMaxTurns,
    ErrorMaxBudgetUsd,
    ErrorMaxStructuredOutputRetries,
}

impl ClaudeResultSubtype {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "success" => Some(Self::Success),
            "error_during_execution" => Some(Self::ErrorDuringExecution),
            "error_max_turns" => Some(Self::ErrorMaxTurns),
            "error_max_budget_usd" => Some(Self::ErrorMaxBudgetUsd),
            "error_max_structured_output_retries" => Some(Self::ErrorMaxStructuredOutputRetries),
            _ => None,
        }
    }

    pub fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::ErrorDuringExecution => "error_during_execution",
            Self::ErrorMaxTurns => "error_max_turns",
            Self::ErrorMaxBudgetUsd => "error_max_budget_usd",
            Self::ErrorMaxStructuredOutputRetries => "error_max_structured_output_retries",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeResultMessage {
    pub raw: Value,
    pub subtype: ClaudeResultSubtype,
    pub uuid: String,
    pub session_id: String,
    pub is_error: bool,
    pub result: Option<String>,
    pub errors: Vec<String>,
    pub usage: Option<BTreeMap<String, Value>>,
    pub total_cost_usd: Option<f64>,
    pub user_message_uuid: Option<String>,
    pub user_message_uuids: Vec<String>,
    pub user_message_uuids_present: bool,
}

impl ClaudeResultMessage {
    /// modelUsage can also include earlier turns and sidechains.
    pub(crate) fn context_window(&self, model: Option<&str>) -> Option<f64> {
        let models = self.raw.get("modelUsage")?.as_object()?;
        let entry = models.get(model.filter(|id| !id.is_empty())?)?;
        entry
            .get("contextWindow")?
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.0)
    }

    pub(crate) fn consumed_user_message_uuids(&self) -> Vec<String> {
        let plural_present = self.user_message_uuids_present || !self.user_message_uuids.is_empty();
        let mut consumed = if plural_present {
            self.user_message_uuids.clone()
        } else {
            self.user_message_uuid.iter().cloned().collect()
        };
        consumed.sort();
        consumed.dedup();
        consumed
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClaudeTaskPatch {
    pub status: Option<String>,
    pub is_backgrounded: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClaudeBackgroundTask {
    pub task_id: String,
    pub task_type: String,
    pub description: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum ClaudeTaskEvent {
    TaskStarted {
        #[serde(default)]
        task_id: String,
        tool_use_id: Option<String>,
        task_type: Option<String>,
        subagent_type: Option<String>,
        description: Option<String>,
        prompt: Option<String>,
        skip_transcript: Option<bool>,
        is_backgrounded: Option<bool>,
    },
    TaskUpdated {
        #[serde(default)]
        task_id: String,
        #[serde(default)]
        patch: ClaudeTaskPatch,
    },
    TaskProgress {
        #[serde(default)]
        task_id: String,
        #[serde(default)]
        usage: Value,
    },
    TaskNotification {
        uuid: Option<String>,
        output_file: Option<String>,
        #[serde(default)]
        task_id: String,
        tool_use_id: Option<String>,
        status: Option<String>,
        summary: Option<String>,
        #[serde(default)]
        usage: Value,
    },
    BackgroundTasksChanged {
        #[serde(default)]
        tasks: Vec<ClaudeBackgroundTask>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ClaudeInboundFrame {
    ControlRequest(ClaudeControlRequest),
    ControlResponse(ClaudeControlResponse),
    ControlCancelRequest {
        request_id: String,
    },
    SystemInit(ClaudeSystemInit),
    Task(ClaudeTaskEvent),
    SystemStatus {
        permission_mode: Option<String>,
        compacting: bool,
    },
    CompactBoundary {
        trigger: Option<String>,
        pre_tokens: Option<f64>,
        post_tokens: Option<f64>,
    },
    Notification {
        key: Option<String>,
        priority: Option<String>,
        text: String,
    },
    RateLimitEvent(Value),
    StreamEvent(ClaudeStreamEvent),
    Assistant(ClaudeAssistantMessage),
    User(ClaudeUserOutputMessage),
    Result(ClaudeResultMessage),
    /// Normal SDK message types outside the MVP. The SDK explicitly tells
    /// consumers to ignore unknown normal output types, so these are preserved
    /// rather than treated as protocol failures.
    UnknownMessage(Value),
}

fn object<'a>(value: &'a Value, frame_type: &str) -> Result<&'a JsonMap, ClaudeProtocolError> {
    value.as_object().ok_or_else(|| {
        ClaudeProtocolError::invalid_field(frame_type, "<root>", "expected a JSON object")
    })
}

fn required_string<'a>(
    map: &'a JsonMap,
    frame_type: &str,
    field: &'static str,
) -> Result<&'a str, ClaudeProtocolError> {
    let value = map
        .get(field)
        .ok_or_else(|| ClaudeProtocolError::missing_field(frame_type, field))?;
    value
        .as_str()
        .ok_or_else(|| ClaudeProtocolError::invalid_field(frame_type, field, "expected a string"))
}

fn is_sidechain(map: &JsonMap) -> bool {
    map.get("parent_tool_use_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
}

fn optional_string(map: &JsonMap, field: &str) -> Option<String> {
    map.get(field)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn insert_typed_fields(
    target: &mut JsonMap,
    frame_type: &str,
    value: Value,
) -> Result<(), ClaudeProtocolError> {
    let Value::Object(fields) = value else {
        return Err(ClaudeProtocolError::invalid_field(
            frame_type,
            "<inner>",
            "expected a JSON object",
        ));
    };
    for (key, value) in fields {
        target.insert(key, value);
    }
    Ok(())
}

fn control_request_inner_to_value(
    inner: &ClaudeControlRequestInner,
) -> Result<Value, ClaudeProtocolError> {
    let mut output = JsonMap::new();
    output.insert(
        "subtype".to_string(),
        Value::String(inner.subtype().to_string()),
    );
    let serialized = match inner {
        ClaudeControlRequestInner::Initialize(value) => {
            serde_json::to_value(value).map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            })?
        }
        ClaudeControlRequestInner::Interrupt(value) => {
            serde_json::to_value(value).map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            })?
        }
        ClaudeControlRequestInner::CancelAsyncMessage(value) => serde_json::to_value(value)
            .map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            })?,
        ClaudeControlRequestInner::CanUseTool(value) => {
            serde_json::to_value(value).map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            })?
        }
        ClaudeControlRequestInner::SetPermissionMode(value) => serde_json::to_value(value)
            .map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            })?,
        ClaudeControlRequestInner::SetModel(value) => {
            serde_json::to_value(value).map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            })?
        }
        ClaudeControlRequestInner::ApplyFlagSettings(value) => serde_json::to_value(value)
            .map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            })?,
        ClaudeControlRequestInner::Unknown { raw, .. } => Value::Object(raw.clone()),
    };
    insert_typed_fields(&mut output, "control_request", serialized)?;
    if let ClaudeControlRequestInner::Unknown { subtype, .. } = inner {
        output.insert("subtype".to_string(), Value::String(subtype.clone()));
    }
    Ok(Value::Object(output))
}

fn decode_control_request_inner(
    value: &Value,
) -> Result<ClaudeControlRequestInner, ClaudeProtocolError> {
    let map = object(value, "control_request")?;
    let subtype = required_string(map, "control_request", "subtype")?;
    let without_subtype = {
        let mut clone = map.clone();
        clone.remove("subtype");
        Value::Object(clone)
    };
    match subtype {
        "initialize" => serde_json::from_value(without_subtype)
            .map(ClaudeControlRequestInner::Initialize)
            .map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            }),
        "interrupt" => serde_json::from_value(without_subtype)
            .map(ClaudeControlRequestInner::Interrupt)
            .map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            }),
        "cancel_async_message" => serde_json::from_value(without_subtype)
            .map(ClaudeControlRequestInner::CancelAsyncMessage)
            .map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            }),
        "can_use_tool" => serde_json::from_value(without_subtype)
            .map(ClaudeControlRequestInner::CanUseTool)
            .map_err(|error| {
                ClaudeProtocolError::invalid_field("control_request", "request", error.to_string())
            }),
        // Host-originated subtypes: a malformed copy from the CLI stays an
        // unknown request (answered as unsupported) instead of a fatal error.
        "set_permission_mode" => Ok(serde_json::from_value(without_subtype)
            .map(ClaudeControlRequestInner::SetPermissionMode)
            .unwrap_or_else(|_| ClaudeControlRequestInner::Unknown {
                subtype: subtype.to_string(),
                raw: map.clone(),
            })),
        "set_model" => Ok(serde_json::from_value(without_subtype)
            .map(ClaudeControlRequestInner::SetModel)
            .unwrap_or_else(|_| ClaudeControlRequestInner::Unknown {
                subtype: subtype.to_string(),
                raw: map.clone(),
            })),
        "apply_flag_settings" => Ok(serde_json::from_value(without_subtype)
            .map(ClaudeControlRequestInner::ApplyFlagSettings)
            .unwrap_or_else(|_| ClaudeControlRequestInner::Unknown {
                subtype: subtype.to_string(),
                raw: map.clone(),
            })),
        unknown => Ok(ClaudeControlRequestInner::Unknown {
            subtype: unknown.to_string(),
            raw: map.clone(),
        }),
    }
}

fn decode_control_request_value(
    value: &Value,
) -> Result<ClaudeControlRequest, ClaudeProtocolError> {
    let map = object(value, "control_request")?;
    if map.get("type").and_then(Value::as_str) != Some("control_request") {
        return Err(ClaudeProtocolError::invalid_field(
            "control_request",
            "type",
            "expected `control_request`",
        ));
    }
    let request_id = required_string(map, "control_request", "request_id")?.to_string();
    let request = map
        .get("request")
        .ok_or_else(|| ClaudeProtocolError::missing_field("control_request", "request"))?;
    Ok(ClaudeControlRequest {
        request_id,
        request: decode_control_request_inner(request)?,
    })
}

fn encode_control_request(request: &ClaudeControlRequest) -> Result<Value, ClaudeProtocolError> {
    let mut output = JsonMap::new();
    output.insert(
        "type".to_string(),
        Value::String("control_request".to_string()),
    );
    output.insert(
        "request_id".to_string(),
        Value::String(request.request_id.clone()),
    );
    output.insert(
        "request".to_string(),
        control_request_inner_to_value(&request.request)?,
    );
    Ok(Value::Object(output))
}

fn decode_request_array(
    value: Option<&Value>,
) -> Result<Vec<ClaudeControlRequest>, ClaudeProtocolError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let items = value.as_array().ok_or_else(|| {
        ClaudeProtocolError::invalid_field(
            "control_response",
            "pending_permission_requests",
            "expected an array",
        )
    })?;
    items.iter().map(decode_control_request_value).collect()
}

fn response_extra(map: &JsonMap) -> JsonMap {
    let mut extra = map.clone();
    for key in [
        "subtype",
        "request_id",
        "response",
        "error",
        "error_code",
        "pending_permission_requests",
        "pending_user_dialog_requests",
        "pending_elicitation_requests",
    ] {
        extra.remove(key);
    }
    extra
}

fn decode_control_response_value(
    value: &Value,
) -> Result<ClaudeControlResponse, ClaudeProtocolError> {
    let map = object(value, "control_response")?;
    if map.get("type").and_then(Value::as_str) != Some("control_response") {
        return Err(ClaudeProtocolError::invalid_field(
            "control_response",
            "type",
            "expected `control_response`",
        ));
    }
    let nested_value = map
        .get("response")
        .ok_or_else(|| ClaudeProtocolError::missing_field("control_response", "response"))?;
    let nested = object(nested_value, "control_response")?;
    let subtype = required_string(nested, "control_response", "subtype")?;
    let request_id = required_string(nested, "control_response", "request_id")?.to_string();
    let pending_permission_requests =
        decode_request_array(nested.get("pending_permission_requests"))?;
    let pending_user_dialog_requests =
        decode_request_array(nested.get("pending_user_dialog_requests"))?;
    let pending_elicitation_requests =
        decode_request_array(nested.get("pending_elicitation_requests"))?;
    match subtype {
        "success" => {
            let response = match nested.get("response") {
                Some(Value::Object(response)) => Some(response.clone()),
                Some(_) => {
                    return Err(ClaudeProtocolError::invalid_field(
                        "control_response",
                        "response",
                        "expected an object",
                    ));
                }
                None => None,
            };
            Ok(ClaudeControlResponse {
                response: ClaudeControlResponsePayload::Success(ClaudeControlResponseSuccess {
                    request_id,
                    response,
                    pending_permission_requests,
                    pending_user_dialog_requests,
                    pending_elicitation_requests,
                    extra: response_extra(nested),
                }),
            })
        }
        "error" => {
            let error = required_string(nested, "control_response", "error")?.to_string();
            Ok(ClaudeControlResponse {
                response: ClaudeControlResponsePayload::Error(ClaudeControlResponseError {
                    request_id,
                    error,
                    error_code: optional_string(nested, "error_code"),
                    pending_permission_requests,
                    pending_user_dialog_requests,
                    pending_elicitation_requests,
                    extra: response_extra(nested),
                }),
            })
        }
        _ => Err(ClaudeProtocolError::invalid_field(
            "control_response",
            "subtype",
            "expected `success` or `error`",
        )),
    }
}

fn success_to_value(success: &ClaudeControlResponseSuccess) -> Value {
    let mut nested = JsonMap::new();
    nested.insert("subtype".to_string(), Value::String("success".to_string()));
    nested.insert(
        "request_id".to_string(),
        Value::String(success.request_id.clone()),
    );
    if let Some(response) = &success.response {
        nested.insert("response".to_string(), Value::Object(response.clone()));
    }
    for (key, value) in &success.extra {
        nested.insert(key.clone(), value.clone());
    }
    Value::Object(nested)
}

fn error_to_value(error: &ClaudeControlResponseError) -> Value {
    let mut nested = JsonMap::new();
    nested.insert("subtype".to_string(), Value::String("error".to_string()));
    nested.insert(
        "request_id".to_string(),
        Value::String(error.request_id.clone()),
    );
    nested.insert("error".to_string(), Value::String(error.error.clone()));
    if let Some(code) = &error.error_code {
        nested.insert("error_code".to_string(), Value::String(code.clone()));
    }
    for (key, value) in &error.extra {
        nested.insert(key.clone(), value.clone());
    }
    Value::Object(nested)
}

fn encode_control_response(response: &ClaudeControlResponse) -> Value {
    let nested = match &response.response {
        ClaudeControlResponsePayload::Success(success) => success_to_value(success),
        ClaudeControlResponsePayload::Error(error) => error_to_value(error),
    };
    let mut output = JsonMap::new();
    output.insert(
        "type".to_string(),
        Value::String("control_response".to_string()),
    );
    output.insert("response".to_string(), nested);
    Value::Object(output)
}

fn encode_user_message(message: &ClaudeUserMessage) -> Value {
    let mut message_param = JsonMap::new();
    message_param.insert("role".to_string(), Value::String("user".to_string()));
    message_param.insert("content".to_string(), message.content.clone());

    let mut output = JsonMap::new();
    output.insert("type".to_string(), Value::String("user".to_string()));
    output.insert("message".to_string(), Value::Object(message_param));
    output.insert(
        "parent_tool_use_id".to_string(),
        message
            .parent_tool_use_id
            .as_ref()
            .map_or(Value::Null, |value| Value::String(value.clone())),
    );
    output.insert("uuid".to_string(), Value::String(message.uuid.clone()));
    if let Some(priority) = &message.priority {
        output.insert("priority".to_string(), Value::String(priority.clone()));
    }
    if let Some(session_id) = &message.session_id {
        output.insert("session_id".to_string(), Value::String(session_id.clone()));
    }
    if message.client_composed == Some(true) {
        output.insert("client_composed".to_string(), Value::Bool(true));
    }
    Value::Object(output)
}

/// Stateful chunked JSONL codec. Bytes may be split at any boundary and many
/// newline-delimited frames may arrive in one chunk. Empty lines are ignored;
/// non-JSON lines are skipped. Invalid frame fields remain fatal.
pub struct ClaudeWireCodec {
    buffer: Vec<u8>,
    max_line_bytes: usize,
    poisoned: bool,
}

impl Default for ClaudeWireCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeWireCodec {
    pub fn new() -> Self {
        Self::with_max_line_bytes(DEFAULT_MAX_LINE_BYTES)
    }

    pub fn with_max_line_bytes(max_line_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            max_line_bytes,
            poisoned: false,
        }
    }

    pub fn encode_outbound(frame: &ClaudeOutboundFrame) -> Result<String, ClaudeProtocolError> {
        let value = match frame {
            ClaudeOutboundFrame::ControlRequest(request) => encode_control_request(request)?,
            ClaudeOutboundFrame::ControlResponse(response) => encode_control_response(response),
            ClaudeOutboundFrame::ControlCancelRequest { request_id } => {
                let mut output = JsonMap::new();
                output.insert(
                    "type".to_string(),
                    Value::String("control_cancel_request".to_string()),
                );
                output.insert("request_id".to_string(), Value::String(request_id.clone()));
                Value::Object(output)
            }
            ClaudeOutboundFrame::User(message) => encode_user_message(message),
        };
        let mut encoded = serde_json::to_string(&value).map_err(|error| {
            ClaudeProtocolError::invalid_field("outbound", "<root>", error.to_string())
        })?;
        encoded.push('\n');
        Ok(encoded)
    }

    pub fn decode_line(line: &str) -> Result<ClaudeInboundFrame, ClaudeProtocolError> {
        let value: Value =
            serde_json::from_str(line).map_err(|error| ClaudeProtocolError::InvalidJson {
                line_preview: preview_bytes(line.as_bytes()),
                message: error.to_string(),
            })?;
        let map = object(&value, "frame")?;
        let frame_type = required_string(map, "frame", "type")?.to_string();
        match frame_type.as_str() {
            "control_request" => {
                decode_control_request_value(&value).map(ClaudeInboundFrame::ControlRequest)
            }
            "control_response" => {
                decode_control_response_value(&value).map(ClaudeInboundFrame::ControlResponse)
            }
            "control_cancel_request" => {
                let request_id =
                    required_string(map, "control_cancel_request", "request_id")?.to_string();
                Ok(ClaudeInboundFrame::ControlCancelRequest { request_id })
            }
            "rate_limit_event" => Ok(ClaudeInboundFrame::RateLimitEvent(
                map.get("rate_limit_info").cloned().unwrap_or_default(),
            )),
            "system" if is_sidechain(map) => Ok(ClaudeInboundFrame::UnknownMessage(value)),
            "system" if map.get("subtype").and_then(Value::as_str) == Some("init") => {
                for field in [
                    "apiKeySource",
                    "tools",
                    "mcp_servers",
                    "slash_commands",
                    "output_style",
                    "skills",
                    "plugins",
                ] {
                    if !map.contains_key(field) {
                        return Err(ClaudeProtocolError::missing_field("system/init", field));
                    }
                }
                let capabilities = map
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
                    uuid: required_string(map, "system/init", "uuid")?.to_string(),
                    session_id: required_string(map, "system/init", "session_id")?.to_string(),
                    claude_code_version: required_string(
                        map,
                        "system/init",
                        "claude_code_version",
                    )?
                    .to_string(),
                    model: required_string(map, "system/init", "model")?.to_string(),
                    cwd: required_string(map, "system/init", "cwd")?.to_string(),
                    permission_mode: required_string(map, "system/init", "permissionMode")?
                        .to_string(),
                    capabilities,
                    raw: value,
                }))
            }
            "system" => match map.get("subtype").and_then(Value::as_str) {
                Some(
                    "task_started"
                    | "task_updated"
                    | "task_progress"
                    | "task_notification"
                    | "background_tasks_changed",
                ) => Ok(serde_json::from_value(value.clone())
                    .map(ClaudeInboundFrame::Task)
                    .unwrap_or_else(|_| ClaudeInboundFrame::UnknownMessage(value))),
                Some("status") => Ok(ClaudeInboundFrame::SystemStatus {
                    permission_mode: optional_string(map, "permissionMode"),
                    compacting: map.get("status").and_then(Value::as_str) == Some("compacting"),
                }),
                Some("compact_boundary") => {
                    let metadata = ["compact_metadata", "compactMetadata", "compactionMetadata"]
                        .iter()
                        .find_map(|key| map.get(*key).and_then(Value::as_object));
                    let tokens = |camel: &str, snake: &str| {
                        let fields = metadata?;
                        fields
                            .get(camel)
                            .filter(|v| !v.is_null())
                            .or_else(|| fields.get(snake))
                            .and_then(Value::as_f64)
                    };
                    Ok(ClaudeInboundFrame::CompactBoundary {
                        trigger: metadata.and_then(|fields| optional_string(fields, "trigger")),
                        pre_tokens: tokens("preTokens", "pre_tokens"),
                        post_tokens: tokens("postTokens", "post_tokens"),
                    })
                }
                Some("notification") => {
                    let Some(text) = optional_string(map, "text") else {
                        return Ok(ClaudeInboundFrame::UnknownMessage(value));
                    };
                    Ok(ClaudeInboundFrame::Notification {
                        key: optional_string(map, "key"),
                        priority: optional_string(map, "priority"),
                        text,
                    })
                }
                _ => Ok(ClaudeInboundFrame::UnknownMessage(value)),
            },
            "stream_event" => Ok(ClaudeInboundFrame::StreamEvent(ClaudeStreamEvent {
                event: map
                    .get("event")
                    .filter(|value| value.is_object())
                    .cloned()
                    .ok_or_else(|| ClaudeProtocolError::missing_field("stream_event", "event"))?,
                parent_tool_use_id: optional_string(map, "parent_tool_use_id"),
                uuid: required_string(map, "stream_event", "uuid")?.to_string(),
                session_id: required_string(map, "stream_event", "session_id")?.to_string(),
                user_message_uuid: optional_string(map, "user_message_uuid"),
                raw: value,
            })),
            "assistant" => Ok(ClaudeInboundFrame::Assistant(ClaudeAssistantMessage {
                message: map
                    .get("message")
                    .filter(|value| value.is_object())
                    .cloned()
                    .ok_or_else(|| ClaudeProtocolError::missing_field("assistant", "message"))?,
                parent_tool_use_id: optional_string(map, "parent_tool_use_id"),
                uuid: required_string(map, "assistant", "uuid")?.to_string(),
                session_id: required_string(map, "assistant", "session_id")?.to_string(),
                user_message_uuid: optional_string(map, "user_message_uuid"),
                raw: value,
            })),
            "user" => Ok(ClaudeInboundFrame::User(ClaudeUserOutputMessage {
                message: map
                    .get("message")
                    .filter(|value| value.is_object())
                    .cloned()
                    .ok_or_else(|| ClaudeProtocolError::missing_field("user", "message"))?,
                parent_tool_use_id: optional_string(map, "parent_tool_use_id"),
                uuid: optional_string(map, "uuid"),
                session_id: optional_string(map, "session_id"),
                tool_use_result: map.get("tool_use_result").cloned(),
                raw: value,
            })),
            "result" => {
                let subtype_value = required_string(map, "result", "subtype")?;
                let subtype = ClaudeResultSubtype::parse(subtype_value).ok_or_else(|| {
                    ClaudeProtocolError::invalid_field(
                        "result",
                        "subtype",
                        format!("unknown result subtype `{subtype_value}`"),
                    )
                })?;
                let errors = map
                    .get("errors")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let usage = map.get("usage").and_then(Value::as_object).map(|usage| {
                    usage
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                });
                let user_message_uuids_present = map.contains_key("user_message_uuids");
                let user_message_uuids = match map.get("user_message_uuids") {
                    None => Vec::new(),
                    Some(Value::Array(items)) => items
                        .iter()
                        .map(|item| {
                            item.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                                ClaudeProtocolError::invalid_field(
                                    "result",
                                    "user_message_uuids",
                                    "expected an array of strings",
                                )
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    Some(_) => {
                        return Err(ClaudeProtocolError::invalid_field(
                            "result",
                            "user_message_uuids",
                            "expected an array of strings",
                        ));
                    }
                };
                let uuid = required_string(map, "result", "uuid")?.to_string();
                let session_id = required_string(map, "result", "session_id")?.to_string();
                if is_sidechain(map) {
                    return Ok(ClaudeInboundFrame::UnknownMessage(value));
                }
                Ok(ClaudeInboundFrame::Result(ClaudeResultMessage {
                    subtype,
                    uuid,
                    session_id,
                    is_error: map
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    result: optional_string(map, "result"),
                    errors,
                    usage,
                    total_cost_usd: map.get("total_cost_usd").and_then(Value::as_f64),
                    user_message_uuid: optional_string(map, "user_message_uuid"),
                    user_message_uuids,
                    user_message_uuids_present,
                    raw: value,
                }))
            }
            _ => Ok(ClaudeInboundFrame::UnknownMessage(value)),
        }
    }

    pub fn feed_chunk(
        &mut self,
        chunk: &[u8],
    ) -> Result<Vec<ClaudeInboundFrame>, ClaudeProtocolError> {
        let (frames, error) = self.feed_chunk_batch(chunk);
        if let Some(error) = error {
            Err(error)
        } else {
            Ok(frames)
        }
    }

    /// Process-owned decoding variant preserving valid frames that preceded a
    /// fatal malformed line in the same OS read. Returning only `Err` would
    /// silently skip a possible control response that had already arrived.
    pub(crate) fn feed_chunk_batch(
        &mut self,
        chunk: &[u8],
    ) -> (Vec<ClaudeInboundFrame>, Option<ClaudeProtocolError>) {
        if self.poisoned {
            return (Vec::new(), Some(ClaudeProtocolError::CodecPoisoned));
        }
        // The buffered prefix has already been scanned. Searching it again on
        // every read makes decoding a large, fragmented frame quadratic.
        let buffered = self.buffer.len();
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();
        let mut consumed = 0;
        for (index, &byte) in chunk.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let end = buffered + index;
            let line = &self.buffer[consumed..end];
            consumed = end + 1;
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                continue;
            }
            if line.len() > self.max_line_bytes {
                self.poisoned = true;
                return (
                    frames,
                    Some(ClaudeProtocolError::OversizedLine {
                        limit_bytes: self.max_line_bytes,
                    }),
                );
            }
            let line = match std::str::from_utf8(line) {
                Ok(line) => line,
                Err(_) => {
                    eprintln!("WARN skipping non-UTF-8 Claude stdout line");
                    continue;
                }
            };
            match Self::decode_line(line) {
                Ok(frame) => frames.push(frame),
                Err(ClaudeProtocolError::InvalidJson {
                    line_preview,
                    message,
                }) => {
                    eprintln!(
                        "WARN skipping non-JSON Claude stdout line {line_preview:?}: {message}"
                    );
                }
                Err(error) => {
                    self.poisoned = true;
                    return (frames, Some(error));
                }
            }
        }
        self.buffer.drain(..consumed);
        // Release large image lines without reallocating as a partial frame grows.
        if consumed > 0
            && self.buffer.capacity() > DEFAULT_MAX_LINE_BYTES
            && self.buffer.len() <= DEFAULT_MAX_LINE_BYTES
        {
            self.buffer.shrink_to(64 * 1024);
        }
        if self.buffer.len() > self.max_line_bytes {
            self.poisoned = true;
            return (
                frames,
                Some(ClaudeProtocolError::OversizedLine {
                    limit_bytes: self.max_line_bytes,
                }),
            );
        }
        (frames, None)
    }

    pub fn finish_eof(&mut self) -> Result<Vec<ClaudeInboundFrame>, ClaudeProtocolError> {
        if self.poisoned {
            return Err(ClaudeProtocolError::CodecPoisoned);
        }
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }
        // EOF terminates the last line just like a newline.
        self.feed_chunk(b"\n")
    }
}

pub(crate) fn preview_bytes(bytes: &[u8]) -> String {
    const LIMIT: usize = 160;
    let lossy = String::from_utf8_lossy(bytes);
    let mut output = String::new();
    for character in lossy.chars() {
        if output.len() >= LIMIT {
            output.push('…');
            return output;
        }
        match character {
            '\n' | '\r' | '\t' => output.push(' '),
            character if character.is_control() => output.push('�'),
            character => output.push(character),
        }
    }
    output
}

pub(crate) fn json_map_to_btree(map: &JsonMap) -> BTreeMap<String, Value> {
    map.iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

pub(crate) fn btree_to_json_map(map: &BTreeMap<String, Value>) -> JsonMap {
    map.iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[test]
fn wire_releases_large_line_and_preserves_partial_frame() {
    let mut codec = ClaudeWireCodec::with_max_line_bytes(DEFAULT_MAX_LINE_BYTES * 2);
    let mut line = vec![b' '; DEFAULT_MAX_LINE_BYTES];
    line.extend_from_slice(br#"{"type":"rate_limit_event"}"#);
    assert!(codec.feed_chunk(&line).unwrap().is_empty());
    assert!(codec.buffer.capacity() > DEFAULT_MAX_LINE_BYTES);
    assert_eq!(codec.feed_chunk(b"\n{\"type\":").unwrap().len(), 1);
    assert!(codec.buffer.capacity() <= DEFAULT_MAX_LINE_BYTES);
    let frames = codec.feed_chunk(b"\"rate_limit_event\"}\n").unwrap();
    assert!(matches!(
        frames.as_slice(),
        [ClaudeInboundFrame::RateLimitEvent(_)]
    ));
}
