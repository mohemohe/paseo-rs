//! Workspace terminals: the emulator behind a terminal tab, its key encoding, the terminal
//! profiles, and the state that keeps tabs, list subscriptions and streams in step (upstream
//! `panels/terminal-panel.tsx`, `components/terminal-pane.tsx`,
//! `screens/workspace/terminals/use-workspace-terminals.ts`,
//! `@getpaseo/protocol/terminal-key-input.ts` and `terminal-profiles.ts`).

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;

use paseo_client::TerminalStreamEvent;
use paseo_protocol::TerminalListItem;
use rune::{Color, Key, KeyEvent, Tx};
use serde_json::{Value, json};

use crate::bridge::{BridgeCommand, TerminalCommand, TerminalEvent};
use crate::i18n::tr;
use crate::state::{
    ActiveTab, State, WorkspaceTab, WorkspaceTabSlot, displayed_host_id,
    finish_workspace_tab_close, open_workspace_tab,
};

/// Lines of history kept by the emulator (upstream restores up to as many).
const SCROLLBACK_LINES: usize = 10_000;
/// Upstream `TERMINAL_RESIZE_DEBOUNCE_MS`.
const RESIZE_DEBOUNCE: f64 = 0.1;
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

/// Whether a terminal view has keyboard focus.
pub(crate) fn focused(tx: &Tx) -> bool {
    tx.focused()
        .is_some_and(|key| key.starts_with("terminal-view-"))
}

/// One terminal's emulator.
pub(crate) struct Screen {
    parser: vt100::Parser,
}

