//! File paths in assistant replies, linked as upstream links them
//! (`components/markdown/source.ts` `PROSE_PATH` and `assistant-file-links/parse.ts`): a path
//! in prose or an inline-code span that is a whole path opens the file, and `https` links open
//! in the browser.

use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use rune_kit::TextLink;

/// Upstream `ASSISTANT_FILE_EXTENSIONS`: a bare file name is a path only with one of these.
const FILE_EXTENSIONS: [&str; 56] = [
    "astro", "bash", "c", "cc", "cjs", "cpp", "cs", "css", "csv", "cts", "cxx", "env", "fish",
    "go", "gql", "gradle", "graphql", "h", "hpp", "htm", "html", "ini", "java", "js", "json",
    "jsonc", "jsx", "kt", "kts", "less", "lock", "lua", "md", "mdx", "mjs", "mts", "php", "proto",
    "py", "rb", "rs", "sass", "scss", "sh", "sql", "svelte", "swift", "toml", "ts", "tsx", "txt",
    "vue", "xml", "yaml", "yml", "zsh",
];

/// CJK, fullwidth and typographic punctuation (、。，：（）「」“”…) ends a path; CJK letters
/// do not (upstream `PUNCTUATION_BOUNDARY_RANGES`).
fn is_boundary_punctuation(character: char) -> bool {
    matches!(
        u32::from(character),
        0x2018..=0x2019
            | 0x201c..=0x201d
            | 0x2026
            | 0x3000..=0x3003
            | 0x3008..=0x3011
            | 0x3014..=0x301f
            | 0xff01..=0xff0f
            | 0xff1a..=0xff20
            | 0xff3b..=0xff40
            | 0xff5b..=0xff65
    )
}

/// A character a path segment can hold (upstream `PATH_CHARACTER`).
fn is_path_character(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(character, '_' | '@' | '.' | '%' | '+' | '-')
        || (!character.is_ascii()
            && !character.is_whitespace()
            && !is_boundary_punctuation(character))
}

/// A character a path candidate can run through: segment characters, separators, and the `:`
/// of a line suffix or a drive and the `~` of a home prefix.
fn is_candidate_character(character: char) -> bool {
    is_path_character(character) || matches!(character, '/' | '\\' | ':' | '~')
}

