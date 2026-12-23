//! Links in terminal output: web addresses, OSC 8 hyperlinks and paths of files on the host
//! (upstream `terminal/local-links/` and xterm.js's web links).

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::LazyLock;

use paseo_protocol::{
    DirectorySuggestionEntry, DirectorySuggestionKind, DirectorySuggestionMatchMode,
    DirectorySuggestionsRequest,
};
use regex::Regex;

use crate::bridge::BridgeCommand;
use crate::file_links::{self, TerminalPath};
use crate::sidebar_actions::{LinkAction, open_timeline_link_at, run_timeline_link};
use crate::state::State;
use crate::terminal::{Point, Screen, terminal_workspace};

/// Upstream `MAX_LINE_LENGTH`: a longer line has no file links.
const MAX_LINE_LENGTH: usize = 2_000;
/// Upstream `MAX_LINK_LENGTH`; also how far a wrapped line is followed each way for a path.
const MAX_LINK_LENGTH: usize = 500;
/// How far xterm.js follows a wrapped line each way for a web address.
const MAX_WEB_LENGTH: usize = 2_048;
/// The OSC 8 links remembered per terminal.
const MAX_HYPERLINKS: usize = 1_000;

/// xterm.js's web link pattern.
static WEB: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r#"(?:https?|HTTPS?)://[^\s"'!*(){}|\\^<>`]*[^\s"':,.!?{}|\\^~\[\]`()<>]"#)
});

/// Upstream `linkSuffixRegex`: a line and column after a path, as compilers and tools print it.
static SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    let clauses = [
        r#"(?::|#| |['"],|, )(?<row0>[0-9]+)(?:[:.][0-9]+(?:-(?:(?<end0>[0-9]+)\.)?[0-9]+)?)?"#,
        r#"['"]?(?:,? |: ?| on )lines? (?<row1>[0-9]+)(?:-(?<end1>[0-9]+))?(?:,? (?:col(?:umn)?|characters?) [0-9]+(?:-[0-9]+)?)?"#,
        r"(?::? ?[\[\(](?<row2>[0-9]+)(?:(?:, ?|:)[0-9]+)?[\]\)])",
    ];
    pattern(&clauses.join("|").replace(' ', "[\u{a0} ]"))
});

/// Upstream `linkWithSuffixPathCharacters`.
static BEFORE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?:file:///)?[^\s|<>\[({][^\s|<>]*$"));

/// Upstream `unixLocalLinkClause`.
static UNIX_PATH: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?:(?:\.\.?|~|file://)|(?:[^\x00<>?\s!`&*()\[\]'":;\\][^\x00<>?\s!`&*()'":;\\]*))?(?:/[^\x00<>?\s!`&*()'":;\\]+)+"#,
    )
});

/// Upstream `winLocalLinkClause`.
static WINDOWS_PATH: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?:(?:(?:\\\\\?\\|file:///)?[a-zA-Z]:|\.\.?|~)|(?:[^\x00<>?|/\s!`&*()\[\]'":;][^\x00<>?|/\s!`&*()'":;]*))?(?:[\\/][^\x00<>?|/\s!`&*()'":;]+)+"#,
    )
});

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid link pattern")
}

/// A path found in a line, with the lines its suffix names.
#[derive(Debug, PartialEq, Eq)]
struct PathMatch {
    /// The path with its suffix.
    range: Range<usize>,
    path: Range<usize>,
    lines: Option<(u64, Option<u64>)>,
}

