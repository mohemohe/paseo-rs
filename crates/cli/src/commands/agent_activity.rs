use std::collections::{BTreeMap, HashMap};

use paseo_core::Utf16Text;
use paseo_protocol::{
    AgentMessageEvent, AgentTimelineItem as Item, CompactionStatus, McpToolIdentity,
    ToolCallDetail, ToolCallStatus,
};
use serde_json::Value;

fn merge_tool(previous: &mut Item, incoming: &mut Item) {
    if let (
        Item::ToolCall {
            detail: old,
            metadata: prior,
            agent_message: message,
            mcp: prior_mcp,
            ..
        },
        Item::ToolCall {
            detail,
            metadata,
            status,
            error,
            agent_message,
            mcp,
            ..
        },
    ) = (previous, incoming)
    {
        if matches!(detail, ToolCallDetail::Unknown { .. })
            && !matches!(old, ToolCallDetail::Unknown { .. })
        {
            std::mem::swap(detail, old);
        }
        if let Some(mut merged) = prior.take() {
            merged.extend(metadata.take().unwrap_or_default());
            *metadata = Some(merged);
        }
        if agent_message.is_none() {
            *agent_message = message.take();
        }
        if mcp.is_none() {
            *mcp = prior_mcp.take();
        }
        if matches!(status, ToolCallStatus::Completed | ToolCallStatus::Canceled) {
            *error = Value::Null;
        }
    }
}

// Upstream re-wraps bare items with synthetic sequence numbers and no turn IDs.
// Retain the original positions: folded lifecycle updates leave gaps in text streams.
pub(super) fn project(items: Vec<Item>) -> Vec<Item> {
    let mut rows: Vec<(usize, Item)> = Vec::new();
    let mut identities = HashMap::<String, usize>::new();
    for (seq, mut item) in items.into_iter().enumerate() {
        let identity = match &item {
            Item::ToolCall { call_id, .. } => Some(call_id.clone()),
            Item::Plugin { plugin_id, id, .. } => Some(format!("{}/{id}", plugin_id.as_str())),
            _ => None,
        };
        if let Some(key) = identity {
            if let Some(&index) = identities.get(&key) {
                let old = &mut rows[index].1;
                if std::mem::discriminant(old) == std::mem::discriminant(&item) {
                    merge_tool(old, &mut item);
                    rows[index] = (seq, item);
                    continue;
                }
            }
            identities.insert(key, rows.len());
        }
        match &item {
            Item::Reasoning { text } => {
                if let Some((end, Item::Reasoning { text: prev })) = rows.last_mut()
                    && *end + 1 == seq
                {
                    prev.push_str(text);
                    *end = seq;
                    continue;
                }
            }
            Item::AssistantMessage { text, message_id } => {
                let mut index = rows.len();
                let mut covered = 0;
                while message_id.is_some()
                    && index > 0
                    && matches!(rows[index - 1].1, Item::UserMessage { .. })
                {
                    index -= 1;
                    covered = covered.max(rows[index].0);
                }
                if let Some((
                    end,
                    Item::AssistantMessage {
                        text: prev,
                        message_id: id,
                    },
                )) = rows[..index].last_mut()
                    && (message_id.is_none() || message_id == id)
                    && covered.max(*end) + 1 == seq
                {
                    prev.push_str(text);
                    *end = seq;
                    continue;
                }
            }
            _ => {}
        }
        rows.push((seq, item));
    }
    rows.into_iter().map(|(_, item)| item).collect()
}