/// Splits a `:12`, `:12:3` or `:12-20` line suffix off `path`.
fn split_line_suffix(path: &str) -> (&str, &str) {
    let Some(colon) = path.find(':') else {
        return (path, "");
    };
    // A drive letter's colon (`C:\`) is not a suffix.
    let colon = if colon == 1 && path.as_bytes()[0].is_ascii_alphabetic() {
        match path[2..].find(':') {
            Some(next) => next + 2,
            None => return (path, ""),
        }
    } else {
        colon
    };
    let suffix = &path[colon..];
    let valid = suffix.split(['-']).enumerate().all(|(index, part)| {
        let part = if index == 0 {
            part.strip_prefix(':').unwrap_or("")
        } else {
            part
        };
        let mut numbers = part.split(':');
        let first = numbers.next().unwrap_or("");
        let rest: Vec<&str> = numbers.collect();
        !first.is_empty()
            && first.bytes().all(|byte| byte.is_ascii_digit())
            && rest.len() <= 1
            && rest
                .iter()
                .all(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    }) && suffix.matches('-').count() <= 1;
    if valid {
        (&path[..colon], suffix)
    } else {
        (path, "")
    }
}

/// A segment as upstream's `PATH_SEGMENT`: path characters, not ending in a dot.
fn is_segment(segment: &str) -> bool {
    !segment.is_empty() && segment.chars().all(is_path_character) && !segment.ends_with('.')
}

/// A file name with a known extension (upstream `FILE_NAME`).
fn is_file_name(segment: &str) -> bool {
    is_segment(segment)
        && segment.rsplit_once('.').is_some_and(|(stem, extension)| {
            !stem.is_empty() && FILE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

/// Whether `candidate` (with no surrounding text) is a path upstream links: a prefixed path
/// (`./`, `../`, `/`, `~/`, `C:\`) with a separator, or a bare path with a known extension, a
/// line suffix, or at least two separators. It needs an ASCII letter somewhere.
pub(crate) fn is_path(candidate: &str) -> bool {
    let (path, suffix) = split_line_suffix(candidate);
    if path.contains(':') && !(path.len() > 2 && path.as_bytes()[1] == b':') {
        return false;
    }
    if !path.bytes().any(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    let bytes = path.as_bytes();
    let drive = bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    let (prefixed, rest) = if drive {
        (true, &path[3..])
    } else if let Some(rest) = path
        .strip_prefix("../")
        .or_else(|| path.strip_prefix("./"))
        .or_else(|| path.strip_prefix("~/"))
        .or_else(|| path.strip_prefix('/'))
    {
        (true, rest)
    } else {
        (false, path)
    };
    if rest.contains('~') || rest.contains(':') {
        return false;
    }
    let segments: Vec<&str> = rest.split(['/', '\\']).collect();
    if !segments.iter().all(|segment| is_segment(segment)) {
        return false;
    }
    let separators = segments.len() - 1;
    if prefixed {
        return separators >= 1 || (drive && separators == 0) || is_file_name(segments[0]);
    }
    segments.last().is_some_and(|last| is_file_name(last))
        || separators >= 2
        || (separators >= 1 && !suffix.is_empty())
}

/// The byte ranges of the file paths in a run of prose.
fn prose_path_ranges(run: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut push = |range: Range<usize>| {
        let mut end = range.end;
        // Trailing sentence punctuation stays outside, as upstream's segments never end in it.
        while end > range.start && matches!(run.as_bytes()[end - 1], b'.' | b':' | b',') {
            end -= 1;
        }
        if is_path(&run[range.start..end]) {
            ranges.push(range.start..end);
        }
    };
    let mut start: Option<usize> = None;
    for (index, character) in run.char_indices() {
        match (start, is_candidate_character(character)) {
            (None, true) => start = Some(index),
            (Some(from), false) => {
                push(from..index);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        push(from..run.len());
    }
    ranges
}

/// The scheme of a link to a path found in prose or inline code, which opens the path as
/// written; an authored Markdown link's destination is percent-decoded instead.
const RAW_PATH_SCHEME: &str = "paseo-path:";

/// The link target of a path found as written in the reply's text.
fn raw_path_target(path: &str) -> String {
    format!("{RAW_PATH_SCHEME}{path}")
}

/// The file paths in a run of prose, as links whose target is the path as written.
pub(crate) fn prose_links(run: &str) -> Vec<TextLink> {
    prose_path_ranges(run)
        .into_iter()
        .map(|range| TextLink::new(range.clone(), raw_path_target(&run[range])))
        .collect()
}

/// The link an inline-code span is: an `https` URL, or a path upstream classifies as a file.
/// Plain `http` stays code, as the desktop only opens `https` links.
pub(crate) fn inline_code_target(code: &str) -> Option<String> {
    let code = code.trim();
    if code.is_empty() || code.chars().any(char::is_whitespace) {
        return None;
    }
    if code.starts_with("https://") {
        return Some(code.to_owned());
    }
    is_path(code).then(|| raw_path_target(code))
}

/// A fence line's marker (`` ` `` or `~`) and its length: three or more of either, after any
/// indentation.
fn fence_marker(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    let marker = *trimmed.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = trimmed.bytes().take_while(|&byte| byte == marker).count();
    // A backtick fence's info string has no backticks; with one, the line is a code span.
    let info_ok = marker == b'~' || !trimmed[length..].contains('`');
    (length >= 3 && info_ok).then_some((marker, length))
}

/// The source byte ranges of the code of the inline-code spans [`inline_code_target`] links
/// (without their backticks or surrounding spaces), outside fenced code blocks. Only spans
/// within one line are found, which is where a path or URL sits.
pub(crate) fn code_link_ranges(src: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut offset = 0;
    for line in src.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        match (fence, fence_marker(line)) {
            // A closing fence is the opening's marker, at least as long, and nothing after it.
            (Some((open, length)), Some((marker, count))) => {
                if marker == open && count >= length && line.trim_start()[count..].trim().is_empty()
                {
                    fence = None;
                }
                continue;
            }
            (Some(_), None) => continue,
            (None, Some(marker)) => {
                fence = Some(marker);
                continue;
            }
            (None, None) => {}
        }
        let bytes = line.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' => index += 2,
                b'`' => {
                    let open = index;
                    while index < bytes.len() && bytes[index] == b'`' {
                        index += 1;
                    }
                    let length = index - open;
                    // The span closes at the next run of exactly as many backticks.
                    let mut cursor = index;
                    let mut close = None;
                    while cursor < bytes.len() {
                        if bytes[cursor] != b'`' {
                            cursor += 1;
                            continue;
                        }
                        let run = cursor;
                        while cursor < bytes.len() && bytes[cursor] == b'`' {
                            cursor += 1;
                        }
                        if cursor - run == length {
                            close = Some(run);
                            break;
                        }
                    }
                    let Some(close) = close else {
                        continue;
                    };
                    let code = &line[index..close];
                    let trimmed = code.trim();
                    if inline_code_target(trimmed).is_some() {
                        let lead = code.len() - code.trim_start().len();
                        let from = start + index + lead;
                        ranges.push(from..from + trimmed.len());
                    }
                    index = close + length;
                }
                _ => index += 1,
            }
        }
    }
    ranges
}

/// Whether a link target opens in the browser rather than as a file.
pub(crate) fn is_web_link(target: &str) -> bool {
    target.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
    })
}

/// Upstream `safeDecodeURIComponent`: `%XX` escapes decoded as UTF-8, or `value` unchanged
/// when an escape is malformed or the bytes are not UTF-8.
fn percent_decode(value: &str) -> String {
    if !value.contains('%') {
        return value.to_owned();
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        let byte = bytes
            .get(index + 1..index + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .filter(|hex| hex.bytes().all(|digit| digit.is_ascii_hexdigit()))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        let Some(byte) = byte else {
            return value.to_owned();
        };
        decoded.push(byte);
        index += 3;
    }
    String::from_utf8(decoded).unwrap_or_else(|_| value.to_owned())
}

/// The local path a file link names, with `file:` prefixes, `#L12` anchors and `:12` line
/// suffixes dropped. An authored Markdown link's destination is percent-decoded after that
/// (CommonMark writes a space as `%20`); a path found in prose or inline code stays as written.
/// `None` for other schemes (`mailto:`) and empty targets.
pub(crate) fn file_link_path(target: &str) -> Option<String> {
    file_location(target).map(|(path, _)| path)
}

fn file_location(target: &str) -> Option<(String, &str)> {
    if let Some(raw) = target.strip_prefix(RAW_PATH_SCHEME) {
        let (path, suffix) = split_line_suffix(raw.trim());
        return (!path.is_empty()).then(|| (path.to_owned(), suffix));
    }
    let target = target.trim();
    let target = match target.strip_prefix("file://") {
        // A `file://` URL names a local path only with an empty or `localhost` authority; a
        // path under another host is not this machine's.
        Some(rest) if rest.starts_with('/') => rest,
        Some(rest) => rest
            .strip_prefix("localhost")
            .filter(|path| path.starts_with('/'))?,
        None => target.strip_prefix("file:").unwrap_or(target),
    };
    let (target, fragment) = target.split_once('#').unwrap_or((target, ""));
    let scheme = target.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1 && scheme.chars().all(|c| c.is_ascii_alphabetic())
    });
    if target.is_empty() || (scheme && !target.contains("/")) || target.contains("://") {
        return None;
    }
    let (path, suffix) = split_line_suffix(target);
    (!path.is_empty()).then(|| {
        (
            percent_decode(path),
            if suffix.is_empty() { fragment } else { suffix },
        )
    })
}

/// Expand without stat or canonicalization. Leave symlink traversal to the editor.
pub(crate) fn expand_path(workspace: Option<&str>, path: &str) -> Option<PathBuf> {
    let resolved = if let Some(rest) = path.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME")?).join(rest)
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        Path::new(workspace?).join(path)
    };
    resolved.is_absolute().then_some(resolved)
}

