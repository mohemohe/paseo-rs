//! HTML in a chat or a comment, as the Markdown that draws the same (upstream
//! `components/markdown/html.ts`).
use std::borrow::Cow;
use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

const BLOCK_TAGS: [&str; 17] = [
    "div",
    "p",
    "table",
    "tr",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "ul",
    "ol",
    "li",
    "blockquote",
    "pre",
];

/// A line break a table cell can hold.
const CELL_LINE_BREAK: &str = " \u{2028} ";

/// `source` with its tags as Markdown. Code and math keep their spelling.
pub(crate) fn to_markdown(source: &str) -> Cow<'_, str> {
    let may_contain = source.match_indices('<').any(|(at, _)| {
        source[at + 1..].starts_with(|next: char| next.is_ascii_alphabetic() || "!/".contains(next))
    });
    if !may_contain {
        return Cow::Borrowed(source);
    }
    let html = html_ranges(source);
    if html.is_empty() {
        return Cow::Borrowed(source);
    }
    let protected = protected_ranges(source);
    let mut converter = Converter {
        tables: table_ranges(source, &protected),
        source,
        protected,
        links: Vec::new(),
        previous: None,
    };
    let mut result = String::with_capacity(source.len());
    let mut copied = 0;
    for range in html {
        if range.start < copied {
            continue;
        }
        // The two tags of an inline `<code>` are apart; its contents must stay literal.
        let paired = ["code", "summary"]
            .iter()
            .find_map(|name| element(source, range.start, name));
        let end = paired.map_or(range.end, |(_, end)| range.end.max(end));
        let mut at = range.start;
        while let Some(found) = source[at..end].find('<') {
            let start = at + found;
            at = start + 1;
            if source[range.start..start].ends_with('\\') {
                continue;
            }
            let Some(html) = html_at(&source[..end], start) else {
                continue;
            };
            at = html.end();
            result.push_str(&source[copied..start]);
            converter.convert(start, html, &mut result);
            copied = at;
        }
    }
    result.push_str(&source[copied..]);
    Cow::Owned(result)
}

/// One piece of HTML and where it ends.
enum Html<'a> {
    Comment(usize),
    /// Everything between the tags of a `<code>`.
    Code(&'a str, usize),
    Summary(&'a str, usize),
    Tag(HtmlTag<'a>),
}

struct HtmlTag<'a> {
    name: String,
    closing: bool,
    attributes: Vec<(&'a str, &'a str)>,
    end: usize,
}

impl HtmlTag<'_> {
    fn attribute(&self, name: &str) -> Option<&str> {
        let mut found = self.attributes.iter();
        found
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }
}

impl Html<'_> {
    fn end(&self) -> usize {
        match self {
            Self::Comment(end) | Self::Code(_, end) | Self::Summary(_, end) => *end,
            Self::Tag(tag) => tag.end,
        }
    }
}

fn html_at(source: &str, at: usize) -> Option<Html<'_>> {
    if let Some(comment) = source[at..].strip_prefix("<!--") {
        let end = comment.find("-->")?;
        return Some(Html::Comment(at + 4 + end + 3));
    }
    if let Some((body, end)) = element(source, at, "code") {
        return Some(Html::Code(body, end));
    }
    if let Some((body, end)) = element(source, at, "summary") {
        return Some(Html::Summary(body, end));
    }
    tag_at(source, at).map(Html::Tag)
}

/// The contents and the end of the `name` element that starts at `at`.
fn element<'a>(source: &'a str, at: usize, name: &str) -> Option<(&'a str, usize)> {
    let rest = source[at..].strip_prefix('<')?;
    if !rest.get(..name.len())?.eq_ignore_ascii_case(name)
        || !rest[name.len()..]
            .starts_with(|next: char| next == '>' || next == '/' || next.is_ascii_whitespace())
    {
        return None;
    }
    let start = at + source[at..].find('>')? + 1;
    let mut from = start;
    loop {
        let close = from + source[from..].find("</")?;
        from = close + 2;
        let Some(tag) = source[from..].get(..name.len()) else {
            continue;
        };
        if tag.eq_ignore_ascii_case(name)
            && let Some(after) = source[from + name.len()..]
                .trim_start_matches(|next: char| next.is_ascii_whitespace())
                .strip_prefix('>')
        {
            return Some((&source[start..close], source.len() - after.len()));
        }
    }
}