/// Upstream `detectTerminalLocalLinks`.
fn paths(line: &str) -> Vec<PathMatch> {
    let mut found = Vec::new();
    for captures in SUFFIX.captures_iter(line) {
        let Some(suffix) = captures.get(0) else {
            continue;
        };
        let number = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| captures.name(name))
                .and_then(|value| value.as_str().parse::<u64>().ok())
        };
        let start = number(&["row0", "row1", "row2"]).filter(|row| *row > 0);
        let end = number(&["end0", "end1"]);
        let lines = start.map(|start| (start, end.filter(|end| *end >= start)));
        let Some(before) = BEFORE_SUFFIX.find(&line[..suffix.start()]) else {
            continue;
        };
        let quotes = before.as_str().len() - before.as_str().trim_start_matches(['\'', '"']).len();
        let from = before.start() + quotes;
        if from == suffix.start() {
            continue;
        }
        let mut push = |from: usize| {
            found.push(PathMatch {
                range: from..suffix.end(),
                path: from..suffix.start(),
                lines,
            });
        };
        push(from);
        // `[src/main.rs:12]` and `foo(src/main.rs:12` also hold a path after the bracket.
        let path = &line[from..suffix.start()];
        for (at, _) in path.match_indices(['[', '(']) {
            if !matches!(path.as_bytes().get(at + 1), None | Some(b']' | b')')) {
                push(from + at + 1);
            }
        }
    }
    for pattern in [&*UNIX_PATH, &*WINDOWS_PATH] {
        let mut plain = Vec::new();
        for path in pattern.find_iter(line) {
            let mut range = path.range();
            let side = path.as_str().starts_with("a/") || path.as_str().starts_with("b/");
            if ((line.starts_with("--- a/") || line.starts_with("+++ b/")) && range.start == 4)
                || (line.starts_with("diff --git") && side)
            {
                range.start += 2;
            }
            if range.is_empty() || found.iter().any(|other| overlap(&other.range, &range)) {
                continue;
            }
            plain.push(PathMatch {
                range: range.clone(),
                path: range,
                lines: None,
            });
        }
        found.extend(plain);
    }
    found.sort_by_key(|path| path.range.start);
    found
}

fn overlap<T: PartialOrd>(a: &Range<T>, b: &Range<T>) -> bool {
    a.start < b.end && b.start < a.end
}

/// A line of text as the program wrote it: soft-wrapped rows joined, and the absolute line and
/// columns each byte shows at.
#[derive(Default)]
pub(crate) struct LogicalLine {
    pub text: String,
    pub cells: Vec<(usize, u16, u16)>,
}

impl LogicalLine {
    /// The cells `range` covers, one span a row.
    fn spans(&self, range: &Range<usize>) -> Vec<(usize, u16, u16)> {
        let mut spans: Vec<(usize, u16, u16)> = Vec::new();
        for &(line, from, to) in self.cells.get(range.clone()).unwrap_or_default() {
            match spans.last_mut() {
                Some(last) if last.0 == line => last.2 = last.2.max(to),
                _ => spans.push((line, from, to)),
            }
        }
        spans
    }
}

/// Whether the pointer's place is on one of `spans`.
fn covers(spans: &[(usize, u16, u16)], at: Point) -> bool {
    spans
        .iter()
        .any(|&(line, from, to)| line == at.line && (from..to).contains(&at.col))
}

/// Whether two links share a cell.
fn meet(a: &[(usize, u16, u16)], b: &[(usize, u16, u16)]) -> bool {
    a.iter().any(|a| {
        b.iter()
            .any(|b| a.0 == b.0 && overlap(&(a.1..a.2), &(b.1..b.2)))
    })
}

/// What a link opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Web(String),
    /// A path on the host, as `file_links` writes one found in code.
    File(String),
}

/// Whether a path is known to be a link.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Check {
    /// Not looked up yet.
    Open,
    /// Waiting on the host's answer to this request.
    Asked(String),
    Found(Target),
    Missing,
}

/// A stretch of the line under the pointer that is, or may be, a link.
#[derive(Clone, Debug)]
struct Candidate {
    spans: Vec<(usize, u16, u16)>,
    /// The suffix the host looks a relative path up by, and the lines it names.
    query: Option<(String, String)>,
    check: Check,
}

/// The links in `line`, and the paths in `near`, the part of it closer to the pointer.
fn candidates(line: &LogicalLine, near: &LogicalLine, root: &str) -> Vec<Candidate> {
    let mut found = Vec::new();
    for web in WEB.find_iter(&line.text) {
        if let Some(url) = crate::browser::validated_url(web.as_str()) {
            found.push(Candidate {
                spans: line.spans(&web.range()),
                query: None,
                check: Check::Found(Target::Web(url)),
            });
        }
    }
    if near.text.chars().count() > MAX_LINE_LENGTH {
        return found;
    }
    let web = found.len();
    for path in paths(&near.text) {
        let written = &near.text[path.path.clone()];
        if written.chars().count() > MAX_LINK_LENGTH
            || written.ends_with(['[', ']', '"', '\'', '.'])
        {
            continue;
        }
        let spans = near.spans(&path.range);
        if found[..web].iter().any(|web| meet(&web.spans, &spans)) {
            continue;
        }
        // `src/main.rs#L42` names its line; another fragment is left out.
        let (written, fragment) = written.split_once('#').unwrap_or((written, ""));
        let lines = path
            .lines
            .or_else(|| file_links::line_range(fragment).map(|(start, end)| (start, Some(end))));
        let suffix = match lines {
            Some((start, Some(end))) if end > start => format!(":{start}-{end}"),
            Some((start, _)) => format!(":{start}"),
            None => String::new(),
        };
        let (query, check) = match file_links::terminal_path(written, root) {
            Some(TerminalPath::Direct(path)) => (
                None,
                Check::Found(Target::File(file_links::inline_path_target(&path, &suffix))),
            ),
            Some(TerminalPath::Lookup(query)) => (Some((query, suffix)), Check::Open),
            None => continue,
        };
        found.push(Candidate {
            spans,
            query,
            check,
        });
    }
    found
}

