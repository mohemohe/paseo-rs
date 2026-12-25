//! The summary fields of protocol/tool-call-display.ts. Never serialize the
//! unknown detail or tool result into a fork.
use serde_json::Value;

use super::utf16_prefix;

pub(super) fn append(entries: &mut Vec<String>, item: &Value) {
    let message = &item["agentMessage"];
    if let Some(event) = message["event"].as_str() {
        let sender = message["sender"]["title"]
            .as_str()
            .or_else(|| message["sender"]["id"].as_str())
            .unwrap_or_default();
        let label = match event {
            "message" => "Message received",
            "finished" => "Agent finished",
            "errored" => "Agent errored",
            "permission-required" => "Agent needs permission",
            "closed" => "Agent closed",
            _ => return,
        };
        if event == "message" {
            entries.push(format!("[{label}] {sender}"));
        } else {
            entries.push(summary(label, sender));
        }
        append_body(entries, message);
        return;
    }
    let name = item["name"].as_str().unwrap_or_default();
    let detail = &item["detail"];
    let kind = detail["type"].as_str().unwrap_or_default();
    let field = |key: &str| detail[key].as_str().unwrap_or_default();
    let normalized = name.trim().to_lowercase();
    let fallback;
    let (label, context) = match kind {
        "unknown" if let Some(leaf) = paseo_leaf(&normalized, &item["mcp"]) => {
            let (label, context) = paseo_display(&leaf, &detail["input"]);
            entries.push(summary(&label, &context));
            return;
        }
        "unknown" if normalized == "task" => (
            "Task",
            item["metadata"]["subAgentActivity"]
                .as_str()
                .unwrap_or_default(),
        ),
        "unknown" if normalized == "thinking" => ("Thinking", ""),
        "shell" => ("Shell", field("command")),
        "read" => ("Read", field("filePath")),
        "edit" => ("Edit", field("filePath")),
        "write" => ("Write", field("filePath")),
        "search" => ("Search", field("query")),
        "fetch" => ("Fetch", field("url")),
        "worktree_setup" => ("Worktree setup", field("branchName")),
        "sub_agent" => (
            detail["subAgentType"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("Task"),
            field("description"),
        ),
        "plan" => ("Plan", ""),
        _ => {
            fallback = display_name(name, &item["mcp"]);
            (
                fallback.as_str(),
                if kind == "plain_text" {
                    field("label")
                } else {
                    ""
                },
            )
        }
    };
    entries.push(summary(
        if normalized == "terminal" {
            "Terminal"
        } else {
            label
        },
        context,
    ));
    if kind == "plain_text" && paseo_core::timeline::is_timeline_turn_trigger(item) {
        append_body(entries, detail);
    }
}

fn append_body(entries: &mut Vec<String>, detail: &Value) {
    if let Some(body) = detail["text"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        entries.push(body.to_owned());
    }
}

fn summary(label: &str, text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        format!("[{label}]")
    } else if text.encode_utf16().count() > 200 {
        format!("[{label}] {}...", utf16_prefix(&text, 197))
    } else {
        format!("[{label}] {text}")
    }
}

fn speak(name: &str) -> bool {
    name.rsplit(|c: char| !c.is_ascii_alphanumeric())
        .find(|s| !s.is_empty())
        .is_some_and(|s| s.eq_ignore_ascii_case("speak"))
}

fn display_name(name: &str, mcp: &Value) -> String {
    if let (Some(server), Some(tool)) = (mcp["server"].as_str(), mcp["tool"].as_str())
        && !speak(tool)
    {
        return format!("{server}.{tool}");
    }
    let name = name.trim();
    if name.contains([':', '.', '/']) || name.contains("__") {
        return name.to_owned();
    }
    humanize(name)
}

fn humanize(name: &str) -> String {
    let text = name
        .split([' ', '.', '_', '-'])
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => text,
    }
}

