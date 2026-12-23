//! Muse items as timeline rows (upstream `plugins/muse-provider/server/timeline.ts`).

use std::fmt::Write;

use paseo_protocol::{OptionalNullable, ProviderSubagentStatus, ToolCallDetail};

use super::super::import::text;
use super::*;

/// The items of one session as they arrive.
#[derive(Default)]
pub(super) struct Items {
    items: HashMap<String, Value>,
    texts: StreamedText,
}

impl Items {
    /// Whether the item is new or has changed, and the row it adds.
    pub(super) async fn fold(
        &mut self,
        rpc: &JsonRpcProcess,
        session_id: &str,
        item: &Value,
    ) -> (bool, Option<AgentTimelineItem>) {
        let Some(id) = item["itemId"].as_str() else {
            return (false, None);
        };
        // Reminders are housekeeping of Muse.
        if item["kind"] == "reminderChild" {
            return (false, None);
        }
        let known = self.items.get(id);
        if known.is_some_and(|known| known["revision"].as_i64() >= item["revision"].as_i64()) {
            return (false, None);
        }
        let patch = read_patch(rpc, session_id, item).await;
        self.items.insert(id.to_owned(), item.clone());
        (true, self.row(item, patch))
    }

    /// The row that adds a part to an item that still grows.
    pub(super) fn delta(&mut self, params: &Value) -> Option<AgentTimelineItem> {
        let item = self.items.get_mut(params["itemId"].as_str()?)?;
        let added = params["delta"].as_str().filter(|delta| !delta.is_empty())?;
        if item["status"] != "inProgress" {
            return None;
        }
        let field = params["field"].as_str().unwrap_or("text");
        let grown = match field {
            "text" => &mut item["text"],
            "output" => &mut item["visibleOutput"],
            _ => {
                let index: usize = field.strip_prefix("summary.")?.parse().ok()?;
                if !item["summary"].is_array() {
                    item["summary"] = json!([]);
                }
                let parts = item["summary"].as_array_mut()?;
                // A summary has a few parts.
                if index > parts.len() + 64 {
                    return None;
                }
                while parts.len() <= index {
                    parts.push(json!(""));
                }
                &mut parts[index]
            }
        };
        *grown = json!(format!("{}{added}", grown.as_str().unwrap_or_default()));
        let item = item.clone();
        self.row(&item, None)
    }

    /// Muse reports whole items, and the timeline takes only the text that is new.
    fn row(&mut self, item: &Value, patch: Option<String>) -> Option<AgentTimelineItem> {
        let mut row = map_item(item, patch)?;
        if let AgentTimelineItem::AssistantMessage { text, .. }
        | AgentTimelineItem::Reasoning { text } = &mut row
        {
            let id = item["itemId"].as_str().unwrap_or_default();
            *text = self.texts.advance(id, text).unwrap_or_default();
            if text.is_empty() {
                return None;
            }
        }
        Some(row)
    }
}

/// How a child ended. Muse 1.4.7 leaves the item of a finished child in progress.
pub(super) fn child_outcome(item: &Value) -> Option<ProviderSubagentStatus> {
    let status = item["status"].as_str();
    let control = item["controlStatus"].as_str();
    let failed = text(&item["result"]["errorKind"]).is_some();
    Some(match status {
        Some("cancelled") => ProviderSubagentStatus::Canceled,
        Some("inProgress") if !matches!(control, Some("resultReady" | "closed")) => return None,
        Some("inProgress" | "completed") if !failed => ProviderSubagentStatus::Completed,
        _ => ProviderSubagentStatus::Failed,
    })
}

/// The row of an item. `None` is housekeeping, or a prompt, which its sender records.
pub(super) fn map_item(item: &Value, patch: Option<String>) -> Option<AgentTimelineItem> {
    let id = text(&item["itemId"]);
    let kind = item["kind"].as_str()?;
    Some(match kind {
        "userMessage" | "reminderChild" => return None,
        "agentMessage" => {
            let text = item["text"].as_str().unwrap_or_default();
            assistant_chunk(text.to_owned(), id)
        }
        "reasoning" => {
            let summary = item["summary"].as_array().into_iter().flatten();
            let lines: Vec<_> = summary.filter_map(Value::as_str).collect();
            reasoning_item(lines.join("\n"))
        }
        "compaction" => compaction_item(
            item["status"] == "inProgress",
            item["tokensBefore"].as_f64(),
        ),
        "toolCall" | "workflow" | "subagent" => tool_call(item, kind, id, patch),
        _ => tool_call_item(
            id.unwrap_or_else(new_id),
            kind.to_owned(),
            ToolCallStatus::Completed,
            ToolCallDetail::PlainText {
                label: Some(kind.to_owned()),
                text: text(&item["fallbackText"]),
                icon: None,
            },
            None,
        ),
    })
}

