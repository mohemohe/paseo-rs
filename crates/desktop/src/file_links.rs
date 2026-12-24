//! File paths in assistant replies, linked as upstream links them
//! (`components/markdown/source.ts` `PROSE_PATH` and `assistant-file-links/parse.ts`): a path
//! in prose or an inline-code span that is a whole path opens the file, and HTTP(S) links open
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

/// The schemes of links to paths found as written in prose or inline code, which open the path
/// as written; an authored Markdown link's destination is percent-decoded instead.
const PROSE_PATH_SCHEME: &str = "paseo-prose:";
const INLINE_CODE_PATH_SCHEME: &str = "paseo-path:";

/// The link target of a path found as written in the reply's text.
fn raw_path_target(scheme: &str, path: &str) -> String {
    format!("{scheme}{path}")
}

/// The link target of a path found in prose. Upstream's
/// `shouldResolveDirectFileThroughSuggestions` runs the daemon's bare-name suffix lookup only for
/// inline code, not for linkified prose.
pub(crate) fn prose_path_target(path: &str) -> String {
    raw_path_target(PROSE_PATH_SCHEME, path)
}

/// Whether a link target was found in inline code, rather than in prose or an authored Markdown
/// link destination.
pub(crate) fn is_inline_code_path_target(target: &str) -> bool {
    target.starts_with(INLINE_CODE_PATH_SCHEME)
}

/// Whether a link target is a path found in the reply's text, rather than an authored link.
pub(crate) fn is_found_path_target(target: &str) -> bool {
    target.starts_with(INLINE_CODE_PATH_SCHEME) || target.starts_with(PROSE_PATH_SCHEME)
}

/// The file paths in a run of prose, as links whose target is the path as written, and the
/// issues it names.
pub(crate) fn prose_links(
    run: &str,
    references: Option<&crate::forge_url::References>,
) -> Vec<TextLink> {
    // Where two of them overlap, Rune keeps the first: `a/b/c#1` is an issue.
    let mut links = references.map_or_else(Vec::new, |own| own.links(run));
    links.extend(
        prose_path_ranges(run)
            .into_iter()
            .map(|range| TextLink::new(range.clone(), prose_path_target(&run[range]))),
    );
    links
}

/// Recognize HTTP(S) URLs and file paths in inline code.
pub(crate) fn inline_code_target(code: &str) -> Option<String> {
    let code = code.trim();
    if code.is_empty() || code.chars().any(char::is_whitespace) {
        return None;
    }
    if is_web_link(code) {
        return crate::browser::validated_url(code);
    }
    is_path(code).then(|| raw_path_target(INLINE_CODE_PATH_SCHEME, code))
}

/// The link target of a path found as written, with its line suffix.
pub(crate) fn inline_path_target(path: &str, suffix: &str) -> String {
    raw_path_target(INLINE_CODE_PATH_SCHEME, &format!("{path}{suffix}"))
}

/// How a path printed in a terminal is known to be a file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TerminalPath {
    /// It says where it is.
    Direct(String),
    /// The host looks for it under the workspace, by this path or its end.
    Lookup(String),
}