fn paseo_leaf(name: &str, mcp: &Value) -> Option<String> {
    let paseo = |s: &str| s == "paseo" || s.starts_with("paseo_");
    if let Some(tool) = mcp["tool"].as_str() {
        let server = mcp["server"].as_str()?.trim().to_lowercase();
        return (paseo(&server) && !speak(tool)).then(|| tool.trim().to_lowercase());
    }
    if !speak(name) {
        if let Some((server, leaf)) = name.strip_prefix("mcp__").and_then(|s| s.split_once("__"))
            && paseo(server)
        {
            return Some(leaf.to_owned());
        }
        if !name.contains("__")
            && let Some((server, leaf)) = name.split_once('.')
            && paseo(server)
        {
            return Some(leaf.to_owned());
        }
    }
    name.strip_prefix("paseo_")
        .filter(|s| !s.starts_with('_'))
        .map(str::to_owned)
}

// Only Paseo's own catalog uses named context fields. Other MCP tools get
// their display name without any raw input, even for a namespaced call.
fn paseo_display(leaf: &str, input: &Value) -> (String, String) {
    let (label, keys): (&str, &[&str]) = match leaf {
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
        "create_workspace" => (
            "Create workspace",
            &["title", "branchName", "branch", "path"],
        ),
        "list_workspaces" => ("List workspaces", &["query", "projectId", "cwd"]),
        "inspect_workspace" => ("Inspect workspace", &["workspaceId"]),
        "rename_workspace" => ("Rename workspace", &["title"]),
        "update_workspace" => ("Update workspace", &["title", "workspaceId"]),
        "archive_workspace" => ("Archive workspace", &["workspaceId"]),
        "list_workspace_scripts" => ("List scripts", &[]),
        "start_workspace_script" => ("Start script", &["scriptName"]),
        "stop_workspace_script" => ("Stop script", &["scriptName"]),
        "create_terminal" => ("Create terminal", &["name", "command"]),
        "capture_terminal" => ("Read terminal", &["terminalId"]),
        "send_terminal_keys" => ("Send keys", &["keys"]),
        "kill_terminal" => ("Kill terminal", &["terminalId"]),
        "subscribe_change_request" => ("Watch change request", &["url"]),
        "unsubscribe_change_request" => ("Stop watching change request", &["url"]),
        "create_schedule" => ("Create schedule", &["name", "cron"]),
        "create_heartbeat" => ("Create heartbeat", &["name", "cron"]),
        "update_schedule" => ("Update schedule", &["name", "id"]),
        "inspect_schedule" => ("Inspect schedule", &["id"]),
        "schedule_logs" => ("Read schedule logs", &["id"]),
        "run_schedule_once" => ("Run schedule", &["id"]),
        "pause_schedule" => ("Pause schedule", &["id"]),
        "resume_schedule" => ("Resume schedule", &["id"]),
        "delete_schedule" => ("Delete schedule", &["id"]),
        "delete_heartbeat" => ("Delete heartbeat", &["id"]),
        "list_models" => ("List models", &["provider"]),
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
        "browser_resize" if input["width"].is_number() && input["height"].is_number() => {
            return (
                "Resize browser".into(),
                format!("{}×{}", input["width"], input["height"]),
            );
        }
        "browser_resize" => ("Resize browser", &[]),
        "browser_logs" => ("Read browser logs", &[]),
        "browser_evaluate" => ("Run JavaScript", &["function"]),
        _ => return (humanize(leaf), String::new()),
    };
    let context = keys.iter().find_map(|&key| match &input[key] {
        Value::String(s) if !s.trim().is_empty() => {
            let s = if key == "path" {
                s.rsplit(['/', '\\']).find(|s| !s.is_empty())?
            } else {
                s
            };
            Some(short_context(s))
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Array(a) if !a.is_empty() => {
            let mut text = short_context(a[0].as_str()?);
            if !text.is_empty() && a.len() > 1 {
                text.push_str(&format!(" +{}", a.len() - 1));
            }
            Some(text)
        }
        _ => None,
    });
    (label.into(), context.unwrap_or_default())
}

fn short_context(value: &str) -> String {
    let window = utf16_prefix(value, 480);
    let collapsed = window.split_whitespace().collect::<Vec<_>>().join(" ");
    if !collapsed.is_empty()
        && (window.len() < value.len() || collapsed.encode_utf16().count() > 120)
    {
        format!("{}…", utf16_prefix(&collapsed, 119).trim_end())
    } else {
        collapsed
    }
}