/// The links around the pointer in one terminal.
#[derive(Default)]
pub(crate) struct Links {
    /// The visible cell under the pointer.
    pub pointer: Option<(u16, u16)>,
    /// The line the candidates were found in: where it was read from, and its text.
    line: Option<(usize, String)>,
    candidates: Vec<Candidate>,
    /// The link under the pointer.
    pub hovered: Option<Hovered>,
    /// The link the held press started on.
    pressed: Option<Target>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hovered {
    pub spans: Vec<(usize, u16, u16)>,
    pub target: Target,
}

impl Links {
    /// Finds the link under the pointer, and returns the path the host must look up to tell.
    fn update(&mut self, screen: &mut Screen, root: &str) -> Option<String> {
        self.hovered = None;
        let Some((row, col)) = self.pointer else {
            self.line = None;
            self.candidates.clear();
            return None;
        };
        let at = Point {
            line: screen.line_at(row),
            col,
        };
        if let Some(link) = screen.hyperlink_at(at) {
            self.hovered = Some(link);
            return None;
        }
        let line = screen.logical_line(at.line, MAX_WEB_LENGTH);
        // Which paths of a long line are near changes with the pointer's row.
        let start = match line.cells.first() {
            Some(cell) if line.text.len() <= MAX_LINK_LENGTH => cell.0,
            _ => at.line,
        };
        if self
            .line
            .as_ref()
            .is_none_or(|(known, text)| *known != start || *text != line.text)
        {
            let known = std::mem::take(&mut self.candidates);
            let near = screen.logical_line(at.line, MAX_LINK_LENGTH);
            self.candidates = candidates(&line, &near, root);
            // A line still being written keeps what the host said about its paths.
            for candidate in &mut self.candidates {
                if candidate.query.is_some()
                    && let Some(known) = known.iter().find(|known| known.query == candidate.query)
                {
                    candidate.check = known.check.clone();
                }
            }
            self.line = Some((start, line.text));
        }
        for candidate in &self.candidates {
            if !covers(&candidate.spans, at) {
                continue;
            }
            match &candidate.check {
                Check::Found(target) => {
                    self.hovered = Some(Hovered {
                        spans: candidate.spans.clone(),
                        target: target.clone(),
                    });
                    return None;
                }
                Check::Open => return candidate.query.as_ref().map(|(query, _)| query.clone()),
                Check::Asked(_) => return None,
                Check::Missing => {}
            }
        }
        None
    }

    fn set_check(&mut self, query: &str, check: &Check) {
        for candidate in &mut self.candidates {
            if candidate.check == Check::Open
                && candidate.query.as_ref().is_some_and(|(q, _)| q == query)
            {
                candidate.check = check.clone();
            }
        }
    }
}

/// Moves the pointer to visible `cell` of a terminal, or off its text.
pub(crate) fn point(state: &mut State, terminal_id: &str, cell: Option<(u16, u16)>) {
    let Some(view) = state.terminals.views.get_mut(terminal_id) else {
        return;
    };
    view.links.pointer = cell;
    refresh(state, terminal_id);
}

/// Looks again for a link under the pointer: it moved, or the text under it did.
pub(crate) fn refresh(state: &mut State, terminal_id: &str) {
    let Some((server_id, _, root)) = terminal_workspace(state) else {
        return;
    };
    // Each turn settles at least one candidate, or waits for the host.
    loop {
        let Some(view) = state.terminals.views.get_mut(terminal_id) else {
            return;
        };
        let Some(query) = view.links.update(&mut view.screen, &root) else {
            return;
        };
        let request_id = paseo_client::new_request_id();
        // The daemon checks for a bare name's exact file only when the query is rooted.
        let asked = if query.contains('/') {
            query.clone()
        } else {
            format!("./{query}")
        };
        let request = DirectorySuggestionsRequest {
            request_id: request_id.clone(),
            cwd: Some(root.clone()),
            query: asked,
            include_files: Some(true),
            include_directories: Some(false),
            match_mode: Some(DirectorySuggestionMatchMode::Suffix),
            limit: Some(1),
        };
        let command = match &server_id {
            Some(host) if crate::state::displayed_host(state) != Some(host.as_str()) => {
                BridgeCommand::RemoteDirectorySuggestions {
                    server_id: host.clone(),
                    request,
                }
            }
            _ => BridgeCommand::DirectorySuggestions(request),
        };
        let sent = state
            .bridge_commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok());
        let check = if sent {
            Check::Asked(request_id)
        } else {
            Check::Missing
        };
        if let Some(view) = state.terminals.views.get_mut(terminal_id) {
            view.links.set_check(&query, &check);
        }
    }
}