/// Upstream `classifyForResolution` for a terminal's path, without its line suffix or fragment.
pub(crate) fn terminal_path(path: &str, root: &str) -> Option<TerminalPath> {
    if let Some(rest) = path.strip_prefix("file://") {
        let decoded = percent_decode(rest);
        let local = decoded
            .strip_prefix('/')
            .filter(|rest| is_windows_absolute_path(rest))
            .unwrap_or(&decoded);
        return is_absolute_link_path(local).then(|| TerminalPath::Direct(local.to_owned()));
    }
    if path.starts_with("//") || path.contains("://") || path.chars().any(char::is_whitespace) {
        return None;
    }
    if is_absolute_link_path(path) || path.starts_with("~/") || path.starts_with("~\\") {
        return Some(TerminalPath::Direct(path.to_owned()));
    }
    let normalized = normalize_token(path)?;
    if normalized.contains(['?', ':']) || !is_plausible_local_path(&normalized) {
        return None;
    }
    if root.trim().is_empty() {
        return None;
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    (!segments.is_empty()).then(|| TerminalPath::Lookup(segments.join("/")))
}

/// Source ranges let Rune paint the same highlight on plain code, auto-linked
/// paths and explicit link labels, without rewriting the text or link targets.
pub(crate) fn inline_code_ranges(src: &str) -> Vec<Range<usize>> {
    use pulldown_cmark::{Event, Options, Parser};
    if !src.contains('`') {
        return Vec::new();
    }
    Parser::new_ext(src, Options::ENABLE_TABLES | Options::ENABLE_MATH)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            let Event::Code(_) = event else { return None };
            let raw = &src[range.clone()];
            let ticks = raw.bytes().take_while(|b| *b == b'`').count();
            let body = &raw[ticks..raw.len() - ticks];
            // CommonMark strips a single surrounding space from nonblank spans.
            let pad = usize::from(
                body.starts_with(' ') && body.ends_with(' ') && !body.trim().is_empty(),
            );
            Some(range.start + ticks + pad..range.end - ticks - pad)
        })
        .collect()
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

/// The path and optional line range of a file link (upstream `parseAssistantFileLink`).
pub(crate) fn file_link_location(target: &str) -> Option<(String, Option<(u64, u64)>)> {
    let (path, suffix) = file_location(target)?;
    Some((path, line_range(suffix)))
}

fn has_scheme(target: &str) -> bool {
    target.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+.-".contains(&c))
    })
}

fn file_location(target: &str) -> Option<(String, &str)> {
    if let Some(raw) = target
        .strip_prefix(INLINE_CODE_PATH_SCHEME)
        .or_else(|| target.strip_prefix(PROSE_PATH_SCHEME))
    {
        let (path, suffix) = split_line_suffix(raw.trim());
        return (!path.is_empty()).then(|| (path.to_owned(), suffix));
    }
    let target = target.trim();
    // Codex writes links to files it saw in its sandbox as `sandbox:/absolute/path`.
    let target = target
        .split_at_checked("sandbox:".len())
        .filter(|(scheme, path)| {
            scheme.eq_ignore_ascii_case("sandbox:")
                && path.starts_with('/')
                && !path.starts_with("//")
        })
        .map_or(target, |(_, path)| path);
    let explicit_file = target.starts_with("file:");
    let target = if explicit_file {
        target.split_once('?').map_or(target, |(path, _)| path)
    } else {
        target
    };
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
    let (path, suffix) = split_line_suffix(target);
    // A dotted filename can look like a URI scheme in `README.md:12`.
    // Keep checking the original target for bare numeric URIs like `tel:123`.
    let scheme_target = if explicit_file || (!suffix.is_empty() && path.contains('.')) {
        path
    } else {
        target
    };
    if has_scheme(scheme_target) || path.contains("://") {
        return None;
    }
    (!path.is_empty()).then(|| {
        (
            percent_decode(path),
            if suffix.is_empty() { fragment } else { suffix },
        )
    })
}

