//! Muse items as timeline rows (upstream `plugins/muse-provider/server/timeline.ts`).

use std::fmt::Write;

use paseo_protocol::{OptionalNullable, ToolCallDetail};

use super::super::import::text;
use super::*;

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
    let status = match item["status"].as_str() {
        Some("cancelled") => ToolCallStatus::Canceled,
        // Muse 1.4.7 leaves the item of a finished child in progress.
        Some("inProgress")
            if !child
                || !matches!(
                    item["controlStatus"].as_str(),
                    Some("resultReady" | "closed")
                ) =>
        {
            ToolCallStatus::Running
        }
        Some("inProgress" | "completed")
            if !child || text(&item["result"]["errorKind"]).is_none() =>
        {
            ToolCallStatus::Completed
        }
        _ => ToolCallStatus::Failed,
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
