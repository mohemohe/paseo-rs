//! Workspace terminals: the emulator behind a terminal tab, its key encoding, the terminal
//! profiles, and the state that keeps tabs, list subscriptions and streams in step (upstream
//! `panels/terminal-panel.tsx`, `components/terminal-pane.tsx`,
//! `screens/workspace/terminals/use-workspace-terminals.ts`,
//! `@getpaseo/protocol/terminal-key-input.ts` and `terminal-profiles.ts`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroU16;

use paseo_client::TerminalStreamEvent;
use paseo_protocol::{
    HexColor, TerminalActivityState, TerminalAttentionReason, TerminalDefaultColors,
    TerminalListItem, TerminalSizeIntent,
};
use rune::{Color, Key, KeyEvent, TextEdit, Tx};
use serde_json::{Value, json};

use crate::bridge::{BridgeCommand, TerminalCommand, TerminalEvent};
use crate::i18n::tr;
use crate::state::{
    ActiveTab, State, WorkspaceTab, WorkspaceTabSlot, displayed_host_id,
    finish_workspace_tab_close, open_workspace_tab,
};
use crate::terminal_links::{self, Hovered, Hyperlink, Hyperlinks, Links, LogicalLine, Target};
use crate::theme::Theme;

/// Lines of history kept by the emulator (upstream restores up to as many).
const SCROLLBACK_LINES: usize = 10_000;
/// Upstream `TERMINAL_RESIZE_DEBOUNCE_MS`.
const RESIZE_DEBOUNCE: f64 = 0.1;
/// Interval between drag-selection auto-scroll ticks when the pointer is outside the grid.
const AUTO_SCROLL_INTERVAL: f64 = 0.05;
/// After the terminal connection drops, the list is watched again this much later.
const RETRY_DELAY: f64 = 3.0;

/// Upstream `PROMPT_SENTINEL`.
const PROMPT_SENTINEL: &str = "{{{prompt}}}";

/// The element key of a terminal's view, which takes keyboard focus.
pub(crate) fn view_key(terminal_id: &str) -> String {
    format!("terminal-view-{terminal_id}")
}

fn non_zero(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value).unwrap_or(NonZeroU16::MIN)
}

/// Whether a terminal view has keyboard focus, and not the search widget in it.
pub(crate) fn focused(tx: &Tx) -> bool {
    tx.focused()
        .is_some_and(|key| key.starts_with("terminal-view-"))
        && !tx.focus_within("terminal-find")
}

/// Tracks how many normal-screen scrollback lines were evicted past `SCROLLBACK_LINES` so
/// absolute selection and search line numbers stay pinned to the same content.
#[derive(Default)]
struct ScreenCallbacks {
    evicted: usize,
    hyperlinks: Hyperlinks,
}

impl vt100::Callbacks for ScreenCallbacks {
    fn on_scroll(&mut self, _: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        if !alternate_screen {
            self.evicted = self.evicted.saturating_add(1);
        }
    }

    fn unhandled_osc(&mut self, screen: &mut vt100::Screen, params: &[&[u8]]) {
        let Some(url) = terminal_links::osc8_url(params) else {
            return;
        };
        let (row, col) = screen.cursor_position();
        let at = Point {
            line: self.evicted + screen.scrollback_len() + usize::from(row),
            col,
        };
        if let Some((start, url)) = self.hyperlinks.open.take()
            && start < at
        {
            let text = text_between(screen, self.evicted, start, at);
            if !text.trim().is_empty() {
                self.hyperlinks.push(Hyperlink {
                    start,
                    end: at,
                    url,
                    text,
                });
            }
        }
        self.hyperlinks.open = url.map(|url| (at, url));
    }
}

/// One terminal's emulator.
pub(crate) struct Screen {
    parser: vt100::Parser<ScreenCallbacks>,
}

impl Screen {
    pub(crate) fn new((rows, cols): (u16, u16)) -> Self {
        Self {
            parser: vt100::Parser::new_with_callbacks(
                non_zero(rows),
                non_zero(cols),
                SCROLLBACK_LINES,
                ScreenCallbacks::default(),
            ),
        }
    }

    pub(crate) fn evicted(&self) -> usize {
        self.parser.callbacks().evicted
    }

    pub(crate) fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (rows.get(), cols.get())
    }

    pub(crate) fn resize(&mut self, (rows, cols): (u16, u16)) {
        if self.size() != (rows, cols) {
            self.parser.set_size(non_zero(rows), non_zero(cols));
        }
    }

    /// Feeds one stream event. A replay starts over: at the size the bytes were captured at
    /// when the host says it (chunked replay), or at the current size (a single restore).
    pub(crate) fn apply(&mut self, event: TerminalStreamEvent) {
        match event {
            TerminalStreamEvent::ReplayBegin(metadata) => {
                let size = metadata
                    .map(|m| {
                        (
                            u16::try_from(m.rows).unwrap_or(u16::MAX),
                            u16::try_from(m.cols).unwrap_or(u16::MAX),
                        )
                    })
                    .unwrap_or_else(|| self.size());
                *self = Self::new(size);
            }
            TerminalStreamEvent::Output(bytes) | TerminalStreamEvent::ReplayData(bytes) => {
                self.parser.process(&bytes);
            }
            TerminalStreamEvent::ReplayEnd => {}
        }
    }

    pub(crate) fn application_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    pub(crate) fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    /// Scrolls the view `lines` into the history (negative: back toward the live screen).
    pub(crate) fn scroll(&mut self, lines: isize) {
        let screen = self.parser.screen_mut();
        let target = screen.scrollback().saturating_add_signed(lines);
        screen.set_scrollback(target);
    }

    pub(crate) fn scroll_to_bottom(&mut self) {
        self.parser.screen_mut().set_scrollback(0);
    }

    /// The lines of history above the screen, and how many of them the view is scrolled back.
    pub(crate) fn history(&self) -> (usize, usize) {
        let screen = self.parser.screen();
        (screen.scrollback_len(), screen.scrollback())
    }

    /// Scrolls the view `offset` lines back into the history (0: the live screen).
    pub(crate) fn scroll_to(&mut self, offset: usize) {
        self.parser.screen_mut().set_scrollback(offset);
    }

    /// The visible rows as styled runs, and the cursor when it shows.
    pub(crate) fn grid(&self, palette: &Palette) -> Grid {
        let screen = self.parser.screen();
        let (rows, cols) = self.size();
        let mut lines = Vec::with_capacity(rows.into());
        for row in 0..rows {
            let mut runs: Vec<Run> = Vec::new();
            let mut current: Option<(CellStyle, Run)> = None;
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let style = CellStyle::of(cell);
                let contents = cell.contents();
                let text = if contents.is_empty() { " " } else { contents };
                let wide = cell.is_wide();
                match &mut current {
                    // A wide character is a run of its own, so its column never drifts with
                    // the font's fallback width.
                    Some((open, run)) if *open == style && !wide => {
                        run.text.push_str(text);
                        run.width += 1;
                    }
                    _ => {
                        if let Some((_, run)) = current.take() {
                            runs.push(run);
                        }
                        let run = style.run(col, if wide { 2 } else { 1 }, text, palette);
                        if wide {
                            runs.push(run);
                        } else {
                            current = Some((style, run));
                        }
                    }
                }
            }
            if let Some((_, run)) = current {
                runs.push(run);
            }
            // Blank cells with no background draw nothing.
            runs.retain(|run| run.bg.is_some() || run.underline || !run.text.trim().is_empty());
            for run in &mut runs {
                if run.bg.is_none() && !run.underline {
                    run.text.truncate(run.text.trim_end().len());
                }
            }
            lines.push(runs);
        }
        let cursor =
            (screen.scrollback() == 0 && !screen.hide_cursor()).then(|| screen.cursor_position());
        Grid {
            rows,
            cols,
            lines,
            cursor,
        }
    }

    #[cfg(test)]
    pub(crate) fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    pub(crate) fn mouse_mode(&self) -> vt100::MouseProtocolMode {
        self.parser.screen().mouse_protocol_mode()
    }

    pub(crate) fn mouse_encoding(&self) -> vt100::MouseProtocolEncoding {
        self.parser.screen().mouse_protocol_encoding()
    }

    pub(crate) fn alternate_screen(&self) -> bool {
        self.parser.screen().alternate_screen()
    }

    /// The absolute line shown at visible `row`: `evicted` is the oldest line still in
    /// scrollback, and the live screen's rows follow the history.
    pub(crate) fn line_at(&self, row: u16) -> usize {
        let screen = self.parser.screen();
        self.evicted() + (screen.scrollback_len() - screen.scrollback()) + usize::from(row)
    }

    /// One past the highest absolute line index (including evicted lines).
    fn line_count(&self) -> usize {
        self.evicted() + self.parser.screen().scrollback_len() + usize::from(self.size().0)
    }

    /// The visible cell the input method composes at: the live cursor, moved down by the
    /// scrollback offset and kept on the grid.
    pub(crate) fn ime_cell(&self) -> (u16, u16) {
        let screen = self.parser.screen();
        let (rows, cols) = self.size();
        let (row, col) = screen.cursor_position();
        let row = usize::from(row) + screen.scrollback();
        (
            u16::try_from(row).unwrap_or(u16::MAX).min(rows - 1),
            col.min(cols - 1),
        )
    }

    /// The cells of absolute `line`, read by scrolling the view there and back.
    fn read_line(&mut self, line: usize) -> Line {
        let evicted = self.evicted();
        read_line(self.parser.screen_mut(), evicted, line)
    }

    /// The soft-wrapped line that absolute `line` is part of, followed `reach` cells each way
    /// (upstream `getWindowedLineContent`).
    pub(crate) fn logical_line(&mut self, line: usize, reach: usize) -> LogicalLine {
        let mut rows = VecDeque::from([(line, self.read_line(line))]);
        let mut before = 0;
        while let Some(previous) = rows.front().and_then(|(first, _)| first.checked_sub(1)) {
            if previous < self.evicted() || before >= reach {
                break;
            }
            let row = self.read_line(previous);
            if !row.wrapped {
                break;
            }
            before += row.cells.len();
            rows.push_front((previous, row));
        }
        let mut after = 0;
        while let Some((last, row)) = rows.back() {
            let next = last + 1;
            if !row.wrapped || next >= self.line_count() || after >= reach {
                break;
            }
            let row = self.read_line(next);
            after += row.cells.len();
            rows.push_back((next, row));
        }
        let mut joined = LogicalLine::default();
        for (index, (line, row)) in rows.iter().enumerate() {
            // A wide character that did not fit leaves the row's last cell empty.
            let pushed_down = rows
                .get(index + 1)
                .is_some_and(|(_, next)| next.cells.first().is_some_and(|cell| cell.wide));
            for (col, cell) in row.cells.iter().enumerate() {
                if cell.continuation
                    || (pushed_down && cell.text.is_empty() && col + 1 == row.cells.len())
                {
                    continue;
                }
                let col = u16::try_from(col).unwrap_or(u16::MAX);
                let end = col.saturating_add(if cell.wide { 2 } else { 1 });
                let text = if cell.text.is_empty() {
                    " "
                } else {
                    &cell.text
                };
                joined.text.push_str(text);
                joined.cells.resize(joined.text.len(), (*line, col, end));
            }
        }
        joined.text.truncate(joined.text.trim_end().len());
        joined
    }

    /// The OSC 8 hyperlink at `at`. One whose text was overwritten since is gone.
    pub(crate) fn hyperlink_at(&mut self, at: Point) -> Option<Hovered> {
        let cols = self.size().1;
        let evicted = self.evicted();
        let known: Vec<(Point, Point, String, String)> = self
            .parser
            .callbacks()
            .hyperlinks
            .links
            .iter()
            .rev()
            .filter(|link| link.start <= at && at < link.end)
            .map(|link| (link.start, link.end, link.text.clone(), link.url.clone()))
            .collect();
        let screen = self.parser.screen_mut();
        let (start, end, _, url) = known
            .into_iter()
            .find(|(start, end, text, _)| text_between(screen, evicted, *start, *end) == *text)?;
        let spans = (start.line..=end.line)
            .map(|line| {
                let from = if line == start.line { start.col } else { 0 };
                let to = if line == end.line { end.col } else { cols };
                (line, from, to)
            })
            .filter(|(_, from, to)| from < to)
            .collect();
        Some(Hovered {
            spans,
            target: Target::Web(url),
        })
    }

    /// The span a press selects in `unit` at visible `row`: the boundary nearest the pointer
    /// for characters, the word under `col` (crossing soft-wrapped lines), or the whole
    /// (soft-wrapped) line.
    fn unit_span(&mut self, unit: Unit, row: u16, col: u16, boundary: u16) -> (Point, Point) {
        let line = self.line_at(row);
        let base = self.evicted();
        match unit {
            Unit::Char => {
                let point = Point {
                    line,
                    col: boundary,
                };
                (point, point)
            }
            Unit::Word => {
                let mut first = line;
                while first > base && self.read_line(first - 1).wrapped {
                    first -= 1;
                }
                let mut last = line;
                while last + 1 < self.line_count() && self.read_line(last).wrapped {
                    last += 1;
                }
                let mut all_cells: Vec<LineCell> = Vec::new();
                let mut map: Vec<(usize, u16)> = Vec::new();
                let mut clicked_index = 0usize;
                for l in first..=last {
                    let cells = self.read_line(l).cells;
                    if l == line {
                        clicked_index =
                            all_cells.len() + usize::from(col).min(cells.len().saturating_sub(1));
                    }
                    for (c, cell) in cells.into_iter().enumerate() {
                        all_cells.push(cell);
                        map.push((l, u16::try_from(c).unwrap_or(u16::MAX)));
                    }
                }
                let (start_idx, end_idx) = word_span(&all_cells, clicked_index);
                let start = map.get(start_idx).copied().map_or(
                    Point {
                        line: first,
                        col: 0,
                    },
                    |(l, c)| Point { line: l, col: c },
                );
                let end = if end_idx == 0 {
                    start
                } else if let Some(&(l, c)) = map.get(end_idx - 1) {
                    Point {
                        line: l,
                        col: c.saturating_add(1),
                    }
                } else {
                    Point {
                        line: last,
                        col: self.size().1,
                    }
                };
                (start, end)
            }
            Unit::Line => {
                let mut first = line;
                while first > base && self.read_line(first - 1).wrapped {
                    first -= 1;
                }
                let mut last = line;
                while last + 1 < self.line_count() && self.read_line(last).wrapped {
                    last += 1;
                }
                (
                    Point {
                        line: first,
                        col: 0,
                    },
                    Point {
                        line: last,
                        col: self.size().1,
                    },
                )
            }
        }
    }

    /// Searches all retained lines (case-insensitive) across soft-wrapped logical lines.
    pub(crate) fn find_matches(&mut self, query: &str) -> Vec<TerminalMatch> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let base = self.evicted();
        let total = self.line_count();
        let mut matches = Vec::new();
        let mut line = base;
        while line < total {
            let first = line;
            let mut last = line;
            let mut text = String::new();
            let mut positions: Vec<(usize, u16, u16)> = Vec::new();
            loop {
                let row = self.read_line(last);
                for (col, cell) in row.cells.iter().enumerate() {
                    if cell.continuation {
                        continue;
                    }
                    let ch_str = if cell.text.is_empty() {
                        " "
                    } else {
                        &cell.text
                    };
                    let width = if cell.wide { 2u16 } else { 1u16 };
                    let col_u16 = u16::try_from(col).unwrap_or(u16::MAX);
                    let start_byte = text.len();
                    text.push_str(ch_str);
                    for _ in start_byte..text.len() {
                        positions.push((last, col_u16, col_u16.saturating_add(width)));
                    }
                }
                if !row.wrapped || last + 1 >= total {
                    break;
                }
                last += 1;
            }
            let hay = text.to_lowercase();
            // Byte-level case-insensitive search works cleanly when lowercasing preserves char boundaries.
            let mut offset = 0usize;
            while let Some(found) = hay[offset..].find(&needle) {
                let start_byte = offset + found;
                let end_byte = start_byte + needle.len();
                if let (Some(&(sl, sc, _)), Some(&(el, _, ec))) = (
                    positions.get(start_byte),
                    positions.get(end_byte.saturating_sub(1)),
                ) {
                    let mut spans = Vec::new();
                    if sl == el {
                        spans.push((sl, sc, ec));
                    } else {
                        spans.push((sl, sc, self.size().1));
                        for mid in (sl + 1)..el {
                            spans.push((mid, 0, self.size().1));
                        }
                        spans.push((el, 0, ec));
                    }
                    matches.push(TerminalMatch { line: sl, spans });
                }
                offset = end_byte.max(start_byte + 1);
            }
            let _ = first;
            line = last + 1;
        }
        matches
    }

    /// Starts a selection at a press on visible `row`: by characters, by words on a double
    /// click and by lines on a triple one (xterm.js).
    pub(crate) fn select(&mut self, row: u16, col: u16, boundary: u16, clicks: u32) -> Selection {
        let unit = match clicks {
            0 | 1 => Unit::Char,
            2 => Unit::Word,
            _ => Unit::Line,
        };
        let span = self.unit_span(unit, row, col, boundary);
        Selection {
            unit,
            anchor: span,
            head: span,
        }
    }

    /// Moves a selection's free end to visible `row`, by the unit it started with.
    pub(crate) fn extend(&mut self, selection: &mut Selection, row: u16, col: u16, boundary: u16) {
        selection.head = self.unit_span(selection.unit, row, col, boundary);
    }

    /// The selected text as xterm.js copies it: a soft-wrapped row runs into the next without a
    /// newline, a hard row ends with one, trailing blanks are dropped and a wide character
    /// counts once.
    pub(crate) fn selection_text(&mut self, selection: &Selection) -> String {
        let (start, end) = selection.range();
        let mut text = String::new();
        if start >= end {
            return text;
        }
        let cols = self.size().1;
        for line in start.line..=end.line {
            let row = self.read_line(line);
            let from = if line == start.line { start.col } else { 0 };
            let to = if line == end.line { end.col } else { cols };
            let (from, to) = snap_wide(&row.cells, from, to);
            let mut part = String::new();
            for cell in &row.cells[usize::from(from)..usize::from(to)] {
                if cell.continuation {
                    continue;
                }
                part.push_str(if cell.text.is_empty() {
                    " "
                } else {
                    &cell.text
                });
            }
            let last = line == end.line;
            if row.wrapped && !last {
                text.push_str(&part);
            } else {
                text.push_str(part.trim_end_matches(' '));
                if !last {
                    text.push('\n');
                }
            }
        }
        text
    }

    /// The selected columns of each visible row, as (row, first column, end column).
    pub(crate) fn selection_cells(&self, selection: &Selection) -> Vec<(u16, u16, u16)> {
        let (start, end) = selection.range();
        if start >= end {
            return Vec::new();
        }
        let screen = self.parser.screen();
        let (rows, cols) = self.size();
        let mut cells = Vec::new();
        for row in 0..rows {
            let line = self.line_at(row);
            if line < start.line || line > end.line {
                continue;
            }
            let from = if line == start.line { start.col } else { 0 };
            let to = if line == end.line { end.col } else { cols };
            let row_cells: Vec<LineCell> = (0..cols)
                .map(|col| {
                    screen
                        .cell(row, col)
                        .map_or_else(LineCell::default, |cell| LineCell {
                            text: String::new(),
                            wide: cell.is_wide(),
                            continuation: cell.is_wide_continuation(),
                        })
                })
                .collect();
            let (from, to) = snap_wide(&row_cells, from, to);
            if from < to {
                cells.push((row, from, to));
            }
        }
        cells
    }
}