/// Upstream `encodeURI`: escapes everything outside the URI unescaped set as UTF-8 percent
/// escapes, leaving the path's `/` and common punctuation intact.
fn encode_uri(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unescaped = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b';' | b','
                    | b'/'
                    | b'?'
                    | b':'
                    | b'@'
                    | b'&'
                    | b'='
                    | b'+'
                    | b'$'
                    | b'-'
                    | b'_'
                    | b'.'
                    | b'!'
                    | b'~'
                    | b'*'
                    | b'\''
                    | b'('
                    | b')'
                    | b'#'
            );
        if unescaped {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Upstream `normalizePathToken`: trim, strip one surrounding quote and use `/` separators.
fn normalize_token(value: &str) -> Option<String> {
    let mut trimmed = value.trim();
    if trimmed
        .chars()
        .next()
        .is_some_and(|character| matches!(character, '\'' | '"' | '`'))
    {
        trimmed = &trimmed[1..];
    }
    if trimmed
        .chars()
        .next_back()
        .is_some_and(|character| matches!(character, '\'' | '"' | '`'))
    {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.replace('\\', "/"))
}

pub(crate) fn is_absolute_link_path(value: &str) -> bool {
    value.starts_with('/') || is_windows_absolute_path(value)
}

/// Windows host path syntax: a drive-letter (`C:/...`, `C:\...`) or UNC (`\\server\share`) path.
fn is_windows_absolute_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

/// Upstream `INLINE_LINE_FRAGMENT` (`#L12`, `#L12C3-L20`).
fn is_line_fragment(fragment: &str) -> bool {
    let bytes = fragment.as_bytes();
    if bytes.len() < 2 || !matches!(bytes[0], b'L' | b'l') {
        return false;
    }
    let mut index = 1;
    let digits = |index: &mut usize| {
        let start = *index;
        while *index < bytes.len() && bytes[*index].is_ascii_digit() {
            *index += 1;
        }
        *index > start
    };
    if !digits(&mut index) {
        return false;
    }
    if index < bytes.len() && matches!(bytes[index], b'C' | b'c') {
        index += 1;
        if !digits(&mut index) {
            return false;
        }
    }
    if index < bytes.len() && bytes[index] == b'-' {
        index += 1;
        if index < bytes.len() && matches!(bytes[index], b'L' | b'l') {
            index += 1;
        }
        if !digits(&mut index) {
            return false;
        }
        if index < bytes.len() && matches!(bytes[index], b'C' | b'c') {
            index += 1;
            if !digits(&mut index) {
                return false;
            }
        }
    }
    index == bytes.len()
}

/// Upstream `getHeuristicLocalPath`: the path part of a token after its fragment and line suffix.
fn heuristic_local_path(value: &str) -> Option<String> {
    let before = match value.find('#') {
        Some(index) => {
            let fragment = &value[index + 1..];
            if !fragment.is_empty() && !is_line_fragment(fragment) {
                return None;
            }
            &value[..index]
        }
        None => value,
    };
    let (path, suffix) = split_line_suffix(before);
    if !suffix.is_empty() && !path.is_empty() && !path.contains("://") {
        return Some(path.to_owned());
    }
    if before.is_empty() || before.contains(':') {
        return None;
    }
    Some(before.to_owned())
}

fn is_plausible_file_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name.starts_with('.') && name.len() > 1 {
        return true;
    }
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        FILE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
    })
}

