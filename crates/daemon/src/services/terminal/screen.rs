//! The daemon's model of one terminal screen (upstream's headless xterm): the replies a
//! terminal owes the program it runs, and the ANSI replay and plain capture of its buffer.

use paseo_protocol::TerminalDefaultColors;

/// Upstream `createHeadlessTerminal({ scrollback: 10000 })`.
pub(super) const SCROLLBACK_LINES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rgb {
    red: u8,
    green: u8,
    blue: u8,
}

const DEFAULT_BACKGROUND: Rgb = Rgb {
    red: 0x0b,
    green: 0x0b,
    blue: 0x0b,
};
const DEFAULT_FOREGROUND: Rgb = Rgb {
    red: 0xe6,
    green: 0xe6,
    blue: 0xe6,
};

/// Upstream `resolveTerminalPalette`: the colors OSC 10/11/12 queries report and the
/// light/dark scheme behind `COLORFGBG` and DSR 996.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Palette {
    foreground: Rgb,
    background: Rgb,
    cursor: Rgb,
    light: bool,
}

impl Palette {
    pub(super) fn resolve(colors: Option<&TerminalDefaultColors>) -> Self {
        let background = resolve_color(
            colors.map(|colors| colors.background.as_str()),
            DEFAULT_BACKGROUND,
            DEFAULT_BACKGROUND,
        );
        let foreground = resolve_color(
            colors.map(|colors| colors.foreground.as_str()),
            DEFAULT_FOREGROUND,
            background,
        );
        let cursor = resolve_color(
            colors.map(|colors| {
                colors
                    .cursor
                    .as_ref()
                    .unwrap_or(&colors.foreground)
                    .as_str()
            }),
            foreground,
            background,
        );
        // Rec. 709 perceived luminance normalized to [0, 1].
        let luma = (0.2126 * f64::from(background.red)
            + 0.7152 * f64::from(background.green)
            + 0.0722 * f64::from(background.blue))
            / 255.0;
        Self {
            foreground,
            background,
            cursor,
            light: luma >= 0.5,
        }
    }

    pub(super) fn color_fg_bg(&self) -> &'static str {
        if self.light { "0;15" } else { "15;0" }
    }

    fn osc_response(&self, code: &[u8]) -> Option<String> {
        let color = match code {
            b"10" => self.foreground,
            b"11" => self.background,
            b"12" => self.cursor,
            _ => return None,
        };
        let channel = |value: u8| format!("{value:02x}{value:02x}");
        Some(format!(
            "rgb:{}/{}/{}",
            channel(color.red),
            channel(color.green),
            channel(color.blue)
        ))
    }
}

fn parse_hex_color(value: &str) -> Option<(Rgb, u8)> {
    let hex = value.trim().trim_start_matches('#').to_ascii_lowercase();
    if !matches!(hex.len(), 3 | 4 | 6 | 8) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let expanded: String = if hex.len() <= 4 {
        hex.chars().flat_map(|channel| [channel, channel]).collect()
    } else {
        hex
    };
    let byte = |index: usize| u8::from_str_radix(&expanded[index..index + 2], 16).ok();
    let alpha = if expanded.len() == 8 { byte(6)? } else { 0xff };
    Some((
        Rgb {
            red: byte(0)?,
            green: byte(2)?,
            blue: byte(4)?,
        },
        alpha,
    ))
}

fn resolve_color(value: Option<&str>, fallback: Rgb, background: Rgb) -> Rgb {
    let Some((color, alpha)) = value.and_then(parse_hex_color) else {
        return fallback;
    };
    if alpha == 0xff {
        return color;
    }
    let opacity = f64::from(alpha) / 255.0;
    let blend = |front: u8, back: u8| {
        let value = f64::from(back) + (f64::from(front) - f64::from(back)) * opacity;
        // The blend of two bytes stays within a byte.
        value.round().clamp(0.0, 255.0) as u8
    };
    Rgb {
        red: blend(color.red, background.red),
        green: blend(color.green, background.green),
        blue: blend(color.blue, background.blue),
    }
}

