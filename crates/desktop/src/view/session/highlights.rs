//! Find on the text that draws. Both the fallback counter and the marks use the
//! same ranges so an occurrence number always names the same visible text.

use std::ops::Range;

use paseo_protocol::AgentTimelineSearchRole;
use rune::{Color, El, TextHighlight, text};
use rune_kit::Highlight;
use rune_kit::markdown::{Dialect, Rendered};

use crate::theme::Theme;

const ACTIVE: &str = "timeline-find-active";

/// Simple, locale-independent case folding. Keep a single scalar per input
/// character, including when Unicode's full case conversion would expand it.
fn fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    if matches!(c, 'İ' | 'ı') {
        return c;
    }
    // Uppercasing first also unifies e.g. final sigma with ordinary sigma.
    let mut upper = c.to_uppercase();
    let first = upper.next().unwrap();
    let canonical = if upper.next().is_some() { c } else { first };
    canonical.to_lowercase().next().unwrap()
}

fn needle(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(fold)
        .collect()
}

/// Collapse whitespace and discard CR as the daemon does. Byte indices in the
/// normalized string can differ even for one character (e.g. K vs k).
fn ranges(body: &str, needle: &str) -> Vec<Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut folded = String::with_capacity(body.len());
    let mut offsets = Vec::with_capacity(body.len() + 1);
    for (offset, c) in body.char_indices() {
        if c == '\r' {
            continue;
        }
        if c.is_whitespace() {
            if folded.ends_with(' ') {
                continue;
            }
            folded.push(' ');
        } else {
            folded.push(fold(c));
        }
        offsets.resize(folded.len(), offset);
    }
    offsets.push(body.len());
    folded
        .match_indices(needle)
        .map(|(at, hit)| offsets[at]..offsets[at + hit.len()])
        .collect()
}

fn markdown_ranges(body: &str, needle: &str) -> Vec<Vec<Range<usize>>> {
    if needle.is_empty() {
        return Vec::new();
    }
    // Use Rune's find index with the same dialect as assistant_message. One
    // visible match may cover several disjoint source ranges across markup.
    let document = Rendered::new_with(body, Dialect::new().hard_breaks(true));
    let mut hits = Vec::new();
    for (index, block) in document.texts().enumerate() {
        for range in ranges(block, needle) {
            let source = document.source_ranges(body, index, range);
            if !source.is_empty() {
                hits.push(source);
            }
        }
    }
    hits
}

/// The light Dracula theme renders diffs as separate Markdown documents.
/// Translate the active occurrence to a (diff index, occurrence within it).
pub(super) fn diff_target(
    body: &str,
    query: &str,
    active: Option<usize>,
) -> Option<(usize, usize)> {
    use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
    let active = active?;
    let hits = markdown_ranges(body, &needle(query));
    let byte = hits.get(active)?.first()?.start;
    let diffs = Parser::new(body)
        .into_offset_iter()
        .filter_map(|(event, span)| {
            if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(lang))) = event
                && matches!(lang.split_whitespace().next(), Some("diff" | "patch"))
            {
                Some(span)
            } else {
                None
            }
        });
    let (index, span) = diffs.enumerate().find(|(_, span)| span.contains(&byte))?;
    let first = hits.partition_point(|ranges| ranges[0].start < span.start);
    Some((index, active - first))
}

pub(crate) fn count(body: &str, role: AgentTimelineSearchRole, query: &str) -> usize {
    let needle = needle(query);
    match role {
        AgentTimelineSearchRole::User => ranges(body, &needle).len(),
        AgentTimelineSearchRole::Assistant => {
            markdown_ranges(&crate::markdown_html::to_markdown(body), &needle).len()
        }
    }
}

fn background(active: bool, t: &Theme) -> Color {
    if active {
        t.status_warning
    } else {
        t.status_warning.alpha(0.72)
    }
}

pub(super) fn user(body: &str, query: &str, active: Option<usize>, t: &Theme) -> El {
    let label = text(body.to_owned());
    if query.is_empty() {
        return label;
    }
    // Paint-only highlight spans can carry a scroll key without changing line breaks.
    label.text_highlights(ranges(body, &needle(query)).into_iter().enumerate().map(
        |(index, range)| {
            let selected = active == Some(index);
            let mark = TextHighlight::new(range, background(selected, t))
                .color(t.surface0)
                .pad(0.0)
                .radius(0.0);
            if selected { mark.key(ACTIVE) } else { mark }
        },
    ))
}