fn whitespace(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

fn normalize(text: &str) -> String {
    text.split(whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate(text: &str, limit: usize, keep: usize) -> Utf16Text {
    let units: Vec<_> = text.encode_utf16().take(limit + 1).collect();
    if units.len() > limit {
        let mut kept = units[..keep].to_vec();
        kept.extend("...".encode_utf16());
        Utf16Text::from_units(kept)
    } else {
        Utf16Text::from(text)
    }
}

fn humanize(name: &str) -> String {
    let trimmed = name.trim_matches(whitespace);
    if trimmed.is_empty() {
        return name.into();
    }
    // Without configured server names, Claude's mapper splits at the first separator.
    if let Some((server, tool)) = trimmed
        .strip_prefix("mcp__")
        .and_then(|s| s.split_once("__"))
        && !server.is_empty()
        && !tool.is_empty()
        && !speak(&tool.to_lowercase())
    {
        return format!("{server}.{tool}");
    }
    if trimmed.contains([':', '.', '/']) || trimmed.contains("__") {
        return trimmed.into();
    }
    sentence(
        trimmed
            .split(['_', '-', ' '])
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn sentence(name: String) -> String {
    let lower = name.to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => lower,
    }
}

fn speak(name: &str) -> bool {
    name.rsplit(|c: char| !c.is_ascii_alphanumeric())
        .find(|s| !s.is_empty())
        == Some("speak")
}

fn external(name: &str) -> bool {
    let mut parts = name.split("__").filter(|s| !s.is_empty());
    speak(name)
        || name.contains(['.', ':', '/'])
        || parts
            .nth(1)
            .is_some_and(|s| s.contains('_') || parts.next().is_some())
}

fn paseo_leaf(name: &str, mcp: Option<&McpToolIdentity>) -> Option<String> {
    let server = |s: &str| s == "paseo" || s.starts_with("paseo_");
    if let Some(mcp) = mcp {
        let tool = mcp.tool.trim().to_lowercase();
        if speak(&tool) {
            return None;
        }
        return server(mcp.server.trim().to_lowercase().as_str()).then_some(tool);
    }
    if !speak(name) {
        if name.contains("__") {
            let parts: Vec<_> = name.split("__").filter(|s| !s.is_empty()).collect();
            if parts.len() >= 3 && parts[0] == "mcp" && server(parts[1]) {
                return Some(parts[2..].join("__"));
            }
        } else if let Some((prefix, leaf)) = name.split_once('.')
            && server(prefix)
        {
            return Some(leaf.into());
        }
    }
    name.strip_prefix("paseo_")
        .filter(|s| !s.starts_with('_'))
        .map(str::to_owned)
}

fn tool_name(name: &str, mcp: Option<&McpToolIdentity>) -> String {
    if let Some(mcp) = mcp
        && !speak(&mcp.tool.to_lowercase())
    {
        return format!("{}.{}", mcp.server, mcp.tool);
    }
    humanize(name)
}

// v0.20.3 paseo-tool-presentation/catalog.ts, in context field priority order.
fn catalog(leaf: &str, input: &Value) -> (String, String) {
    let (label, fields): (&str, &[&str]) = match leaf {
        "create_agent" => ("Create agent", &["title", "initialPrompt"]),
        "send_agent_prompt" => ("Send message", &["prompt"]),
        "subscribe_agent" => ("Subscribe to agent", &["agentId"]),
        "unsubscribe_agent" => ("Unsubscribe from agent", &["agentId"]),
        "list_agent_subscriptions" => ("List agent subscriptions", &[]),
        "get_agent_status" => ("Check agent", &["agentId"]),
        "get_agent_activity" => ("Read agent activity", &["agentId"]),
        "list_agents" => ("List agents", &["query", "workspaceId", "cwd"]),
        "update_agent" => ("Update agent", &["name", "agentId"]),
        "set_agent_mode" => ("Set agent mode", &["modeId"]),
        "cancel_agent" => ("Cancel agent", &["agentId"]),
        "archive_agent" => ("Archive agent", &["agentId"]),
        "kill_agent" => ("Kill agent", &["agentId"]),
        "list_pending_permissions" => ("List permissions", &[]),
        "respond_to_permission" => ("Respond to permission", &["agentId"]),
        "create_workspace" => ("Create workspace", &["title", "branchName", "branch"]),
        "list_hosts" => ("List hosts", &[]),
        "list_workspaces" => ("List workspaces", &["query", "projectId", "cwd"]),
        "inspect_workspace" => ("Inspect workspace", &["workspaceId"]),
        "rename_workspace" => ("Rename workspace", &["title"]),
        "update_workspace" => ("Update workspace", &["title", "workspaceId"]),
        "archive_workspace" => ("Archive workspace", &["workspaceId"]),
        "list_workspace_scripts" => ("List scripts", &[]),
        "start_workspace_script" => ("Start script", &["scriptName"]),
        "stop_workspace_script" => ("Stop script", &["scriptName"]),
        "create_terminal" => ("Create terminal", &["name", "command"]),
        "list_terminals" => ("List terminals", &[]),
        "capture_terminal" => ("Read terminal", &["terminalId"]),
        "send_terminal_keys" => ("Send keys", &["keys"]),
        "kill_terminal" => ("Kill terminal", &["terminalId"]),
        "subscribe_change_request" => ("Watch change request", &["url"]),
        "unsubscribe_change_request" => ("Stop watching change request", &["url"]),
        "change_request_update" => ("Change request update", &[]),
        "create_schedule" => ("Create schedule", &["name", "cron"]),
        "create_heartbeat" => ("Create heartbeat", &["name", "cron"]),
        "update_schedule" => ("Update schedule", &["name", "id"]),
        "list_schedules" => ("List schedules", &[]),
        "inspect_schedule" => ("Inspect schedule", &["id"]),
        "schedule_logs" => ("Read schedule logs", &["id"]),
        "run_schedule_once" => ("Run schedule", &["id"]),
        "pause_schedule" => ("Pause schedule", &["id"]),
        "resume_schedule" => ("Resume schedule", &["id"]),
        "delete_schedule" => ("Delete schedule", &["id"]),
        "delete_heartbeat" => ("Delete heartbeat", &["id"]),
        "list_providers" => ("List providers", &[]),
        "list_models" => ("List models", &["provider"]),
        "list_profiles" => ("List profiles", &[]),
        "inspect_provider" => ("Inspect provider", &["provider"]),
        "browser_list_hosts" => ("List browser hosts", &[]),
        "browser_list_tabs" => ("List browser tabs", &[]),
        "browser_new_tab" => ("Open browser tab", &["url"]),
        "browser_close_tab" => ("Close browser tab", &["browserId"]),
        "browser_navigate" => ("Navigate", &["url"]),
        "browser_back" => ("Go back", &[]),
        "browser_forward" => ("Go forward", &[]),
        "browser_reload" => ("Reload page", &[]),
        "browser_snapshot" => ("Snapshot page", &[]),
        "browser_screenshot" => ("Take screenshot", &[]),
        "browser_click" => ("Click element", &["ref"]),
        "browser_hover" => ("Hover element", &["ref"]),
        "browser_drag" => ("Drag element", &["sourceRef"]),
        "browser_fill" => ("Fill field", &["ref"]),
        "browser_select" => ("Select option", &["value", "ref"]),
        "browser_type" => ("Type text", &["text"]),
        "browser_keypress" => ("Press key", &["key"]),
        "browser_upload" => ("Upload files", &["filePaths"]),
        "browser_wait" => ("Wait for page", &["text", "url"]),
        "browser_scroll" => ("Scroll page", &[]),
        "browser_resize" => ("Resize browser", &[]),
        "browser_logs" => ("Read browser logs", &[]),
        "browser_evaluate" => ("Run JavaScript", &["function"]),
        _ => {
            let words = leaf
                .split(['.', '_', '-'])
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            return (sentence(words), String::new());
        }
    };
    let mut context = String::new();
    for &key in fields {
        let value = &input[key];
        if key == "agentId" && !value.is_string() {
            continue;
        }
        match value {
            Value::String(s) if !s.trim_matches(whitespace).is_empty() => {
                context = short_context(s)
            }
            Value::Number(n) => context = n.to_string(),
            Value::Array(a) if !a.is_empty() => {
                context = short_context(a[0].as_str().unwrap_or_default());
                if !context.is_empty() && a.len() > 1 {
                    context.push_str(&format!(" +{}", a.len() - 1));
                }
            }
            _ => continue,
        }
        break;
    }
    if leaf == "create_workspace"
        && context.is_empty()
        && let Some(path) = input["path"].as_str()
        && let Some(base) = path.rsplit(['/', '\\']).find(|s| !s.is_empty())
    {
        context = short_context(base);
    }
    if leaf == "browser_resize" && input["width"].is_number() && input["height"].is_number() {
        context = format!("{}×{}", input["width"], input["height"]);
    }
    (label.into(), context)
}

fn short_context(value: &str) -> String {
    let window: Vec<_> = value.encode_utf16().take(481).collect();
    let text = normalize(&String::from_utf16_lossy(&window[..window.len().min(480)]));
    if text.is_empty() || (window.len() <= 480 && text.encode_utf16().count() <= 120) {
        return text;
    }
    let mut kept: Vec<_> = text.encode_utf16().take(119).collect();
    if matches!(kept.last(), Some(0xd800..=0xdbff)) {
        kept.pop();
    }
    format!(
        "{}…",
        String::from_utf16_lossy(&kept).trim_end_matches(whitespace)
    )
}

fn bracket_line(display: &str, body: &Utf16Text) -> Utf16Text {
    let mut units: Vec<u16> = format!("[{display}] ").encode_utf16().collect();
    units.extend_from_slice(body.units());
    Utf16Text::from_units(units)
}

fn summary_line(display: &str, summary: &str) -> Utf16Text {
    let summary = normalize(summary);
    if summary.is_empty() {
        Utf16Text::from(format!("[{display}]"))
    } else {
        bracket_line(display, &truncate(&summary, 200, 197))
    }
}

fn render_tool(
    name: &str,
    detail: &ToolCallDetail,
    metadata: Option<&BTreeMap<String, Value>>,
    mcp: Option<&McpToolIdentity>,
) -> Utf16Text {
    use ToolCallDetail::*;
    let lower = name.trim_matches(whitespace).to_lowercase();
    let fallback;
    let (display, summary): (&str, &str) = match detail {
        Shell { command, .. } => ("Shell", command),
        Read { file_path, .. } => ("Read", file_path),
        Edit { file_path, .. } => ("Edit", file_path),
        Write { file_path, .. } => ("Write", file_path),
        Search(search) => ("Search", &search.query),
        Fetch(fetch) => ("Fetch", &fetch.url),
        WorktreeSetup { branch_name, .. } => ("Worktree setup", branch_name),
        SubAgent {
            sub_agent_type,
            description,
            ..
        } => (
            sub_agent_type
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Task"),
            description.as_deref().unwrap_or_default(),
        ),
        PlainText { label, .. } => {
            fallback = tool_name(name, mcp);
            (&fallback, label.as_deref().unwrap_or_default())
        }
        Plan { .. } => ("Plan", ""),
        // Claude history can retain raw inputs for these typed tools.
        Unknown { input, .. } if matches!(name, "Grep" | "Glob" | "WebSearch" | "WebFetch") => {
            let (display, key) = match name {
                "WebFetch" => ("Fetch", "url"),
                "WebSearch" => ("Search", "query"),
                _ => ("Search", "pattern"),
            };
            (
                display,
                input.get(key).and_then(Value::as_str).unwrap_or_default(),
            )
        }
        Unknown { input, .. } => {
            let (display, summary) = match paseo_leaf(&lower, mcp).filter(|s| !s.is_empty()) {
                Some(leaf) => catalog(&leaf, input),
                None if lower == "task" => (
                    "Task".into(),
                    metadata
                        .and_then(|m| m.get("subAgentActivity"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .into(),
                ),
                None => (tool_name(name, mcp), String::new()),
            };
            if mcp.is_some() || external(&lower) {
                return bracket_line(&display, &truncate(&input.to_string(), 400, 400));
            }
            return summary_line(&display, &summary);
        }
    };
    summary_line(
        if lower == "terminal" {
            "Terminal"
        } else {
            display
        },
        summary,
    )
}

fn append_body(lines: &mut Vec<Utf16Text>, text: &str) {
    let body = text.trim_matches(whitespace);
    if !body.is_empty() {
        lines.push(Utf16Text::from(body));
    }
}

pub(super) fn preview_utf16(items: Vec<Item>) -> Utf16Text {
    let rows = project(items);
    format_activity_utf16(&rows[rows.len().saturating_sub(5)..])
        .unwrap_or_else(|| Utf16Text::from("No activity to display."))
}

pub(super) fn format_activity<'a>(items: impl IntoIterator<Item = &'a Item>) -> Option<String> {
    format_activity_utf16(items).map(|text| text.lossy().to_owned())
}

pub(super) fn format_activity_utf16<'a>(
    items: impl IntoIterator<Item = &'a Item>,
) -> Option<Utf16Text> {
    use Item::*;
    let mut lines = Vec::new();
    for item in items {
        match item {
            UserMessage { text, .. } => lines.push(Utf16Text::from(format!(
                "[User] {}",
                text.trim_matches(whitespace)
            ))),
            AssistantMessage { text, .. } if !text.trim_matches(whitespace).is_empty() => {
                lines.push(Utf16Text::from(text.trim_matches(whitespace)))
            }
            Reasoning { text } if !text.trim_matches(whitespace).is_empty() => lines.push(
                Utf16Text::from(format!("[Thought] {}", text.trim_matches(whitespace))),
            ),
            ToolCall {
                agent_message: Some(msg),
                ..
            } => {
                let sender = msg
                    .sender
                    .title
                    .as_deref()
                    .unwrap_or(msg.sender.id.as_str());
                let label = match msg.event {
                    AgentMessageEvent::Message => None,
                    AgentMessageEvent::Finished => Some("Agent finished"),
                    AgentMessageEvent::Errored => Some("Agent errored"),
                    AgentMessageEvent::PermissionRequired => Some("Agent needs permission"),
                    AgentMessageEvent::Closed => Some("Agent closed"),
                };
                lines.push(match label {
                    None => Utf16Text::from(format!("[Message received] {sender}")),
                    Some(label) => summary_line(label, sender),
                });
                append_body(&mut lines, &msg.text);
            }
            ToolCall {
                name,
                detail,
                metadata,
                mcp,
                ..
            } => {
                lines.push(render_tool(name, detail, metadata.as_ref(), mcp.as_deref()));
                if matches!(
                    name.as_str(),
                    "heartbeat"
                        | "agent_message"
                        | "agent_finished"
                        | "agent_errored"
                        | "agent_needs_permission"
                        | "agent_closed"
                ) && let ToolCallDetail::PlainText {
                    text: Some(text), ..
                } = detail
                {
                    append_body(&mut lines, text);
                }
            }
            Todo { items } => {
                lines.push(Utf16Text::from("[Tasks]"));
                for item in items {
                    let check = if item.completed { "x" } else { " " };
                    lines.push(Utf16Text::from(format!("- [{check}] {}", item.text)));
                }
            }
            Error { message } => lines.push(Utf16Text::from(format!("[Error] {message}"))),
            Compaction {
                status: CompactionStatus::Completed,
                ..
            } => lines.push(Utf16Text::from("[Compacted]")),
            ProviderSwitch {
                from_provider,
                to_provider,
                ..
            } => lines.push(Utf16Text::from(format!(
                "[Switched provider: {from_provider} -> {to_provider}]"
            ))),
            _ => {}
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut units = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            units.extend("\n".encode_utf16());
        }
        units.extend_from_slice(line.units());
    }
    Some(Utf16Text::from_units(units))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_line(name: &str, detail: &ToolCallDetail) -> Utf16Text {
        render_tool(name, detail, None, None)
    }

    #[test]
    fn external_preview_preserves_input_before_summary_rules() {
        let input = json!({"query":"two  words", "filters":["open"]});
        let detail = ToolCallDetail::Unknown {
            input: input.clone(),
            output: json!(null),
        };
        for name in [
            "docs.search",
            "docs:search",
            "docs/search",
            "docs__search_all",
        ] {
            assert_eq!(tool_line(name, &detail), format!("[{name}] {input}"));
        }
        assert_eq!(tool_line("speak", &detail), format!("[Speak] {input}"));
        assert_eq!(tool_line("custom__search", &detail), "[custom__search]");
    }

    #[test]
    fn claude_mcp_labels_preserve_tool_suffix_and_input() {
        let detail = ToolCallDetail::Unknown {
            input: json!({"q":"test"}),
            output: Value::Null,
        };
        for (name, expected) in [
            ("mcp__docs__search", r#"[docs.search] {"q":"test"}"#),
            (
                "mcp__Docs__search__all",
                r#"[Docs.search__all] {"q":"test"}"#,
            ),
            ("mcp__docs__", "[mcp__docs__]"),
            ("mcp____search", "[mcp____search]"),
        ] {
            assert_eq!(tool_line(name, &detail), expected);
        }
    }

    #[test]
    fn claude_mcp_identity_uses_protocol_mcp_field() {
        let input = json!({"q":"test"});
        for (name, server, tool, expected) in [
            (
                "mcp__team__wiki__read",
                "team__wiki",
                "read",
                r#"[team__wiki.read] {"q":"test"}"#,
            ),
            (
                "mcp__my_docs__read",
                "my.docs",
                "read",
                r#"[my.docs.read] {"q":"test"}"#,
            ),
        ] {
            let item = Item::ToolCall {
                name: name.into(),
                call_id: "call".into(),
                mcp: Some(Box::new(McpToolIdentity {
                    server: server.into(),
                    tool: tool.into(),
                })),
                detail: ToolCallDetail::Unknown {
                    input: input.clone(),
                    output: Value::Null,
                },
                status: ToolCallStatus::Completed,
                error: Value::Null,
                agent_message: None,
                metadata: None,
            };
            assert_eq!(
                format_activity([&item]).as_deref(),
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn split_surrogate_in_text_output() {
        // Node's UTF-8 stdout encoding replaces a lone surrogate with one U+FFFD.
        for (limit, keep) in [(400, 400), (200, 197)] {
            let prefix = "x".repeat(keep - 1);
            assert_eq!(
                truncate(&format!("{prefix}😀tail"), limit, keep).lossy(),
                format!("{prefix}\u{fffd}...")
            );
        }
    }

    #[test]
    fn wait_json_message_escapes_surrogate_split_at_tool_input_limit() {
        let input = json!({"x": format!("{}😀tail", "a".repeat(393))});
        let item = Item::ToolCall {
            name: "docs.search".into(),
            call_id: "call-1".into(),
            mcp: None,
            detail: ToolCallDetail::Unknown {
                input,
                output: Value::Null,
            },
            status: ToolCallStatus::Completed,
            error: Value::Null,
            agent_message: None,
            metadata: None,
        };
        let transcript = preview_utf16(vec![item]);
        let message =
            crate::commands::agent_support::append_activity("Agent is idle.", Some(&transcript));
        assert!(message.lossy().contains('\u{fffd}'));
        let rendered =
            crate::commands::agent_support::render_status_json("abc", "idle", &message, None);
        assert!(rendered.contains("\\ud83d..."), "{rendered}");
        assert!(!rendered.contains('\u{fffd}'), "{rendered}");
        assert!(
            rendered.starts_with(
                "{\n  \"agentId\": \"abc\",\n  \"status\": \"idle\",\n  \"message\": \"Agent is idle.\\nLast 5 activity items:\\n[docs.search] "
            ),
            "{rendered}"
        );
    }

    #[test]
    fn external_json_and_known_summary_have_separate_limits() {
        for len in [400, 401] {
            let input = json!("界".repeat(len - 2));
            let expected = if len == 400 {
                input.to_string()
            } else {
                format!("\"{}...", "界".repeat(399))
            };
            let detail = ToolCallDetail::Unknown {
                input,
                output: json!(null),
            };
            assert_eq!(
                tool_line("docs.search", &detail),
                format!("[docs.search] {expected}")
            );
        }
        let known = ToolCallDetail::PlainText {
            label: Some("x".repeat(201)),
            text: None,
            icon: None,
        };
        assert_eq!(
            tool_line("docs.search", &known),
            format!("[docs.search] {}...", "x".repeat(197))
        );
    }

    #[test]
    fn tool_summaries() {
        let unknown = |input| ToolCallDetail::Unknown {
            input,
            output: serde_json::Value::Null,
        };
        assert_eq!(
            tool_line("Bash", &unknown(json!({"command":" echo\n   hello "}))),
            "[Bash]"
        );
        for (name, input, expected) in [
            ("Grep", json!({"pattern":"fn main"}), "[Search] fn main"),
            ("Glob", json!({"pattern":"**/*.rs"}), "[Search] **/*.rs"),
            (
                "WebSearch",
                json!({"query":"rust docs"}),
                "[Search] rust docs",
            ),
            (
                "WebFetch",
                json!({"url":"https://example.org"}),
                "[Fetch] https://example.org",
            ),
            ("Custom", json!({"query":"hidden"}), "[Custom]"),
        ] {
            assert_eq!(tool_line(name, &unknown(input)), expected, "{name}");
        }
        assert_eq!(
            tool_line("Read", &unknown(json!({"file_path":"界".repeat(201)}))),
            "[Read]"
        );
    }

    fn tool(detail: ToolCallDetail, status: ToolCallStatus) -> Item {
        Item::ToolCall {
            name: "run_check".into(),
            call_id: "call".into(),
            mcp: None,
            detail,
            status,
            error: json!("old"),
            agent_message: None,
            metadata: Some(BTreeMap::from([(format!("{status:?}"), json!(true))])),
        }
    }

    fn update() -> Item {
        tool(
            ToolCallDetail::Unknown {
                input: Value::Null,
                output: Value::Null,
            },
            ToolCallStatus::Completed,
        )
    }

    #[test]
    fn lifecycle_preserves_known_detail_and_merges_metadata() {
        let start = tool(
            ToolCallDetail::PlainText {
                label: Some("  check\n  now ".into()),
                text: None,
                icon: None,
            },
            ToolCallStatus::Running,
        );
        let rows = project(vec![start, update()]);
        assert_eq!(format_activity(&rows).unwrap(), "[Run check] check now");
        let [
            Item::ToolCall {
                metadata: Some(meta),
                error,
                status: ToolCallStatus::Completed,
                ..
            },
        ] = rows.as_slice()
        else {
            panic!("expected a single completed call")
        };
        assert!(error.is_null());
        assert_eq!(meta.len(), 2);
    }

    #[test]
    fn text_fragments_require_contiguity() {
        let assistant = |s: &str| Item::AssistantMessage {
            text: s.into(),
            message_id: None,
        };
        assert_eq!(
            preview_utf16(vec![assistant("Hel"), assistant("lo")]),
            "Hello"
        );
        let thought = |s: &str| Item::Reasoning { text: s.into() };
        assert_eq!(
            preview_utf16(vec![
                update(),
                thought("a"),
                thought("b"),
                update(),
                thought("c")
            ]),
            "[Run check]\n[Thought] ab\n[Thought] c"
        );
    }

    #[test]
    fn preview_counts_hidden_rows_before_expanding_tasks() {
        let hidden = Item::Reasoning { text: " ".into() };
        let todo = serde_json::from_value(json!({"type":"todo","items":[
            {"text":"one","completed":true},{"text":"two","completed":false}
        ]}))
        .unwrap();
        let error = Item::Error {
            message: "oops".into(),
        };
        assert_eq!(
            preview_utf16(vec![
                update(),
                error.clone(),
                hidden.clone(),
                error.clone(),
                hidden,
                todo
            ]),
            "[Error] oops\n[Error] oops\n[Tasks]\n- [x] one\n- [ ] two"
        );
        assert_eq!(preview_utf16(vec![]), "No activity to display.");
    }

    #[test]
    fn utf16_limits_and_catalog() {
        let detail = ToolCallDetail::Unknown {
            input: json!({"x":"😀".repeat(200)}),
            output: Value::Null,
        };
        assert_eq!(
            tool_line("mcp__srv__tool", &detail),
            format!("[srv.tool] {{\"x\":\"{}...", "😀".repeat(197))
        );
        assert_eq!(
            summary_line("Shell", &format!("a{}", "😀".repeat(100))),
            format!("[Shell] a{}...", "😀".repeat(98))
        );
        let prompt = ToolCallDetail::Unknown {
            input: json!({"prompt":"hello"}),
            output: Value::Null,
        };
        assert_eq!(
            tool_line("paseo_send_agent_prompt", &prompt),
            "[Send message] hello"
        );
        assert_eq!(
            tool_line("mcp__paseo__send_agent_prompt", &prompt),
            r#"[Send message] {"prompt":"hello"}"#
        );
    }
}