/// Parser callbacks: OSC titles and the query replies upstream's headless terminal writes
/// back to the PTY (DA1, DSR 5/6, DECDSR 6/996, OSC 10/11/12).
pub(super) struct Callbacks {
    pub(super) palette: Palette,
    /// The latest OSC 0/2 title seen since the last [`Self::take_title`].
    title: Option<String>,
    replies: Vec<u8>,
}

impl Callbacks {
    pub(super) fn new(palette: Palette) -> Self {
        Self {
            palette,
            title: None,
            replies: Vec::new(),
        }
    }

    pub(super) fn take_title(&mut self) -> Option<String> {
        self.title.take()
    }

    pub(super) fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }
}

impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let single = match params {
            [] => Some(0),
            [param] if param.len() == 1 => Some(param[0]),
            _ => None,
        };
        let (row, col) = screen.cursor_position();
        let reply = match (first, second, c, single) {
            (None, None, 'c', Some(0)) => "\x1b[?62;4;22c".to_owned(),
            (None, None, 'n', Some(5)) => "\x1b[0n".to_owned(),
            (None, None, 'n', Some(6)) => format!("\x1b[{};{}R", row + 1, col + 1),
            (Some(b'?'), None, 'n', Some(6)) => format!("\x1b[?{};{}R", row + 1, col + 1),
            (Some(b'?'), None, 'n', Some(996)) => if self.palette.light {
                "\x1b[?997;2n"
            } else {
                "\x1b[?997;1n"
            }
            .to_owned(),
            _ => return,
        };
        self.replies.extend_from_slice(reply.as_bytes());
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        let [code, query] = params else {
            return;
        };
        if query.trim_ascii() != b"?" {
            return;
        }
        if let Some(color) = self.palette.osc_response(code) {
            let code = String::from_utf8_lossy(code);
            self.replies
                .extend_from_slice(format!("\x1b]{code};{color}\x1b\\").as_bytes());
        }
    }
}

/// The length of the longest prefix of `bytes` that does not end inside a UTF-8 sequence.
/// Live output frames then never split a character.
pub(super) fn complete_utf8_len(bytes: &[u8]) -> usize {
    let start = bytes.len().saturating_sub(3);
    for index in (start..bytes.len()).rev() {
        let byte = bytes[index];
        if byte & 0xc0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0x00..=0x7f => 1,
            _ if byte >> 5 == 0b110 => 2,
            _ if byte >> 4 == 0b1110 => 3,
            _ if byte >> 3 == 0b1_1110 => 4,
            _ => 1,
        };
        return if bytes.len() - index < needed {
            index
        } else {
            bytes.len()
        };
    }
    bytes.len()
}

/// Returns the input-mode preamble to replay on a live-only attach so the client's
/// keyboard, mouse and bracketed-paste handling match the running program.
pub(super) fn input_mode_preamble(screen: &vt100::Screen) -> Vec<u8> {
    screen.input_mode_formatted().into_bytes()
}

/// Tracks DECSTBM scroll regions separately for the normal and alternate screens.
#[derive(Clone, Copy, Debug)]
pub(super) struct ScrollRegionTracker {
    rows: u16,
    in_alt: bool,
    normal: Option<(u16, u16)>,
    alt: Option<(u16, u16)>,
    state: EscapeState,
    params: [u16; 4],
    param_count: usize,
    has_digit: bool,
    private: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscapeState {
    Ground,
    Escape,
    Csi,
}

impl ScrollRegionTracker {
    pub(super) fn new(rows: u16) -> Self {
        Self {
            rows: rows.max(1),
            in_alt: false,
            normal: None,
            alt: None,
            state: EscapeState::Ground,
            params: [0; 4],
            param_count: 0,
            has_digit: false,
            private: false,
        }
    }

    pub(super) fn set_size(&mut self, rows: u16) {
        self.rows = rows.max(1);
        self.normal = None;
        self.alt = None;
    }

