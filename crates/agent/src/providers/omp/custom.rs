//! The messages that OMP and its extensions add to a session (upstream `omp/custom-message.ts`,
//! `omp/advisor-message.ts` and `omp/system-notice.ts`).

use paseo_protocol::{AgentTimelineItem, NotificationLevel, ToolCallDetail, ToolCallStatus};
use serde_json::Value;

use super::super::common::tool_call_item;
use super::super::import::user_message;
use super::super::stream::{content_text, custom_message};

/// The row of a message of the role `custom`, or `None` when OMP hides it. The text of a skill
/// shows as the prompt that asked for it. `call_id` names the row unless the message has an id.
pub(in super::super) fn read(message: &Value, call_id: String) -> Option<AgentTimelineItem> {
    let text = content_text(&message["content"], "\n\n");
    if message["display"] == false || text.is_empty() {
        return None;
    }
    let details = &message["details"];
    match message["customType"].as_str() {
        Some("skill-prompt") if message["attribution"] == "user" => {
            let name = details["name"].as_str().filter(|name| !name.is_empty());
            if let Some(name) = name {
                let args = details["args"].as_str().unwrap_or_default();
                let prompt = format!("/skill:{name} {}", args.trim());
                return Some(user_message(prompt.trim_end().to_owned(), None));
            }
        }
        Some("advisor") => return Some(advice(message, text, call_id)),
        _ => {}
    }
    notice(&text).or_else(|| Some(custom_message(message, text, call_id)))
}

fn advice(message: &Value, text: String, call_id: String) -> AgentTimelineItem {
    let trimmed = |value: &Value| {
        let text = value.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let mut blockers = 0;
    let notes = message["details"]["notes"].as_array().into_iter().flatten();
    let notes: Vec<String> = notes
        .filter_map(|note| {
            let text = trimmed(&note["note"])?;
            let severity = trimmed(&note["severity"])
                .filter(|own| matches!(own.as_str(), "nit" | "concern" | "blocker"));
            blockers += usize::from(severity.as_deref() == Some("blocker"));
            let marks = [severity, trimmed(&note["advisor"])];
            let marks = marks.into_iter().flatten().map(|mark| format!("[{mark}] "));
            Some(marks.collect::<String>() + &text)
        })
        .collect();
    let count = |count: usize, name: &str| {
        let plural = if count == 1 { "" } else { "s" };
        format!(" · {count} {name}{plural}")
    };
    let mut label = "Advisor".to_owned();
    if !notes.is_empty() {
        label.push_str(&count(notes.len(), "note"));
    }
    if blockers > 0 {
        label.push_str(&count(blockers, "blocker"));
    }
    let detail = ToolCallDetail::PlainText {
        label: Some(label),
        text: Some(if notes.is_empty() {
            text
        } else {
            notes.join("\n\n")
        }),
        icon: Some("brain".to_owned()),
    };
    let id = trimmed(&message["id"]).map_or(call_id, |id| format!("omp-advisor:{id}"));
    let status = ToolCallStatus::Completed;
    tool_call_item(id, "advisor".to_owned(), status, detail, None)
}

/// Tells how a background job ended, or the first line of another notice.
fn notice(text: &str) -> Option<AgentTimelineItem> {
    let body = text.trim_start().strip_prefix("<system-notice>")?;
    let body = body.split("</system-notice>").next().unwrap_or(body);
    let job = body
        .split_once("<task-result")
        .and_then(|(_, rest)| rest.split('>').next());
    let status = job.and_then(|job| attribute(job, "status"));
    let level = match status.map(str::to_lowercase).as_deref() {
        Some("failed" | "error") => NotificationLevel::Error,
        Some("canceled" | "cancelled" | "stopped") => NotificationLevel::Warning,
        _ => NotificationLevel::Info,
    };
    let message = match job.and_then(|job| attribute(job, "id")) {
        Some(id) => format!("Background job {id} {}", status.unwrap_or("completed")),
        None => body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('<'))
            .unwrap_or("System notice")
            .to_owned(),
    };
    Some(AgentTimelineItem::Notification { level, message })
}

/// OMP writes straight quotes, but copied transcripts can have curly ones.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let quotes: &[char] = &['"', '\'', '“', '”', '‘', '’'];
    let mut rest = tag;
    loop {
        let (key, after) = rest.split_once('=')?;
        let value = after.strip_prefix(quotes)?;
        let end = value.find(quotes)?;
        if key.trim() == name {
            return Some(value[..end].trim()).filter(|value| !value.is_empty());
        }
        rest = value[end..].trim_start_matches(quotes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(message: Value) -> AgentTimelineItem {
        read(&message, "row".to_owned()).unwrap()
    }

    #[test]
    fn each_kind_of_message_has_its_own_row() {
        let notes = json!({"notes": [
            {"note": " Check it ", "severity": "blocker", "advisor": "Ann"}, {"note": "Fine", "severity": "x"}]});
        let advisor =
            row(json!({"customType": "advisor", "id": "7", "content": "raw", "details": notes}));
        let AgentTimelineItem::ToolCall {
            call_id, detail, ..
        } = advisor
        else {
            panic!("{advisor:?}");
        };
        assert_eq!(call_id, "omp-advisor:7");
        assert_eq!(
            detail,
            ToolCallDetail::PlainText {
                label: Some("Advisor · 2 notes · 1 blocker".into()),
                text: Some("[blocker] [Ann] Check it\n\nFine".into()),
                icon: Some("brain".into()),
            }
        );

        let notified = |text: &str| row(json!({"customType": "x", "content": text}));
        let shown = |level, message: &str| AgentTimelineItem::Notification {
            level,
            message: message.to_owned(),
        };
        assert_eq!(
            notified(
                "<system-notice>\n<task-result id=\"job-1\" agent=\"\" status=\"failed\">\nx</task-result></system-notice>"
            ),
            shown(NotificationLevel::Error, "Background job job-1 failed")
        );
        assert_eq!(
            notified("<system-notice>\n<b>\n Low on disk\n</system-notice> tail"),
            shown(NotificationLevel::Info, "Low on disk")
        );
        assert!(matches!(
            notified("plain"),
            AgentTimelineItem::ToolCall { .. }
        ));

        let skill = json!({"customType": "skill-prompt", "attribution": "user", "content": "long",
            "details": {"name": "docs", "args": " now "}});
        assert_eq!(row(skill), user_message("/skill:docs now".into(), None));
        let hidden = json!({"display": false, "content": "x"});
        assert!(read(&hidden, String::new()).is_none());
    }
}