impl Screen {
    pub(crate) fn new((rows, cols): (u16, u16)) -> Self {
        Self {
            parser: vt100::Parser::new(non_zero(rows), non_zero(cols), SCROLLBACK_LINES),
        }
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
    ansi: [Color; 16],
}

impl Palette {
    pub(crate) fn new(background: Color, foreground: Color, dark: bool) -> Self {
        let light = [
            "#1a1a1e", "#dc2626", "#16a34a", "#ca8a04", "#2563eb", "#9333ea", "#0891b2", "#ffffff",
            "#3f3f46", "#ef4444", "#22c55e", "#f59e0b", "#3b82f6", "#a855f7", "#06b6d4", "#fafafa",
        ];
        let dark_colors = [
            "#141716", "#e07070", "#5dba80", "#d4a44a", "#6a9de0", "#b07ad0", "#4aabb8", "#d4d4d8",
            "#434645", "#e89090", "#7ecf9a", "#e0be6e", "#8ab4e8", "#c49ae0", "#6ec2cc", "#f0f0f2",
        ];
        let names = if dark { dark_colors } else { light };
        Self {
            background,
            foreground,
            ansi: names.map(|hex| rune::color::hex(hex).unwrap_or(foreground)),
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

/// Pasted text, wrapped when the program asked for bracketed paste.
pub(crate) fn paste_data(text: &str, bracketed: bool) -> String {
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~")
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r")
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

/// One streamed terminal.
pub(crate) struct View {
    pub screen: Screen,
    pub subscribed: bool,
    pub error: Option<String>,
    /// Wheel travel not yet a whole line.
    pub wheel: f32,
}

/// The window's terminal bookkeeping.
#[derive(Default)]
pub(crate) struct Terminals {
    /// The last list each workspace's subscription reported.
    lists: HashMap<String, Vec<TerminalListItem>>,
    /// The workspace (id, directory) whose list is followed.
    watched: Option<(String, String)>,
    pub(crate) views: HashMap<String, View>,
    /// Rows and columns each shown terminal's pane fits.
    pub(crate) fits: HashMap<String, (u16, u16)>,
    /// The size last claimed for each terminal.
    claimed: HashMap<String, (u16, u16)>,
    resize_at: HashMap<String, f64>,
    focused: Option<String>,
    /// Workspaces with a creation in flight.
    creating: HashSet<String>,
    /// Terminals whose tab was closed: a list that still has them does not reopen them.
    killed: HashSet<String>,
    retry_at: Option<f64>,
    /// Each host's daemon config `terminalProfiles` (absent: built-ins).
    profile_configs: HashMap<String, Value>,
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

/// The selected workspace's (id, directory) when its terminals can be reached: it is on the
/// displayed host and has a directory.
fn terminal_workspace(state: &State) -> Option<(String, String)> {
    let workspace = state.selected_workspace()?;
    let displayed = displayed_host_id(state);
    let on_displayed = workspace.server_id.is_empty() || workspace.server_id == displayed;
    (on_displayed && !workspace.path.trim().is_empty())
        .then(|| (workspace.id.clone(), workspace.path.clone()))
}

/// Opens a new terminal in the selected workspace (upstream "New terminal"), running
/// `profile` when given.
pub(crate) fn create(state: &mut State, profile: Option<&Profile>) {
    state.open_menu = None;
    let lang = state.settings.lang();
    let Some((workspace_id, cwd)) = terminal_workspace(state) else {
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
    let sent = (!state.live_mode || state.is_connected())
        && send(
            state,
            TerminalCommand::Create {
                workspace_id: workspace_id.clone(),
                cwd,
                name,
                command,
                args,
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

fn focused_terminal(state: &State) -> Option<String> {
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
            Some((workspace_id, cwd)) => TerminalCommand::Watch {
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
        state.terminals.resize_at.remove(&terminal_id);
        send(state, TerminalCommand::Unsubscribe { terminal_id });
        changed = true;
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
        state.terminals.views.insert(
            terminal_id,
            View {
                screen: Screen::new(size),
                subscribed: false,
                error: None,
                wheel: 0.0,
            },
        );
        changed = true;
    }
    // Focusing a terminal claims its size again (upstream `terminal-pane-focus-claim`).
    let focused = focused_terminal(state);
    if focused != state.terminals.focused {
        if let Some(id) = &focused {
            state.terminals.claimed.remove(id);
        }
        state.terminals.focused = focused.clone();
    }
    if let Some(terminal_id) = focused
        && state
            .terminals
            .views
            .get(&terminal_id)
            .is_some_and(|view| view.subscribed)
        && let Some(&size) = state.terminals.fits.get(&terminal_id)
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
            }
            send(
                state,
                TerminalCommand::Resize {
                    terminal_id,
                    rows: size.0,
                    cols: size.1,
                },
            );
            changed = true;
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64(at - now));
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

/// Sends typed bytes to a terminal, returning the view to the live screen.
pub(crate) fn input(state: &mut State, terminal_id: &str, data: String) -> bool {
    if data.is_empty() {
        return false;
    }
    if let Some(view) = state.terminals.views.get_mut(terminal_id) {
        view.screen.scroll_to_bottom();
    }
    send(
        state,
        TerminalCommand::Input {
            terminal_id: terminal_id.to_owned(),
            data,
        },
    )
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
            if let Some(view) = state.terminals.views.get_mut(&terminal_id) {
                view.screen.apply(event);
            }
        }
        TerminalEvent::Exited { terminal_id } => {
            // Upstream clears the emulator; the list update then closes the tab.
            if let Some(view) = state.terminals.views.get_mut(&terminal_id) {
                let size = view.screen.size();
                view.screen = Screen::new(size);
                view.subscribed = false;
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
            texts.iter().any(|text| text.ends_with('T') && text.contains('⇧')),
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
        assert_eq!(
            terminal_commands(&rx),
            [TerminalCommand::Create {
                workspace_id: workspace.id.clone(),
                cwd: workspace.path.clone(),
                name: Some("OpenCode".into()),
                command: Some("opencode".into()),
                args: Some(Vec::new()),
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
        assert_eq!(paste_data("a\nb", false), "a\rb");
        assert_eq!(paste_data("a\nb", true), "\x1b[200~a\nb\x1b[201~");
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
        let palette = Palette::new(Color::BLACK, Color::WHITE, true);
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
        assert_eq!(first[1].fg, Color::WHITE);
        // Inverse swaps the default colours.
        let second = &grid.lines[1];
        assert_eq!(second[0].text, "inv");
        assert_eq!(second[0].bg, Some(Color::WHITE));
        assert_eq!(second[0].fg, Color::BLACK);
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
}