    pub(super) fn region(&self, alt: bool) -> Option<(u16, u16)> {
        if alt { self.alt } else { self.normal }
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match self.state {
                EscapeState::Ground => {
                    if byte == 0x1b {
                        self.state = EscapeState::Escape;
                    }
                }
                EscapeState::Escape => match byte {
                    b'[' => {
                        self.state = EscapeState::Csi;
                        self.params = [0; 4];
                        self.param_count = 0;
                        self.has_digit = false;
                        self.private = false;
                    }
                    b'c' => {
                        self.normal = None;
                        self.alt = None;
                        self.in_alt = false;
                        self.state = EscapeState::Ground;
                    }
                    0x1b => {}
                    _ => self.state = EscapeState::Ground,
                },
                EscapeState::Csi => match byte {
                    b'?' if self.param_count == 0 && !self.has_digit => {
                        self.private = true;
                    }
                    b'0'..=b'9' => {
                        let digit = u16::from(byte - b'0');
                        if self.param_count < self.params.len() {
                            self.params[self.param_count] = self.params[self.param_count]
                                .saturating_mul(10)
                                .saturating_add(digit);
                        }
                        self.has_digit = true;
                    }
                    b';' => {
                        if self.param_count < self.params.len() {
                            self.param_count += 1;
                        }
                        self.has_digit = false;
                    }
                    0x20..=0x3f => {}
                    0x40..=0x7e => {
                        let count = if self.has_digit || self.param_count > 0 {
                            (self.param_count + 1).min(self.params.len())
                        } else {
                            0
                        };
                        let params = self.params;
                        self.finish_csi(byte, &params[..count], self.private);
                        self.state = EscapeState::Ground;
                    }
                    0x1b => self.state = EscapeState::Escape,
                    _ => self.state = EscapeState::Ground,
                },
            }
        }
    }