/// Takes the host's answer about a path in a terminal. Returns whether it was one.
pub(crate) fn finish_lookup(
    state: &mut State,
    request_id: &str,
    entries: &[DirectorySuggestionEntry],
) -> bool {
    let Some((_, _, root)) = terminal_workspace(state) else {
        return false;
    };
    let found = entries
        .iter()
        .find(|entry| entry.kind == DirectorySuggestionKind::File)
        .map(|entry| crate::sidebar_actions::join_workspace_path(&root, &entry.path));
    let mut answered = None;
    for (terminal_id, view) in &mut state.terminals.views {
        for candidate in &mut view.links.candidates {
            if !matches!(&candidate.check, Check::Asked(id) if id == request_id) {
                continue;
            }
            answered = Some(terminal_id.clone());
            candidate.check = match (&found, &candidate.query) {
                (Some(path), Some((_, suffix))) => {
                    Check::Found(Target::File(file_links::inline_path_target(path, suffix)))
                }
                _ => Check::Missing,
            };
        }
    }
    let Some(terminal_id) = answered else {
        return false;
    };
    refresh(state, &terminal_id);
    true
}

/// Remembers the link a press starts on.
pub(crate) fn press(state: &mut State, terminal_id: &str, cell: Option<(u16, u16)>) {
    point(state, terminal_id, cell);
    if let Some(view) = state.terminals.views.get_mut(terminal_id) {
        view.links.pressed = view.links.hovered.as_ref().map(|link| link.target.clone());
    }
}

/// Opens the link a click pressed and released on; `beside` opens a file to the side.
pub(crate) fn release(
    state: &mut State,
    terminal_id: &str,
    cell: Option<(u16, u16)>,
    beside: bool,
) {
    point(state, terminal_id, cell);
    let Some(view) = state.terminals.views.get_mut(terminal_id) else {
        return;
    };
    let Some(pressed) = view.links.pressed.take() else {
        return;
    };
    if view.links.hovered.as_ref().map(|link| &link.target) != Some(&pressed) {
        return;
    }
    let Some((server_id, _, root)) = terminal_workspace(state) else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    match pressed {
        Target::File(target) if beside => run_timeline_link(
            state,
            server_id.as_deref(),
            &target,
            Some(&root),
            LinkAction::Side,
        ),
        Target::Web(target) | Target::File(target) => {
            open_timeline_link_at(state, server_id.as_deref(), &target, Some(&root));
        }
    }
}

/// Forgets a press that turned into a selection.
pub(crate) fn cancel_press(state: &mut State, terminal_id: &str) {
    if let Some(view) = state.terminals.views.get_mut(terminal_id) {
        view.links.pressed = None;
    }
}

/// An OSC 8 hyperlink. The emulator does not keep them with its cells, so a link holds while
/// the text it was written over is still there.
pub(crate) struct Hyperlink {
    pub start: Point,
    pub end: Point,
    pub url: String,
    pub text: String,
}

/// The OSC 8 hyperlinks a program wrote.
#[derive(Default)]
pub(crate) struct Hyperlinks {
    /// The link being written.
    pub open: Option<(Point, String)>,
    pub links: VecDeque<Hyperlink>,
}

impl Hyperlinks {
    pub(crate) fn push(&mut self, link: Hyperlink) {
        // A program redrawing its screen writes the same link again.
        self.links
            .retain(|known| known.start != link.start || known.end != link.end);
        if self.links.len() >= MAX_HYPERLINKS {
            self.links.pop_front();
        }
        self.links.push_back(link);
    }
}

