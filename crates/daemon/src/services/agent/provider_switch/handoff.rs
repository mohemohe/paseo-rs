//! What a new provider reads about the conversation before it (upstream
//! `agent/provider-switch/handoff-context.ts`).
use super::super::{fork_context, trim_javascript_whitespace, utf16_prefix};
use paseo_core::timeline::ProjectedTimelineRow;
use paseo_protocol::ProviderSwitchContext;

pub(super) const TAIL_LIMIT: usize = 80;
const BUDGET: usize = 100_000;
const OMITTED: &str = "[Earlier chat history omitted]\n";

pub(super) struct Source<'a> {
    pub(super) from: &'a str,
    pub(super) to: &'a str,
    pub(super) title: Option<&'a str>,
    pub(super) cwd: &'a str,
}

/// The text to send ahead of the first prompt, when there is any history, and its summary.
pub(super) fn build(
    rows: &[ProjectedTimelineRow],
    has_older: bool,
    source: &Source<'_>,
) -> (Option<String>, ProviderSwitchContext) {
    let has_older = has_older || rows.len() > TAIL_LIMIT;
    let mut entries = Vec::new();
    for row in &rows[rows.len().saturating_sub(TAIL_LIMIT)..] {
        fork_context::append_labeled(&mut entries, &row.row.item);
    }
    let mut summary = ProviderSwitchContext {
        included_items: 0,
        truncated: false,
        char_count: 0,
        budget_chars: BUDGET as u64,
        omitted_reasons: None,
    };
    if entries.is_empty() && !has_older {
        return (None, summary);
    }
    let budget = BUDGET.saturating_sub(units(&wrap("", source)));
    let (body, included, cut) = if entries.is_empty() {
        (OMITTED.trim_end().to_owned(), 0, false)
    } else {
        fit(&entries, budget, has_older)
    };
    let text = wrap(&body, source);
    let reasons: Vec<_> = [(has_older, "tail_window_limit"), (cut, "char_budget")]
        .into_iter()
        .filter(|(applies, _)| *applies)
        .map(|(_, reason)| reason.to_owned())
        .collect();
    summary.included_items = included as u64;
    summary.char_count = units(&text) as u64;
    summary.truncated = !reasons.is_empty();
    summary.omitted_reasons = (!reasons.is_empty()).then_some(reasons);
    (Some(text), summary)
}

/// JavaScript's string length, which upstream counts the budget in.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn wrap(body: &str, source: &Source<'_>) -> String {
    let mut text = format!(
        "<chat-history-summary>\nChat history from this Paseo conversation before switching from {} to {}.\n",
        source.from, source.to
    );
    for (label, value) in [
        ("Conversation", source.title),
        ("Directory", Some(source.cwd)),
    ] {
        if let Some(value) = value
            .map(trim_javascript_whitespace)
            .filter(|value| !value.is_empty())
        {
            text.push_str(&format!("{label}: {}\n", utf16_prefix(value, 1000)));
        }
    }
    format!("{text}\n{body}\n</chat-history-summary>")
}

/// The newest entries that fit, how many they are, and whether the budget left any out.
fn fit(entries: &[String], budget: usize, has_older: bool) -> (String, usize, bool) {
    let prefix = if has_older { OMITTED } else { "" };
    let all = entries.join("\n");
    if prefix.len() + units(&all) <= budget {
        return (format!("{prefix}{all}"), entries.len(), false);
    }
    let mut remaining = budget.saturating_sub(OMITTED.len());
    let mut start = entries.len();
    while start > 0 {
        let size = units(&entries[start - 1]) + usize::from(start < entries.len());
        if size > remaining {
            break;
        }
        remaining -= size;
        start -= 1;
    }
    if start == entries.len() {
        let latest = fork_context::truncate_middle(&entries[start - 1], remaining);
        return (format!("{OMITTED}{latest}"), 1, true);
    }
    (
        format!("{OMITTED}{}", entries[start..].join("\n")),
        entries.len() - start,
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: Source<'static> = Source {
        from: "claude",
        to: "codex",
        title: Some("  Fix the tests "),
        cwd: "/repo",
    };

    #[test]
    fn keeps_the_newest_entries_within_the_budget() {
        let entries = ["a".repeat(40), "b".repeat(40), "c".repeat(40)];
        assert_eq!(
            fit(&entries, 200, false),
            (entries.join("\n"), 3, false),
            "everything fits"
        );
        let (text, included, cut) = fit(&entries, OMITTED.len() + 81, false);
        assert_eq!((included, cut), (2, true));
        assert_eq!(text, format!("{OMITTED}{}\n{}", entries[1], entries[2]));
        let (text, included, cut) = fit(&entries, OMITTED.len() + 39, false);
        assert_eq!((included, cut), (1, true));
        assert_eq!(units(&text), OMITTED.len() + 39);
        assert!(text.contains("\n[Message truncated]\n"), "{text}");
    }

    #[test]
    fn an_empty_history_sends_nothing() {
        let (text, summary) = build(&[], false, &SOURCE);
        assert_eq!(text, None);
        assert_eq!((summary.included_items, summary.char_count), (0, 0));
        let (text, summary) = build(&[], true, &SOURCE);
        assert_eq!(
            text.unwrap(),
            "<chat-history-summary>\nChat history from this Paseo conversation before switching from claude to codex.\nConversation: Fix the tests\nDirectory: /repo\n\n[Earlier chat history omitted]\n</chat-history-summary>"
        );
        assert_eq!(
            summary.omitted_reasons,
            Some(vec!["tail_window_limit".to_owned()])
        );
    }
}