    fn finish_csi(&mut self, final_byte: u8, params: &[u16], private: bool) {
        if !private && final_byte == b'r' {
            let rows = self.rows.max(1);
            let top = params.first().copied().unwrap_or(0);
            let bottom = params.get(1).copied().unwrap_or(0);
            let top = if top == 0 { 1 } else { top }.min(rows);
            let bottom = if bottom == 0 { rows } else { bottom }.min(rows);
            let region = if top < bottom && (top != 1 || bottom != rows) {
                Some((top, bottom))
            } else {
                None
            };
            if self.in_alt {
                self.alt = region;
            } else {
                self.normal = region;
            }
        } else if private && (final_byte == b'h' || final_byte == b'l') {
            let enter = final_byte == b'h';
            for &param in params {
                match param {
                    47 => self.in_alt = enter,
                    1047 | 1049 => {
                        self.in_alt = enter;
                        if enter {
                            self.alt = None;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// One restore cut (upstream `serializeReplay`).
#[derive(Debug)]
pub(crate) struct Replay {
    pub(crate) rows: u16,
    pub(crate) cols: u16,
    pub(crate) retained_history_lines: usize,
    pub(crate) data: Vec<u8>,
}

/// Counts visible columns written by `rows_formatted` on a single row by simulating cursor
/// movement past non-ESC characters (good enough to detect trailing blanks omitted before
/// a soft-wrap boundary).
fn formatted_row_width(formatted: &str) -> usize {
    let bytes = formatted.as_bytes();
    let mut i = 0;
    let mut cols = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                i += 1;
            }
            continue;
        }
        let ch = formatted[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
        cols += if ch.is_ascii() {
            usize::from(!ch.is_ascii_control())
        } else {
            let cp = ch as u32;
            let wide = matches!(
                cp,
                0x1100..=0x115f
                    | 0x2e80..=0xa4cf
                    | 0xac00..=0xd7a3
                    | 0xf900..=0xfaff
                    | 0xfe10..=0xfe19
                    | 0xfe30..=0xfe6f
                    | 0xff00..=0xff60
                    | 0xffe0..=0xffe6
                    | 0x20000..=0x2fffd
                    | 0x30000..=0x3fffd
            );
            if wide { 2 } else { 1 }
        };
    }
    cols
}

fn serialize_active_grid(
    out: &mut String,
    screen: &mut vt100::Screen,
    scrollback_lines: Option<usize>,
    scroll_region: Option<(u16, u16)>,
) -> usize {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let height = usize::from(rows);
    let history = screen.scrollback_len();
    let first = history - scrollback_lines.map_or(history, |lines| lines.min(history));
    let total = history + height;
    let mut previous_wrapped: Option<bool> = None;
    let chunk = height.saturating_sub(1).max(1);
    let mut start = first;
    while start < total {
        let end = (start + chunk).min(total);
        // Keep the row above in the window: `rows_formatted` derives a continuation row's
        // output from it.
        let top = if start == first { start } else { start - 1 }.min(history);
        screen.set_scrollback(history - top);
        let skip = start - top;
        let window: Vec<String> = screen.rows_formatted(0, cols).take(end - top).collect();
        let window_len = window.len();
        for (index, row) in window.iter().enumerate().skip(skip) {
            let visible_row = u16::try_from(index).unwrap_or(u16::MAX);
            if previous_wrapped == Some(false) {
                out.push_str("\r\n");
            }
            out.push_str("\x1b[m");
            out.push_str(row);
            let wrapped = screen.row_wrapped(visible_row);
            if wrapped {
                // If `rows_formatted` omitted trailing default-styled blanks (or a wide char
                // forced the last cell empty before wrapping), emit enough spaces so the next
                // row's first character wraps at the right column boundary.
                let next_wide = (index + 1 < window_len)
                    .then(|| screen.cell(visible_row + 1, 0))
                    .flatten()
                    .is_some_and(vt100::Cell::is_wide);
                let last_empty = screen
                    .cell(visible_row, cols.saturating_sub(1))
                    .is_none_or(|cell| cell.contents().is_empty());
                let target = if next_wide && last_empty {
                    usize::from(cols.saturating_sub(1))
                } else {
                    usize::from(cols)
                };
                let width = formatted_row_width(row);
                if width < target {
                    out.push_str("\x1b[m");
                    for _ in width..target {
                        out.push(' ');
                    }
                }
            }
            previous_wrapped = Some(wrapped);
        }
        start = end;
    }
    screen.set_scrollback(0);
    out.push_str("\x1b[m");
    if let Some((top, bottom)) = scroll_region {
        out.push_str(&format!("\x1b[{top};{bottom}r"));
    }
    out.push_str(&screen.cursor_state_formatted());
    history
}

/// ANSI that reproduces the buffer on a blank terminal of the same size: up to
/// `scrollback_lines` history lines (all when `None`), the normal screen (even when the
/// alternate screen is active), the alternate screen if active, DECSTBM scroll regions,
/// cursor state, drawing attributes and input modes.
pub(super) fn serialize_replay(
    parser: &mut vt100::Parser<Callbacks>,
    scroll_regions: &ScrollRegionTracker,
    scrollback_lines: Option<usize>,
) -> Replay {
    let (rows, cols) = parser.screen().size();
    let (rows, cols) = (rows.get(), cols.get());
    let mut out = String::new();
    let retained_history_lines;
    if parser.screen().alternate_screen() {
        // Temporarily flip to the normal grid without clearing alternate_grid or saved cursor.
        parser.process(b"\x1b[?47l");
        retained_history_lines = serialize_active_grid(
            &mut out,
            parser.screen_mut(),
            scrollback_lines,
            scroll_regions.region(false),
        );
        parser.process(b"\x1b[?47h");
        out.push_str("\x1b[?1049h\x1b[H\x1b[2J");
        serialize_active_grid(
            &mut out,
            parser.screen_mut(),
            Some(0),
            scroll_regions.region(true),
        );
    } else {
        retained_history_lines = serialize_active_grid(
            &mut out,
            parser.screen_mut(),
            scrollback_lines,
            scroll_regions.region(false),
        );
    }
    out.push_str(&parser.screen().attributes_formatted());
    out.push_str(&parser.screen().input_mode_formatted());
    Replay {
        rows,
        cols,
        retained_history_lines,
        data: out.into_bytes(),
    }
}

/// Every buffer line, oldest history first, without formatting or trailing whitespace
/// (upstream `translateToString(true).trimEnd()`).
pub(super) fn capture_lines(screen: &mut vt100::Screen) -> Vec<String> {
    let (rows, cols) = screen.size();
    let height = usize::from(rows.get());
    let history = screen.scrollback_len();
    let mut lines = Vec::with_capacity(history + height);
    let mut start = 0;
    while start < history {
        screen.set_scrollback(history - start);
        let take = (history - start).min(height);
        lines.extend(
            screen
                .rows(0, cols.get())
                .take(take)
                .map(|line| line.trim_end().to_owned()),
        );
        start += take;
    }
    screen.set_scrollback(0);
    lines.extend(
        screen
            .rows(0, cols.get())
            .map(|line| line.trim_end().to_owned()),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn parser(rows: u16, cols: u16) -> vt100::Parser<Callbacks> {
        vt100::Parser::new_with_callbacks(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            SCROLLBACK_LINES,
            Callbacks::new(Palette::resolve(None)),
        )
    }

    fn replay_into(replay: &Replay) -> vt100::Parser {
        let mut target = vt100::Parser::new(
            NonZeroU16::new(replay.rows).unwrap(),
            NonZeroU16::new(replay.cols).unwrap(),
            SCROLLBACK_LINES,
        );
        target.process(&replay.data);
        target
    }

    #[test]
    fn replay_reproduces_history_screen_cursor_and_wraps() {
        let mut source = parser(4, 10);
        for line in 0..8 {
            source.process(format!("line {line}\r\n").as_bytes());
        }
        source.process(b"\x1b[31mabcdefghijklmno\x1b[m end");
        source.process(b"\x1b[2;3H\x1b[?2004h");
        let regions = ScrollRegionTracker::new(4);
        let replay = serialize_replay(&mut source, &regions, None);
        assert_eq!(source.screen().scrollback(), 0);
        assert_eq!(
            replay.retained_history_lines,
            source.screen().scrollback_len()
        );
        let target = replay_into(&replay);
        assert_eq!(target.screen().contents(), source.screen().contents());
        assert_eq!(
            target.screen().contents_formatted(),
            source.screen().contents_formatted()
        );
        assert_eq!(
            target.screen().cursor_position(),
            source.screen().cursor_position()
        );
        assert!(target.screen().bracketed_paste());
        assert_eq!(
            target.screen().scrollback_len(),
            source.screen().scrollback_len()
        );
        let mut target = target;
        assert_eq!(
            capture_lines(target.screen_mut()),
            capture_lines(source.screen_mut())
        );
        let lines = capture_lines(source.screen_mut());
        assert_eq!(lines[0], "line 0");
        assert!(lines.iter().any(|line| line == "abcdefghij"));
    }

    #[test]
    fn replay_limits_history() {
        let mut source = parser(3, 20);
        for line in 0..10 {
            source.process(format!("row {line}\r\n").as_bytes());
        }
        let regions = ScrollRegionTracker::new(3);
        let replay = serialize_replay(&mut source, &regions, Some(2));
        let mut target = replay_into(&replay);
        let lines = capture_lines(target.screen_mut());
        assert_eq!(lines[..2], ["row 6", "row 7"]);
        assert_eq!(target.screen().contents(), source.screen().contents());
    }

    #[test]
    fn replay_preserves_normal_screen_behind_alt_screen() {
        let mut source = parser(5, 20);
        let mut regions = ScrollRegionTracker::new(5);
        let normal_bytes = b"normal-1\r\nnormal-2\r\n\x1b[3;5H";
        source.process(normal_bytes);
        regions.feed(normal_bytes);
        let alt_bytes = b"\x1b[?1049hALT-SCREEN\x1b[4;2H";
        source.process(alt_bytes);
        regions.feed(alt_bytes);

        let replay = serialize_replay(&mut source, &regions, None);
        let mut target = replay_into(&replay);
        assert!(target.screen().alternate_screen());
        assert!(target.screen().contents().contains("ALT-SCREEN"));
        assert_eq!(target.screen().cursor_position(), (3, 1));

        target.process(b"\x1b[?1049l");
        assert!(!target.screen().alternate_screen());
        let normal_text = target.screen().contents();
        assert!(normal_text.contains("normal-1"), "{normal_text:?}");
        assert!(normal_text.contains("normal-2"), "{normal_text:?}");
        assert_eq!(target.screen().cursor_position(), (2, 4));
    }

    #[test]
    fn replay_restores_decstbm_scroll_region() {
        let mut source = parser(5, 20);
        let mut regions = ScrollRegionTracker::new(5);
        let bytes = b"header\r\nrow2\r\nrow3\r\nrow4\r\nfooter\x1b[2;4r\x1b[4;1H";
        source.process(bytes);
        regions.feed(bytes);
        assert_eq!(regions.region(false), Some((2, 4)));

        let replay = serialize_replay(&mut source, &regions, None);
        let mut target = replay_into(&replay);
        assert_eq!(target.screen().cursor_position(), (3, 0));
        target.process(b"\r\nscrolled");
        let rows: Vec<String> = target.screen().rows(0, 20).collect();
        assert_eq!(rows[0], "header");
        assert_eq!(rows[4], "footer");
        assert_eq!(rows[3], "scrolled");
    }

    #[test]
    fn replay_preserves_soft_wrap_with_wide_chars_and_full_hard_row() {
        let mut source = parser(4, 5);
        let regions = ScrollRegionTracker::new(4);
        // Full 5-col line that wraps into next row, followed by a full 5-col hard-newline row.
        source.process(b"abcdefgh\r\n12345\r\nend");
        assert!(source.screen().row_wrapped(0));
        assert!(!source.screen().row_wrapped(1));
        assert!(!source.screen().row_wrapped(2));

        let replay = serialize_replay(&mut source, &regions, None);
        let target = replay_into(&replay);
        assert!(target.screen().row_wrapped(0));
        assert!(!target.screen().row_wrapped(1));
        assert!(!target.screen().row_wrapped(2));
        assert_eq!(target.screen().contents(), source.screen().contents());
    }

    #[test]
    fn queries_and_titles() {
        let mut source = parser(24, 80);
        source.process(b"ab\x1b[6n\x1b[c\x1b[5n\x1b]11;?\x07\x1b]2;hello\x07");
        let callbacks = source.callbacks_mut();
        assert_eq!(callbacks.take_title().as_deref(), Some("hello"));
        assert_eq!(
            String::from_utf8(callbacks.take_replies()).unwrap(),
            "\x1b[1;3R\x1b[?62;4;22c\x1b[0n\x1b]11;rgb:0b0b/0b0b/0b0b\x1b\\"
        );
    }

    #[test]
    fn utf8_boundaries() {
        assert_eq!(complete_utf8_len(b"abc"), 3);
        let snowman = "\u{2603}".as_bytes();
        assert_eq!(complete_utf8_len(&snowman[..2]), 0);
        assert_eq!(complete_utf8_len(snowman), 3);
        let mut mixed = b"x".to_vec();
        mixed.extend_from_slice(&snowman[..1]);
        assert_eq!(complete_utf8_len(&mixed), 1);
    }

    #[test]
    fn palette_scheme() {
        assert_eq!(Palette::resolve(None).color_fg_bg(), "15;0");
        let light = TerminalDefaultColors {
            foreground: paseo_protocol::HexColor::new("#000000").unwrap(),
            background: paseo_protocol::HexColor::new("#ffffff").unwrap(),
            cursor: None,
        };
        assert_eq!(Palette::resolve(Some(&light)).color_fg_bg(), "0;15");
    }
}