fn line_range(suffix: &str) -> Option<(u64, u64)> {
    let range = suffix.strip_prefix([':', 'L', 'l'])?;
    let line = |part: &str| {
        let mut numbers = part.split([':', 'C', 'c']);
        let value = numbers.next()?.parse::<u64>().ok()?;
        if let Some(column) = numbers.next() {
            column.parse::<u64>().ok()?;
        }
        numbers.next().is_none().then_some(value)
    };
    let (start, end) = match range.split_once('-') {
        Some((first, last)) => (
            line(first)?,
            line(last.strip_prefix(['L', 'l']).unwrap_or(last))?,
        ),
        None => {
            let single = line(range)?;
            (single, single)
        }
    };
    (start > 0 && end >= start).then_some((start, end))
}

pub(crate) fn file_link_help(workspace: Option<&str>, target: &str) -> Option<String> {
    let (path, suffix) = file_location(target)?;
    let expanded = expand_path(workspace, &path).unwrap_or_else(|| PathBuf::from(path));
    // Collapse parent components only for display.
    let mut display = PathBuf::new();
    for component in expanded.components() {
        if component == Component::ParentDir && expanded.is_absolute() {
            display.pop();
        } else {
            display.push(component);
        }
    }
    let relative = workspace
        .and_then(|root| display.strip_prefix(root).ok())
        .unwrap_or(&display);
    let mut help = if relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        relative.display().to_string()
    };
    if let Some((start, end)) = line_range(suffix) {
        help.push_str(&format!(":{start}"));
        if end != start {
            help.push_str(&format!("-{end}"));
        }
    }
    Some(help)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_link_tooltips() {
        let help = |target| file_link_help(Some("/repo"), target);
        for (target, expected) in [
            ("src/a.rs", "src/a.rs"),
            ("file:///repo", "."),
            ("/repo/src/a.rs:12:3", "src/a.rs:12"),
            ("../other/a.rs", "/other/a.rs"),
            ("/repo2/a.rs", "/repo2/a.rs"),
            ("docs/a%20b.md#L3C2-L8C4", "docs/a b.md:3-8"),
            ("paseo-path:src/a.rs:2:1-5:3", "src/a.rs:2-5"),
            ("a.rs:4-4", "a.rs:4"),
        ] {
            assert_eq!(help(target).as_deref(), Some(expected), "{target}");
        }
        assert_eq!(help("https://example.com"), None);
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(
            file_link_help(None, "~/a.rs").unwrap(),
            home.join("a.rs").display().to_string()
        );
    }

    fn linked(run: &str) -> Vec<&str> {
        prose_path_ranges(run)
            .into_iter()
            .map(|range| &run[range])
            .collect()
    }

    #[test]
    fn prose_paths_link_like_upstream() {
        assert_eq!(
            linked("修正は src/query/bookmarks.rs で、テストは tests/a.rs:12 です。"),
            ["src/query/bookmarks.rs", "tests/a.rs:12"]
        );
        assert_eq!(
            linked("See CLAUDE.md and ./scripts/run."),
            ["CLAUDE.md", "./scripts/run"]
        );
        assert_eq!(
            linked("a/b/c but not a/b or author.acct or 1/2/3"),
            ["a/b/c"]
        );
        assert_eq!(linked("〜は「src/main.rs」に"), ["src/main.rs"]);
        assert!(linked("e.g. v1.2 and alice@example.social").is_empty());
    }

    #[test]
    fn inline_code_links_only_whole_paths_and_urls() {
        assert_eq!(
            inline_code_target("src/query/filter.rs").as_deref(),
            Some("paseo-path:src/query/filter.rs")
        );
        assert_eq!(
            inline_code_target("https://example.com").as_deref(),
            Some("https://example.com")
        );
        for code in [
            "normalize_acct()",
            "author.acct",
            "WHERE",
            "cargo test -p x",
            "http://example.com",
        ] {
            assert_eq!(inline_code_target(code), None, "{code}");
        }
    }

    #[test]
    fn code_link_ranges_find_linked_code_outside_fences() {
        let src = "See `src/a.rs`, `author.acct`, `` `x` `` and `https://e.com`.\n\
                   ```rust\nlet p = `src/b.rs`;\n```\n\
                   ```foo``` then ` src/c.rs ` and \\`src/d.rs`\n\
                   ~~~\n`src/e.rs`\n~~~\n`src/f.rs`\n";
        let found: Vec<&str> = code_link_ranges(src)
            .into_iter()
            .map(|range| &src[range])
            .collect();
        assert_eq!(found, ["src/a.rs", "https://e.com", "src/c.rs", "src/f.rs"]);
    }

    #[test]
    fn file_link_paths_drop_schemes_anchors_and_line_suffixes() {
        assert_eq!(file_link_path("src/a.rs:12:3").as_deref(), Some("src/a.rs"));
        assert_eq!(
            file_link_path("file:///tmp/a.rs#L4").as_deref(),
            Some("/tmp/a.rs")
        );
        assert_eq!(file_link_path("mailto:someone@example.com"), None);
        assert_eq!(file_link_path("ssh://host/x"), None);
        // Only an empty or `localhost` authority names a local path.
        assert_eq!(
            file_link_path("file://localhost/tmp/a.rs").as_deref(),
            Some("/tmp/a.rs")
        );
        assert_eq!(file_link_path("file://remote.example/dir/test.rs"), None);
        assert!(is_web_link("https://example.com"));
        assert!(is_web_link("HTTPS://Example.com"));
        assert!(is_web_link("hTtP://Example.com"));
        assert!(!is_web_link("file://example.com"));
        assert!(!is_web_link("src/a.rs"));
    }

    #[test]
    fn authored_link_destinations_are_percent_decoded_but_found_paths_are_not() {
        assert_eq!(
            file_link_path("docs/User%20Guide.md").as_deref(),
            Some("docs/User Guide.md")
        );
        assert_eq!(
            file_link_path("file:///tmp/%E8%A8%AD%E8%A8%88.md#L3").as_deref(),
            Some("/tmp/設計.md")
        );
        assert_eq!(
            file_link_path("docs/User%20Guide.md:12").as_deref(),
            Some("docs/User Guide.md")
        );
        // A malformed escape leaves the destination as written.
        assert_eq!(file_link_path("a/100%.md").as_deref(), Some("a/100%.md"));
        // A path found in prose or inline code is taken as written.
        let found = prose_links("see docs/a%20b.md");
        assert_eq!(found.len(), 1);
        let target = inline_code_target("docs/a%20b.md").expect("a path");
        assert_eq!(file_link_path(&target).as_deref(), Some("docs/a%20b.md"));
        assert_eq!(
            file_link_path(&inline_code_target("src/a.rs:12").expect("a path")).as_deref(),
            Some("src/a.rs")
        );
    }
}
