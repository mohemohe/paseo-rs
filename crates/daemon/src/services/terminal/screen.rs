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

/// One restore cut (upstream `serializeReplay`).
#[derive(Debug)]
pub(crate) struct Replay {
    pub(crate) rows: u16,
    pub(crate) cols: u16,
    pub(crate) retained_history_lines: usize,
    pub(crate) data: Vec<u8>,
}

/// ANSI that reproduces the buffer on a blank terminal of the same size: up to
/// `scrollback_lines` history lines (all when `None`), the screen, then the cursor, the
/// drawing attributes and the input modes (upstream serialize addon plus its extra modes).
pub(super) fn serialize_replay(
    screen: &mut vt100::Screen,
    scrollback_lines: Option<usize>,
) -> Replay {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let height = usize::from(rows);
    let history = screen.scrollback_len();
    let first = history - scrollback_lines.map_or(history, |lines| lines.min(history));
    let total = history + height;
    let mut out = String::new();
    if screen.alternate_screen() {
        out.push_str("\x1b[?1049h\x1b[H\x1b[2J");
    }
    // A soft-wrapped row continues on the next one without a line break, so the client
    // reflows it like the original output.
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
        for (index, row) in window.into_iter().enumerate().skip(skip) {
            if previous_wrapped == Some(false) {
                out.push_str("\r\n");
            }
            out.push_str("\x1b[m");
            out.push_str(&row);
            previous_wrapped = Some(screen.row_wrapped(u16::try_from(index).unwrap_or(u16::MAX)));
        }
        start = end;
    }
    screen.set_scrollback(0);
    out.push_str("\x1b[m");
    out.push_str(&screen.cursor_state_formatted());
    out.push_str(&screen.attributes_formatted());
    out.push_str(&screen.input_mode_formatted());
    Replay {
        rows,
        cols,
        retained_history_lines: history,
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
        let replay = serialize_replay(source.screen_mut(), None);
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
        let replay = serialize_replay(source.screen_mut(), Some(2));
        let mut target = replay_into(&replay);
        let lines = capture_lines(target.screen_mut());
        assert_eq!(lines[..2], ["row 6", "row 7"]);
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