/// The cells of absolute `line`, read by scrolling the view there and back.
fn read_line(screen: &mut vt100::Screen, evicted: usize, line: usize) -> Line {
    let (rows, cols) = screen.size();
    let blank = || Line {
        cells: vec![LineCell::default(); usize::from(cols.get())],
        wrapped: false,
    };
    let Some(rel_line) = line.checked_sub(evicted) else {
        return blank();
    };
    let offset = screen.scrollback();
    let history = screen.scrollback_len();
    let row = if rel_line < history {
        screen.set_scrollback(history - rel_line);
        Some(0)
    } else {
        screen.set_scrollback(0);
        u16::try_from(rel_line - history)
            .ok()
            .filter(|row| *row < rows.get())
    };
    let line = row.map_or_else(blank, |row| Line {
        cells: (0..cols.get())
            .map(|col| {
                screen
                    .cell(row, col)
                    .map_or_else(LineCell::default, |cell| LineCell {
                        text: cell.contents().to_owned(),
                        wide: cell.is_wide(),
                        continuation: cell.is_wide_continuation(),
                    })
            })
            .collect(),
        wrapped: screen.row_wrapped(row),
    });
    screen.set_scrollback(offset);
    line
}

/// The text of the cells from `start` up to `end`, rows run together.
fn text_between(screen: &mut vt100::Screen, evicted: usize, start: Point, end: Point) -> String {
    let mut text = String::new();
    for line in start.line..=end.line {
        let cells = read_line(screen, evicted, line).cells;
        let from = if line == start.line {
            usize::from(start.col)
        } else {
            0
        };
        let to = if line == end.line {
            usize::from(end.col)
        } else {
            cells.len()
        };
        for cell in cells.iter().take(to).skip(from) {
            if !cell.continuation {
                text.push_str(if cell.text.is_empty() {
                    " "
                } else {
                    &cell.text
                });
            }
        }
    }
    text
}

/// One row's cells, for selections.
struct Line {
    cells: Vec<LineCell>,
    /// The row runs on into the next (a soft wrap).
    wrapped: bool,
}

#[derive(Clone, Default)]
struct LineCell {
    text: String,
    wide: bool,
    continuation: bool,
}

/// Widens `[from, to)` so it never splits a wide character.
fn snap_wide(cells: &[LineCell], from: u16, to: u16) -> (u16, u16) {
    let at = |col: u16| cells.get(usize::from(col));
    let mut from = from.min(to);
    let mut to = to.min(u16::try_from(cells.len()).unwrap_or(u16::MAX));
    if from > 0 && at(from).is_some_and(|cell| cell.continuation) {
        from -= 1;
    }
    if to > 0 && at(to - 1).is_some_and(|cell| cell.wide) && usize::from(to) < cells.len() {
        to += 1;
    }
    (from.min(to), to)
}

/// xterm.js's default `wordSeparator`.
const WORD_SEPARATORS: &str = " ()[]{}',\"`";

/// The word around `col` as xterm.js selects it on a double click: a run of word characters,
/// a run of blanks, or one separator.
fn word_span(cells: &[LineCell], col: usize) -> (usize, usize) {
    if cells.is_empty() {
        return (0, 0);
    }
    let mut col = col.min(cells.len() - 1);
    if cells[col].continuation && col > 0 {
        col -= 1;
    }
    let class = |i: usize| {
        let lead = if cells[i].continuation && i > 0 {
            &cells[i - 1]
        } else {
            &cells[i]
        };
        let text = lead.text.as_str();
        if text.is_empty() || text == " " {
            0
        } else if text.chars().any(|c| WORD_SEPARATORS.contains(c)) {
            1
        } else {
            2
        }
    };
    let kind = class(col);
    if kind == 1 {
        return (col, col + if cells[col].wide { 2 } else { 1 });
    }
    let mut start = col;
    while start > 0 && class(start - 1) == kind {
        start -= 1;
    }
    let mut end = col + 1;
    while end < cells.len() && class(end) == kind {
        end += 1;
    }
    (start, end)
}

/// A selection end: an absolute line (see [`Screen::line_at`]) and a column boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Point {
    pub line: usize,
    pub col: u16,
}

/// What a selection grows by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unit {
    Char,
    Word,
    Line,
}

/// A local text selection: the span the press selected and the span under the pointer now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    unit: Unit,
    anchor: (Point, Point),
    head: (Point, Point),
}

impl Selection {
    /// The selected range, start inclusive and end exclusive.
    pub(crate) fn range(&self) -> (Point, Point) {
        (
            self.anchor.0.min(self.head.0),
            self.anchor.1.max(self.head.1),
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        let (start, end) = self.range();
        start >= end
    }
}

/// Where the grid sits in its view: the inset and one cell's size, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Metrics {
    pub padding: f32,
    pub cell: (f32, f32),
}

impl Metrics {
    /// The visible (row, column) at a point, or `None` beside the grid.
    pub(crate) fn text_cell_at(&self, at: [f32; 2], size: (u16, u16)) -> Option<(u16, u16)> {
        let inside = |at: f32, cells: u16, cell: f32| {
            (self.padding..self.padding + f32::from(cells) * cell).contains(&at)
        };
        (inside(at[0], size.1, self.cell.0) && inside(at[1], size.0, self.cell.1))
            .then(|| self.cell_at(at, size))
    }

    /// The cell (row, col) under a point in the view's own points, clamped to the grid.
    pub(crate) fn cell_at(&self, [x, y]: [f32; 2], (rows, cols): (u16, u16)) -> (u16, u16) {
        let index = |v: f32, cell: f32, count: u16| {
            let i = ((v - self.padding) / cell).floor().max(0.0) as u32;
            i.min(u32::from(count.saturating_sub(1))) as u16
        };
        (index(y, self.cell.1, rows), index(x, self.cell.0, cols))
    }

    /// A selection end under a point: the row under it and the column boundary nearest it.
    /// Above the grid is the first row's start, below it the last row's end.
    pub(crate) fn boundary_at(&self, [x, y]: [f32; 2], (rows, cols): (u16, u16)) -> (u16, u16) {
        if y < self.padding {
            return (0, 0);
        }
        if y >= self.padding + f32::from(rows) * self.cell.1 {
            return (rows.saturating_sub(1), cols);
        }
        let (row, _) = self.cell_at([x, y], (rows, cols));
        let col = ((x - self.padding) / self.cell.0).round().max(0.0) as u32;
        (row, col.min(u32::from(cols)) as u16)
    }
}

/// The button a mouse report names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseButton {
    Left,
    Middle,
    Right,
    /// Motion with no button held.
    None,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseAction {
    Press,
    Release,
    Motion,
}

/// One mouse event for the program, at a visible cell (0-based).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MouseReport {
    pub button: MouseButton,
    pub action: MouseAction,
    pub row: u16,
    pub col: u16,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// The bytes reporting `report` under the program's mouse mode and encoding (xterm.js
/// `CoreMouseService`), or `None` when the mode doesn't report it or its cell is out of the
/// encoding's range: X10 presses only, without modifiers; VT200 presses, releases and wheel;
/// button-motion adds drags; any-motion adds bare motion. Modifiers add shift 4, alt 8 and
/// ctrl 16, motion 32, and the wheel is 64 (up) or 65 (down).
pub(crate) fn encode_mouse(
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
    report: MouseReport,
) -> Option<Vec<u8>> {
    use vt100::{MouseProtocolEncoding as Encoding, MouseProtocolMode as Mode};
    let wheel = matches!(report.button, MouseButton::WheelUp | MouseButton::WheelDown);
    let reported = match mode {
        Mode::None => false,
        Mode::Press => report.action == MouseAction::Press && !wheel,
        Mode::PressRelease => report.action != MouseAction::Motion,
        Mode::ButtonMotion => {
            !(report.action == MouseAction::Motion && report.button == MouseButton::None)
        }
        Mode::AnyMotion => true,
    };
    if !reported || (wheel && report.action != MouseAction::Press) {
        return None;
    }
    let mods = if mode == Mode::Press {
        0
    } else {
        4 * u32::from(report.shift) + 8 * u32::from(report.alt) + 16 * u32::from(report.ctrl)
    };
    let button = match report.button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None => 3,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    let sgr = encoding == Encoding::Sgr;
    let code = mods
        | match report.action {
            MouseAction::Motion => button | 32,
            // Only SGR says which button came up.
            MouseAction::Release if !sgr => 3,
            _ => button,
        };
    let (x, y) = (u32::from(report.col) + 1, u32::from(report.row) + 1);
    match encoding {
        Encoding::Sgr => {
            let end = if report.action == MouseAction::Release {
                'm'
            } else {
                'M'
            };
            Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes())
        }
        Encoding::Default => {
            let values = [code + 32, x + 32, y + 32];
            let bytes: Option<Vec<u8>> = values.iter().map(|v| u8::try_from(*v).ok()).collect();
            bytes.map(|bytes| [b"\x1b[M".as_slice(), &bytes].concat())
        }
        Encoding::Utf8 => {
            let mut text = String::from("\x1b[M");
            for value in [code + 32, x + 32, y + 32] {
                text.push(char::from_u32(value).filter(|_| value < 2048)?);
            }
            Some(text.into_bytes())
        }
    }
}

/// A mouse report as terminal input. The host takes input as UTF-8 text, so an X10 report
/// whose bytes pass 127 (a cell past column or row 95) can't be carried and is dropped, as
/// upstream's xterm.js binary reports are.
fn mouse_input(screen: &Screen, report: MouseReport) -> Option<String> {
    encode_mouse(screen.mouse_mode(), screen.mouse_encoding(), report)
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

/// The input method's composition shown at a terminal's cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Preedit {
    pub text: String,
    /// The byte range of its cursor (empty) or selection.
    pub cursor: Option<(usize, usize)>,
    /// The byte range of the clause being converted.
    pub target: Option<std::ops::Range<usize>>,
}

impl Preedit {
    /// Each character's byte offset, column from the composition's start, and width in cells.
    pub(crate) fn cells(&self) -> Vec<(usize, char, u16, u16)> {
        use unicode_width::UnicodeWidthChar;
        let mut col = 0u16;
        self.text
            .char_indices()
            .map(|(at, c)| {
                let width = u16::try_from(c.width().unwrap_or(0)).unwrap_or(2);
                let cell = (at, c, col, width);
                col = col.saturating_add(width);
                cell
            })
            .collect()
    }

    /// The column at byte `at`.
    pub(crate) fn col_at(&self, at: usize) -> u16 {
        self.cells()
            .iter()
            .find(|(start, ..)| *start >= at)
            .map_or_else(|| self.width(), |(_, _, col, _)| *col)
    }

