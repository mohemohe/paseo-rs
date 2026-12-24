//! Replay workflow summaries only when the parent transcript proves the run's identity.
use std::collections::{BTreeMap, HashMap, HashSet};

use paseo_protocol::{ProviderSubagentState, ProviderSubagentStatus};

use super::*;

pub(super) fn replay(
    root: &[Value],
    runs: &BTreeMap<String, Vec<Value>>,
    summaries: &BTreeMap<String, Value>,
    session_id: &str,
    images: Option<&crate::ProviderImageStore>,
    out: &mut Vec<ChildHistoryEntry>,
) {
    if summaries.is_empty() {
        return;
    }
    let links = workflow_links(root);
    for (run, summary) in summaries {
        let Some(id) = links.get(run) else {
            continue;
        };
        let started = summary["startTime"]
            .as_f64()
            .filter(|ms| ms.abs() <= 8.64e15)
            .map(|ms| epoch_ms(ms as i64));
        let finished = trimmed(&summary["timestamp"]);
        let mut state = ProviderSubagentState {
            id: id.clone(),
            parent_subagent_id: None,
            title: Some("Workflow".into()),
            description: trimmed(&summary["summary"]).or_else(|| trimmed(&summary["workflowName"])),
            status: ProviderSubagentStatus::Running,
            tool_call_id: Some(id.clone()),
            subtitle: None,
            cwd: None,
        };
        let upsert = |subagent, timestamp| ChildHistoryEntry {
            timestamp,
            event: AgentStreamEvent::ProviderSubagentUpserted {
                provider: "claude".into(),
                subagent,
            },
        };
        let timeline = |item, timestamp| ChildHistoryEntry {
            timestamp,
            event: AgentStreamEvent::ProviderSubagentTimeline {
                provider: "claude".into(),
                subagent_id: id.clone(),
                item,
            },
        };
        out.push(upsert(state.clone(), started.clone()));
        if let Some(text) = state.description.clone() {
            out.push(timeline(
                AgentTimelineItem::UserMessage {
                    text,
                    message_id: None,
                    client_message_id: None,
                    images: None,
                    author: None,
                },
                started,
            ));
        }

        let mut result = result_text(&summary["result"]);
        if let Some(rows) = runs.get(run) {
            for row in translate(rows.iter().cloned(), session_id, images) {
                if let AgentTimelineItem::AssistantMessage { text, .. } = &row.item
                    && result.as_deref() == Some(text.trim())
                {
                    result = None;
                }
                out.push(timeline(row.item, row.timestamp));
            }
        }
        if let Some(text) = result {
            out.push(timeline(
                AgentTimelineItem::AssistantMessage {
                    text,
                    message_id: None,
                },
                finished.clone(),
            ));
        }

        state.subtitle = subtitle(
            state.title.as_deref(),
            summary["defaultModel"].as_str(),
            None,
            summary["totalTokens"].as_u64(),
        );
        out.push(upsert(state.clone(), finished.clone()));
        // No provider remains to update a nonterminal workflow after replay.
        state.status = match trimmed(&summary["status"])
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("completed") => ProviderSubagentStatus::Completed,
            Some("canceled" | "cancelled" | "killed" | "stopped") => {
                ProviderSubagentStatus::Canceled
            }
            _ => ProviderSubagentStatus::Failed,
        };
        out.push(upsert(state, finished));
    }
}

fn workflow_links(root: &[Value]) -> HashMap<String, String> {
    let mut calls = HashSet::new();
    let mut results = Vec::new();
    for row in root {
        let Some(blocks) = row["message"]["content"].as_array() else {
            continue;
        };
        for block in blocks {
            if block["type"] == "tool_use"
                && block["name"] == "Workflow"
                && let Some(id) = trimmed(&block["id"])
            {
                calls.insert(id);
            } else if block["type"] == "tool_result"
                && let Some(id) = trimmed(&block["tool_use_id"])
                && let Some(run) = run_id(&block["content"])
            {
                results.push((run, id));
            }
        }
    }
    // Results can precede declarations. The last valid result for each run wins.
    results
        .into_iter()
        .filter(|(_, id)| calls.contains(id))
        .collect()
}

fn run_id(content: &Value) -> Option<String> {
    let joined;
    let text = if let Some(text) = content.as_str() {
        text
    } else {
        joined = content
            .as_array()?
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        &joined
    };
    text.match_indices("Run ID:").find_map(|(offset, prefix)| {
        if offset != 0 && !text[..offset].ends_with('\n') {
            return None;
        }
        let suffix = text[offset + prefix.len()..]
            .trim_start()
            .strip_prefix("wf_")?;
        let len = suffix
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
            .count();
        (len > 0).then(|| format!("wf_{}", &suffix[..len]))
    })
}

fn result_text(mut value: &Value) -> Option<String> {
    for _ in 0..8 {
        let Some(object) = value.as_object().filter(|object| object.len() == 1) else {
            break;
        };
        value = object.values().next()?;
    }
    let text = match value {
        Value::Null => return None,
        Value::String(_) => trimmed(value)?,
        Value::Bool(_) | Value::Number(_) => value.to_string(),
        _ => format!("```json\n{value:#}\n```"),
    };
    // Claude's formatter counts JavaScript string units.
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > 100_000 {
            return Some(format!("{}\n\n…", &text[..index]));
        }
    }
    Some(text)
}

// UTC civil-date conversion as in rewind::timestamp, with signed Unix milliseconds.
pub(super) fn epoch_ms(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let d = days.rem_euclid(146_097);
    let y = (d - d / 1_460 + d / 36_524 - d / 146_096) / 365;
    let day_of_year = d - (365 * y + y / 4 - y / 100);
    let m = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * m + 2) / 5 + 1;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = y + era * 400 + i64::from(month <= 2);
    let time = seconds.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        time / 3600,
        time / 60 % 60,
        time % 60,
        ms.rem_euclid(1000)
    )
}

// Compare instants while keeping the original timestamp on the wire. Lexical
// order is wrong when files use different UTC offsets or fractional precision.
pub(super) fn sort_time(time: &str) -> Option<i64> {
    let (date, clock) = time.split_once('T')?;
    let mut date = date.split('-');
    let year = date.next()?.parse::<u16>().ok()? as i64;
    let month = date.next()?.parse::<u8>().ok()? as i64;
    let day = date.next()?.parse::<u8>().ok()? as i64;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset) = if let Some(utc) = clock.strip_suffix('Z') {
        (utc, 0)
    } else {
        let (clock, zone) = clock.split_at(clock.find(['+', '-'])?);
        let zone = zone.replace(':', "");
        let hours = zone.get(1..3)?.parse::<u8>().ok()? as i64;
        let minutes = zone.get(3..5)?.parse::<u8>().ok()? as i64;
        (
            clock,
            (hours * 60 + minutes) * if zone.starts_with('-') { -1 } else { 1 },
        )
    };
    let mut clock = clock.split(':');
    let hour = clock.next()?.parse::<u8>().ok()? as i64;
    let minute = clock.next()?.parse::<u8>().ok()? as i64;
    let seconds = clock.next().unwrap_or("0").parse::<f64>().ok()?;
    if hour > 23 || minute > 59 || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    // March-based civil day count, inverse of epoch_ms (the epoch is irrelevant here).
    let y = year - i64::from(month <= 2);
    let m = if month <= 2 { month + 9 } else { month - 3 };
    let days =
        y * 365 + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day;
    Some(((days * 24 + hour) * 60 + minute - offset) * 60_000 + (seconds * 1000.).round() as i64)
}