fn tool_call(
    item: &Value,
    kind: &str,
    id: Option<String>,
    patch: Option<String>,
) -> AgentTimelineItem {
    let tool = text(&item["tool"]).filter(|_| kind == "toolCall");
    let name = tool.unwrap_or_else(|| kind.to_owned());
    let args: Value = item["args"]
        .as_str()
        .and_then(|args| serde_json::from_str(args).ok())
        .unwrap_or_else(|| json!({}));
    let output = item["visibleOutput"].as_str().filter(|s| !s.is_empty());
    let child = kind != "toolCall";
    let detail = if child
        || matches!(
            name.as_str(),
            "workflow" | "subagent_spawn" | "subagent_wait" | "subagent_read_result"
        ) {
        let first = |values: &[&Value]| values.iter().find_map(|value| text(value));
        ToolCallDetail::SubAgent {
            sub_agent_type: first(&[&item["role"], &args["role"]]),
            description: first(&[&item["objective"], &item["entryId"], &args["objective"]]),
            child_session_id: text(&item["childSessionId"]),
            log: first(&[
                &item["message"],
                &item["visibleOutput"],
                &item["fallbackText"],
            ]),
            actions: None,
        }
    } else {
        let mut detail = map_tool_detail(&name, &args, output);
        match &mut detail {
            ToolCallDetail::Shell {
                command, exit_code, ..
            } => {
                if let Some(shown) = text(&item["commandText"]) {
                    *command = shown;
                }
                if let Some(code) = item["exitCode"].as_f64() {
                    *exit_code = OptionalNullable::Value(code);
                }
            }
            ToolCallDetail::Edit { unified_diff, .. } => *unified_diff = patch,
            _ => {}
        }
        detail
    };
    let status = if child {
        match child_outcome(item) {
            None => ToolCallStatus::Running,
            Some(ProviderSubagentStatus::Completed) => ToolCallStatus::Completed,
            Some(ProviderSubagentStatus::Canceled) => ToolCallStatus::Canceled,
            Some(_) => ToolCallStatus::Failed,
        }
    } else {
        match item["status"].as_str() {
            Some("inProgress") => ToolCallStatus::Running,
            Some("completed") => ToolCallStatus::Completed,
            Some("cancelled") => ToolCallStatus::Canceled,
            _ => ToolCallStatus::Failed,
        }
    };
    let error = (status == ToolCallStatus::Failed).then(|| {
        text(&item["result"]["errorKind"])
            .or_else(|| text(&item["failureReason"]))
            .or_else(|| text(&item["status"]))
            .unwrap_or_else(|| "failed".to_owned())
    });
    let call_id = text(&item["callId"]).or(id).unwrap_or_else(new_id);
    tool_call_item(call_id, name, status, detail, error)
}

/// The unified diff of a finished edit, which Muse keeps apart from its item.
pub(super) async fn read_patch(
    rpc: &JsonRpcProcess,
    session_id: &str,
    item: &Value,
) -> Option<String> {
    let reference = item["patchRef"]["id"].as_str()?;
    if item["status"] != "completed" {
        return None;
    }
    let params = json!({
        "sessionId": session_id,
        "itemId": item["itemId"],
        "outputRef": reference,
    });
    let output = rpc
        .request("item/readOutput", params, CONTROL_TIMEOUT)
        .await
        .ok()
        .filter(|output| output["encoding"] == "utf8" && output["eof"] == true)?;
    unified_diff(&serde_json::from_str(output["content"].as_str()?).ok()?)
}

fn unified_diff(patch: &Value) -> Option<String> {
    let mut diff = String::new();
    for file in patch["files"].as_array()? {
        let path = file["path"].as_str()?;
        let _ = write!(diff, "--- a/{path}\n+++ b/{path}\n");
        for hunk in file["hunks"].as_array()? {
            let _ = writeln!(
                diff,
                "@@ -{},{} +{},{} @@",
                hunk["oldStart"], hunk["oldLines"], hunk["newStart"], hunk["newLines"]
            );
            for line in hunk["lines"].as_array()?.iter().filter_map(Value::as_str) {
                diff.push_str(line);
                diff.push('\n');
            }
        }
    }
    (!diff.is_empty()).then_some(diff)
}
