//! Full-history conversation search and the user prompt index (Paseo v0.20.3).

use paseo_core::timeline::{
    ProjectedTimelineRow, SqliteTimelineBackend, TimelineScope, create_sqlite_timeline_backend,
};
use paseo_protocol::{
    AgentTimelineListPromptsRequestPayload, AgentTimelineListPromptsResponsePayload,
    AgentTimelinePrompt, AgentTimelineSearchLocation, AgentTimelineSearchRequestPayload,
    AgentTimelineSearchResponsePayload, AgentTimelineSearchRole, RequiredNullable,
    SessionOutboundMessage,
};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use regex::Regex;

use super::{
    AgentService,
    history::{history_head, wire_epoch},
    with_agent_database,
};
use crate::router::SessionContext;

const PAGE_SIZE: usize = 200;

impl AgentService {
    pub(super) async fn handle_search_timeline(
        &self,
        ctx: &SessionContext,
        request: AgentTimelineSearchRequestPayload,
    ) {
        let result = self
            .read_timeline_index(ctx, &request.agent_id, move |backend, scope| {
                let Some(pattern) = search_pattern(&request.query)? else {
                    return Ok((Vec::new(), None));
                };
                let rows = backend
                    .read_rows(scope)
                    .map_err(|error| error.to_string())?;
                Ok(search(&rows, &pattern, request.cursor.unwrap_or(0)))
            })
            .await;
        let (epoch, locations, next_cursor, error) = match result {
            Ok((epoch, (locations, next))) => (epoch, locations, next, None),
            Err(error) => (String::new(), Vec::new(), None, Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::AgentTimelineSearchResponse {
            payload: Box::new(AgentTimelineSearchResponsePayload {
                request_id: request.request_id,
                agent_id: request.agent_id,
                epoch,
                locations,
                next_cursor: next_cursor.into(),
                error: error.into(),
            }),
        })
        .await;
    }

    pub(super) async fn handle_list_timeline_prompts(
        &self,
        ctx: &SessionContext,
        request: AgentTimelineListPromptsRequestPayload,
    ) {
        let result = self
            .read_timeline_index(ctx, &request.agent_id, |backend, scope| {
                let rows = backend
                    .prompt_rows(scope)
                    .map_err(|error| error.to_string())?;
                Ok(rows
                    .iter()
                    .filter_map(|entry| {
                        Some(AgentTimelinePrompt {
                            seq: u64::try_from(entry.row.seq).ok()?,
                            timestamp: entry.row.timestamp.clone(),
                            preview: prompt_preview(entry.row.item.get("text")?.as_str()?),
                            turn_id: entry.row.turn_id.clone(),
                        })
                    })
                    .collect::<Vec<_>>())
            })
            .await;
        let (epoch, prompts, error) = match result {
            Ok((epoch, prompts)) => (epoch, prompts, RequiredNullable::null()),
            Err(error) => (String::new(), Vec::new(), RequiredNullable::value(error)),
        };
        ctx.send_session(SessionOutboundMessage::AgentTimelineListPromptsResponse {
            payload: Box::new(AgentTimelineListPromptsResponsePayload {
                request_id: request.request_id,
                agent_id: request.agent_id,
                epoch,
                prompts,
                error,
            }),
        })
        .await;
    }

    // Scan in the SQLite worker so parsing Markdown doesn't stall the async runtime.
    // Appends are safe, but a rewind or replacement invalidates the locations.
    async fn read_timeline_index<T: Default + Send + 'static>(
        &self,
        ctx: &SessionContext,
        agent_id: &str,
        read: impl FnOnce(&SqliteTimelineBackend<'_>, &TimelineScope) -> Result<T, String>
        + Send
        + 'static,
    ) -> Result<(String, T), String> {
        let record = self.history_record(agent_id).await?;
        let scope = TimelineScope::root(record.id);
        let rewinds = ctx.applies_timeline_rewinds();
        with_agent_database(self.inner.paseo_home.clone(), move |database| {
            let backend = create_sqlite_timeline_backend(database);
            let revision = || {
                history_head(&backend, &scope)
                    .map(|head| head.map(|head| (head.epoch, head.retirement_count)))
            };
            let Some(before) = revision()? else {
                return Ok((String::new(), T::default()));
            };
            let result = read(&backend, &scope);
            if revision()?.as_ref() != Some(&before) {
                return Err("History changed; search again".to_owned());
            }
            Ok((wire_epoch(&before.0, before.1, rewinds), result?))
        })
        .await
    }
}

fn search_pattern(query: &str) -> Result<Option<Regex>, String> {
    let source = query
        .split_whitespace()
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(r"\s+");
    if source.is_empty() {
        return Ok(None);
    }
    Regex::new(&format!("(?i){source}"))
        .map(Some)
        .map_err(|error| error.to_string())
}

fn search(
    rows: &[ProjectedTimelineRow],
    pattern: &Regex,
    cursor: u64,
) -> (Vec<AgentTimelineSearchLocation>, Option<u64>) {
    let mut locations = Vec::<AgentTimelineSearchLocation>::new();
    for entry in rows {
        let Ok(seq) = u64::try_from(entry.seq_end) else {
            continue;
        };
        if seq <= cursor {
            continue;
        }
        let item = &entry.row.item;
        let Some(text) = item.get("text").and_then(|text| text.as_str()) else {
            continue;
        };
        let (role, count) = match item.get("type").and_then(|kind| kind.as_str()) {
            Some("user_message") => (
                AgentTimelineSearchRole::User,
                pattern.find_iter(&text.replace('\r', "")).count(),
            ),
            Some("assistant_message") => (
                AgentTimelineSearchRole::Assistant,
                markdown_matches(&text.replace('\r', ""), pattern),
            ),
            _ => continue,
        };
        if count == 0 {
            continue;
        }
        if locations.len() == PAGE_SIZE {
            let next = locations.last().map(|location| location.seq);
            return (locations, next);
        }
        locations.push(AgentTimelineSearchLocation {
            seq,
            role,
            count: Some(count as u64),
        });
    }
    (locations, None)
}

fn markdown_matches(text: &str, pattern: &Regex) -> usize {
    let mut block = String::new();
    let mut count = 0;
    let mut image_depth = 0;
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    // Escape HTML block openers so their contents still receive inline Markdown
    // parsing. The parser identifies blocks outside code spans and fences.
    let mut escaped = String::new();
    let mut start = 0;
    if text.contains('<') {
        for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
            if matches!(event, Event::Html(_))
                && let Some(offset) = text[range.clone()].find('<')
                && text[range.start..range.start + offset].trim().is_empty()
            {
                let pos = range.start + offset;
                escaped.push_str(&text[start..pos]);
                escaped.push('\\');
                start = pos;
            }
        }
    }
    let source = if escaped.is_empty() {
        text
    } else {
        escaped.push_str(&text[start..]);
        &escaped
    };
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(Tag::Image { .. }) => image_depth += 1,
            Event::End(TagEnd::Image) => image_depth -= 1,
            _ if image_depth != 0 => continue,
            // Upstream disables HTML, leaving tags visible as literal text.
            Event::Text(value)
            | Event::Code(value)
            | Event::InlineHtml(value)
            | Event::Html(value) => block.push_str(&value),
            Event::SoftBreak | Event::HardBreak => block.push('\n'),
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Link { .. } | Tag::Strikethrough)
            | Event::End(
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Link | TagEnd::Strikethrough,
            ) => {}
            // Tight list items may lack paragraph tags. Flush on every block boundary.
            _ if !block.is_empty() => {
                count += pattern.find_iter(&block).count();
                block.clear();
            }
            _ => {}
        }
    }
    count + pattern.find_iter(&block).count()
}