fn tag_at(source: &str, at: usize) -> Option<HtmlTag<'_>> {
    let space = |next: char| next.is_ascii_whitespace();
    let rest = source[at..].strip_prefix('<')?;
    let (closing, rest) = match rest.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    if !rest.starts_with(|next: char| next.is_ascii_alphabetic()) {
        return None;
    }
    let length = rest
        .find(|next: char| !next.is_ascii_alphanumeric() && next != '-')
        .unwrap_or(rest.len());
    let name = rest[..length].to_ascii_lowercase();
    let mut rest = &rest[length..];
    let mut attributes = Vec::new();
    loop {
        let next = rest.trim_start_matches(space);
        let end = match (closing, next.strip_prefix('/')) {
            (false, Some(next)) => next,
            _ => next,
        };
        if let Some(after) = end.strip_prefix('>') {
            return Some(HtmlTag {
                name,
                closing,
                attributes,
                end: source.len() - after.len(),
            });
        }
        // Attributes need white space between them.
        if closing
            || next.len() == rest.len()
            || !next.starts_with(|next: char| next.is_ascii_alphabetic() || "_:".contains(next))
        {
            return None;
        }
        let length =
            next.find(|next: char| !next.is_ascii_alphanumeric() && !"_.:-".contains(next))?;
        let key = &next[..length];
        rest = &next[length..];
        let Some(value) = rest.trim_start_matches(space).strip_prefix('=') else {
            attributes.push((key, ""));
            continue;
        };
        let value = value.trim_start_matches(space);
        let quote = value.chars().next().filter(|quote| "\"'".contains(*quote));
        let value = &value[usize::from(quote.is_some())..];
        let length = value.find(|next: char| match quote {
            Some(quote) => next == quote,
            None => space(next) || "\"'=<>`".contains(next),
        })?;
        if length == 0 && quote.is_none() {
            return None;
        }
        attributes.push((key, &value[..length]));
        rest = &value[length + usize::from(quote.is_some())..];
    }
}

/// Where Markdown reads HTML.
fn html_ranges(source: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    // The text of a picture is no Markdown of its own.
    let mut pictures = 0;
    for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::Image { .. }) => pictures += 1,
            Event::End(TagEnd::Image) => pictures -= 1,
            Event::Start(Tag::HtmlBlock) | Event::InlineHtml(_) if pictures == 0 => {
                let indent = source[range.clone()].find('<').unwrap_or_default();
                ranges.push(range.start + indent..range.end);
            }
            _ => (),
        }
    }
    ranges
}

/// `source` without HTML, so that Markdown inside a block of it is seen.
fn without_html(source: &str) -> String {
    source.replace('<', "x")
}

/// Code and math.
fn protected_ranges(source: &str) -> Vec<Range<usize>> {
    Parser::new_ext(
        &without_html(source),
        Options::ENABLE_TABLES | Options::ENABLE_MATH,
    )
    .into_offset_iter()
    .filter_map(|(event, range)| {
        matches!(
            event,
            Event::Code(_)
                | Event::Start(Tag::CodeBlock(_))
                | Event::InlineMath(_)
                | Event::DisplayMath(_)
        )
        .then_some(range)
    })
    .collect()
}

fn holds(ranges: &[Range<usize>], at: usize) -> bool {
    let next = ranges.partition_point(|range| range.end <= at);
    ranges.get(next).is_some_and(|range| range.contains(&at))
}