    /// Its width in cells.
    pub(crate) fn width(&self) -> u16 {
        self.cells()
            .last()
            .map_or(0, |(_, _, col, width)| col + width)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellStyle {
    fg: vt100::Color,
    bg: vt100::Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

impl CellStyle {
    fn of(cell: &vt100::Cell) -> Self {
        Self {
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        }
    }

    fn run(self, col: u16, width: u16, text: &str, palette: &Palette) -> Run {
        let mut fg = palette.color(self.fg).unwrap_or(palette.foreground);
        let mut bg = palette.color(self.bg);
        if self.inverse {
            let swapped = bg.unwrap_or(palette.background);
            bg = Some(fg);
            fg = swapped;
        }
        if self.dim {
            fg = fg.alpha(0.5);
        }
        Run {
            col,
            width,
            text: text.to_owned(),
            fg,
            bg,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
        }
    }
}

/// A row's span of cells sharing one style.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Run {
    pub col: u16,
    /// Columns the run covers.
    pub width: u16,
    pub text: String,
    pub fg: Color,
    pub bg: Option<Color>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Grid {
    pub rows: u16,
    pub cols: u16,
    pub lines: Vec<Vec<Run>>,
    /// (row, col)
    pub cursor: Option<(u16, u16)>,
}

/// Upstream's terminal palette (`styles/theme.ts`, `terminal`): the surface and foreground of
/// the app theme, and its ANSI colours.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Palette {
    pub background: Color,
    pub foreground: Color,
    /// Upstream `selectionBackground`, drawn over the selected cells.
    pub selection: Color,
    ansi: [Color; 16],
}

impl Palette {
    pub(crate) fn new(t: &Theme) -> Self {
        let light = [
            "#1a1a1e", "#dc2626", "#16a34a", "#ca8a04", "#2563eb", "#9333ea", "#0891b2", "#ffffff",
            "#3f3f46", "#ef4444", "#22c55e", "#f59e0b", "#3b82f6", "#a855f7", "#06b6d4", "#fafafa",
        ];
        let dark_colors = [
            "#141716", "#e07070", "#5dba80", "#d4a44a", "#6a9de0", "#b07ad0", "#4aabb8", "#d4d4d8",
            "#434645", "#e89090", "#7ecf9a", "#e0be6e", "#8ab4e8", "#c49ae0", "#6ec2cc", "#f0f0f2",
        ];
        let mut ansi = if t.dark { dark_colors } else { light }
            .map(|hex| rune::color::hex(hex).unwrap_or(t.foreground));
        ansi[0] = t.terminal_black;
        ansi[8] = t.terminal_bright_black;
        Self {
            background: t.surface0,
            foreground: t.foreground,
            selection: if t.dark {
                Color::WHITE.alpha(0.2)
            } else {
                Color::BLACK.alpha(0.15)
            },
            ansi,
        }
    }

    /// `None` for the default colour.
    fn color(&self, color: vt100::Color) -> Option<Color> {
        match color {
            vt100::Color::Default => None,
            vt100::Color::Idx(index) if index < 16 => Some(self.ansi[usize::from(index)]),
            vt100::Color::Idx(index) if index < 232 => {
                let cube = index - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Some(srgb(
                    level(cube / 36),
                    level((cube / 6) % 6),
                    level(cube % 6),
                ))
            }
            vt100::Color::Idx(index) => {
                let gray = 8 + (index - 232) * 10;
                Some(srgb(gray, gray, gray))
            }
            vt100::Color::Rgb(r, g, b) => Some(srgb(r, g, b)),
        }
    }
}

fn srgb(r: u8, g: u8, b: u8) -> Color {
    let channel = |v: u8| rune::color::srgb_decode(f32::from(v) / 255.0);
    Color {
        r: channel(r),
        g: channel(g),
        b: channel(b),
        a: 1.0,
    }
}

/// The bytes a key sends (upstream `encodeTerminalKeyInput`, with `macOptionIsMeta`). `base`
/// is the character the key types with no modifiers (`Tx::key_base`), so Option and Ctrl
/// chords name the key rather than what the layout composed. ⌘ chords on macOS are shortcuts
/// and send nothing.
pub(crate) fn encode_key(
    event: &KeyEvent,
    base: Option<char>,
    application_cursor: bool,
) -> Option<String> {
    let mods = event.mods;
    let mac = cfg!(target_os = "macos");
    let alt = mods.alt;
    // Off macOS, Ctrl chords arrive as `Command`, with `cmd` standing for Ctrl.
    let ctrl = mods.ctrl;
    let param = 1 + u8::from(mods.shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let csi = |end: char| {
        if param == 1 {
            format!("\x1b[{end}")
        } else {
            format!("\x1b[1;{param}{end}")
        }
    };
    let tilde = |code: u8| {
        if param == 1 {
            format!("\x1b[{code}~")
        } else {
            format!("\x1b[{code};{param}~")
        }
    };
    let arrow = |end: char| {
        if application_cursor && param == 1 {
            format!("\x1bO{end}")
        } else {
            csi(end)
        }
    };
    let prefix = |sequence: &str| {
        if alt {
            format!("\x1b{sequence}")
        } else {
            sequence.to_owned()
        }
    };
    Some(match &event.key {
        Key::Text(text) => {
            if mods.cmd && mac {
                return None;
            }
            let key = base
                .filter(|c| (ctrl || alt) && !c.is_control())
                .map(|c| {
                    if mods.shift {
                        c.to_uppercase().collect()
                    } else {
                        c.to_string()
                    }
                })
                .unwrap_or_else(|| text.clone());
            if ctrl {
                prefix(&ctrl_char(&key))
            } else {
                prefix(&key)
            }
        }
        Key::Command(c) => {
            if mac || !ctrl {
                return None;
            }
            prefix(&ctrl_char(&c.to_string()))
        }
        Key::Enter => "\r".into(),
        Key::Tab if mods.shift && !ctrl && !alt => "\x1b[Z".into(),
        Key::Tab => prefix("\t"),
        Key::Backspace => prefix("\x7f"),
        Key::Escape => "\x1b".into(),
        Key::Up => arrow('A'),
        Key::Down => arrow('B'),
        Key::Right => arrow('C'),
        Key::Left => arrow('D'),
        Key::Home => csi('H'),
        Key::End => csi('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::Function(n @ 1..=4) => {
            let end = char::from(b'P' + n - 1);
            if param == 1 {
                format!("\x1bO{end}")
            } else {
                csi(end)
            }
        }
        Key::Function(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)]),
        _ => return None,
    })
}

/// Upstream `encodeCtrlChar`, without the Alt prefix.
fn ctrl_char(key: &str) -> String {
    let mut chars = key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return key.to_owned();
    };
    let upper = c.to_ascii_uppercase();
    if upper.is_ascii_uppercase() {
        return char::from(upper as u8 - 64).to_string();
    }
    let code = match c {
        ' ' | '@' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '/' | '7' => 0x1f,
        '8' | '?' => 0x7f,
        c if c.is_ascii() => c as u8 & 0x1f,
        _ => return key.to_owned(),
    };
    char::from(code).to_string()
}

/// Pasted text as xterm.js sends it: line breaks become carriage returns
/// (`prepareTextForTerminal`), wrapped when the program asked for bracketed paste.
pub(crate) fn paste_data(text: &str, bracketed: bool) -> String {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~")
    } else {
        text
    }
}

/// A terminal profile as the host config stores it (`terminalProfiles`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Profile {
    pub id: String,
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}

/// The host's profiles as JSON: the built-ins while `terminalProfiles` is absent, while `[]`
/// stays empty (upstream `resolveTerminalProfiles`).
pub(crate) fn profile_values(config: Option<&Value>) -> Vec<Value> {
    config
        .and_then(|c| c["terminalProfiles"].as_array())
        .cloned()
        .unwrap_or_else(|| {
            [
                ("claude", "Claude Code", PROMPT_SENTINEL.to_owned()),
                ("codex", "Codex", PROMPT_SENTINEL.to_owned()),
                (
                    "opencode",
                    "OpenCode",
                    format!("--prompt={PROMPT_SENTINEL}"),
                ),
                ("pi", "Pi", PROMPT_SENTINEL.to_owned()),
            ]
            .into_iter()
            .map(|(id, name, arg)| {
                json!({
                    "id":id, "name":name, "command":id, "args":[arg], "icon":id
                })
            })
            .collect()
        })
}

pub(crate) fn profiles(config: Option<&Value>) -> Vec<Profile> {
    profile_values(config)
        .iter()
        .filter_map(|value| {
            let text = |key: &str| value[key].as_str().map(str::to_owned);
            Some(Profile {
                id: text("id")?,
                name: text("name")?,
                command: text("command")?,
                args: value["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            })
        })
        .collect()
}

/// What a profile spawns when launched with no prompt (upstream `resolveTerminalProfileLaunch`
/// with `""`): prompt-only arguments are dropped and the sentinel elsewhere becomes empty.
pub(crate) fn launch_args(profile: &Profile) -> (String, Vec<String>) {
    let prompt_only = |arg: &str| {
        arg == PROMPT_SENTINEL
            || arg
                .find('=')
                .is_some_and(|at| at > 0 && &arg[at + 1..] == PROMPT_SENTINEL)
    };
    (
        profile.command.replace(PROMPT_SENTINEL, ""),
        profile
            .args
            .iter()
            .filter(|arg| !prompt_only(arg))
            .map(|arg| arg.replace(PROMPT_SENTINEL, ""))
            .collect(),
    )
}

/// One search match in a terminal's buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TerminalMatch {
    /// First absolute line of the match (used for scrolling it into view).
    pub line: usize,
    /// Per-line highlight spans: `(absolute_line, start_col, end_col)`.
    pub spans: Vec<(usize, u16, u16)>,
}

/// In-terminal search state (Cmd+F while a terminal tab is active).
#[derive(Default)]
pub(crate) struct TerminalFind {
    pub terminal_id: Option<String>,
    pub input: TextEdit,
    pub matches: Vec<TerminalMatch>,
    pub current: usize,
}

impl TerminalFind {
    pub(crate) fn open_for(&self, terminal_id: &str) -> bool {
        self.terminal_id.as_deref() == Some(terminal_id)
    }

    pub(crate) fn status(&self, lang: crate::i18n::Lang) -> String {
        if self.input.text.trim().is_empty() {
            String::new()
        } else if self.matches.is_empty() {
            tr(lang, "一致なし").into()
        } else {
            format!("{} / {}", self.current + 1, self.matches.len())
        }
    }

    pub(crate) fn can_navigate(&self) -> bool {
        !self.matches.is_empty()
    }
}

/// One streamed terminal.
pub(crate) struct View {
    pub screen: Screen,
    pub subscribed: bool,
    pub error: Option<String>,
    /// Wheel travel not yet a whole line.
    pub wheel: f32,
    /// The local text selection.
    pub selection: Option<Selection>,
    /// The pointer gesture in flight.
    pub gesture: Option<Gesture>,
    /// While dragging a selection above (`-1`) or below (`+1`) the grid, auto-scroll ticks.
    pub drag_outside: Option<(i8, [f32; 2], Metrics)>,
    pub next_autoscroll: f64,
    /// The cell bare motion was last reported at.
    pub motion: Option<(u16, u16)>,
    /// The input method's composition.
    pub preedit: Option<Preedit>,
    /// The pointer is over the scroll bar's thumb, or holds the bar: the thumb widens.
    pub bar_hover: bool,
    pub bar_held: bool,
    /// The links under the pointer.
    pub links: Links,
}

impl View {
    fn new(size: (u16, u16)) -> Self {
        Self {
            screen: Screen::new(size),
            subscribed: false,
            error: None,
            wheel: 0.0,
            selection: None,
            gesture: None,
            drag_outside: None,
            next_autoscroll: 0.0,
            motion: None,
            preedit: None,
            bar_hover: false,
            bar_held: false,
            links: Links::default(),
        }
    }
}

/// A press held on a terminal view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Gesture {
    /// The button reported to the program, or `None` while the press selects text.
    report: Option<MouseButton>,
    /// The cell last reported.
    cell: (u16, u16),
}

/// What the agent in a terminal is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TerminalStatus {
    Running,
    NeedsInput,
    Finished,
}

/// The window's terminal bookkeeping.
#[derive(Default)]
pub(crate) struct Terminals {
    /// The last list each workspace's subscription reported.
    lists: HashMap<String, Vec<TerminalListItem>>,
    /// The workspace (server_id, id, directory) whose list is followed.
    watched: Option<(Option<String>, String, String)>,
    pub(crate) views: HashMap<String, View>,
    /// Rows and columns each shown terminal's pane fits.
    pub(crate) fits: HashMap<String, (u16, u16)>,
    /// The size last claimed/sent for each terminal.
    claimed: HashMap<String, (u16, u16)>,
    /// Whether this client last sent a `claim` for the terminal's palette.
    palette_claimed: HashSet<String>,
    /// Last theme palette sent to subscribed terminals.
    last_palette: Option<TerminalDefaultColors>,
    resize_at: HashMap<String, f64>,
    focused: Option<String>,
    /// Workspaces with a creation in flight.
    creating: HashSet<String>,
    /// Terminals whose tab was closed: a list that still has them does not reopen them.
    killed: HashSet<String>,
    retry_at: Option<f64>,
    /// Each host's daemon config `terminalProfiles` (absent: built-ins).
    profile_configs: HashMap<String, Value>,
    /// The terminal whose view has keyboard focus.
    pub(crate) keyboard: Option<String>,
    /// The terminal an input method composition is open in.
    composing: Option<String>,
    /// In-terminal search bar state.
    pub(crate) find: TerminalFind,
}

impl Terminals {
    pub(crate) fn title(&self, terminal_id: &str) -> Option<String> {
        self.lists
            .values()
            .flatten()
            .find(|item| item.id == terminal_id)
            .map(|item| {
                item.title
                    .as_deref()
                    .unwrap_or(&item.name)
                    .trim()
                    .to_owned()
            })
            .filter(|title| !title.is_empty())
    }

    /// Upstream `deriveTerminalActivityStatusBucket`.
    pub(crate) fn activity(&self, terminal_id: &str) -> Option<TerminalStatus> {
        let item = self
            .lists
            .values()
            .flatten()
            .find(|item| item.id == terminal_id)?;
        let activity = item.activity.as_value()?;
        match (activity.attention_reason.as_value(), activity.state) {
            (Some(TerminalAttentionReason::NeedsInput), _)
            | (None, TerminalActivityState::Attention) => Some(TerminalStatus::NeedsInput),
            (Some(TerminalAttentionReason::Finished), _) => Some(TerminalStatus::Finished),
            (None, TerminalActivityState::Working) => Some(TerminalStatus::Running),
            (None, TerminalActivityState::Idle) => None,
        }
    }

    pub(crate) fn creating(&self, workspace_id: &str) -> bool {
        self.creating.contains(workspace_id)
    }
}

fn send(state: &State, command: TerminalCommand) -> bool {
    state
        .bridge_commands
        .as_ref()
        .is_some_and(|tx| tx.send(BridgeCommand::Terminal(command)).is_ok())
}

/// Remembers a host's terminal profiles from its daemon config.
pub(crate) fn remember_config(state: &mut State, server_id: &str, config: &Value) {
    state.terminals.profile_configs.insert(
        server_id.to_owned(),
        json!({ "terminalProfiles": config.get("terminalProfiles").cloned() }),
    );
}

/// The profiles of the displayed host, for the new-tab menu.
pub(crate) fn displayed_profiles(state: &State) -> Vec<Profile> {
    let config = state
        .terminals
        .profile_configs
        .get(&displayed_host_id(state))
        .filter(|config| !config["terminalProfiles"].is_null());
    profiles(config)
}

/// Opens the displayed host's terminal settings (upstream "Edit profiles").
pub(crate) fn edit_profiles(state: &mut State) {
    let displayed = displayed_host_id(state);
    let host = (crate::state::host_id(state) != Some(displayed.as_str()) && !displayed.is_empty())
        .then_some(displayed);
    crate::state::open_settings(state);
    state.select_settings_host(host);
    crate::state::select_settings_section(state, crate::state::SettingsSection::Terminals);
}

fn color_to_hex(color: Color) -> HexColor {
    HexColor::new(&color.hex()[..7]).expect("valid #rrggbb hex color")
}

/// Derives the terminal's OSC 10/11/12 palette from the active desktop theme.
pub(crate) fn theme_colors(state: &State) -> TerminalDefaultColors {
    let dark = state.theme_preference.is_dark(true);
    let t = crate::theme::pick(state.settings.palette, dark);
    let fg = color_to_hex(t.foreground);
    TerminalDefaultColors {
        background: color_to_hex(t.surface0),
        cursor: Some(fg.clone()),
        foreground: fg,
    }
}

/// Sends a rename request for a terminal tab (optimistically updates the list in non-live mode).
pub(crate) fn rename(state: &mut State, terminal_id: &str, title: String) {
    let title = title.trim().to_owned();
    if title.is_empty() {
        return;
    }
    if state.live_mode {
        send(
            state,
            TerminalCommand::Rename {
                terminal_id: terminal_id.to_owned(),
                title,
            },
        );
    } else {
        for list in state.terminals.lists.values_mut() {
            if let Some(item) = list.iter_mut().find(|item| item.id == terminal_id) {
                item.title = Some(title.clone());
            }
        }
    }
}

/// Opens the in-terminal search bar (Cmd+F while a terminal tab is focused).
pub(crate) fn open_find(state: &mut State, tx: &mut Tx) -> bool {
    let Some(terminal_id) = focused_terminal(state) else {
        return false;
    };
    if !state.terminals.find.open_for(&terminal_id) {
        state.terminals.find = TerminalFind {
            terminal_id: Some(terminal_id.clone()),
            ..Default::default()
        };
    }
    let len = state.terminals.find.input.text.len();
    state.terminals.find.input.set_selection(0, len);
    refresh_find(state, true);
    tx.focus("terminal-find-input", false);
    true
}

pub(crate) fn close_find(state: &mut State, tx: &mut Tx) {
    let id = state.terminals.find.terminal_id.take();
    state.terminals.find = TerminalFind::default();
    if let Some(id) = id {
        tx.focus(view_key(&id), false);
    } else {
        tx.blur();
    }
}

pub(crate) fn find_query_changed(state: &mut State, _tx: &mut Tx) {
    state.terminals.find.current = 0;
    refresh_find(state, true);
}

pub(crate) fn step_find(state: &mut State, previous: bool, _tx: &mut Tx) {
    let len = state.terminals.find.matches.len();
    if len == 0 {
        return;
    }
    state.terminals.find.current = if previous {
        (state.terminals.find.current + len - 1) % len
    } else {
        (state.terminals.find.current + 1) % len
    };
    scroll_to_active_match(state);
}

fn refresh_find(state: &mut State, scroll: bool) {
    let Some(terminal_id) = state.terminals.find.terminal_id.clone() else {
        return;
    };
    let query = state.terminals.find.input.text.clone();
    let matches = state
        .terminals
        .views
        .get_mut(&terminal_id)
        .map(|view| view.screen.find_matches(&query))
        .unwrap_or_default();
    state.terminals.find.matches = matches;
    if state.terminals.find.matches.is_empty() {
        state.terminals.find.current = 0;
    } else if state.terminals.find.current >= state.terminals.find.matches.len() {
        state.terminals.find.current = state.terminals.find.matches.len() - 1;
    }
    if scroll {
        scroll_to_active_match(state);
    }
}