fn is_domain_like_segment(segment: &str) -> bool {
    let parts: Vec<&str> = segment.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn is_plausible_local_path(value: &str) -> bool {
    let Some(normalized) = normalize_token(value) else {
        return false;
    };
    if is_absolute_link_path(&normalized)
        || normalized.starts_with("./")
        || normalized.starts_with("../")
        || normalized.starts_with("~/")
    {
        return true;
    }
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let Some(first) = segments.first() else {
        return false;
    };
    if segments.len() > 1 {
        let last = segments[segments.len() - 1];
        !is_domain_like_segment(first) && is_plausible_file_name(last)
    } else {
        is_plausible_file_name(first)
    }
}

/// Upstream `isFileLookingAssistantToken`.
fn is_file_looking_assistant_token(value: &str) -> bool {
    let Some(normalized) = normalize_token(value) else {
        return false;
    };
    if normalized.chars().any(char::is_whitespace)
        || normalized.contains('?')
        || normalized.contains("://")
    {
        return false;
    }
    let Some(path) = heuristic_local_path(&normalized) else {
        return false;
    };
    is_plausible_local_path(&path)
}

/// Upstream `nestedRelativeLookupQuery`: the base-relative query for a path that needs the
/// daemon's suffix lookup, or `None` when the path escapes the base or is not file-looking.
/// Authored Markdown links only look up nested relative paths (upstream
/// `resolveMissingNestedRelativeFile`); `allow_bare` also admits a bare file name, which inline
/// code looks up without a directory separator (upstream `shouldResolveDirectFileThroughSuggestions`
/// and `isAmbiguousWorkspaceCandidate`). Prose paths stay on the nested-only rule.
pub(crate) fn relative_lookup_query(
    target_path: &str,
    root: &str,
    allow_bare: bool,
) -> Option<String> {
    let root = root.trim();
    if root.is_empty() {
        return None;
    }
    let normalized_root = root.replace('\\', "/");
    let normalized_root = normalized_root.trim_end_matches('/');
    let normalized_path = target_path.replace('\\', "/");
    let prefix = format!("{normalized_root}/");
    let relative = normalized_path.strip_prefix(&prefix)?;
    if (!allow_bare && !relative.contains('/'))
        || !is_file_looking_assistant_token(&encode_uri(relative))
    {
        return None;
    }
    Some(relative.to_owned())
}

/// Image extensions the file tab previews (upstream `builtin:image`).
fn is_image_extension(extension: &str) -> bool {
    matches!(extension, "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg")
}

/// Binary extensions the daemon never serves as text (upstream `binary_mime`).
fn is_binary_extension(extension: &str) -> bool {
    matches!(extension, "pdf" | "zip" | "gz" | "mp3" | "mp4" | "woff2")
}

/// The daemon's binary sniff: control bytes or a NUL.
fn looks_binary(bytes: &[u8]) -> bool {
    let controls = bytes
        .iter()
        .filter(|&&byte| byte.is_ascii_control() && !matches!(byte, b'\t' | b'\n' | b'\r'))
        .count();
    controls * 10 > bytes.len() * 3 || bytes.contains(&0)
}

/// Whether the workspace file tab cannot display this existing local file (binary or larger
/// than the daemon's display budget), matching the daemon's file classification. Images are
/// previewed by the tab instead.
pub(crate) fn unreadable_for_file_tab(path: &Path, max_display_bytes: u64) -> bool {
    use std::io::Read;
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    if metadata.len() > max_display_bytes {
        return true;
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if is_image_extension(&extension) {
        return false;
    }
    if is_binary_extension(&extension) {
        return true;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut sample = Vec::new();
    if file.by_ref().take(8192).read_to_end(&mut sample).is_err() {
        return false;
    }
    // A sniff sample can end mid-character; complete reads stay strict, like the daemon.
    if let Err(error) = std::str::from_utf8(&sample)
        && error.error_len().is_none()
    {
        sample.truncate(error.valid_up_to());
    }
    looks_binary(&sample) || std::str::from_utf8(&sample).is_err()
}

/// Expand without stat or canonicalization. Leave symlink traversal to the editor.
pub(crate) fn expand_path(workspace: Option<&str>, path: &str) -> Option<PathBuf> {
    let resolved = if let Some(rest) = path.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME")?).join(rest)
    } else if path == "~" {
        PathBuf::from(std::env::var_os("HOME")?)
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        Path::new(workspace?).join(path)
    };
    resolved.is_absolute().then_some(resolved)
}

/// Collapse `.` and `..` without touching the filesystem, as upstream's `path.resolve` does.
pub(crate) fn collapse_path(path: &Path) -> PathBuf {
    let absolute = path.is_absolute();
    let mut collapsed = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !collapsed.pop() && !absolute {
                    collapsed.push("..");
                }
            }
            other => collapsed.push(other.as_os_str()),
        }
    }
    collapsed
}

/// Splits a normalized (`/`-separated) Windows absolute path into its root (`C:/` or
/// `//server/share`) and the remaining `/`-separated path.
fn split_windows_root(value: &str) -> Option<(String, &str)> {
    if let Some(after) = value.strip_prefix("//") {
        let mut parts = after.splitn(3, '/');
        let server = parts.next().filter(|part| !part.is_empty())?;
        let share = parts.next().filter(|part| !part.is_empty())?;
        let prefix_len = server.len() + 1 + share.len();
        let rest = after.get(prefix_len..).unwrap_or("");
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        Some((format!("//{server}/{share}"), rest))
    } else {
        let bytes = value.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/'
        {
            Some((format!("{}/", &value[..2]), &value[3..]))
        } else {
            None
        }
    }
}

