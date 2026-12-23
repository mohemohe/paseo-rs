//! Shared helpers for non-Claude provider backends.

use std::collections::BTreeMap;

use paseo_protocol::{
    AgentCapabilityFlags, AgentMode, AgentPermissionRequest, AgentPermissionResponse,
    AgentStreamEvent, AgentTimelineItem, CompactionStatus, FetchToolCallDetail, OptionalNullable,
    PermissionRequestKind, SearchToolCallDetail, TodoItem, TodoStatus, ToolCallDetail,
    ToolCallStatus,
};
use serde_json::Value;

/// Extract plain text and image blocks `(mime_type, base64_data)` from a `ClaudePromptInput`.
pub(crate) fn extract_prompt_parts(
    input: &crate::prompt::ClaudePromptInput,
) -> (String, Vec<(String, String)>) {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    match input {
        crate::prompt::ClaudePromptInput::Text(text) => {
            if !text.is_empty() {
                texts.push(text.clone());
            }
        }
        crate::prompt::ClaudePromptInput::Blocks(blocks) => {
            for block in blocks {
                match block {
                    crate::prompt::ClaudePromptBlock::Text(text)
                    | crate::prompt::ClaudePromptBlock::Attachment(text) => {
                        if !text.is_empty() {
                            texts.push(text.clone());
                        }
                    }
                    crate::prompt::ClaudePromptBlock::Image { mime_type, data } => {
                        images.push((mime_type.clone(), data.clone()));
                    }
                }
            }
        }
    }
    (texts.join("\n"), images)
}

/// Convert a JSON value into an optional `BTreeMap<String, Value>`.
pub(crate) fn json_to_map(value: Value) -> Option<BTreeMap<String, Value>> {
    match value {
        Value::Object(map) => Some(map.into_iter().collect()),
        _ => None,
    }
}

/// Convert a generic tool name + JSON input/output into a `ToolCallDetail`.
pub(crate) fn map_tool_detail(name: &str, input: &Value, output: Option<&str>) -> ToolCallDetail {
    let lower = name.to_ascii_lowercase();
    let str_field = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(v) = input.get(*key).and_then(Value::as_str)
                && !v.is_empty()
            {
                return Some(v.to_owned());
            }
        }
        None
    };

    if matches!(
        lower.as_str(),
        "shell" | "bash" | "command" | "execute" | "exec" | "terminal" | "run_command"
    ) {
        let exit_code = match input.get("exitCode").and_then(Value::as_f64) {
            Some(code) => OptionalNullable::Value(code),
            None => OptionalNullable::Missing,
        };
        return ToolCallDetail::Shell {
            command: str_field(&["command", "CommandLine", "cmd"]).unwrap_or_default(),
            cwd: str_field(&["cwd", "Cwd"]),
            output: output.map(str::to_owned),
            exit_code,
        };
    }

    if matches!(lower.as_str(), "read" | "read_file" | "view_file" | "cat") {
        return ToolCallDetail::Read {
            file_path: str_field(&["file_path", "filePath", "path", "Path", "AbsolutePath"])
                .unwrap_or_default(),
            content: output.map(str::to_owned),
            offset: None,
            limit: None,
        };
    }

    if matches!(
        lower.as_str(),
        "edit" | "edit_file" | "replace" | "str_replace" | "apply_patch"
    ) {
        return ToolCallDetail::Edit {
            file_path: str_field(&["file_path", "filePath", "path", "Path", "TargetFile"])
                .unwrap_or_default(),
            old_string: str_field(&["old_string", "oldString", "find", "Target"]),
            new_string: str_field(&["new_string", "newString", "replace", "Replacement"]),
            unified_diff: output.map(str::to_owned),
        };
    }

    if matches!(lower.as_str(), "write" | "write_file" | "create_file") {
        return ToolCallDetail::Write {
            file_path: str_field(&["file_path", "filePath", "path", "Path", "TargetFile"])
                .unwrap_or_default(),
            content: str_field(&["content", "Content"]).or_else(|| output.map(str::to_owned)),
        };
    }

    if matches!(
        lower.as_str(),
        "grep" | "glob" | "search" | "ls" | "find" | "web_search"
    ) {
        return ToolCallDetail::Search(Box::new(SearchToolCallDetail {
            query: str_field(&["query", "pattern", "path", "Pattern"]).unwrap_or_default(),
            tool_name: None,
            content: output.map(str::to_owned),
            file_paths: None,
            web_results: None,
            annotations: None,
            num_files: None,
            num_matches: None,
            duration_ms: None,
            duration_seconds: None,
            truncated: None,
            mode: None,
        }));
    }

    if matches!(lower.as_str(), "fetch" | "web_fetch" | "http") {
        return ToolCallDetail::Fetch(Box::new(FetchToolCallDetail {
            url: str_field(&["url", "Url"]).unwrap_or_default(),
            prompt: None,
            result: output.map(str::to_owned),
            code: None,
            code_text: None,
            bytes: None,
            duration_ms: None,
        }));
    }

    ToolCallDetail::Unknown {
        input: input.clone(),
        output: output
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
    }
}