/// The tables, also those which start right after the tag that wraps them. Only `<br>` asks.
fn table_ranges(source: &str, protected: &[Range<usize>]) -> Vec<Range<usize>> {
    let has_break = source.match_indices('<').any(|(at, _)| {
        source[at + 1..]
            .get(..2)
            .is_some_and(|name| name.eq_ignore_ascii_case("br"))
    });
    if !has_break || !source.contains('|') {
        return Vec::new();
    }
    let mut masked = String::with_capacity(source.len());
    let mut at = 0;
    while let Some(found) = source[at..].find('<') {
        let start = at + found;
        masked.push_str(&source[at..start]);
        at = start;
        let wrapper = html_at(source, start)
            .filter(|_| !holds(protected, start))
            .filter(|html| match html {
                Html::Comment(_) | Html::Summary(..) => true,
                Html::Code(..) => false,
                Html::Tag(tag) => {
                    BLOCK_TAGS.contains(&tag.name.as_str())
                        || matches!(tag.name.as_str(), "summary" | "details")
                }
            });
        let Some(wrapper) = wrapper else {
            masked.push('<');
            at += 1;
            continue;
        };
        for byte in source[start..wrapper.end()].bytes() {
            masked.push(if byte == b'\n' { '\n' } else { ' ' });
        }
        let line = masked.rfind('\n').map_or(0, |line| line + 1);
        if masked.ends_with(' ') && masked[line..].trim().is_empty() {
            masked.pop();
            masked.push('\n');
        }
        at = wrapper.end();
    }
    masked.push_str(&source[at..]);
    Parser::new_ext(&without_html(&masked), Options::ENABLE_TABLES)
        .into_offset_iter()
        .filter_map(|(event, range)| matches!(event, Event::Start(Tag::Table(_))).then_some(range))
        .collect()
}

struct Converter<'a> {
    source: &'a str,
    protected: Vec<Range<usize>>,
    tables: Vec<Range<usize>>,
    /// Whether each open `<a>` has a target.
    links: Vec<Option<String>>,
    /// Whether the last tag is a block's, and where it ends.
    previous: Option<(bool, usize)>,
}

impl Converter<'_> {
    fn convert(&mut self, at: usize, html: Html<'_>, out: &mut String) {
        if holds(&self.protected, at) {
            out.push_str(&self.source[at..html.end()]);
            return;
        }
        let tag = match html {
            Html::Comment(_) => return,
            Html::Summary(title, _) => {
                out.push_str(&format!("**{}**\n\n", one_paragraph(title)));
                return;
            }
            Html::Code(code, _) => {
                out.push_str(&inline_code(&decoded(code)));
                return;
            }
            Html::Tag(tag) => tag,
        };
        let block = BLOCK_TAGS.contains(&tag.name.as_str());
        let blank = |text: &str| text.trim().is_empty();
        let after_boundary = match self.previous {
            Some((block, end)) => block && blank(&self.source[end..at]),
            None => blank(&self.source[..at]),
        };
        self.previous = Some((block, tag.end));
        let following = &self.source[tag.end..];
        let markdown = match tag.name.as_str() {
            "b" | "strong" => "**",
            "i" | "em" => "*",
            "br" if tag.closing => "",
            "br" if holds(&self.tables, at) => CELL_LINE_BREAK,
            "br" => "  \n",
            "summary" if tag.closing => "**\n\n",
            "summary" => "**",
            "details" if tag.closing && following.is_empty() => "",
            "details" if !tag.closing && at == 0 => "",
            "details" => "\n\n",
            _ if block => {
                let needless = if tag.closing {
                    let next = following.trim_start();
                    next.is_empty()
                        || following.starts_with("\n\n")
                        || tag_at(next, 0).is_some_and(|next| {
                            next.closing && BLOCK_TAGS.contains(&next.name.as_str())
                        })
                } else {
                    after_boundary
                };
                if needless { "" } else { "\n\n" }
            }
            "td" | "th" if tag.closing => {
                let next = tag_at(following, 0)
                    .is_some_and(|next| !next.closing && matches!(&*next.name, "td" | "th"));
                if next { " " } else { "" }
            }
            "a" if tag.closing => {
                if let Some(target) = self.links.pop().flatten() {
                    out.push_str(&format!("](<{target}>)"));
                }
                return;
            }
            "a" => {
                let target = tag.attribute("href").map(url);
                let linked = target.is_some();
                self.links.push(target);
                if linked { "[" } else { "" }
            }
            "img" if !tag.closing => {
                let alt = tag.attribute("alt").unwrap_or_default();
                match tag.attribute("src").filter(|source| !source.is_empty()) {
                    Some(source) => {
                        out.push_str("![");
                        for next in alt.chars() {
                            if "[]\\".contains(next) {
                                out.push('\\');
                            }
                            out.push(next);
                        }
                        out.push_str(&format!("](<{}>)", url(source)));
                    }
                    None => out.push_str(alt),
                }
                return;
            }
            _ => "",
        };
        out.push_str(markdown);
    }
}