fn prompt_preview(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // Upstream's String.length and slice use UTF-16 code units.
    if collapsed.encode_utf16().count() <= 120 {
        return collapsed;
    }
    let mut preview =
        String::from_utf16_lossy(&collapsed.encode_utf16().take(119).collect::<Vec<_>>());
    preview.push('…');
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_search_counts_rendered_blocks_separately() {
        let matches =
            |text| markdown_matches(text, &search_pattern("  héLLo   a+b ").unwrap().unwrap());
        assert_eq!(matches("**HÉLLO**\n`a+b` and [héllo a+b](hidden)"), 2);
        assert_eq!(matches("héllo\n\na+b\n\n- héllo\n- a+b"), 0);
        assert_eq!(matches("![héllo a+b](url)\n\n```\nhéllo a+b\n```"), 1);
        assert_eq!(matches("héllo aaab"), 0);
        assert!(search_pattern("  \n\t").unwrap().is_none());
    }

    #[test]
    fn html_blocks_keep_literal_tags_and_parse_markdown() {
        let text = "<div>\n**hello** world\n</div>";
        for query in ["hello world", "<div>", "</div>"] {
            assert_eq!(
                markdown_matches(text, &search_pattern(query).unwrap().unwrap()),
                1
            );
        }
    }

    #[test]
    fn prompt_preview_collapses_whitespace_and_limits_utf16_length() {
        assert_eq!(prompt_preview(" \n first\t second  "), "first second");
        assert_eq!(prompt_preview(&"a".repeat(120)), "a".repeat(120));
        let prefix = format!("{}a", "🌲".repeat(59));
        assert_eq!(prompt_preview(&format!("{prefix}bc")), format!("{prefix}…"));
    }
}