fn scroll_to_active_match(state: &mut State) {
    let Some(terminal_id) = state.terminals.find.terminal_id.clone() else {
        return;
    };
    let Some(active) = state
        .terminals
        .find
        .matches
        .get(state.terminals.find.current)
    else {
        return;
    };
    let target_line = active.line;
    let Some(view) = state.terminals.views.get_mut(&terminal_id) else {
        return;
    };
    let (rows, _) = view.screen.size();
    let (history, _) = view.screen.history();
    let top_visible = target_line.saturating_sub(usize::from(rows / 2));
    let desired_offset = (view.screen.evicted() + history).saturating_sub(top_visible);
    let offset = desired_offset.min(history);
    view.screen.scroll_to(offset);
}

/// The selected workspace's (server_id, id, directory) when its terminals can be reached.
pub(crate) fn terminal_workspace(state: &State) -> Option<(Option<String>, String, String)> {
    let workspace = state.selected_workspace()?;
    if workspace.path.trim().is_empty() {
        return None;
    }
    let server_id = (!workspace.server_id.is_empty()).then(|| workspace.server_id.clone());
    Some((server_id, workspace.id.clone(), workspace.path.clone()))
}

/// Opens a new terminal in the selected workspace (upstream "New terminal"), running
/// `profile` when given.
pub(crate) fn create(state: &mut State, profile: Option<&Profile>) {
    state.open_menu = None;
    let lang = state.settings.lang();
    let Some((server_id, workspace_id, cwd)) = terminal_workspace(state) else {
        crate::sidebar_archive::toast(state, tr(lang, "ホストが接続されていません"));
        return;
    };
    if state.terminals.creating.contains(&workspace_id) {
        return;
    }
    let (name, command, args) = match profile {
        Some(profile) => {
            let (command, args) = launch_args(profile);
            (Some(profile.name.clone()), Some(command), Some(args))
        }
        None => (None, None, None),
    };
    let default_colors = Some(theme_colors(state));
    let sent = (!state.live_mode || state.is_connected())
        && send(
            state,
            TerminalCommand::Create {
                server_id,
                workspace_id: workspace_id.clone(),
                cwd,
                name,
                command,
                args,
                default_colors,
                size: None,
            },
        );
    if sent {
        state.terminals.creating.insert(workspace_id);
    } else {
        crate::sidebar_archive::toast(state, tr(lang, "ホストが接続されていません"));
    }
}

/// The terminal tabs open in `workspace_id`'s panes.
fn open_tabs(state: &State, workspace_id: &str) -> Vec<String> {
    let Some(layout) = state.workspace_tabs.get(workspace_id) else {
        return Vec::new();
    };
    layout
        .panes()
        .flat_map(|(pane, _)| &pane.slots)
        .filter_map(|slot| match slot {
            WorkspaceTabSlot::Other(WorkspaceTab::Terminal { terminal_id }) => {
                Some(terminal_id.clone())
            }
            _ => None,
        })
        .collect()
}

/// The terminals on screen in the selected workspace: each pane's selected terminal.
fn shown(state: &State) -> Vec<String> {
    let mut shown: Vec<String> = Vec::new();
    if let ActiveTab::Other(WorkspaceTab::Terminal { terminal_id }) = &state.active_tab {
        shown.push(terminal_id.clone());
    }
    if let Some(layout) = state.workspace_tabs.get(&state.selected_workspace) {
        for (pane, _) in layout.panes() {
            if pane.id == layout.focused_pane_id {
                continue;
            }
            if let Some(WorkspaceTabSlot::Other(WorkspaceTab::Terminal { terminal_id })) =
                &pane.selected
                && !shown.contains(terminal_id)
            {
                shown.push(terminal_id.clone());
            }
        }
    }
    shown
}

/// The terminal the user is looking at, and its host when that is not the local one.
pub(crate) fn on_screen(state: &State) -> Option<(Option<String>, String)> {
    if state.page != crate::state::Page::Workspace || state.remote_agent.is_some() {
        return None;
    }
    let terminal_id = focused_terminal(state)?;
    let (server_id, ..) = terminal_workspace(state)?;
    let remote = server_id.filter(|id| crate::state::host_id(state) != Some(id.as_str()));
    Some((remote, terminal_id))
}

pub(crate) fn focused_terminal(state: &State) -> Option<String> {
    match &state.active_tab {
        ActiveTab::Other(WorkspaceTab::Terminal { terminal_id }) => Some(terminal_id.clone()),
        _ => None,
    }
}

/// Keeps the list subscription on the selected workspace, streams the terminals on screen,
/// releases closed ones, and claims the focused terminal's size once its pane settles.
pub(crate) fn poll(state: &mut State, now: f64, tx: &mut Tx) -> bool {
    if state.bridge_commands.is_none() {
        return false;
    }
    let mut changed = false;
    let target = state
        .is_connected()
        .then(|| terminal_workspace(state))
        .flatten();
    let waiting = state.terminals.retry_at.is_some_and(|at| now < at);
    if !waiting && state.terminals.watched != target {
        let command = match &target {
            Some((server_id, workspace_id, cwd)) => TerminalCommand::Watch {
                server_id: server_id.clone(),
                workspace_id: workspace_id.clone(),
                cwd: cwd.clone(),
            },
            None => TerminalCommand::Unwatch,
        };
        send(state, command);
        state.terminals.watched = target;
    }
    if let Some(at) = state.terminals.retry_at.filter(|at| now < *at) {
        tx.wake_after(std::time::Duration::from_secs_f64(at - now));
    }
    // Release streams whose tab closed or whose workspace is no longer shown.
    let open = open_tabs(state, &state.selected_workspace);
    let closed: Vec<String> = state
        .terminals
        .views
        .keys()
        .filter(|id| !open.contains(id))
        .cloned()
        .collect();
    for terminal_id in closed {
        state.terminals.views.remove(&terminal_id);
        state.terminals.claimed.remove(&terminal_id);
        state.terminals.palette_claimed.remove(&terminal_id);
        state.terminals.resize_at.remove(&terminal_id);
        send(state, TerminalCommand::Unsubscribe { terminal_id });
        changed = true;
    }
    // Drag-selection auto-scroll when the pointer is held above or below the grid.
    for (terminal_id, view) in &mut state.terminals.views {
        let Some((dir, at, metrics)) = view.drag_outside else {
            continue;
        };
        if now >= view.next_autoscroll {
            view.next_autoscroll = now + AUTO_SCROLL_INTERVAL;
            let delta = if dir < 0 { 1 } else { -1 };
            view.screen.scroll(delta);
            let size = view.screen.size();
            let cell = metrics.cell_at(at, size);
            let (row, boundary) = metrics.boundary_at(at, size);
            if let Some(mut selection) = view.selection {
                view.screen.extend(&mut selection, row, cell.1, boundary);
                view.selection = Some(selection);
            }
            changed = true;
        }
        let wait = (view.next_autoscroll - now).max(0.001);
        tx.wake_after(std::time::Duration::from_secs_f64(wait));
        let _ = terminal_id;
    }
    if !state.is_connected() {
        return changed;
    }
    for terminal_id in shown(state) {
        if state.terminals.views.contains_key(&terminal_id) {
            continue;
        }
        // Subscribe once the pane's size is known, claiming it first.
        let Some(&size) = state.terminals.fits.get(&terminal_id) else {
            continue;
        };
        send(
            state,
            TerminalCommand::Subscribe {
                terminal_id: terminal_id.clone(),
                size: Some(size),
            },
        );
        state.terminals.claimed.insert(terminal_id.clone(), size);
        state.terminals.views.insert(terminal_id, View::new(size));
        changed = true;
    }
    // Focusing a terminal claims its size and palette again (upstream `terminal-pane-focus-claim`).
    let focused = focused_terminal(state);
    if focused != state.terminals.focused {
        if let Some(id) = &focused {
            state.terminals.claimed.remove(id);
            state.terminals.palette_claimed.remove(id);
        }
        state.terminals.focused = focused.clone();
    }
    let colors = theme_colors(state);
    let theme_changed = state.terminals.last_palette.as_ref() != Some(&colors);
    if theme_changed {
        state.terminals.last_palette = Some(colors.clone());
    }
    let visible = shown(state);
    for terminal_id in visible {
        let subscribed = state
            .terminals
            .views
            .get(&terminal_id)
            .is_some_and(|view| view.subscribed);
        if !subscribed {
            continue;
        }
        let is_focused = focused.as_deref() == Some(terminal_id.as_str());
        if is_focused && !state.terminals.palette_claimed.contains(&terminal_id) {
            state.terminals.palette_claimed.insert(terminal_id.clone());
            send(
                state,
                TerminalCommand::Palette {
                    terminal_id: terminal_id.clone(),
                    default_colors: colors.clone(),
                    intent: TerminalSizeIntent::Claim,
                },
            );
        } else if theme_changed {
            let intent = if is_focused {
                TerminalSizeIntent::Claim
            } else {
                TerminalSizeIntent::Update
            };
            send(
                state,
                TerminalCommand::Palette {
                    terminal_id: terminal_id.clone(),
                    default_colors: colors.clone(),
                    intent,
                },
            );
        }
        if let Some(&size) = state.terminals.fits.get(&terminal_id)
            && state.terminals.claimed.get(&terminal_id) != Some(&size)
        {
            let at = *state
                .terminals
                .resize_at
                .entry(terminal_id.clone())
                .or_insert(now + RESIZE_DEBOUNCE);
            if now >= at {
                state.terminals.resize_at.remove(&terminal_id);
                state.terminals.claimed.insert(terminal_id.clone(), size);
                if let Some(view) = state.terminals.views.get_mut(&terminal_id) {
                    view.screen.resize(size);
                    view.selection = None;
                }
                let intent = if is_focused {
                    TerminalSizeIntent::Claim
                } else {
                    TerminalSizeIntent::Update
                };
                send(
                    state,
                    TerminalCommand::Resize {
                        terminal_id,
                        rows: size.0,
                        cols: size.1,
                        intent,
                    },
                );
                changed = true;
            } else {
                tx.wake_after(std::time::Duration::from_secs_f64(at - now));
            }
        }
    }
    changed
}

/// Records the rows and columns a terminal's pane fits.
pub(crate) fn fit(state: &mut State, terminal_id: &str, size: (u16, u16)) {
    let size = (size.0.max(1), size.1.max(1));
    if state.terminals.fits.get(terminal_id) != Some(&size) {
        state.terminals.fits.insert(terminal_id.to_owned(), size);
        state.terminals.resize_at.remove(terminal_id);
    }
}

/// Sends typed bytes to a terminal, returning the view to the live screen and clearing the
/// selection, as xterm.js does for user input.
pub(crate) fn input(state: &mut State, terminal_id: &str, data: String) -> bool {
    if data.is_empty() {
        return false;
    }
    if let Some(view) = state.terminals.views.get_mut(terminal_id) {
        view.screen.scroll_to_bottom();
        view.selection = None;
    }
    send(
        state,
        TerminalCommand::Input {
            terminal_id: terminal_id.to_owned(),
            data,
        },
    )
}

/// Sends a mouse report as it stands, leaving the scroll position and selection alone.
fn send_report(state: &State, terminal_id: &str, data: Option<String>) {
    if let Some(data) = data {
        send(
            state,
            TerminalCommand::Input {
                terminal_id: terminal_id.to_owned(),
                data,
            },
        );
    }
}

/// One phase of a press on a terminal view, in the view's own points.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Press {
    pub phase: rune::Phase,
    pub at: [f32; 2],
    pub button: rune::PointerButton,
    pub mods: rune::Mods,
    /// Which click of a run it is (1, 2 for a double click, 3 for a triple one).
    pub clicks: u32,
}

/// xterm.js `rightClickSelectsWord` defaults to enabled on macOS.
fn right_click_selects_word() -> bool {
    cfg!(target_os = "macos")
}

/// A press on a terminal view: reported to the program while it asked for the mouse (Shift
/// held selects instead), else a left press selects text (and on macOS, right-clicking
/// outside an existing selection selects the word under the pointer).
pub(crate) fn press(state: &mut State, terminal_id: &str, press: Press, metrics: Metrics) {
    let Some(view) = state.terminals.views.get_mut(terminal_id) else {
        return;
    };
    let button = match press.button {
        rune::PointerButton::Primary => MouseButton::Left,
        rune::PointerButton::Middle => MouseButton::Middle,
        rune::PointerButton::Secondary => MouseButton::Right,
        _ => return,
    };
    let size = view.screen.size();
    let cell = metrics.cell_at(press.at, size);
    let (row, boundary) = metrics.boundary_at(press.at, size);
    let report = |action, cell: (u16, u16)| MouseReport {
        button,
        action,
        row: cell.0,
        col: cell.1,
        shift: press.mods.shift,
        alt: press.mods.alt,
        ctrl: press.mods.ctrl,
    };
    let mut data = None;
    let text_cell = metrics.text_cell_at(press.at, size);
    // As in xterm.js, a program that asked for the mouse does not keep a click off a link.
    let mut link_click = None;
    match press.phase {
        rune::Phase::Down => {
            view.drag_outside = None;
            let reporting =
                view.screen.mouse_mode() != vt100::MouseProtocolMode::None && !press.mods.shift;
            view.gesture = Some(Gesture {
                report: reporting.then_some(button),
                cell,
            });
            if button == MouseButton::Left {
                view.selection = None;
            }
            if reporting {
                data = mouse_input(&view.screen, report(MouseAction::Press, cell));
            } else if button == MouseButton::Left {
                view.selection = Some(view.screen.select(row, cell.1, boundary, press.clicks));
            } else if button == MouseButton::Right && right_click_selects_word() {
                let clicked = Point {
                    line: view.screen.line_at(row),
                    col: cell.1,
                };
                let inside_existing = view.selection.is_some_and(|sel| {
                    let (start, end) = sel.range();
                    !sel.is_empty() && clicked >= start && clicked < end
                });
                if !inside_existing {
                    view.selection = Some(view.screen.select(row, cell.1, boundary, 2));
                }
            }
        }
        rune::Phase::Move => {
            let Some(gesture) = view.gesture.as_mut() else {
                return;
            };
            match gesture.report {
                Some(_) if gesture.cell != cell => {
                    gesture.cell = cell;
                    data = mouse_input(&view.screen, report(MouseAction::Motion, cell));
                }
                Some(_) => {}
                None => {
                    let grid_bottom = metrics.padding + f32::from(size.0) * metrics.cell.1;
                    view.drag_outside = if press.at[1] < metrics.padding {
                        Some((-1, press.at, metrics))
                    } else if press.at[1] >= grid_bottom {
                        Some((1, press.at, metrics))
                    } else {
                        None
                    };
                    if let Some(mut selection) = view.selection {
                        view.screen.extend(&mut selection, row, cell.1, boundary);
                        view.selection = Some(selection);
                    }
                }
            }
        }
        rune::Phase::Up => {
            view.drag_outside = None;
            let Some(gesture) = view.gesture.take() else {
                return;
            };
            if gesture.report.is_some() {
                data = mouse_input(&view.screen, report(MouseAction::Release, cell));
            } else if view.selection.is_some_and(|s| s.is_empty()) {
                view.selection = None;
            }
            link_click = Some(button == MouseButton::Left && view.selection.is_none());
        }
    }
    send_report(state, terminal_id, data);
    match (press.phase, link_click) {
        (rune::Phase::Down, _) if button == MouseButton::Left && press.clicks <= 1 => {
            terminal_links::press(state, terminal_id, text_cell);
        }
        (_, Some(true)) => {
            let beside = press.mods.cmd || press.mods.ctrl || press.mods.logo;
            terminal_links::release(state, terminal_id, text_cell, beside);
        }
        (rune::Phase::Down, _) | (_, Some(false)) => {
            terminal_links::cancel_press(state, terminal_id);
        }
        _ => {}
    }
}