/// The address an OSC 8 sequence starts a link to, `None` when it ends one. As in xterm.js only
/// web addresses link. The outer `None` is another sequence.
pub(crate) fn osc8_url(params: &[&[u8]]) -> Option<Option<String>> {
    let [b"8", _, url @ ..] = params else {
        return None;
    };
    // The emulator splits at every `;`, and an address may hold some.
    let url = String::from_utf8_lossy(&url.join(&b';')).into_owned();
    Some(
        Some(url)
            .filter(|url| file_links::is_web_link(url))
            .and_then(|url| crate::browser::validated_url(&url)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(line: &str) -> Vec<(&str, &str)> {
        paths(line)
            .into_iter()
            .map(|path| (&line[path.path], &line[path.range]))
            .collect()
    }

    #[test]
    fn paths_and_their_lines_are_found_as_upstream_does() {
        assert_eq!(
            found("error at src/main.rs:12:3"),
            [("src/main.rs", "src/main.rs:12:3")]
        );
        let python = "File \"app/run.py\", line 42";
        assert_eq!(found(python), [("app/run.py", "app/run.py\", line 42")]);
        assert_eq!(paths(python)[0].lines, Some((42, None)));
        assert_eq!(paths("a.ts:3.1-9.2")[0].lines, Some((3, Some(9))));
        assert_eq!(paths("a/b.cs(12,3)")[0].lines, Some((12, None)));
        // The bracket's inside is a path of its own.
        assert_eq!(
            found("at run(src/a.js:3").last(),
            Some(&("src/a.js", "src/a.js:3"))
        );
        assert_eq!(
            found("modified ./src/a.rs, ../b/c.rs"),
            [("./src/a.rs,", "./src/a.rs,"), ("../b/c.rs", "../b/c.rs")]
        );
        assert_eq!(found("--- a/src/x.rs"), [("src/x.rs", "src/x.rs")]);
        assert_eq!(
            found("diff --git a/x/y.rs b/x/y.rs"),
            [("x/y.rs", "x/y.rs"), ("x/y.rs", "x/y.rs")]
        );
        assert_eq!(
            found("in C:\\work\\a.txt"),
            [("C:\\work\\a.txt", "C:\\work\\a.txt")]
        );
        assert!(found("nothing here").is_empty());
    }

    #[test]
    fn a_fragment_names_the_line() {
        let line = |text: &str| LogicalLine {
            text: text.to_owned(),
            cells: vec![(0, 0, 1); text.len()],
        };
        let query = |text: &str| {
            candidates(&line(text), &line(text), "/work")[0]
                .query
                .clone()
        };
        let asked = |path: &str, lines: &str| Some((path.to_owned(), lines.to_owned()));
        assert_eq!(query("src/main.rs#L42"), asked("src/main.rs", ":42"));
        assert_eq!(query("src/main.rs#L4-L9"), asked("src/main.rs", ":4-9"));
        assert_eq!(query("docs/a.md#usage"), asked("docs/a.md", ""));
        assert_eq!(
            candidates(&line("/tmp/a.rs#L3"), &line("/tmp/a.rs#L3"), "/work")[0].check,
            Check::Found(Target::File("paseo-path:/tmp/a.rs:3".into()))
        );
    }

    #[test]
    fn only_plausible_paths_are_looked_up() {
        let path = |path: &str| file_links::terminal_path(path, "/work");
        let direct = |path: &str| Some(TerminalPath::Direct(path.to_owned()));
        let lookup = |path: &str| Some(TerminalPath::Lookup(path.to_owned()));
        assert_eq!(path("/etc/hosts"), direct("/etc/hosts"));
        assert_eq!(path("~/notes.md"), direct("~/notes.md"));
        assert_eq!(path("file:///tmp/a%20b.txt"), direct("/tmp/a b.txt"));
        assert_eq!(path("./src/../a.rs"), lookup("a.rs"));
        assert_eq!(path("Cargo.toml"), lookup("Cargo.toml"));
        for none in ["../a.rs", "and/or", "12", "//host/x", "a:b.rs"] {
            assert_eq!(path(none), None, "{none}");
        }
    }

    #[test]
    fn an_osc_8_sequence_starts_and_ends_a_web_link() {
        let url = |params: &[&[u8]]| osc8_url(params);
        assert_eq!(
            url(&[b"8", b"", b"https://a.test/x", b"y"]),
            Some(Some("https://a.test/x;y".into()))
        );
        assert_eq!(url(&[b"8", b"", b""]), Some(None));
        assert_eq!(url(&[b"8", b"", b"file:///etc/hosts"]), Some(None));
        assert_eq!(url(&[b"7", b"file:///x"]), None);
    }
}