/// Markdown decodes the character references of a target itself.
fn url(target: &str) -> String {
    let mut encoded = String::with_capacity(target.len());
    for next in target.chars() {
        match next {
            '<' => encoded.push_str("%3C"),
            '>' => encoded.push_str("%3E"),
            '\r' => encoded.push_str("%0D"),
            '\n' => encoded.push_str("%0A"),
            _ => encoded.push(next),
        }
    }
    encoded
}

/// A summary is one bold paragraph, whatever blocks its title is made of.
fn one_paragraph(title: &str) -> String {
    let title = to_markdown(title);
    let title = title.trim();
    let mut depth = 0;
    let mut blocks = Vec::new();
    for (event, range) in Parser::new(title).into_offset_iter() {
        match event {
            Event::End(_) => depth -= 1,
            event => {
                if depth == 0 {
                    blocks.push(title[range].trim());
                }
                depth += usize::from(matches!(event, Event::Start(_)));
            }
        }
    }
    blocks.join(" ")
}

/// Code does not decode character references, but HTML does.
fn decoded(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(found) = rest.find('&') {
        text.push_str(&rest[..found]);
        rest = &rest[found..];
        let end = rest[1..]
            .find(|next: char| !next.is_ascii_alphanumeric() && next != '#')
            .map(|end| end + 1)
            .filter(|end| rest[*end..].starts_with(';'));
        let end = end.map_or(1, |end| end + 1);
        let reference = &rest[..end];
        let decoded = Parser::new(reference).find_map(|event| match event {
            Event::Text(text) => Some(text),
            _ => None,
        });
        text.push_str(decoded.as_deref().unwrap_or(reference));
        rest = &rest[end..];
    }
    text.push_str(rest);
    text
}