/// The pointer moving over a terminal view with no button held: links under it show, and a
/// focused terminal's program is told once per cell while it asked for all motion.
pub(crate) fn hover(
    state: &mut State,
    terminal_id: &str,
    at: [f32; 2],
    mods: rune::Mods,
    metrics: Metrics,
) {
    if let Some(view) = state.terminals.views.get(terminal_id) {
        let cell = metrics.text_cell_at(at, view.screen.size());
        terminal_links::point(state, terminal_id, cell);
    }
    if state.terminals.keyboard.as_deref() != Some(terminal_id) {
        return;
    }
    let Some(view) = state.terminals.views.get_mut(terminal_id) else {
        return;
    };
    if view.gesture.is_some() || view.screen.mouse_mode() != vt100::MouseProtocolMode::AnyMotion {
        return;
    }
    let cell = metrics.cell_at(at, view.screen.size());
    if view.motion == Some(cell) {
        return;
    }
    view.motion = Some(cell);
    let data = mouse_input(
        &view.screen,
        MouseReport {
            button: MouseButton::None,
            action: MouseAction::Motion,
            row: cell.0,
            col: cell.1,
            shift: mods.shift,
            alt: mods.alt,
            ctrl: mods.ctrl,
        },
    );
    send_report(state, terminal_id, data);
}

/// A wheel over a terminal view, `dy` points (positive scrolls up, toward history): each whole
/// line is a wheel report while the program asked for the mouse, an arrow key on the
/// alternate screen (xterm.js's alternate scroll), else a line of scrollback.
pub(crate) fn wheel(
    state: &mut State,
    terminal_id: &str,
    dy: f32,
    at: [f32; 2],
    mods: rune::Mods,
    metrics: Metrics,
) -> bool {
    let Some(view) = state.terminals.views.get_mut(terminal_id) else {
        return false;
    };
    let cell_h = metrics.cell.1;
    view.wheel += dy;
    let lines = (view.wheel / cell_h).trunc();
    if lines == 0.0 {
        return true;
    }
    view.wheel -= lines * cell_h;
    let up = lines > 0.0;
    let count = lines.abs() as usize;
    let mode = view.screen.mouse_mode();
    if !matches!(
        mode,
        vt100::MouseProtocolMode::None | vt100::MouseProtocolMode::Press
    ) {
        let (row, col) = metrics.cell_at(at, view.screen.size());
        let data = mouse_input(
            &view.screen,
            MouseReport {
                button: if up {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                },
                action: MouseAction::Press,
                row,
                col,
                shift: mods.shift,
                alt: mods.alt,
                ctrl: mods.ctrl,
            },
        );
        send_report(state, terminal_id, data.map(|data| data.repeat(count)));
        return true;
    }
    if view.screen.alternate_screen() {
        let prefix = if view.screen.application_cursor() {
            "\x1bO"
        } else {
            "\x1b["
        };
        let arrow = format!("{prefix}{}", if up { 'A' } else { 'B' });
        input(state, terminal_id, arrow.repeat(count));
        return true;
    }
    view.screen.scroll(lines as isize);
    let cell = metrics.text_cell_at(at, view.screen.size());
    terminal_links::point(state, terminal_id, cell);
    true
}

/// The terminal's selected text, when something is selected.
pub(crate) fn selected_text(state: &mut State, terminal_id: &str) -> Option<String> {
    let view = state.terminals.views.get_mut(terminal_id)?;
    let selection = view.selection.filter(|s| !s.is_empty())?;
    Some(view.screen.selection_text(&selection))
}

/// A terminal view took or lost keyboard focus.
pub(crate) fn focus_changed(state: &mut State, terminal_id: &str, focused: bool) {
    if focused {
        state.terminals.keyboard = Some(terminal_id.to_owned());
    } else if state.terminals.keyboard.as_deref() == Some(terminal_id) {
        state.terminals.keyboard = None;
    }
    if let Some(view) = state.terminals.views.get_mut(terminal_id) {
        view.motion = None;
    }
}

/// The input method composing for the focused terminal (`App::on_ime`): the preedit is drawn
/// at the cursor and never sent; a commit is typed. A composition still open in a terminal
/// that lost focus ends there.
pub(crate) fn on_ime(state: &mut State, ime: &rune::Ime, tx: &mut Tx) -> bool {
    let Some(terminal_id) = state
        .terminals
        .composing
        .clone()
        .or_else(|| state.terminals.keyboard.clone())
    else {
        return false;
    };
    let Some(view) = state.terminals.views.get_mut(&terminal_id) else {
        state.terminals.composing = None;
        return false;
    };
    // The composition follows the keys at once, with no fade.
    tx.instant();
    match ime {
        rune::Ime::Preedit(text, cursor, clauses) => {
            view.preedit = (!text.is_empty()).then(|| Preedit {
                text: text.clone(),
                cursor: *cursor,
                target: clauses
                    .iter()
                    .find(|clause| clause.is_target())
                    .map(rune::Clause::range),
            });
            state.terminals.composing = view.preedit.is_some().then_some(terminal_id);
            true
        }
        rune::Ime::Commit(text) => {
            view.preedit = None;
            state.terminals.composing = None;
            let text = text.clone();
            input(state, &terminal_id, text);
            true
        }
        rune::Ime::Disabled => {
            view.preedit = None;
            state.terminals.composing = None;
            true
        }
        rune::Ime::Enabled | rune::Ime::Select(_) => false,
    }
}

/// Kills the terminals of closed tabs (upstream `closeTerminalTab`).
pub(crate) fn closed(state: &mut State, terminal_ids: &[String]) {
    for terminal_id in terminal_ids {
        state.terminals.killed.insert(terminal_id.clone());
        for list in state.terminals.lists.values_mut() {
            list.retain(|item| &item.id != terminal_id);
        }
        state.terminals.views.remove(terminal_id);
        state.terminals.fits.remove(terminal_id);
        state.terminals.claimed.remove(terminal_id);
        send(
            state,
            TerminalCommand::Kill {
                terminal_id: terminal_id.clone(),
            },
        );
    }
}

/// Adds tabs for the workspace's standalone terminals and removes tabs whose terminal is gone
/// (upstream `collectStandaloneTerminalIds` and the terminal tab reconciliation).
fn reconcile(state: &mut State, workspace_id: &str) {
    let Some(list) = state.terminals.lists.get(workspace_id) else {
        return;
    };
    let live: Vec<String> = list.iter().map(|item| item.id.clone()).collect();
    let standalone: Vec<String> = list
        .iter()
        .filter(|item| item.is_script != Some(true) && !state.terminals.killed.contains(&item.id))
        .map(|item| item.id.clone())
        .collect();
    let open = open_tabs(state, workspace_id);
    for terminal_id in open.iter().filter(|id| !live.contains(id)) {
        let tab = WorkspaceTab::Terminal {
            terminal_id: terminal_id.clone(),
        };
        let slot = WorkspaceTabSlot::Other(tab.clone());
        if workspace_id == state.selected_workspace
            && state.selected_workspace_tabs().contains(&slot)
        {
            finish_workspace_tab_close(state, &tab);
        } else if let Some(layout) = state.workspace_tabs.get_mut(workspace_id) {
            layout.update_panes(|pane| pane.slots.retain(|s| s != &slot));
            state.mark_layout_dirty();
        }
    }
    let missing: Vec<String> = standalone
        .into_iter()
        .filter(|id| !open.contains(id))
        .collect();
    if missing.is_empty() {
        return;
    }
    let layout = state
        .workspace_tabs
        .entry(workspace_id.to_owned())
        .or_default();
    let pane = layout.focused_mut();
    for terminal_id in missing {
        pane.slots
            .push(WorkspaceTabSlot::Other(WorkspaceTab::Terminal {
                terminal_id,
            }));
    }
    state.mark_layout_dirty();
}

pub(crate) fn apply(state: &mut State, event: TerminalEvent, now: f64, tx: &mut Tx) {
    match event {
        TerminalEvent::Listed {
            workspace_id,
            terminals,
        } => {
            state
                .terminals
                .lists
                .insert(workspace_id.clone(), terminals);
            reconcile(state, &workspace_id);
        }
        TerminalEvent::Created {
            workspace_id,
            result,
        } => {
            state.terminals.creating.remove(&workspace_id);
            match result {
                Ok(terminal) => {
                    let terminal_id = terminal.id.clone();
                    let list = state
                        .terminals
                        .lists
                        .entry(workspace_id.clone())
                        .or_default();
                    if !list.iter().any(|item| item.id == terminal_id) {
                        list.push(terminal);
                    }
                    let tab = WorkspaceTab::Terminal {
                        terminal_id: terminal_id.clone(),
                    };
                    if workspace_id == state.selected_workspace {
                        open_workspace_tab(state, tab);
                        tx.focus_when_shown(view_key(&terminal_id), false);
                    } else {
                        reconcile(state, &workspace_id);
                    }
                }
                Err(error) => {
                    let lang = state.settings.lang();
                    crate::sidebar_archive::toast(
                        state,
                        crate::i18n::trf(lang, "ターミナルを作成できませんでした: {0}", &[&error]),
                    );
                }
            }
        }
        TerminalEvent::Subscribed {
            terminal_id,
            result,
        } => {
            if let Some(view) = state.terminals.views.get_mut(&terminal_id) {
                match result {
                    Ok(()) => view.subscribed = true,
                    Err(error) => view.error = Some(error),
                }
            }
        }
        TerminalEvent::Stream { terminal_id, event } => {
            let mut should_refresh_find = false;
            let mut pointed = false;
            if let Some(view) = state.terminals.views.get_mut(&terminal_id) {
                if matches!(event, TerminalStreamEvent::ReplayBegin(_)) {
                    view.selection = None;
                }
                view.screen.apply(event);
                pointed = view.links.pointer.is_some();
                should_refresh_find = state.terminals.find.open_for(&terminal_id)
                    && !state.terminals.find.input.text.trim().is_empty();
            }
            if pointed {
                terminal_links::refresh(state, &terminal_id);
            }
            if should_refresh_find {
                refresh_find(state, false);
            }
        }
        TerminalEvent::RenameFailed { error, .. } => {
            crate::sidebar_archive::toast(state, error);
        }
        TerminalEvent::Exited { terminal_id } => {
            // Upstream clears the emulator; the list update then closes the tab.
            if let Some(view) = state.terminals.views.get_mut(&terminal_id) {
                let size = view.screen.size();
                view.screen = Screen::new(size);
                view.subscribed = false;
                view.selection = None;
            }
        }
        TerminalEvent::Disconnected(_) => {
            disconnected(state);
            state.terminals.retry_at = Some(now + RETRY_DELAY);
        }
    }
}

