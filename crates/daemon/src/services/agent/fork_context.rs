//! Fork selection and text budget from v0.20.3 agent/activity-curator.ts.
mod tools;

use paseo_core::timeline::{ProjectedTimelineRow, TimelineFetchOptions, TimelineScope};
use paseo_protocol::{
    AgentForkContextResponsePayload, AgentTimelineCursor, ChatHistoryContextKind, OptionalNullable,
    RequiredNullable, SessionOutboundMessage, TextAttachment, TextMime,
};
use serde_json::Value;

use super::{
    AgentService, SessionContext, history, trim_javascript_whitespace, utf16_prefix,
    with_agent_database,
};

const MAX_CONTEXT: usize = 100_000;
const OMITTED: &str = "[Earlier chat history omitted]\n";
const TRUNCATED: &str = "\n[Message truncated]\n";
const STALE_CURSOR: &str = "Selected timeline position is no longer available.";

impl AgentService {
    pub(super) async fn handle_fork_context(
        &self,
        ctx: &SessionContext,
        request_id: String,
        agent_id: String,
        boundary_cursor: Option<AgentTimelineCursor>,
        boundary_message_id: Option<String>,
    ) {
        let scope = TimelineScope::root(&agent_id);
        let storage = self.inner.storage.clone();
        let cursor = boundary_cursor.clone();
        let message_id = boundary_message_id
            .as_deref()
            .map(trim_javascript_whitespace)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let selected_id = message_id.clone();
        let rewinds = ctx.applies_timeline_rewinds();
        // The SQLite backend already projects adjacent chunks and tool updates. Keep
        // the full read and curation off the async worker, including oversized prompts.
        let result = with_agent_database(self.inner.paseo_home.clone(), move |database| {
            let record = storage
                .get(&scope.agent_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Agent not found: {}", scope.agent_id))?;
            let page = history::fetch_page(
                database,
                &scope,
                &TimelineFetchOptions {
                    limit: Some(0),
                    ..Default::default()
                },
            )?;
            let rows = match page {
                Some(page) => {
                    if cursor.as_ref().is_some_and(|c| {
                        c.epoch != history::wire_epoch(&page.epoch, page.retirement_count, rewinds)
                    }) {
                        return Err(STALE_CURSOR.into());
                    }
                    page.rows
                }
                None => Vec::new(),
            };
            let (entries, count) = curate(rows, cursor.as_ref(), selected_id.as_deref())?;
            Ok((
                attachment(
                    &entries,
                    record.title.as_option().map(String::as_str),
                    &record.cwd,
                ),
                count,
            ))
        })
        .await;
        let (attachment, item_count, boundary_message_id, error) = match result {
            Ok((attachment, count)) => (Some(attachment), count, message_id, None),
            Err(error) => (None, 0, boundary_message_id, Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::AgentForkContextResponse {
            payload: Box::new(AgentForkContextResponsePayload {
                request_id,
                agent_id,
                attachment: attachment.into(),
                item_count,
                boundary_cursor: boundary_cursor
                    .map_or(OptionalNullable::Null, OptionalNullable::Value),
                boundary_message_id: boundary_message_id.into(),
                error: RequiredNullable::from(error),
            }),
        })
        .await;
    }
}

fn curate(
    rows: Vec<ProjectedTimelineRow>,
    cursor: Option<&AgentTimelineCursor>,
    message_id: Option<&str>,
) -> Result<(Vec<String>, u64), String> {
    let through = if let Some(cursor) = cursor {
        let seq = i64::try_from(cursor.seq).map_err(|_| STALE_CURSOR)?;
        if !rows.iter().any(|row| row.seq_end == seq) {
            return Err(STALE_CURSOR.into());
        }
        seq
    } else if let Some(id) = message_id {
        rows.iter()
            .rev()
            .find(|row| {
                row.row.item["type"] == "assistant_message" && row.row.item["messageId"] == id
            })
            .ok_or("Selected assistant message is no longer available.")?
            .seq_end
    } else {
        i64::MAX
    };
    let mut entries = Vec::new();
    let mut count = 0;
    for mut row in rows {
        let item = &mut row.row.item;
        if row.seq_end > through {
            // A folded background tool may outlive the selected assistant reply.
            if row.seq_start > through || item["type"] != "tool_call" {
                continue;
            }
            item["status"] = Value::String("running".into());
            item["error"] = Value::Null;
        }
        count += 1; // Upstream counts selected rows before filtering out reasoning etc.
        if item["type"] != "provider_switch" {
            append_labeled(&mut entries, item);
        }
    }
    Ok((entries, count))
}

/// The messages, tool calls and provider switches of a conversation, as another agent reads it.
pub(super) fn append_labeled(entries: &mut Vec<String>, item: &Value) {
    let field = |key: &str| item[key].as_str().unwrap_or_default();
    let text = trim_javascript_whitespace(field("text"));
    match field("type") {
        "user_message" => entries.push(format!("[User] {text}")),
        "assistant_message" if !text.is_empty() => entries.push(format!("[Assistant] {text}")),
        "tool_call" => tools::append(entries, item),
        "provider_switch" => entries.push(switched(item)),
        _ => {}
    }
}

fn switched(item: &Value) -> String {
    let field = |key: &str| item[key].as_str().unwrap_or_default();
    format!(
        "[Switched provider: {} -> {}]",
        field("fromProvider"),
        field("toProvider")
    )
}

fn attachment(entries: &[String], title: Option<&str>, cwd: &str) -> TextAttachment {
    let mut text =
        String::from("<chat-history-summary>\nChat history from a previous Paseo agent.\n");
    for (label, value) in [("Source agent", title), ("Source directory", Some(cwd))] {
        if let Some(value) = value
            .map(trim_javascript_whitespace)
            .filter(|s| !s.is_empty())
        {
            text.push_str(&format!("{label}: {}\n", utf16_prefix(value, 1000)));
        }
    }
    text.push('\n');
    let end = "\n</chat-history-summary>";
    let budget = MAX_CONTEXT - text.encode_utf16().count() - end.len();
    if entries.is_empty() {
        text.push_str("No chat history to display.");
    } else {
        text.push_str(&fit_entries(entries, budget));
    }
    text.push_str(end);
    TextAttachment {
        mime_type: TextMime,
        context_kind: Some(ChatHistoryContextKind),
        title: OptionalNullable::Value("Chat history".into()),
        text,
        external_resource: None,
    }
}

fn fit_entries(entries: &[String], budget: usize) -> String {
    // JavaScript measures the budget in UTF-16 code units. Avoid splitting a scalar
    // when a slice would otherwise leave a lone surrogate in the attachment.
    let mut used = 0;
    let mut start = entries.len();
    for (index, entry) in entries.iter().enumerate().rev() {
        used += entry.encode_utf16().count() + usize::from(index + 1 < entries.len());
        if used <= budget - OMITTED.len() {
            start = index;
        } else if used > budget {
            if start < entries.len() {
                return format!("{OMITTED}{}", entries[start..].join("\n"));
            }
            let latest = truncate_middle(&entries[entries.len() - 1], budget - OMITTED.len());
            return format!("{OMITTED}{latest}");
        }
    }
    entries.join("\n")
}

/// The start and the end of `text`, in `budget` UTF-16 code units together with the marker
/// between them.
pub(super) fn truncate_middle(text: &str, budget: usize) -> String {
    let available = budget.saturating_sub(TRUNCATED.len());
    let head = utf16_prefix(text, available.div_ceil(2));
    let mut tail = text.len();
    let mut remaining = available / 2;
    for ch in text.chars().rev() {
        if ch.len_utf16() > remaining {
            break;
        }
        remaining -= ch.len_utf16();
        tail -= ch.len_utf8();
    }
    format!("{head}{TRUNCATED}{}", &text[tail..])
}

impl AgentService {
    pub(crate) async fn activity_for_tool(
        &self,
        id: &str,
        limit: usize,
    ) -> Result<(usize, String), String> {
        let scope = TimelineScope::root(id);
        with_agent_database(self.inner.paseo_home.clone(), move |database| {
            let rows = history::fetch_page(
                database,
                &scope,
                &TimelineFetchOptions {
                    limit: Some(0),
                    ..Default::default()
                },
            )?
            .map(|page| page.rows)
            .unwrap_or_default();
            let items = rows.iter().map(|row| row.row.item.clone()).collect();
            Ok(summarize_activity(items, limit))
        })
        .await
    }
}

/// The number of timeline items, and the last `limit` of them (0 for all) as text.
pub(crate) fn summarize_activity(mut items: Vec<Value>, limit: usize) -> (usize, String) {
    let count = items.len();
    let noun = if count == 1 { "activity" } else { "activities" };
    let header = if limit > 0 && count > limit {
        items.drain(..count - limit);
        format!("Showing {limit} of {count} {noun} (limited to {limit})")
    } else {
        format!("Showing all {count} {noun}")
    };
    let mut entries = Vec::new();
    for item in &items {
        append_activity(&mut entries, item);
    }
    if entries.is_empty() {
        entries.push("No activity to display.".into());
    }
    (count, format!("{header}\n\n{}", entries.join("\n")))
}

fn append_activity(entries: &mut Vec<String>, item: &Value) {
    let field = |key: &str| item[key].as_str().unwrap_or_default();
    let text = trim_javascript_whitespace(field("text"));
    match field("type") {
        "user_message" => entries.push(format!("[User] {text}")),
        "assistant_message" if !text.is_empty() => entries.push(text.to_owned()),
        "reasoning" if !text.is_empty() => entries.push(format!("[Thought] {text}")),
        "error" => entries.push(format!("[Error] {}", field("message"))),
        "compaction" if item["status"] == "completed" => entries.push("[Compacted]".into()),
        "provider_switch" => entries.push(switched(item)),
        "todo" => {
            entries.push("[Tasks]".into());
            for task in item["items"].as_array().into_iter().flatten() {
                let check = if task["completed"] == true { "x" } else { " " };
                entries.push(format!(
                    "- [{check}] {}",
                    task["text"].as_str().unwrap_or_default()
                ));
            }
        }
        "tool_call" => {
            let index = entries.len();
            tools::append(entries, item);
            let name = field("name");
            if item["agentMessage"].is_null()
                && item["detail"]["type"] == "unknown"
                && (!item["mcp"].is_null()
                    || name.contains([':', '.', '/'])
                    || name.contains("__")
                    || name.eq_ignore_ascii_case("speak"))
                && let Some(input) = item["detail"].get("input")
                && let Some(line) = entries.get_mut(index)
                && let Some(end) = line.find(']')
            {
                let json = input.to_string();
                let prefix = utf16_prefix(&json, 400);
                line.truncate(end + 1);
                line.push(' ');
                line.push_str(prefix);
                if prefix.len() < json.len() {
                    line.push_str("...");
                }
            }
        }
        _ => {}
    }
}

#[test]
fn activity_includes_failure_and_completed_compaction() {
    use serde_json::json;
    let mut entries = Vec::new();
    for item in [
        json!({"type":"error","message":"worker failed"}),
        json!({"type":"todo","items":[{"completed":true,"text":"read"}]}),
        json!({"type":"compaction","status":"started"}),
        json!({"type":"compaction","status":"completed"}),
    ] {
        append_activity(&mut entries, &item);
    }
    assert_eq!(
        entries,
        [
            "[Error] worker failed",
            "[Tasks]",
            "- [x] read",
            "[Compacted]"
        ]
    );
}

#[cfg(test)]
#[tokio::test]
async fn activity_counts_folded_rows_before_limiting_display() {
    let home = tempfile::tempdir().unwrap();
    let inner = super::tests::test_inner(home.path(), super::default_agent_resumer());
    for (turn, text) in [("one", "first"), ("two", "second"), ("two", " reply")] {
        super::persist_timeline_event(
            inner.clone(),
            "worker",
            "claude",
            &paseo_protocol::AgentTimelineItem::AssistantMessage {
                text: text.into(),
                message_id: Some(turn.into()),
            },
            Some(turn),
            None,
            None,
        )
        .await
        .unwrap();
    }
    let (count, content) = AgentService { inner }
        .activity_for_tool("worker", 1)
        .await
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(
        content,
        "Showing 1 of 2 activities (limited to 1)\n\nsecond reply"
    );
}