/// Collapses `.` and `..` in a `/`-separated Windows absolute path, keeping its root
/// (`C:/` or `//server/share`) intact.
fn collapse_windows_path(value: &str) -> Option<String> {
    let (root, rest) = split_windows_root(value)?;
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    Some(if segments.is_empty() {
        root
    } else if root.ends_with('/') {
        format!("{root}{}", segments.join("/"))
    } else {
        format!("{root}/{}", segments.join("/"))
    })
}

/// Resolves `path` under Windows host rules even when the client runs on another OS: drive and
/// UNC paths are absolute, and relative paths join `workspace` with `/` separators.
fn resolve_windows_path(workspace: Option<&str>, path: &str) -> Option<PathBuf> {
    let trimmed = path.trim();
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        return None;
    }
    let workspace = workspace.map(str::trim).filter(|value| !value.is_empty());
    let path_windows = is_windows_absolute_path(trimmed);
    let workspace_windows = workspace.is_some_and(is_windows_absolute_path);
    if !path_windows && !workspace_windows {
        return None;
    }
    if path_windows {
        let normalized = trimmed.replace('\\', "/");
        return collapse_windows_path(&normalized).map(PathBuf::from);
    }
    let workspace = workspace?.replace('\\', "/");
    // A Windows root-relative path (`\repo\...`, or `/repo/...` for a Windows cwd) resolves from
    // the cwd's drive or share root rather than joining the cwd itself.
    if (trimmed.starts_with('\\') && !trimmed.starts_with("\\\\"))
        || (trimmed.starts_with('/') && !trimmed.starts_with("//"))
    {
        let (root, _) = split_windows_root(&workspace)?;
        let rest = trimmed[1..].replace('\\', "/");
        let combined = if root.ends_with('/') {
            format!("{root}{rest}")
        } else {
            format!("{root}/{rest}")
        };
        return collapse_windows_path(&combined).map(PathBuf::from);
    }
    if trimmed.starts_with('/') {
        // A POSIX absolute path stays under POSIX rules.
        return None;
    }
    let combined = format!(
        "{}/{}",
        workspace.trim_end_matches('/'),
        trimmed.replace('\\', "/")
    );
    collapse_windows_path(&combined).map(PathBuf::from)
}

/// The absolute path a link or tool path names, collapsed and independent of the filesystem.
pub(crate) fn resolve_path(workspace: Option<&str>, path: &str) -> Option<PathBuf> {
    if let Some(resolved) = resolve_windows_path(workspace, path) {
        return Some(resolved);
    }
    expand_path(workspace, path).map(|resolved| collapse_path(&resolved))
}

/// `resolved` relative to the workspace root, with `.` for the root itself and `/` separators;
/// `None` when it escapes the workspace (or the root is not absolute).
pub(crate) fn relative_to(root: &str, resolved: &Path) -> Option<String> {
    let resolved_text = resolved.to_string_lossy();
    let (root_path, resolved_path);
    let (root, resolved) =
        if is_windows_absolute_path(root) || is_windows_absolute_path(&resolved_text) {
            root_path = PathBuf::from(root.replace('\\', "/"));
            resolved_path = PathBuf::from(resolved_text.replace('\\', "/"));
            (root_path.as_path(), resolved_path.as_path())
        } else {
            (Path::new(root), resolved)
        };
    let root = collapse_path(root);
    let relative = resolved.strip_prefix(&root).ok()?;
    if relative.as_os_str().is_empty() {
        return Some(".".into());
    }
    Some(relative.to_string_lossy().replace('\\', "/"))
}