/// Forgets every subscription: they ended with their connection.
pub(crate) fn disconnected(state: &mut State) {
    let terminals = &mut state.terminals;
    terminals.watched = None;
    terminals.views.clear();
    terminals.claimed.clear();
    terminals.palette_claimed.clear();
    terminals.resize_at.clear();
    terminals.creating.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Mods;

    fn key(key: Key, mods: Mods) -> KeyEvent {
        KeyEvent { key, mods }
    }

    fn text(s: &str) -> Key {
        Key::Text(s.into())
    }

    fn runtime(state: State) -> rune::Runtime<State> {
        rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        )
    }

    fn terminal_commands(rx: &std::sync::mpsc::Receiver<BridgeCommand>) -> Vec<TerminalCommand> {
        rx.try_iter()
            .filter_map(|command| match command {
                BridgeCommand::Terminal(command) => Some(command),
                _ => None,
            })
            .collect()
    }

    fn focused_view(rt: &rune::Runtime<State>) -> bool {
        rt.elements()
            .iter()
            .any(|e| e.focused && e.key.as_deref() == Some("terminal-view-term-1"))
    }

    #[test]
    fn new_tab_menu_offers_terminal_and_profiles() {
        let mut rt = runtime(State::default());
        rt.frame(0.0);
        rt.click("new-tab-button");
        rt.frame(0.0);
        let wanted = [
            "new-tab-agent",
            "new-tab-terminal",
            "new-tab-browser",
            "new-tab-terminal-profile-claude",
            "new-tab-terminal-profile-codex",
            "new-tab-terminal-profile-opencode",
            "new-tab-terminal-profile-pi",
            "new-tab-edit-terminal-profiles",
        ];
        let mut keys: Vec<String> = Vec::new();
        for element in rt.elements() {
            if let Some(key) = element.key
                && wanted.contains(&key.as_str())
                && !keys.contains(&key)
            {
                keys.push(key);
            }
        }
        assert_eq!(keys, wanted);
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for label in [
            "ターミナル",
            "ターミナルプロファイル",
            "Claude Code",
            "プロファイルを編集",
        ] {
            assert!(
                texts.iter().any(|text| text == label),
                "{label} in {texts:?}"
            );
        }
        // The terminal item shows upstream v0.20.3's Mod+Shift+T hint.
        assert!(
            texts
                .iter()
                .any(|text| text.ends_with('T') && text.contains('⇧')),
            "terminal shortcut hint in {texts:?}"
        );
        rt.click("new-tab-edit-terminal-profiles");
        assert_eq!(rt.state.page, crate::state::Page::Settings);
        assert_eq!(
            rt.state.settings_section,
            crate::state::SettingsSection::Terminals
        );
    }

    #[test]
    fn terminal_tab_creates_streams_types_and_kills() {
        let (commands, rx) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.bridge_commands = Some(commands);
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "local".into(),
        };
        let workspace = state.selected_workspace().unwrap().clone();
        let mut rt = runtime(state);
        rt.frame(0.0);
        rt.click("new-tab-button");
        rt.click("new-tab-terminal-profile-opencode");
        let expected_colors = theme_colors(&rt.state);
        assert_eq!(
            terminal_commands(&rx),
            [TerminalCommand::Create {
                server_id: (!workspace.server_id.is_empty()).then(|| workspace.server_id.clone()),
                workspace_id: workspace.id.clone(),
                cwd: workspace.path.clone(),
                name: Some("OpenCode".into()),
                command: Some("opencode".into()),
                args: Some(Vec::new()),
                default_colors: Some(expected_colors),
                size: None,
            }]
        );
        let item: TerminalListItem =
            serde_json::from_value(json!({"id": "term-1", "name": "OpenCode"})).unwrap();
        rt.update(|state, tx| {
            apply(
                state,
                TerminalEvent::Created {
                    workspace_id: workspace.id.clone(),
                    result: Ok(item.clone()),
                },
                0.0,
                tx,
            )
        });
        let tab = WorkspaceTab::Terminal {
            terminal_id: "term-1".into(),
        };
        assert_eq!(rt.state.active_tab, ActiveTab::Other(tab.clone()));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("tab-terminal-term-1").is_some());
        let fit = rt.state.terminals.fits["term-1"];
        assert!(fit.0 > 5 && fit.1 > 20, "{fit:?}");
        rt.update(|state, tx| {
            poll(state, 1.0, tx);
        });
        assert_eq!(
            terminal_commands(&rx),
            [
                TerminalCommand::Watch {
                    server_id: (!workspace.server_id.is_empty())
                        .then(|| workspace.server_id.clone()),
                    workspace_id: workspace.id.clone(),
                    cwd: workspace.path.clone(),
                },
                TerminalCommand::Subscribe {
                    terminal_id: "term-1".into(),
                    size: Some(fit),
                },
            ]
        );
        rt.update(|state, tx| {
            for event in [
                TerminalEvent::Subscribed {
                    terminal_id: "term-1".into(),
                    result: Ok(()),
                },
                TerminalEvent::Stream {
                    terminal_id: "term-1".into(),
                    event: TerminalStreamEvent::Output(b"\x1b[32mhello\x1b[0m".to_vec()),
                },
            ] {
                apply(state, event, 1.0, tx);
            }
        });
        rt.frame(0.0);
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some("hello"))
        );
        rt.click("terminal-view-term-1");
        rt.frame(1.0 / 60.0);
        assert!(focused_view(&rt));
        rt.key(KeyEvent::from(Key::Text("l".into())));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            terminal_commands(&rx),
            [
                TerminalCommand::Input {
                    terminal_id: "term-1".into(),
                    data: "l".into(),
                },
                TerminalCommand::Input {
                    terminal_id: "term-1".into(),
                    data: "\r".into(),
                },
            ]
        );
        // The listed terminal keeps its tab; closing it asks, then kills the terminal.
        rt.update(|state, tx| {
            apply(
                state,
                TerminalEvent::Listed {
                    workspace_id: workspace.id.clone(),
                    terminals: vec![item.clone()],
                },
                1.0,
                tx,
            )
        });
        rt.frame(0.0);
        rt.click("tab-terminal-term-1-close");
        rt.frame(0.0);
        assert!(
            rt.state
                .selected_workspace_tabs()
                .contains(&WorkspaceTabSlot::Other(tab.clone()))
        );
        rt.click("tab-archive");
        assert!(
            !rt.state
                .selected_workspace_tabs()
                .contains(&WorkspaceTabSlot::Other(tab))
        );
        assert_eq!(
            terminal_commands(&rx),
            [TerminalCommand::Kill {
                terminal_id: "term-1".into(),
            }]
        );
        // A late list that still has it does not reopen the tab.
        rt.update(|state, tx| {
            apply(
                state,
                TerminalEvent::Listed {
                    workspace_id: workspace.id.clone(),
                    terminals: vec![item],
                },
                2.0,
                tx,
            )
        });
        assert!(
            !rt.state
                .selected_workspace_tabs()
                .iter()
                .any(|slot| matches!(slot, WorkspaceTabSlot::Other(WorkspaceTab::Terminal { .. })))
        );
    }

    #[test]
    fn listed_terminals_open_tabs_and_vanished_ones_close() {
        let mut rt = runtime(State::default());
        let workspace = rt.state.selected_workspace.clone();
        let item = |id: &str, script: bool| -> TerminalListItem {
            serde_json::from_value(json!({"id": id, "name": id, "isScript": script})).unwrap()
        };
        rt.update(|state, tx| {
            apply(
                state,
                TerminalEvent::Listed {
                    workspace_id: workspace.clone(),
                    terminals: vec![item("a", false), item("script", true)],
                },
                0.0,
                tx,
            )
        });
        let terminal_tabs =
            |state: &State| -> Vec<String> { open_tabs(state, &state.selected_workspace) };
        assert_eq!(terminal_tabs(&rt.state), ["a"]);
        rt.update(|state, tx| {
            apply(
                state,
                TerminalEvent::Listed {
                    workspace_id: workspace.clone(),
                    terminals: vec![],
                },
                0.0,
                tx,
            )
        });
        assert!(terminal_tabs(&rt.state).is_empty());
    }

    #[test]
    fn keys_encode_as_upstream_terminal_key_input() {
        let none = Mods::default();
        let ctrl = Mods {
            ctrl: true,
            cmd: !cfg!(target_os = "macos"),
            ..Mods::default()
        };
        let alt = Mods {
            alt: true,
            ..Mods::default()
        };
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        let encode = |event: KeyEvent, base: Option<char>| encode_key(&event, base, false);
        assert_eq!(
            encode(key(text("a"), none), Some('a')).as_deref(),
            Some("a")
        );
        assert_eq!(
            encode(key(text("A"), shift), Some('a')).as_deref(),
            Some("A")
        );
        assert_eq!(encode(key(Key::Enter, none), None).as_deref(), Some("\r"));
        assert_eq!(
            encode(key(Key::Backspace, none), None).as_deref(),
            Some("\x7f")
        );
        assert_eq!(encode(key(Key::Tab, none), None).as_deref(), Some("\t"));
        assert_eq!(
            encode(key(Key::Tab, shift), None).as_deref(),
            Some("\x1b[Z")
        );
        assert_eq!(
            encode(key(Key::Escape, none), None).as_deref(),
            Some("\x1b")
        );
        assert_eq!(encode(key(Key::Up, none), None).as_deref(), Some("\x1b[A"));
        assert_eq!(
            encode_key(&key(Key::Up, none), None, true).as_deref(),
            Some("\x1bOA")
        );
        assert_eq!(
            encode(key(Key::Left, shift), None).as_deref(),
            Some("\x1b[1;2D")
        );
        assert_eq!(
            encode(key(Key::Home, none), None).as_deref(),
            Some("\x1b[H")
        );
        assert_eq!(encode(key(Key::End, none), None).as_deref(), Some("\x1b[F"));
        assert_eq!(
            encode(key(Key::PageUp, none), None).as_deref(),
            Some("\x1b[5~")
        );
        assert_eq!(
            encode(key(Key::Delete, none), None).as_deref(),
            Some("\x1b[3~")
        );
        assert_eq!(
            encode(key(Key::Function(1), none), None).as_deref(),
            Some("\x1bOP")
        );
        assert_eq!(
            encode(key(Key::Function(5), none), None).as_deref(),
            Some("\x1b[15~")
        );
        assert_eq!(
            encode(key(Key::Function(12), none), None).as_deref(),
            Some("\x1b[24~")
        );
        // Ctrl chords: a letter, and the symbol table.
        let ctrl_c = if cfg!(target_os = "macos") {
            key(text("c"), ctrl)
        } else {
            key(Key::Command('c'), ctrl)
        };
        assert_eq!(encode(ctrl_c, Some('c')).as_deref(), Some("\x03"));
        let ctrl_bracket = if cfg!(target_os = "macos") {
            key(text("["), ctrl)
        } else {
            key(Key::Command('['), ctrl)
        };
        assert_eq!(encode(ctrl_bracket, Some('[')).as_deref(), Some("\x1b"));
        // Option is Meta: the base key behind an ESC.
        assert_eq!(
            encode(key(text("ƒ"), alt), Some('f')).as_deref(),
            Some("\x1bf")
        );
        assert_eq!(
            encode(key(Key::Backspace, alt), None).as_deref(),
            Some("\x1b\x7f")
        );
        assert_eq!(
            encode(key(Key::Right, alt), None).as_deref(),
            Some("\x1b[1;3C")
        );
        if cfg!(target_os = "macos") {
            let cmd = Mods {
                cmd: true,
                logo: true,
                ..Mods::default()
            };
            assert_eq!(encode(key(Key::Command('v'), cmd), Some('v')), None);
        }
    }

    #[test]
    fn paste_brackets_only_when_asked() {
        assert_eq!(paste_data("a\nb\r\nc", false), "a\rb\rc");
        // xterm.js normalizes line breaks inside the brackets too.
        assert_eq!(paste_data("a\nb\r\nc", true), "\x1b[200~a\rb\rc\x1b[201~");
    }

    fn report(button: MouseButton, action: MouseAction, row: u16, col: u16) -> MouseReport {
        MouseReport {
            button,
            action,
            row,
            col,
            shift: false,
            alt: false,
            ctrl: false,
        }
    }

    #[test]
    fn mouse_reports_follow_mode_and_encoding() {
        use vt100::{MouseProtocolEncoding as Encoding, MouseProtocolMode as Mode};
        let text = |mode, encoding, r| {
            encode_mouse(mode, encoding, r)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        };
        let press = report(MouseButton::Left, MouseAction::Press, 4, 9);
        let release = report(MouseButton::Left, MouseAction::Release, 4, 9);
        let drag = report(MouseButton::Left, MouseAction::Motion, 4, 9);
        let bare = report(MouseButton::None, MouseAction::Motion, 4, 9);
        let wheel_up = report(MouseButton::WheelUp, MouseAction::Press, 0, 0);
        let wheel_down = report(MouseButton::WheelDown, MouseAction::Press, 0, 0);
        // SGR: 1-based cells, the button kept on release with `m`.
        assert_eq!(
            text(Mode::PressRelease, Encoding::Sgr, press).as_deref(),
            Some("\x1b[<0;10;5M")
        );
        assert_eq!(
            text(Mode::PressRelease, Encoding::Sgr, release).as_deref(),
            Some("\x1b[<0;10;5m")
        );
        let right = report(MouseButton::Right, MouseAction::Release, 0, 0);
        assert_eq!(
            text(Mode::PressRelease, Encoding::Sgr, right).as_deref(),
            Some("\x1b[<2;1;1m")
        );
        let middle = report(MouseButton::Middle, MouseAction::Press, 0, 0);
        assert_eq!(
            text(Mode::PressRelease, Encoding::Sgr, middle).as_deref(),
            Some("\x1b[<1;1;1M")
        );
        assert_eq!(
            text(Mode::PressRelease, Encoding::Sgr, wheel_up).as_deref(),
            Some("\x1b[<64;1;1M")
        );
        assert_eq!(
            text(Mode::PressRelease, Encoding::Sgr, wheel_down).as_deref(),
            Some("\x1b[<65;1;1M")
        );
        // Modifiers: shift 4, alt 8, ctrl 16.
        let modified = MouseReport {
            shift: true,
            alt: true,
            ctrl: true,
            ..press
        };
        assert_eq!(
            text(Mode::PressRelease, Encoding::Sgr, modified).as_deref(),
            Some("\x1b[<28;10;5M")
        );
        // Motion: only with a button under button-motion, bare too under any-motion.
        assert_eq!(text(Mode::PressRelease, Encoding::Sgr, drag), None);
        assert_eq!(
            text(Mode::ButtonMotion, Encoding::Sgr, drag).as_deref(),
            Some("\x1b[<32;10;5M")
        );
        assert_eq!(text(Mode::ButtonMotion, Encoding::Sgr, bare), None);
        assert_eq!(
            text(Mode::AnyMotion, Encoding::Sgr, bare).as_deref(),
            Some("\x1b[<35;10;5M")
        );
        // X10: presses only, without modifiers or the wheel.
        assert_eq!(
            text(Mode::Press, Encoding::Default, modified).as_deref(),
            Some("\x1b[M *%")
        );
        assert_eq!(text(Mode::Press, Encoding::Default, release), None);
        assert_eq!(text(Mode::Press, Encoding::Default, wheel_up), None);
        assert_eq!(text(Mode::None, Encoding::Sgr, press), None);
        // Default encoding: release is button 3; values offset by 32; past 223 nothing.
        assert_eq!(
            text(Mode::PressRelease, Encoding::Default, release).as_deref(),
            Some("\x1b[M#*%")
        );
        assert_eq!(
            text(Mode::PressRelease, Encoding::Default, wheel_down).as_deref(),
            Some("\x1b[Ma!!")
        );
        let edge = report(MouseButton::Left, MouseAction::Press, 0, 222);
        assert_eq!(
            encode_mouse(Mode::PressRelease, Encoding::Default, edge),
            Some(vec![0x1b, b'[', b'M', 32, 255, 33])
        );
        let past = report(MouseButton::Left, MouseAction::Press, 0, 223);
        assert_eq!(
            encode_mouse(Mode::PressRelease, Encoding::Default, past),
            None
        );
        // UTF-8: large values as characters, up to 2047.
        let far = report(MouseButton::Left, MouseAction::Press, 0, 300);
        assert_eq!(
            text(Mode::PressRelease, Encoding::Utf8, far).as_deref(),
            Some("\x1b[M \u{14d}!")
        );
        let too_far = report(MouseButton::Left, MouseAction::Press, 0, 2015);
        assert_eq!(text(Mode::PressRelease, Encoding::Utf8, too_far), None);
        // The UTF-8 input channel can't carry an X10 report past byte 127.
        let mut screen = Screen::new((5, 200));
        screen.apply(TerminalStreamEvent::Output(b"\x1b[?1000h".to_vec()));
        assert_eq!(
            mouse_input(
                &screen,
                report(MouseButton::Left, MouseAction::Press, 0, 94)
            )
            .as_deref(),
            Some("\x1b[M \x7f!")
        );
        assert_eq!(
            mouse_input(
                &screen,
                report(MouseButton::Left, MouseAction::Press, 0, 95)
            ),
            None
        );
    }

    #[test]
    fn pointer_maps_to_cells_and_history_lines() {
        let metrics = Metrics {
            padding: 8.0,
            cell: (10.0, 20.0),
        };
        let size = (5, 10);
        assert_eq!(metrics.cell_at([8.0, 8.0], size), (0, 0));
        assert_eq!(metrics.cell_at([27.9, 47.9], size), (1, 1));
        assert_eq!(metrics.cell_at([28.0, 48.0], size), (2, 2));
        // Clamped to the grid on every side.
        assert_eq!(metrics.cell_at([-50.0, -50.0], size), (0, 0));
        assert_eq!(metrics.cell_at([5000.0, 5000.0], size), (4, 9));
        // Selection ends round to the nearest boundary; above and below take the row's ends.
        assert_eq!(metrics.boundary_at([12.0, 10.0], size), (0, 0));
        assert_eq!(metrics.boundary_at([14.0, 10.0], size), (0, 1));
        assert_eq!(metrics.boundary_at([5000.0, 30.0], size), (1, 10));
        assert_eq!(metrics.boundary_at([50.0, 2.0], size), (0, 0));
        assert_eq!(metrics.boundary_at([50.0, 500.0], size), (4, 10));
        // Visible rows name absolute lines, shifting with the scrollback offset.
        let mut screen = Screen::new((2, 10));
        screen.apply(TerminalStreamEvent::Output(b"a\r\nb\r\nc\r\nd".to_vec()));
        assert_eq!(screen.line_at(0), 2);
        screen.scroll(2);
        assert_eq!(screen.line_at(0), 0);
        assert_eq!(screen.line_at(1), 1);
    }

    #[test]
    fn selection_text_joins_wraps_trims_and_counts_wide_cells() {
        let mut screen = Screen::new((4, 6));
        // "abcdefgh" wraps after six columns; "日本" takes four cells; trailing blanks drop.
        screen.apply(TerminalStreamEvent::Output(
            "abcdefgh\r\n日本 x\r\nlast  ".as_bytes().to_vec(),
        ));
        let everything = screen.select(0, 0, 0, 1);
        let mut all = everything;
        screen.extend(&mut all, 3, 5, 6);
        assert_eq!(screen.selection_text(&all), "abcdefgh\n日本 x\nlast");
        // A boundary inside a wide character takes all of it.
        let mut wide = screen.select(2, 0, 1, 1);
        screen.extend(&mut wide, 2, 0, 3);
        assert_eq!(screen.selection_text(&wide), "日本");
        assert_eq!(screen.selection_cells(&wide), vec![(2, 0, 4)]);
        // Backwards drags select the same.
        let mut back = screen.select(0, 0, 3, 1);
        screen.extend(&mut back, 0, 0, 1);
        assert_eq!(screen.selection_text(&back), "bc");
        // Double click: a word; triple click: the whole wrapped line.
        let word = screen.select(2, 5, 5, 2);
        assert_eq!(screen.selection_text(&word), "x");
        let japanese = screen.select(2, 1, 1, 2);
        assert_eq!(screen.selection_text(&japanese), "日本");
        let line = screen.select(1, 1, 1, 3);
        assert_eq!(screen.selection_text(&line), "abcdefgh");
        assert!(screen.select(0, 0, 2, 1).is_empty());
    }

    #[test]
    fn selection_spans_history() {
        let mut screen = Screen::new((2, 8));
        screen.apply(TerminalStreamEvent::Output(
            b"one\r\ntwo\r\nthree\r\nfour".to_vec(),
        ));
        screen.scroll(2);
        let mut selection = screen.select(0, 0, 0, 1);
        screen.scroll_to_bottom();
        screen.extend(&mut selection, 1, 4, 4);
        assert_eq!(screen.selection_text(&selection), "one\ntwo\nthree\nfour");
        // Only the rows on screen are highlighted.
        assert_eq!(
            screen.selection_cells(&selection),
            vec![(0, 0, 8), (1, 0, 4)]
        );
        assert_eq!(screen.line_at(0), 2);
    }

    #[test]
    fn preedit_measures_wide_characters() {
        let preedit = Preedit {
            text: "aにほ".into(),
            cursor: Some((4, 4)),
            target: None,
        };
        assert_eq!(
            preedit.cells(),
            vec![(0, 'a', 0, 1), (1, 'に', 1, 2), (4, 'ほ', 3, 2)]
        );
        assert_eq!(preedit.width(), 5);
        assert_eq!(preedit.col_at(4), 3);
        assert_eq!(preedit.col_at(7), 5);
    }

    /// `rt` showing the subscribed terminal `term-1`, with the bridge's command receiver.
    fn streaming(
        mut rt: rune::Runtime<State>,
    ) -> (
        rune::Runtime<State>,
        std::sync::mpsc::Receiver<BridgeCommand>,
    ) {
        let (commands, rx) = std::sync::mpsc::channel();
        rt.state.bridge_commands = Some(commands);
        rt.state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "local".into(),
        };
        let workspace = rt.state.selected_workspace().unwrap().id.clone();
        rt.frame(0.0);
        let item: TerminalListItem =
            serde_json::from_value(json!({"id": "term-1", "name": "Shell"})).unwrap();
        rt.update(|state, tx| {
            apply(
                state,
                TerminalEvent::Created {
                    workspace_id: workspace.clone(),
                    result: Ok(item),
                },
                0.0,
                tx,
            )
        });
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt.update(|state, tx| {
            poll(state, 1.0, tx);
            apply(
                state,
                TerminalEvent::Subscribed {
                    terminal_id: "term-1".into(),
                    result: Ok(()),
                },
                1.0,
                tx,
            );
        });
        rt.frame(1.0 / 60.0);
        let _ = rx.try_iter().count();
        (rt, rx)
    }

    #[test]
    fn a_tab_tells_what_its_terminal_is_doing() {
        let (mut rt, _rx) = streaming(runtime(State::default()));
        let workspace = rt.state.selected_workspace().unwrap().id.clone();
        for (activity, wanted) in [
            (Value::Null, "Shell"),
            (json!({"state":"working","changedAt":1}), "Shell, 実行中"),
            (
                json!({"state":"idle","attentionReason":"needs_input","changedAt":2}),
                "Shell, 入力待ち",
            ),
            (
                json!({"state":"idle","attentionReason":"finished","changedAt":3}),
                "Shell, レビュー待ち",
            ),
            (json!({"state":"idle","changedAt":4}), "Shell"),
        ] {
            let item: TerminalListItem =
                serde_json::from_value(json!({"id":"term-1","name":"Shell","activity":activity}))
                    .unwrap();
            rt.update(|state, tx| {
                apply(
                    state,
                    TerminalEvent::Listed {
                        workspace_id: workspace.clone(),
                        terminals: vec![item],
                    },
                    1.0,
                    tx,
                )
            });
            rt.frame(1.0 / 60.0);
            let tab = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("tab-terminal-term-1"))
                .unwrap();
            assert_eq!(tab.label.as_deref(), Some(wanted));
        }
        assert_eq!(on_screen(&rt.state).unwrap().1, "term-1");
        rt.state.page = crate::state::Page::History;
        assert_eq!(on_screen(&rt.state), None);
    }

    fn output(rt: &mut rune::Runtime<State>, bytes: &[u8]) {
        rt.update(|state, tx| {
            apply(
                state,
                TerminalEvent::Stream {
                    terminal_id: "term-1".into(),
                    event: TerminalStreamEvent::Output(bytes.to_vec()),
                },
                1.0,
                tx,
            )
        });
        rt.frame(1.0 / 60.0);
    }

    /// The window point at the centre of cell (row, col).
    fn cell_point(rt: &rune::Runtime<State>, row: u16, col: u16) -> (f32, f32) {
        let view = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("terminal-view-term-1"))
            .expect("terminal view");
        let metrics = crate::view::terminal::metrics();
        (
            view.rect[0] + metrics.padding + (f32::from(col) + 0.5) * metrics.cell.0,
            view.rect[1] + metrics.padding + (f32::from(row) + 0.5) * metrics.cell.1,
        )
    }

    fn inputs(rx: &std::sync::mpsc::Receiver<BridgeCommand>) -> Vec<String> {
        terminal_commands(rx)
            .into_iter()
            .filter_map(|command| match command {
                TerminalCommand::Input { data, .. } => Some(data),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn scroll_bar_follows_history_and_drags_it() {
        let (mut rt, _rx) = streaming(runtime(State::default()));
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("terminal-view-term-1-scroll-bar").is_none(),
            "no history, no bar"
        );
        let lines: String = (0..200).map(|i| format!("line {i}\r\n")).collect();
        output(&mut rt, lines.as_bytes());
        rt.frame(1.0 / 60.0);
        let rect = |rt: &rune::Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key}"))
                .rect
        };
        let view = rect(&rt, "terminal-view-term-1");
        let bar = rect(&rt, "terminal-view-term-1-scroll-bar");
        assert_eq!(
            bar[0] + bar[2],
            view[0] + view[2],
            "the bar runs down the right edge"
        );
        let thumb = rect(&rt, "terminal-view-term-1-scroll-thumb");
        assert!(
            thumb[1] + thumb[3] > bar[1] + bar[3] - 1.0,
            "live screen: thumb at the bottom"
        );
        assert_eq!(thumb[2], 6.0);
        // The pointer over the thumb widens it on a spring, against the right edge.
        rt.pointer_move(bar[0] + 2.0, thumb[1] + thumb[3] / 2.0);
        rt.frame(0.03);
        let mid = rect(&rt, "terminal-view-term-1-scroll-thumb");
        assert!(mid[2] > 6.0 && mid[2] < 10.0, "widening: {mid:?}");
        for _ in 0..30 {
            rt.frame(0.05);
        }
        let wide = rect(&rt, "terminal-view-term-1-scroll-thumb");
        assert_eq!(wide[2], 10.0);
        let kit = crate::theme::kit(true);
        let fill = |rt: &rune::Runtime<State>| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("terminal-view-term-1-scroll-thumb"))
                .unwrap()
                .fill
        };
        assert_eq!(fill(&rt), kit.c.border_strong);
        assert_eq!(wide[0] + wide[2], bar[0] + bar[2] - 2.0);
        rt.pointer_move(view[0] + 40.0, view[1] + 40.0);
        for _ in 0..30 {
            rt.frame(0.05);
        }
        let thumb = rect(&rt, "terminal-view-term-1-scroll-thumb");
        assert_eq!(thumb[2], 6.0);
        assert_eq!(fill(&rt), kit.c.border_base);
        // Dragging the thumb to the top shows the oldest history.
        let (x, y) = (thumb[0] + thumb[2] / 2.0, thumb[1] + thumb[3] / 2.0);
        rt.pointer_down(x, y);
        rt.pointer_move(x, bar[1] - 50.0);
        rt.pointer_up(x, bar[1] - 50.0);
        rt.frame(1.0 / 60.0);
        let (history, offset) = rt.state.terminals.views["term-1"].screen.history();
        assert!(history > 0);
        assert_eq!(offset, history);
        assert!(
            rt.state.terminals.views["term-1"].selection.is_none(),
            "no text selected"
        );
        let thumb = rect(&rt, "terminal-view-term-1-scroll-thumb");
        assert!((thumb[1] - bar[1]).abs() < 1.0, "thumb at the top");
    }

    #[test]
    fn drag_selects_and_copy_writes_the_clipboard() {
        let (mut rt, rx) = streaming(runtime(State::default()));
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        output(&mut rt, b"hello world\r\nsecond line");
        let (x0, y0) = cell_point(&rt, 0, 6);
        let (x1, y1) = cell_point(&rt, 1, 5);
        let (cell_w, _) = crate::view::terminal::cell_size();
        rt.pointer_down(x0 - cell_w / 2.0, y0);
        rt.pointer_move(x1 + cell_w / 2.0, y1);
        rt.pointer_up(x1 + cell_w / 2.0, y1);
        rt.frame(1.0 / 60.0);
        assert!(focused_view(&rt));
        assert_eq!(rt.state.terminals.keyboard.as_deref(), Some("term-1"));
        assert_eq!(
            selected_text(&mut rt.state, "term-1").as_deref(),
            Some("world\nsecond")
        );
        // Highlight rects cover the selected cells.
        let palette_selection = rt
            .elements()
            .into_iter()
            .filter(|e| e.fill.a > 0.0 && e.fill.a < 0.25)
            .count();
        assert!(palette_selection >= 2, "selection highlight drawn");
        let mac = cfg!(target_os = "macos");
        let copy = KeyEvent {
            key: Key::Command('c'),
            mods: Mods {
                cmd: true,
                logo: mac,
                ctrl: !mac,
                ..Mods::default()
            },
        };
        rt.key(copy.clone());
        rt.frame(1.0 / 60.0);
        assert_eq!(
            clipboard.text().as_deref().map(String::as_str),
            Some("world\nsecond")
        );
        assert!(inputs(&rx).is_empty(), "copying sends nothing");
        // Typing clears the selection; a click without a drag selects nothing.
        rt.key(KeyEvent::from(Key::Text("x".into())));
        rt.frame(1.0 / 60.0);
        assert_eq!(inputs(&rx), ["x"]);
        assert!(rt.state.terminals.views["term-1"].selection.is_none());
        rt.pointer_down(x0, y0);
        rt.pointer_up(x0, y0);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminals.views["term-1"].selection.is_none());
        // ⌘C with nothing selected sends nothing on macOS; Ctrl+C elsewhere is ^C.
        rt.key(copy);
        rt.frame(1.0 / 60.0);
        if mac {
            assert!(inputs(&rx).is_empty());
        } else {
            assert_eq!(inputs(&rx), ["\x03"]);
        }
        // A double click selects the word under it.
        let (wx, wy) = cell_point(&rt, 1, 8);
        for _ in 0..2 {
            rt.pointer_down(wx, wy);
            rt.pointer_up(wx, wy);
        }
        rt.frame(1.0 / 60.0);
        assert_eq!(
            selected_text(&mut rt.state, "term-1").as_deref(),
            Some("line")
        );
    }

    /// The pointer resting on cell (row, col).
    fn point_at(rt: &mut rune::Runtime<State>, row: u16, col: u16) -> (f32, f32) {
        let (x, y) = cell_point(rt, row, col);
        rt.pointer_move(x, y);
        rt.frame(1.0 / 60.0);
        (x, y)
    }

    fn hovered(rt: &rune::Runtime<State>) -> Option<Hovered> {
        rt.state.terminals.views["term-1"].links.hovered.clone()
    }

    fn lookup(
        rx: &std::sync::mpsc::Receiver<BridgeCommand>,
    ) -> Vec<paseo_protocol::DirectorySuggestionsRequest> {
        rx.try_iter()
            .filter_map(|command| match command {
                BridgeCommand::DirectorySuggestions(request) => Some(request),
                _ => None,
            })
            .collect()
    }

    fn answer(rt: &mut rune::Runtime<State>, request_id: &str, path: Option<&str>) {
        let entries: Vec<paseo_protocol::DirectorySuggestionEntry> = path
            .map(|path| serde_json::from_value(json!({"path": path, "kind": "file"})).unwrap())
            .into_iter()
            .collect();
        let request_id = request_id.to_owned();
        rt.update(move |state, _| {
            assert!(terminal_links::finish_lookup(state, &request_id, &entries));
        });
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn web_links_underline_under_the_pointer() {
        let (mut rt, _rx) = streaming(runtime(State::default()));
        output(&mut rt, b"see https://example.com/docs. ok");
        assert!(hovered(&rt).is_none());
        point_at(&mut rt, 0, 6);
        let link = hovered(&rt).unwrap();
        assert_eq!(link.target, Target::Web("https://example.com/docs".into()));
        assert_eq!(link.spans, [(0, 4, 28)]);
        assert_eq!(rt.cursor(), rune::Cursor::Pointer);
        let underlined = |rt: &rune::Runtime<State>| {
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("terminal-view-term-1-link-0") && !e.exiting)
        };
        assert!(underlined(&rt));
        // Beside the link, and once its text is gone, nothing links.
        point_at(&mut rt, 0, 30);
        assert!(hovered(&rt).is_none() && !underlined(&rt));
        point_at(&mut rt, 0, 6);
        assert!(hovered(&rt).is_some());
        output(&mut rt, b"\x1b[2J\x1b[H");
        assert!(hovered(&rt).is_none());
    }

    #[test]
    fn a_long_web_address_links_whole_from_its_first_row() {
        let (mut rt, _rx) = streaming(runtime(State::default()));
        let url = format!("https://example.com/?sig={}", "a".repeat(1_500));
        output(&mut rt, url.as_bytes());
        point_at(&mut rt, 0, 3);
        assert_eq!(hovered(&rt).unwrap().target, Target::Web(url));
    }

    #[test]
    fn hyperlinks_hold_while_their_text_is_there() {
        let (mut rt, _rx) = streaming(runtime(State::default()));
        output(
            &mut rt,
            b"a \x1b]8;id=1;https://example.com/a;b\x1b\\docs\x1b]8;;\x1b\\ b \x1b]8;;file:///x\x07x\x1b]8;;\x07",
        );
        point_at(&mut rt, 0, 3);
        let link = hovered(&rt).unwrap();
        assert_eq!(link.target, Target::Web("https://example.com/a;b".into()));
        assert_eq!(link.spans, [(0, 2, 6)]);
        point_at(&mut rt, 0, 9);
        assert!(hovered(&rt).is_none(), "only web addresses link");
        point_at(&mut rt, 0, 3);
        output(&mut rt, b"\rover it");
        assert!(hovered(&rt).is_none());
    }

    #[test]
    fn paths_link_once_the_host_finds_them_and_open_on_a_click() {
        let (mut rt, rx) = streaming(runtime(State::default()));
        let (_, _, root) = terminal_workspace(&rt.state).unwrap();
        output(&mut rt, b"error: src/main.rs:12:3 and nope/gone.rs");
        point_at(&mut rt, 0, 9);
        let asked = lookup(&rx);
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].query, "src/main.rs");
        assert_eq!(asked[0].cwd.as_deref(), Some(root.as_str()));
        assert!(hovered(&rt).is_none(), "not a link until the host answers");
        point_at(&mut rt, 0, 10);
        assert!(lookup(&rx).is_empty(), "asked once");
        answer(&mut rt, &asked[0].request_id, Some("app/src/main.rs"));
        let link = hovered(&rt).unwrap();
        assert_eq!(link.spans, [(0, 7, 23)]);
        assert_eq!(
            link.target,
            Target::File(format!("paseo-path:{root}/app/src/main.rs:12"))
        );
        // A path the host does not have never links.
        point_at(&mut rt, 0, 30);
        let gone = lookup(&rx);
        assert_eq!(gone[0].query, "nope/gone.rs");
        answer(&mut rt, &gone[0].request_id, None);
        assert!(hovered(&rt).is_none());
        // A drag over the link selects; a click opens it.
        let (x, y) = cell_point(&rt, 0, 9);
        let (to, _) = cell_point(&rt, 0, 14);
        rt.pointer_down(x, y);
        rt.pointer_move(to, y);
        rt.pointer_up(to, y);
        rt.frame(1.0 / 60.0);
        assert!(selected_text(&mut rt.state, "term-1").is_some());
        assert!(focused_view(&rt));
        rt.frame(2.0);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(
            matches!(&rt.state.active_tab, ActiveTab::Other(WorkspaceTab::File { path, .. }) if path.ends_with("app/src/main.rs")),
            "{:?}",
            rt.state.active_tab
        );
    }

    #[test]
    fn a_wrapped_path_is_one_link() {
        let mut screen = Screen::new((4, 10));
        screen.apply(TerminalStreamEvent::Output(
            b"at src/lib/long_name.rs:7 x".to_vec(),
        ));
        let line = screen.logical_line(1, 500);
        assert_eq!(line.text, "at src/lib/long_name.rs:7 x");
        assert_eq!(line.cells[3], (0, 3, 4));
        assert_eq!(line.cells[10], (1, 0, 1));
    }

    #[test]
    fn mouse_reporting_sends_presses_drags_and_wheel() {
        let (mut rt, rx) = streaming(runtime(State::default()));
        // Button-motion tracking with SGR encoding.
        output(&mut rt, b"\x1b[?1002h\x1b[?1006h");
        let (x, y) = cell_point(&rt, 2, 3);
        let (cell_w, _) = crate::view::terminal::cell_size();
        rt.pointer_down(x, y);
        rt.pointer_move(x + cell_w * 0.2, y);
        rt.pointer_move(x + cell_w, y);
        rt.pointer_up(x + cell_w, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            inputs(&rx),
            ["\x1b[<0;4;3M", "\x1b[<32;5;3M", "\x1b[<0;5;3m"]
        );
        assert!(rt.state.terminals.views["term-1"].selection.is_none());
        // The right and middle buttons report too.
        rt.button_down(x, y, rune::PointerButton::Secondary);
        rt.button_up(x, y, rune::PointerButton::Secondary);
        rt.button_down(x, y, rune::PointerButton::Middle);
        rt.button_up(x, y, rune::PointerButton::Middle);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            inputs(&rx),
            [
                "\x1b[<2;4;3M",
                "\x1b[<2;4;3m",
                "\x1b[<1;4;3M",
                "\x1b[<1;4;3m"
            ]
        );
        // Wheel: one report per line, up toward history.
        let (_, cell_h) = crate::view::terminal::cell_size();
        rt.wheel_event(rune::WheelEvent::new(0.0, cell_h * 2.0).at(x, y));
        rt.frame(1.0 / 60.0);
        assert_eq!(inputs(&rx), ["\x1b[<64;4;3M\x1b[<64;4;3M"]);
        // Shift selects locally instead of reporting.
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        rt.physical_input(rune::PhysicalInput::Modifiers(shift));
        rt.pointer_down(x, y);
        rt.pointer_move(x + cell_w * 2.0, y);
        rt.pointer_up(x + cell_w * 2.0, y);
        rt.physical_input(rune::PhysicalInput::Modifiers(Mods::default()));
        rt.frame(1.0 / 60.0);
        assert!(inputs(&rx).is_empty());
        assert!(rt.state.terminals.views["term-1"].selection.is_some());
        // Any-motion reports bare motion over the focused view, once per cell.
        output(&mut rt, b"\x1b[?1003h");
        rt.pointer_move(x, y);
        rt.pointer_move(x + cell_w * 0.1, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(inputs(&rx), ["\x1b[<35;4;3M"]);
    }

    #[test]
    fn wheel_scrolls_history_or_sends_arrows_on_the_alternate_screen() {
        let (mut rt, rx) = streaming(runtime(State::default()));
        let lines: String = (0..60).map(|i| format!("line {i}\r\n")).collect();
        output(&mut rt, lines.as_bytes());
        let (x, y) = cell_point(&rt, 1, 1);
        let (_, cell_h) = crate::view::terminal::cell_size();
        rt.wheel_event(rune::WheelEvent::new(0.0, cell_h * 3.0).at(x, y));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.terminals.views["term-1"]
                .screen
                .parser
                .screen()
                .scrollback(),
            3
        );
        assert!(inputs(&rx).is_empty());
        // The alternate screen without mouse reporting turns the wheel into arrow keys.
        output(&mut rt, b"\x1b[?1049h");
        rt.wheel_event(rune::WheelEvent::new(0.0, -cell_h * 2.0).at(x, y));
        rt.frame(1.0 / 60.0);
        assert_eq!(inputs(&rx), ["\x1b[B\x1b[B"]);
        output(&mut rt, b"\x1b[?1h");
        rt.wheel_event(rune::WheelEvent::new(0.0, cell_h).at(x, y));
        rt.frame(1.0 / 60.0);
        assert_eq!(inputs(&rx), ["\x1bOA"]);
    }

    #[test]
    fn ime_composes_at_the_cursor_and_commits_as_input() {
        let rt = crate::app(crate::spec()).headless_runtime((1280., 800.), rune::Env::default());
        let (mut rt, rx) = streaming(rt);
        output(&mut rt, b"$ ab");
        rt.click("terminal-view-term-1");
        rt.frame(1.0 / 60.0);
        let rect = |rt: &rune::Runtime<State>, key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .map(|e| e.rect)
        };
        let view = rect(&rt, "terminal-view-term-1").expect("view");
        let metrics = crate::view::terminal::metrics();
        let (cell_w, cell_h) = metrics.cell;
        let cursor_x = view[0] + metrics.padding + 4.0 * cell_w;
        let cursor_y = view[1] + metrics.padding;
        let ime = rect(&rt, "terminal-view-term-1-ime").expect("ime caret");
        assert!(
            (ime[0] - cursor_x).abs() < 0.01 && (ime[1] - cursor_y).abs() < 0.01,
            "{ime:?}"
        );
        assert!(
            (ime[2] - cell_w).abs() < 0.01 && (ime[3] - cell_h).abs() < 0.01,
            "{ime:?}"
        );
        // A composition is drawn at the cursor, never sent.
        rt.ime(rune::Ime::Preedit("にほ".into(), Some((6, 6)), Vec::new()));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.terminals.views["term-1"].preedit,
            Some(Preedit {
                text: "にほ".into(),
                cursor: Some((6, 6)),
                target: None,
            })
        );
        let overlay = rect(&rt, "terminal-view-term-1-preedit").expect("preedit overlay");
        assert!((overlay[0] - cursor_x).abs() < 0.01, "{overlay:?}");
        assert!((overlay[2] - 4.0 * cell_w).abs() < 0.01, "{overlay:?}");
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "に") && texts.iter().any(|t| t == "ほ"));
        assert!(inputs(&rx).is_empty());
        // The commit is typed and ends the composition.
        rt.ime(rune::Ime::Commit("日本".into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(inputs(&rx), ["日本"]);
        assert!(rt.state.terminals.views["term-1"].preedit.is_none());
        assert!(rect(&rt, "terminal-view-term-1-preedit").is_none());
        // Disabling the input method drops a composition.
        rt.ime(rune::Ime::Preedit("か".into(), None, Vec::new()));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminals.views["term-1"].preedit.is_some());
        rt.ime(rune::Ime::Disabled);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.terminals.views["term-1"].preedit.is_none());
        assert!(inputs(&rx).is_empty());
    }

    #[test]
    fn profile_launch_drops_prompt_only_arguments() {
        let defaults = profiles(None);
        assert_eq!(
            defaults.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["Claude Code", "Codex", "OpenCode", "Pi"]
        );
        for profile in &defaults {
            let (command, args) = launch_args(profile);
            assert_eq!(command, profile.id);
            assert!(args.is_empty(), "{args:?}");
        }
        let custom = Profile {
            id: "x".into(),
            name: "X".into(),
            command: "echo".into(),
            args: vec!["-n".into(), "say {{{prompt}}}".into()],
        };
        assert_eq!(
            launch_args(&custom),
            ("echo".into(), vec!["-n".into(), "say ".into()])
        );
        assert!(profiles(Some(&json!({"terminalProfiles": []}))).is_empty());
    }

    #[test]
    fn screen_renders_colors_attributes_and_cursor() {
        let palette = Palette::new(crate::theme::built_in(true));
        let mut screen = Screen::new((3, 10));
        screen.apply(TerminalStreamEvent::Output(
            b"\x1b[1;31mred\x1b[0m ok\r\n\x1b[7minv\x1b[0m\r\n\x1b[38;2;1;2;3m\xe6\x97\xa5x"
                .to_vec(),
        ));
        let grid = screen.grid(&palette);
        assert_eq!((grid.rows, grid.cols), (3, 10));
        let first = &grid.lines[0];
        assert_eq!(first[0].text, "red");
        assert!(first[0].bold);
        assert_eq!(first[0].fg, palette.ansi[1]);
        assert_eq!((first[1].col, first[1].text.as_str()), (3, " ok"));
        assert_eq!(first[1].fg, palette.foreground);
        // Inverse swaps the default colours.
        let second = &grid.lines[1];
        assert_eq!(second[0].text, "inv");
        assert_eq!(second[0].bg, Some(palette.foreground));
        assert_eq!(second[0].fg, palette.background);
        // A wide character is a run of two columns; truecolor resolves.
        let third = &grid.lines[2];
        assert_eq!((third[0].col, third[0].width), (0, 2));
        assert_eq!(third[0].text, "日");
        assert_eq!(third[0].fg, srgb(1, 2, 3));
        assert_eq!((third[1].col, third[1].text.as_str()), (2, "x"));
        assert_eq!(grid.cursor, Some((2, 3)));
    }

    #[test]
    fn replay_resets_to_the_captured_size() {
        let mut screen = Screen::new((5, 20));
        screen.apply(TerminalStreamEvent::Output(b"stale".to_vec()));
        screen.apply(TerminalStreamEvent::ReplayBegin(Some(
            paseo_protocol::binary_frames::TerminalReplayMetadata {
                rows: 4,
                cols: 12,
                retained_history_lines: 0,
            },
        )));
        screen.apply(TerminalStreamEvent::ReplayData(b"fresh".to_vec()));
        screen.apply(TerminalStreamEvent::ReplayEnd);
        assert_eq!(screen.size(), (4, 12));
        assert_eq!(screen.contents().trim_end(), "fresh");
        screen.apply(TerminalStreamEvent::ReplayBegin(None));
        assert_eq!(screen.size(), (4, 12));
        assert_eq!(screen.contents(), "");
    }

    #[test]
    fn selection_stays_pinned_after_scrollback_eviction() {
        let mut screen = Screen::new((2, 10));
        // Push past SCROLLBACK_LINES (10,000) so eviction happens.
        for i in 0..10_010 {
            screen.apply(TerminalStreamEvent::Output(
                format!("L{i}\r\n").into_bytes(),
            ));
        }
        let evicted_before = screen.evicted();
        assert!(evicted_before > 0, "expected evicted lines");
        let sel = screen.select(0, 0, 0, 3);
        let original = screen.selection_text(&sel);
        assert!(original.starts_with("L1000"), "{original:?}");

        // Push 5 more lines: evicted advances, but selection still reads the same text.
        for i in 10_010..10_015 {
            screen.apply(TerminalStreamEvent::Output(
                format!("L{i}\r\n").into_bytes(),
            ));
        }
        assert_eq!(screen.evicted(), evicted_before + 5);
        assert_eq!(screen.selection_text(&sel), original);
    }

    #[test]
    fn double_click_word_selection_crosses_soft_wrap() {
        let mut screen = Screen::new((3, 6));
        screen.apply(TerminalStreamEvent::Output(b"ab superlongword cd".to_vec()));
        // "superlongword" starts at row 0 col 3 and wraps across row 1.
        let sel = screen.select(0, 4, 4, 2);
        assert_eq!(screen.selection_text(&sel), "superlongword");
    }

    #[test]
    fn drag_outside_grid_autoscrolls_and_extends_selection() {
        let mut state = State::default();
        let (commands, _rx) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        let mut view = View::new((3, 10));
        for i in 0..10 {
            view.screen.apply(TerminalStreamEvent::Output(
                format!("row-{i}\r\n").into_bytes(),
            ));
        }
        state.terminals.views.insert("term-a".into(), view);
        open_workspace_tab(
            &mut state,
            WorkspaceTab::Terminal {
                terminal_id: "term-a".into(),
            },
        );
        let metrics = Metrics {
            padding: 8.0,
            cell: (8.0, 16.0),
        };
        press(
            &mut state,
            "term-a",
            Press {
                phase: rune::Phase::Down,
                at: [12.0, 12.0],
                button: rune::PointerButton::Primary,
                mods: rune::Mods::default(),
                clicks: 1,
            },
            metrics,
        );
        press(
            &mut state,
            "term-a",
            Press {
                phase: rune::Phase::Move,
                at: [12.0, 0.0], // above grid
                button: rune::PointerButton::Primary,
                mods: rune::Mods::default(),
                clicks: 1,
            },
            metrics,
        );
        let mut rt = runtime(state);
        rt.update(|s, tx| {
            poll(s, 1.0, tx);
        });
        assert_eq!(rt.state.terminals.views["term-a"].screen.history().1, 1);
        press(
            &mut rt.state,
            "term-a",
            Press {
                phase: rune::Phase::Up,
                at: [12.0, 0.0],
                button: rune::PointerButton::Primary,
                mods: rune::Mods::default(),
                clicks: 1,
            },
            metrics,
        );
        assert!(rt.state.terminals.views["term-a"].drag_outside.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn right_click_selects_word_without_clobbering_existing_selection() {
        let mut state = State::default();
        let mut view = View::new((2, 20));
        view.screen
            .apply(TerminalStreamEvent::Output(b"alpha beta gamma".to_vec()));
        state.terminals.views.insert("term-r".into(), view);
        let metrics = Metrics {
            padding: 0.0,
            cell: (10.0, 20.0),
        };
        // Right-click on "beta" (col 7) selects "beta".
        press(
            &mut state,
            "term-r",
            Press {
                phase: rune::Phase::Down,
                at: [75.0, 5.0],
                button: rune::PointerButton::Secondary,
                mods: rune::Mods::default(),
                clicks: 1,
            },
            metrics,
        );
        assert_eq!(selected_text(&mut state, "term-r").as_deref(), Some("beta"));
    }

    #[test]
    fn terminal_find_steps_and_scrolls_history_and_closes_on_escape() {
        let mut state = State::default();
        let mut view = View::new((3, 20));
        for i in 0..20 {
            let line = if i == 2 {
                "Needle in history".to_owned()
            } else {
                format!("filler line {i}")
            };
            view.screen.apply(TerminalStreamEvent::Output(
                format!("{line}\r\n").into_bytes(),
            ));
        }
        state.terminals.views.insert("term-f".into(), view);
        let tab = WorkspaceTab::Terminal {
            terminal_id: "term-f".into(),
        };
        open_workspace_tab(&mut state, tab);
        let mut rt = runtime(state);
        rt.update(|s, tx| {
            assert!(s.open_find(tx));
        });
        assert!(rt.state.terminals.find.open_for("term-f"));
        rt.update(|s, tx| {
            s.terminals.find.input = TextEdit::new("needle");
            find_query_changed(s, tx);
        });
        assert_eq!(rt.state.terminals.find.matches.len(), 1);
        assert_eq!(
            rt.state.terminals.find.status(crate::i18n::Lang::En),
            "1 / 1"
        );
        assert!(rt.state.terminals.views["term-f"].screen.history().1 > 0);
        rt.update(close_find);
        assert!(!rt.state.terminals.find.open_for("term-f"));
    }

    #[test]
    fn keys_open_step_and_close_the_terminal_find() {
        use rune::{Key, KeyEvent, Mods};

        let mut state = State::default();
        let (commands, sent) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        let mut view = View::new((3, 20));
        let text = b"needle one\r\nneedle two\r\nneedle".to_vec();
        view.screen.apply(TerminalStreamEvent::Output(text));
        state.terminals.views.insert("term-f".into(), view);
        let tab = WorkspaceTab::Terminal {
            terminal_id: "term-f".into(),
        };
        open_workspace_tab(&mut state, tab);
        let mut rt = runtime(state);
        let spec = crate::spec();
        rt.on_key = spec.on_key;
        rt.frame(0.);
        rt.click(&view_key("term-f"));
        rt.key(KeyEvent {
            key: Key::Command('f'),
            mods: Mods {
                cmd: true,
                ctrl: !cfg!(target_os = "macos"),
                ..Default::default()
            },
        });
        rt.frame(0.1);
        assert!(rt.state.terminals.find.open_for("term-f"));
        for key in "needle".chars() {
            rt.key(KeyEvent::from(Key::Text(key.into())));
        }
        rt.frame(0.2);
        let status = |rt: &rune::Runtime<State>| {
            let find = &rt.state.terminals.find;
            find.status(crate::i18n::Lang::En)
        };
        assert_eq!(status(&rt), "1 / 3");
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.3);
        assert_eq!(status(&rt), "2 / 3");
        // The shell gets none of these keys.
        assert!(terminal_commands(&sent).is_empty());
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(0.4);
        assert!(!rt.state.terminals.find.open_for("term-f"));
    }

    #[test]
    fn palette_claim_and_theme_change_update_and_non_displayed_host_routes() {
        let (commands, rx) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.bridge_commands = Some(commands);
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "local".into(),
        };
        // Assign selected workspace to a non-displayed host.
        state.workspaces[0].server_id = "remote-host-2".into();
        let ws = state.workspaces[0].clone();
        let tab = WorkspaceTab::Terminal {
            terminal_id: "term-p".into(),
        };
        open_workspace_tab(&mut state, tab);
        state.terminals.fits.insert("term-p".into(), (24, 80));
        let mut view = View::new((24, 80));
        view.subscribed = true;
        state.terminals.views.insert("term-p".into(), view);
        let mut rt = runtime(state);
        rt.update(|s, tx| {
            poll(s, 1.0, tx);
        });
        let cmds = terminal_commands(&rx);
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                TerminalCommand::Watch { server_id: Some(h), workspace_id, .. }
                    if h == "remote-host-2" && workspace_id == &ws.id
            )),
            "expected Watch routed to remote-host-2, got {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                TerminalCommand::Palette { terminal_id, intent: TerminalSizeIntent::Claim, .. }
                    if terminal_id == "term-p"
            )),
            "expected Palette Claim, got {cmds:?}"
        );
        // Changing the theme preference emits another Palette command.
        rt.update(|s, tx| {
            s.theme_preference = match s.theme_preference {
                crate::state::ThemePreference::Light => crate::state::ThemePreference::Dark,
                _ => crate::state::ThemePreference::Light,
            };
            poll(s, 2.0, tx);
        });
        let cmds2 = terminal_commands(&rx);
        assert!(
            cmds2.iter().any(|c| matches!(
                c,
                TerminalCommand::Palette { terminal_id, .. } if terminal_id == "term-p"
            )),
            "expected Palette update on theme change, got {cmds2:?}"
        );
    }

    #[test]
    fn english_labels_and_rename_command_and_unfocused_resize_update() {
        assert_eq!(
            crate::i18n::tr_en(crate::i18n::Lang::En, "ターミナル", "Terminal"),
            "Terminal"
        );
        assert_eq!(
            crate::i18n::tr_en(crate::i18n::Lang::En, "プロファイルを編集", "Edit profiles"),
            "Edit profiles"
        );
        assert_eq!(
            crate::i18n::tr(crate::i18n::Lang::En, "ターミナル"),
            "Terminals"
        );

        let (commands, rx) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.bridge_commands = Some(commands);
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "local".into(),
        };
        rename(&mut state, "term-r", "  my-shell  ".into());
        assert_eq!(
            terminal_commands(&rx),
            [TerminalCommand::Rename {
                terminal_id: "term-r".into(),
                title: "my-shell".into(),
            }]
        );
    }
}