pub(super) fn assistant(
    body: &str,
    query: &str,
    active: Option<usize>,
    t: &Theme,
    chips: Vec<(Range<usize>, Highlight)>,
) -> Vec<(Vec<Range<usize>>, Highlight)> {
    // Keep inline code chips underneath the marks.
    let mut marks: Vec<_> = chips
        .into_iter()
        .map(|(range, chip)| (vec![range], chip))
        .collect();
    for (index, hit) in markdown_ranges(body, &needle(query))
        .into_iter()
        .enumerate()
    {
        let selected = active == Some(index);
        let mark = Highlight::new()
            .bg(background(selected, t))
            .fg(t.surface0)
            .pad(0.0)
            .radius(0.0);
        marks.push((hit, if selected { mark.key(ACTIVE) } else { mark }));
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::AgentTimelineSearchRole::{Assistant, User};

    #[test]
    fn literal_non_overlapping_matches_keep_utf8_boundaries() {
        let text = "🌲K  \r\n\tA+B k　a+b k aaab";
        let query = "  k   a+b\t";
        let found: Vec<_> = ranges(text, &needle(query))
            .into_iter()
            .map(|r| &text[r])
            .collect();
        assert_eq!(found, ["K  \r\n\tA+B", "k　a+b"]);
        assert_eq!(count(text, User, query), 2);
        assert_eq!(count("Σςσ", User, "σσ"), 1);
        assert_eq!(count("AB\rc", User, "abc"), 1);
        assert_eq!(count(text, User, " \n\t"), 0);
    }

    #[test]
    fn markdown_matches_visible_text_within_a_single_block() {
        let source = "**HÉLLO**\n[a+b](hidden)\n\nhéllo\n\na+b\n\n~~~\nHéllo   a+b\n~~~";
        assert_eq!(count(source, Assistant, "héllo a+b"), 2);
        assert_eq!(count(source, Assistant, "hidden"), 0);
        assert_eq!(count(source, User, "hidden"), 1);
        assert_eq!(count("- hello\n- world", Assistant, "hello world"), 0);
        assert_eq!(count("hello   **world**", Assistant, "Hello world"), 1);
    }

    #[test]
    fn active_mark_is_addressable_in_each_message_kind() {
        use crate::theme;
        use rune_kit::Markdown;
        for role in [User, Assistant] {
            let mut rt = rune::Runtime::new(
                role,
                |role, _| {
                    let t = theme::theme(true);
                    let body = "hello hello";
                    match role {
                        User => user(body, "hello", Some(1), t),
                        Assistant => Markdown::new(body)
                            .highlights(assistant(body, "hello", Some(1), t, Vec::new()))
                            .render(&theme::markdown_style(t, &theme::kit(true))),
                    }
                },
                (400.0, 160.0),
                rune::Env::new(true, 1.0),
            );
            rt.frame(0.0);
            assert!(rt.find(ACTIVE).is_some(), "{role:?}");
        }
    }

    #[test]
    fn light_dracula_diff_keeps_context_ink_and_match_key() {
        use crate::{preferences::SyntaxThemeId, theme};
        use rune_kit::Markdown;

        let original = theme::appearance();
        theme::install_appearance(theme::Appearance {
            syntax_theme: SyntaxThemeId::Dracula,
            ..original
        });
        let mut rt = rune::Runtime::new(
            (),
            |_, _| {
                let t = theme::theme(false);
                let src = "hello\n\n~~~diff\n context hello\n+added\n~~~";
                let md =
                    Markdown::new(src).highlights(assistant(src, "hello", Some(1), t, Vec::new()));
                super::super::render_reply(md, t, &theme::kit(false), (src, "hello", Some(1)))
            },
            (400.0, 160.0),
            rune::Env::new(false, 1.0),
        );
        rt.set_srgb_blend(false);
        rt.frame(0.0);
        theme::install_appearance(original);
        assert!(rt.find(ACTIVE).is_some());
        let ink = rune::color::hex("#f8f8f2").unwrap();
        assert!(
            rt.instances
                .iter()
                .any(|i| i.fill == [ink.r, ink.g, ink.b, ink.a])
        );
    }
}