/// The path relative to the workspace, resolving relative names against `base` (the agent's cwd,
/// or the workspace root). Home-relative paths stay outside like upstream's
/// `isOutsideWorkspacePath`. Shared by opening a reply link and its hover help.
pub(crate) fn relative_path_to_workspace(
    workspace_root: &str,
    base: Option<&str>,
    raw: &str,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        return None;
    }
    let resolved = resolve_path(base, trimmed)?;
    relative_to(workspace_root, &resolved)
}

pub(crate) fn line_range(suffix: &str) -> Option<(u64, u64)> {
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

/// The hover help for a reply link, resolving relative paths from `base` (the agent's cwd when
/// known, otherwise the workspace root) and showing them relative to the workspace like opening
/// them does.
pub(crate) fn file_link_help_at(
    workspace: Option<&str>,
    base: Option<&str>,
    target: &str,
) -> Option<String> {
    let (path, suffix) = file_location(target)?;
    let base = base
        .map(str::trim)
        .filter(|base| !base.is_empty())
        .or(workspace);
    let home_relative = path == "~" || path.starts_with("~/") || path.starts_with("~\\");
    let mut help = if home_relative {
        // Upstream `formatFileLinkTooltipPath` shows `~` paths as written; expanding them with
        // the local HOME would show a remote host's file under this machine's home.
        path
    } else {
        let resolved = resolve_path(base, &path).unwrap_or_else(|| PathBuf::from(&path));
        workspace
            .and_then(|root| relative_path_to_workspace(root, base, &path))
            .unwrap_or_else(|| resolved.display().to_string())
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
    fn authored_line_links_distinguish_filenames_from_schemes() {
        for target in ["tel:123456789", "sms:123", "mailto:x@y"] {
            assert_eq!(file_link_path(target), None, "{target}");
        }
        for path in ["README.md", "src/a.rs", r"C:\foo\a.rs"] {
            assert_eq!(file_link_path(&format!("{path}:12")).as_deref(), Some(path));
        }
    }

    #[test]
    fn t8_numeric_scheme_target_is_not_a_file() {
        assert_eq!(file_link_path("tel:123456789"), None);
        assert_eq!(file_link_path(r"C:\foo").as_deref(), Some(r"C:\foo"));
        assert_eq!(file_link_path("C:/foo:12").as_deref(), Some("C:/foo"));
        assert_eq!(file_link_path("file:foo:12").as_deref(), Some("foo"));
        assert_eq!(file_link_path("file:///foo:12").as_deref(), Some("/foo"));
    }

    #[test]
    fn file_link_tooltips() {
        let help = |target| file_link_help_at(Some("/repo"), None, target);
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
        assert_eq!(
            file_link_help_at(None, None, "~/a.rs").as_deref(),
            Some("~/a.rs")
        );
    }

    #[test]
    fn home_relative_link_help_keeps_the_tilde_for_remote_workspaces() {
        for target in [
            "~/notes.md:3",
            "paseo-path:~/notes.md:3",
            "paseo-prose:~/notes.md:3",
        ] {
            assert_eq!(
                file_link_help_at(Some("/srv/repo"), Some("/srv/ws"), target).as_deref(),
                Some("~/notes.md:3"),
                "{target}"
            );
        }
        assert_eq!(
            file_link_help_at(Some("/repo"), None, "~").as_deref(),
            Some("~")
        );
    }

    #[test]
    fn reply_link_help_resolves_relative_paths_from_the_agent_cwd() {
        assert_eq!(
            file_link_help_at(Some("/repo"), Some("/repo/pkg"), "src/main.rs:120").as_deref(),
            Some("pkg/src/main.rs:120")
        );
        assert_eq!(
            file_link_help_at(
                Some("/repo"),
                Some("/repo/pkg"),
                &inline_code_target("src/main.rs:120").expect("a path"),
            )
            .as_deref(),
            Some("pkg/src/main.rs:120")
        );
        // Without a known cwd the workspace root stays the base.
        assert_eq!(
            file_link_help_at(Some("/repo"), None, "src/main.rs:120").as_deref(),
            Some("src/main.rs:120")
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
        for url in [
            "http://example.com",
            "hTtP://example.com",
            "HtTpS://example.com",
        ] {
            assert_eq!(inline_code_target(url).as_deref(), Some(url));
        }
        for code in [
            "normalize_acct()",
            "author.acct",
            "WHERE",
            "cargo test -p x",
            "ftp://example.com",
            "javascript:alert(1)",
            "http://",
        ] {
            assert_eq!(inline_code_target(code), None, "{code}");
        }
    }

    #[test]
    fn inline_code_ranges_find_code_outside_fences() {
        let src = "See [`任意`](https://example.org) `src/a.rs`, `author.acct`, `` `x` `` and `https://e.com`.\n\
                   ```rust\nlet p = `src/b.rs`;\n```\n\
                   ```foo``` then ` src/c.rs ` and \\`src/d.rs`\n\
                   ~~~\n`src/e.rs`\n~~~\n`src/f.rs`\n";
        let found: Vec<&str> = inline_code_ranges(src)
            .into_iter()
            .map(|range| &src[range])
            .collect();
        assert_eq!(
            found,
            [
                "任意",
                "src/a.rs",
                "author.acct",
                "`x`",
                "https://e.com",
                "foo",
                "src/c.rs",
                "src/f.rs"
            ]
        );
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
        assert_eq!(file_link_path("javascript:foo/bar"), None);
        assert_eq!(
            file_link_path("file:///tmp/a%3Fb.png?v=2#x").as_deref(),
            Some("/tmp/a?b.png")
        );
        // Only an empty or `localhost` authority names a local path.
        assert_eq!(
            file_link_path("file://localhost/tmp/a.rs").as_deref(),
            Some("/tmp/a.rs")
        );
        assert_eq!(file_link_path("file://remote.example/dir/test.rs"), None);
        let sandboxed = file_link_location;
        assert_eq!(
            sandboxed("sandbox:/tmp/my%20guide.md#L12"),
            Some(("/tmp/my guide.md".into(), Some((12, 12))))
        );
        assert_eq!(sandboxed("sandbox:relative/guide.md"), None);
        assert_eq!(sandboxed("sandbox://host/guide.md"), None);
        assert!(is_web_link("https://example.com"));
        assert!(is_web_link("HTTPS://Example.com"));
        assert!(is_web_link("hTtP://Example.com"));
        assert!(!is_web_link("file://example.com"));
        assert!(!is_web_link("src/a.rs"));
    }

    #[test]
    fn nested_suffix_queries_follow_upstream_conditions() {
        let root = "/Users/test/project";
        for allow_bare in [false, true] {
            assert_eq!(
                relative_lookup_query("/Users/test/project/schema/x.md", root, allow_bare)
                    .as_deref(),
                Some("schema/x.md")
            );
            assert_eq!(
                relative_lookup_query("/Users/test/project/docs/my file.md", root, allow_bare)
                    .as_deref(),
                Some("docs/my file.md")
            );
            assert_eq!(
                relative_lookup_query("C:/repo/schema/x.md", "C:\\repo\\", allow_bare).as_deref(),
                Some("schema/x.md")
            );
        }
        // Bare names only search when the caller admits inline-code link text.
        assert_eq!(
            relative_lookup_query("/Users/test/project/file.ts", root, false),
            None
        );
        assert_eq!(
            relative_lookup_query("/Users/test/project/file.ts", root, true).as_deref(),
            Some("file.ts")
        );
        // Paths outside the root, folders and domain-looking first segments skip.
        for path in [
            "/tmp/schema/x.md",
            "/Users/test/project/docs/guides",
            "/Users/test/project/example.com/guide.md",
        ] {
            for allow_bare in [false, true] {
                assert_eq!(
                    relative_lookup_query(path, root, allow_bare),
                    None,
                    "{path}"
                );
            }
        }
        assert_eq!(relative_lookup_query("/repo/schema/x.md", "  ", true), None);
    }

    #[test]
    fn windows_host_paths_resolve_on_any_client() {
        assert_eq!(
            resolve_path(Some("C:/repo"), "Cargo.toml"),
            Some(PathBuf::from("C:/repo/Cargo.toml"))
        );
        assert_eq!(
            resolve_path(Some(r"C:\repo"), r"src\main.rs"),
            Some(PathBuf::from("C:/repo/src/main.rs"))
        );
        assert_eq!(
            resolve_path(Some(r"\\server\share\repo"), "Cargo.toml"),
            Some(PathBuf::from("//server/share/repo/Cargo.toml"))
        );
        assert_eq!(
            resolve_path(None, r"\\server\share\notes.md"),
            Some(PathBuf::from("//server/share/notes.md"))
        );
        assert_eq!(
            resolve_path(Some("C:/repo"), "../shared/notes.md"),
            Some(PathBuf::from("C:/shared/notes.md"))
        );
        // POSIX paths keep their existing resolution.
        assert_eq!(
            resolve_path(Some("/repo"), "src/main.rs"),
            Some(PathBuf::from("/repo/src/main.rs"))
        );
        assert_eq!(
            relative_path_to_workspace("C:\\repo", Some("C:\\repo\\pkg"), "src/main.rs"),
            Some("pkg/src/main.rs".into())
        );
    }

    #[test]
    fn windows_root_relative_paths_resolve_from_the_cwd_drive_root() {
        assert_eq!(
            resolve_path(Some("C:/repo/pkg"), r"\repo\docs\notes.md"),
            Some(PathBuf::from("C:/repo/docs/notes.md"))
        );
        assert_eq!(
            resolve_path(Some("C:/repo/pkg"), "/repo/docs/notes.md"),
            Some(PathBuf::from("C:/repo/docs/notes.md"))
        );
        assert_eq!(
            resolve_path(Some(r"\\nas\share\repo\pkg"), r"\repo\docs\notes.md"),
            Some(PathBuf::from("//nas/share/repo/docs/notes.md"))
        );
        // A POSIX cwd keeps `/...` as a POSIX absolute path.
        assert_eq!(
            resolve_path(Some("/repo/pkg"), "/repo/docs/notes.md"),
            Some(PathBuf::from("/repo/docs/notes.md"))
        );
    }

    #[test]
    fn file_looking_tokens_match_upstream_heuristics() {
        assert!(is_file_looking_assistant_token("schema/x.md"));
        assert!(is_file_looking_assistant_token("docs/my%20file.md"));
        assert!(is_file_looking_assistant_token("./scripts/run"));
        for token in [
            "docs/guides",
            "schema/x",
            "example.com/guide.md",
            "a b.txt",
            "note.md?x=1",
            "https://example.com/x.md",
        ] {
            assert!(!is_file_looking_assistant_token(token), "{token}");
        }
    }

    #[test]
    fn unreadable_files_match_daemon_classification() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "hello\n").unwrap();
        assert!(!unreadable_for_file_tab(&text, 1024));
        let image = dir.path().join("logo.png");
        std::fs::write(&image, "not really an image").unwrap();
        assert!(!unreadable_for_file_tab(&image, 1024));
        let binary = dir.path().join("data.dat");
        std::fs::write(&binary, [0_u8, 1, 2, 3]).unwrap();
        assert!(unreadable_for_file_tab(&binary, 1024));
        let large = dir.path().join("large.txt");
        std::fs::write(&large, "1234567890").unwrap();
        assert!(unreadable_for_file_tab(&large, 5));
        assert!(!unreadable_for_file_tab(
            &dir.path().join("missing.txt"),
            1024
        ));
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
        let found = prose_links("see docs/a%20b.md", None);
        assert_eq!(found.len(), 1);
        let target = inline_code_target("docs/a%20b.md").expect("a path");
        assert_eq!(file_link_path(&target).as_deref(), Some("docs/a%20b.md"));
        assert_eq!(
            file_link_path(&inline_code_target("src/a.rs:12").expect("a path")).as_deref(),
            Some("src/a.rs")
        );
    }
}