/// Whether the daemon added this MCP server to serve its own tools to one agent.
pub(crate) fn is_paseo_mcp(config: &Value) -> bool {
    config["url"]
        .as_str()
        .is_some_and(|url| url.contains("/mcp/agents?callerAgentId="))
}

/// Build default capability flags for non-Claude providers.
pub(crate) fn default_provider_capabilities() -> AgentCapabilityFlags {
    AgentCapabilityFlags {
        supports_streaming: true,
        supports_session_persistence: true,
        supports_session_listing: Some(false),
        supports_dynamic_modes: true,
        supports_mcp_servers: true,
        supports_reasoning_stream: true,
        supports_tool_invocations: true,
        supports_rewind_conversation: false,
        supports_rewind_files: false,
        supports_rewind_both: false,
        extra: BTreeMap::new(),
    }
}

/// Rewrite the `provider` field on an `AgentStreamEvent`.
pub(crate) fn rewrite_event_provider(
    mut event: AgentStreamEvent,
    new_provider: &str,
) -> AgentStreamEvent {
    let owned = new_provider.to_owned();
    match &mut event {
        AgentStreamEvent::ThreadStarted { provider, .. }
        | AgentStreamEvent::TurnStarted { provider, .. }
        | AgentStreamEvent::TurnCompleted { provider, .. }
        | AgentStreamEvent::TurnCanceled { provider, .. }
        | AgentStreamEvent::TurnFailed { provider, .. }
        | AgentStreamEvent::Timeline { provider, .. }
        | AgentStreamEvent::PermissionRequested { provider, .. }
        | AgentStreamEvent::PermissionResolved { provider, .. }
        | AgentStreamEvent::AttentionRequired { provider, .. }
        | AgentStreamEvent::UsageUpdated { provider, .. }
        | AgentStreamEvent::ModeChanged { provider, .. }
        | AgentStreamEvent::SessionConfigChanged { provider, .. }
        | AgentStreamEvent::SessionMetricsUpdated { provider, .. }
        | AgentStreamEvent::ProviderSubagentUpserted { provider, .. }
        | AgentStreamEvent::ProviderSubagentTimeline { provider, .. }
        | AgentStreamEvent::BackgroundWorkChanged { provider, .. } => {
            *provider = owned;
        }
    }
    event
}

pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// How long an idle check waits for each answer of the provider.
pub(crate) const STOP_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) fn timeline_event(provider: &str, item: AgentTimelineItem) -> AgentStreamEvent {
    AgentStreamEvent::Timeline {
        provider: provider.to_owned(),
        item: Box::new(item),
        turn_id: None,
        turn_metrics: None,
    }
}

pub(crate) fn assistant_message(text: String) -> AgentTimelineItem {
    AgentTimelineItem::AssistantMessage {
        text,
        message_id: None,
    }
}

pub(crate) fn reasoning_item(text: String) -> AgentTimelineItem {
    AgentTimelineItem::Reasoning { text }
}