fn inline_code(content: &str) -> String {
    let longest = content.split(|next| next != '`').map(str::len).max();
    let marker = "`".repeat(longest.unwrap_or_default() + 1);
    let padding = if content.starts_with('`') || content.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{marker}{padding}{content}{padding}{marker}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases of upstream's `renderer.test.ts`.
    #[test]
    fn html_becomes_the_markdown_upstream_makes_of_it() {
        for (html, markdown) in [
            ("plain a < b && c > d", "plain a < b && c > d"),
            (
                "<img alt=\"P1\" src=\"https://example.com/p1.svg\" align=\"top\">",
                "![P1](<https://example.com/p1.svg>)",
            ),
            (
                "<a href=\"https://example.com/review\">▶</a>",
                "[▶](<https://example.com/review>)",
            ),
            ("Before<br>After<br/>End", "Before  \nAfter  \nEnd"),
            (
                "<b>bold</b> and <strong>strong</strong>",
                "**bold** and **strong**",
            ),
            (
                "<i>italic</i> and <em>emphasis</em>",
                "*italic* and *emphasis*",
            ),
            ("Use <code>const n = 1</code>.", "Use `const n = 1`."),
            (
                "Use <code>a &lt; `b` &amp;&amp; \\*c</code>.",
                "Use ``a < `b` && \\*c``.",
            ),
            ("H<sub>2</sub>O and x<sup>2</sup>", "H2O and x2"),
            (
                "<details><summary>Review details</summary>Body **stays**.</details>",
                "**Review details**\n\nBody **stays**.",
            ),
            ("Before<!-- private -->After", "BeforeAfter"),
            (
                "<details><summary><h3>Important Files Changed</h3></summary>Body</details>",
                "**Important Files Changed**\n\nBody",
            ),
            (
                "<details><summary><p>First</p><p>Second</p></summary>Body</details>",
                "**First Second**\n\nBody",
            ),
            ("<span>file.</span>ts", "file.ts"),
            ("<a name=\"top\">Top</a>", "Top"),
            (
                "<div><span>Keep the content</span></div>",
                "Keep the content",
            ),
            (
                "<a href=\"https://example.com\"><strong>Review</strong></a>",
                "[**Review**](<https://example.com>)",
            ),
            (
                "`<img src=\"literal.png\">` and <b>bold</b>",
                "`<img src=\"literal.png\">` and **bold**",
            ),
            (
                "```html\n<img src=\"literal.png\">\n```\n\n<b>bold</b>",
                "```html\n<img src=\"literal.png\">\n```\n\n**bold**",
            ),
            (
                "~~~html\n<a href=\"literal\">link</a>\n~~~",
                "~~~html\n<a href=\"literal\">link</a>\n~~~",
            ),
            (
                "<details><summary>Code</summary>\n\n```html\n<img src=\"literal.png\">\n```\n</details>",
                "**Code**\n\n\n\n```html\n<img src=\"literal.png\">\n```\n",
            ),
            (
                "<details>\n```rust\nVec<b>\n```\n</details>",
                "\n```rust\nVec<b>\n```\n",
            ),
            (
                "<https://example.com> and <user@example.com>",
                "<https://example.com> and <user@example.com>",
            ),
            (
                "<div>First</div><p>Second<br>line</p><h3>Heading</h3><table><tr><td>A</td><td>B</td></tr><tr><td>C</td><td>D</td></tr></table>",
                "First\n\nSecond  \nline\n\nHeading\n\nA B\n\nC D",
            ),
            ("<table><tr><td>a<br>b</td></tr></table>", "a  \nb"),
            (
                "| A | B |\n| - | - |\n| 1<br>2 | 3 |",
                "| A | B |\n| - | - |\n| 1 \u{2028} 2 | 3 |",
            ),
            (
                "<div>| A | B |\n| - | - |\n| 1<br>2 | 3 |</div>",
                "| A | B |\n| - | - |\n| 1 \u{2028} 2 | 3 |",
            ),
            ("$a<b>c</b>$ <b>d</b>", "$a<b>c</b>$ **d**"),
        ] {
            assert_eq!(to_markdown(html), markdown, "{html}");
        }
    }

    #[test]
    fn pictures_keep_their_text_and_target() {
        for (html, markdown) in [
            (
                "<img width=\"800\" alt=\"a [b]\" src=\"https://x/a.png?b=1&amp;c=2\" />",
                "![a \\[b\\]](<https://x/a.png?b=1&amp;c=2>)",
            ),
            (
                "See <IMG src='https://x/a.png'> here",
                "See ![](<https://x/a.png>) here",
            ),
            (
                "<details>\n<img src=https://x/a.png>\n</details>",
                "\n![](<https://x/a.png>)\n",
            ),
            ("<img alt=\"none\">", "none"),
            (
                "<code>\nx\n</code>\n<img src=\"shot.png\">",
                "`\nx\n`\n![](<shot.png>)",
            ),
            ("![<b>a</b>](x.png)", "![<b>a</b>](x.png)"),
        ] {
            assert_eq!(to_markdown(html), markdown, "{html}");
        }
    }

    #[test]
    fn a_break_in_a_table_cell_draws_two_lines() {
        let height = |source: &'static str| {
            let mut rt = rune::Runtime::new(
                source,
                |source, _| {
                    let t = crate::theme::theme(true);
                    let style = crate::theme::markdown_style(t, &crate::theme::kit(true));
                    rune::col().w_full().child(
                        rune_kit::Markdown::new(to_markdown(source).into_owned())
                            .render(&style)
                            .key("reply"),
                    )
                },
                (600., 400.),
                rune::Env::new(false, 1.),
            );
            rt.frame(0.);
            // The middle of a reply at the top.
            2.0 * rt.find("reply").unwrap().1
        };
        let one = height("| A | B |\n| - | - |\n| 1 2 | 3 |");
        let two = height("| A | B |\n| - | - |\n| 1<br>2 | 3 |");
        assert!(two > one + 10., "{one} {two}");
    }

    /// Half a reply arrives at any time, and any text can hold a `<`.
    #[test]
    fn unfinished_html_is_no_trouble() {
        let source = "<details><summary>全部</summary>\n<a href='https://x/é' title=\"ñ\">リンク</a><code>a&lt;</code><br>\n| 表 |\n| - |\n| あ<br>い |\n</details> \\<b> <1> </ <!-- ←";
        for (end, _) in source.char_indices() {
            to_markdown(&source[..end]);
            to_markdown(&source[end..]);
        }
    }
}
