//! Whole-turn reconciliation with a provider's persisted conversation.
use crate::timeline::{ProjectedTimelineRow, TimelineEntry};

#[derive(Debug, PartialEq, Eq)]
pub enum ProviderHistoryPlan {
    Unchanged,
    Append { from: usize },
    Diverged,
}

/// Pass active prompt rows from the backend. Each row already carries its own
/// prompt metadata, so there is no separate seqStart join. Output differences
/// within acknowledged turns never justify changing the local timeline.
pub fn plan_provider_history(
    rows: &[ProjectedTimelineRow],
    entries: &[TimelineEntry],
    segment_start: i64,
) -> ProviderHistoryPlan {
    use ProviderHistoryPlan::*;
    let mut owned = Vec::new();
    let mut undelivered = false;
    for row in rows {
        if segment_start > 0 && row.seq_start <= segment_start {
            continue;
        }
        let row = &row.row;
        let item = &row.item;
        if item["type"] != "user_message" {
            continue;
        }
        undelivered = item["clientMessageId"].is_string()
            && row.provider_message_id.as_deref().is_none_or(str::is_empty);
        if !undelivered {
            let Some(id) = row
                .provider_message_id
                .as_deref()
                .or_else(|| item["messageId"].as_str())
            else {
                return Diverged;
            };
            owned.push((
                id,
                row.provider_prompt_text
                    .as_deref()
                    .or_else(|| item["text"].as_str()),
            ));
        }
    }

    let mut previous = None;
    let mut matched = 0;
    let mut extra = None;
    for (index, entry) in entries.iter().enumerate() {
        let item = &entry.item;
        if item["type"] != "user_message" {
            continue;
        }
        let Some(id) = entry
            .provider_message_id
            .as_deref()
            .or_else(|| item["messageId"].as_str())
        else {
            return Diverged;
        };
        let client = item["clientMessageId"].as_str();
        let text = item["text"].as_str();
        // A bundled submission can share an id across distinct clients.
        if let Some((last_id, last_client, last_text)) = previous
            && (id, client) == (last_id, last_client)
        {
            if text != last_text {
                return Diverged;
            }
            continue;
        }
        previous = Some((id, client, text));
        if let Some(prompt) = owned.get(matched) {
            // Claude journals a queue batch as one message without client IDs.
            // A replay that preserves client IDs still matches row by row.
            if client.is_none() && prompt.0 == id {
                let batch = &owned[matched..];
                let count = batch.iter().take_while(|p| p.0 == id).count();
                if count > 1 {
                    let Some(mut parts) = batch[..count]
                        .iter()
                        .map(|p| p.1)
                        .collect::<Option<Vec<_>>>()
                    else {
                        return Diverged;
                    };
                    // Image-only rows contribute no text block to Claude.
                    parts.retain(|part| !part.is_empty());
                    if text != Some(parts.join("\n\n").as_str()) {
                        return Diverged;
                    }
                    matched += count;
                    continue;
                }
            }
            if *prompt != (id, text) {
                return Diverged;
            }
            matched += 1;
        } else {
            // Keep validating the suffix, but append the original, unfiltered slice.
            extra.get_or_insert(index);
        }
    }
    if matched < owned.len() || (undelivered && extra.is_some()) {
        Diverged
    } else if let Some(from) = extra {
        Append { from }
    } else {
        Unchanged
    }
}