pub(crate) fn tool_call_item(
    call_id: String,
    name: String,
    status: ToolCallStatus,
    detail: ToolCallDetail,
    error: Option<String>,
) -> AgentTimelineItem {
    let error_val = match status {
        ToolCallStatus::Failed => {
            Value::String(error.unwrap_or_else(|| "Tool call failed".to_owned()))
        }
        _ => Value::Null,
    };
    AgentTimelineItem::ToolCall {
        agent_message: None,
        call_id,
        name,
        mcp: None,
        detail,
        metadata: None,
        status,
        error: error_val,
    }
}

pub(crate) fn todo_item(text: String, status_str: &str, active_form: Option<String>) -> TodoItem {
    let status = match status_str {
        "completed" => TodoStatus::Completed,
        "in_progress" | "inProgress" => TodoStatus::InProgress,
        _ => TodoStatus::Pending,
    };
    TodoItem {
        text,
        completed: status == TodoStatus::Completed,
        id: None,
        status: Some(status),
        active_form,
    }
}

pub(crate) fn compaction_item(running: bool, pre_tokens: Option<f64>) -> AgentTimelineItem {
    AgentTimelineItem::Compaction {
        status: if running {
            CompactionStatus::Loading
        } else {
            CompactionStatus::Completed
        },
        trigger: None,
        pre_tokens,
    }
}

pub(crate) fn turn_started(provider: &str, turn_id: Option<String>) -> AgentStreamEvent {
    AgentStreamEvent::TurnStarted {
        provider: provider.to_owned(),
        turn_id,
    }
}

pub(crate) fn turn_completed(provider: &str, turn_id: Option<String>) -> AgentStreamEvent {
    AgentStreamEvent::TurnCompleted {
        provider: provider.to_owned(),
        turn_id,
        usage: None,
        metrics: None,
    }
}

pub(crate) fn turn_failed(
    provider: &str,
    turn_id: Option<String>,
    error: String,
    code: Option<String>,
) -> AgentStreamEvent {
    AgentStreamEvent::TurnFailed {
        provider: provider.to_owned(),
        turn_id,
        error,
        code,
        diagnostic: None,
    }
}

pub(crate) fn turn_canceled(
    provider: &str,
    turn_id: Option<String>,
    reason: &str,
) -> AgentStreamEvent {
    AgentStreamEvent::TurnCanceled {
        provider: provider.to_owned(),
        turn_id,
        reason: reason.to_owned(),
    }
}

pub(crate) fn mode_changed(
    provider: &str,
    current_mode_id: Option<String>,
    available_modes: Vec<AgentMode>,
) -> AgentStreamEvent {
    AgentStreamEvent::ModeChanged {
        provider: provider.to_owned(),
        current_mode_id,
        available_modes,
    }
}

pub(crate) fn permission_event(
    provider: &str,
    id: String,
    name: String,
    kind: PermissionRequestKind,
    description: Option<String>,
    input: Value,
) -> AgentStreamEvent {
    AgentStreamEvent::PermissionRequested {
        provider: provider.to_owned(),
        request: Box::new(AgentPermissionRequest {
            mcp: None,
            id,
            provider: provider.to_owned(),
            name,
            kind,
            title: None,
            description,
            input: json_to_map(input),
            detail: None,
            suggestions: None,
            actions: None,
            metadata: None,
        }),
    }
}

/// Interpret an `AgentPermissionResponse` into a simple allow/reject decision.
pub(crate) fn permission_is_allow(response: &AgentPermissionResponse) -> bool {
    matches!(response, AgentPermissionResponse::Allow { .. })
}

/// Extract an optional `updated_input` map from a permission response.
pub(crate) fn permission_updated_input(
    response: &AgentPermissionResponse,
) -> Option<&BTreeMap<String, Value>> {
    match response {
        AgentPermissionResponse::Allow { updated_input, .. } => updated_input.as_ref(),
        AgentPermissionResponse::Deny { .. } => None,
    }
}

/// Drain a `tokio::sync::mpsc::UnboundedReceiver` into a `VecDeque` buffer.
pub(crate) fn drain_into_buffer(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentStreamEvent>,
    buf: &mut std::collections::VecDeque<AgentStreamEvent>,
) {
    while let Ok(ev) = rx.try_recv() {
        buf.push_back(ev);
    }
}

/// Create a UUIDv4 string for synthetic IDs.
pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}
