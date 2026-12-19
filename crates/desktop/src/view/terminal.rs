//! A terminal tab's screen (upstream `panels/terminal-panel.tsx` and
//! `components/terminal-pane.tsx`): the emulator's cells in the code font on the terminal
//! palette, typed keys and pastes sent to the host, wheel scrollback, mouse reports, text
//! selection and the input method's composition.

use rune::{Drag, El, ImePurpose, Key, PointerButton, Span, el, text};

use crate::i18n::tr;
use crate::state::State;
use crate::terminal::{self, Palette, view_key};
use crate::theme::{Theme, type_scale};

/// Inset of the grid inside the pane (upstream's terminal container padding).
const PADDING: f32 = 8.0;

/// The width and height of one cell in the code font.
pub(crate) fn cell_size() -> (f32, f32) {
    let style = type_scale::code();
    (
        rune::text::advance("M", style).max(1.0),
        style.line_height.max(1.0),
    )
}

/// Where the grid sits in the view.
pub(crate) fn metrics() -> terminal::Metrics {
    terminal::Metrics {
        padding: PADDING,
        cell: cell_size(),
    }
}

pub(super) fn panel(state: &State, terminal_id: &str, t: &Theme) -> El {
    let style = type_scale::code();
    let (cell_w, cell_h) = cell_size();
    let palette = Palette::new(t.surface0, t.foreground, t.dark);
    let focused = state.terminals.keyboard.as_deref() == Some(terminal_id);
    let mut screen = el().w_full().h_full();
    match state.terminals.views.get(terminal_id) {
        Some(view) if view.error.is_none() => {
            let grid = view.screen.grid(&palette);
            for (row, runs) in grid.lines.iter().enumerate() {
                let y = PADDING + row as f32 * cell_h;
                for run in runs {
                    let x = PADDING + f32::from(run.col) * cell_w;
                    if let Some(bg) = run.bg {
                        screen = screen.child(
                            el().absolute(x, y)
                                .w(f32::from(run.width) * cell_w)
                                .h(cell_h)
                                .fill(bg),
                        );
                    }
                    if run.text.is_empty() {
                        continue;
                    }
                    let mut span = Span::new(0, run.text.len());
                    if run.bold {
                        span = span.bold();
                    }
                    if run.italic {
                        span = span.italic();
                    }
                    if run.underline {
                        span = span.underline(run.fg);
                    }
                    screen = screen.child(
                        text(run.text.clone())
                            .font(style)
                            .color(run.fg)
                            .spans(vec![span])
                            .nowrap()
                            .absolute(x, y),
                    );
                }
            }
            if let Some(selection) = &view.selection {
                for (row, from, to) in view.screen.selection_cells(selection) {
                    screen = screen.child(
                        el().absolute(
                            PADDING + f32::from(from) * cell_w,
                            PADDING + f32::from(row) * cell_h,
                        )
                        .w(f32::from(to - from) * cell_w)
                        .h(cell_h)
                        .fill(palette.selection),
                    );
                }
            }
            if let Some((row, col)) = grid.cursor {
                screen = screen.child(
                    el().key(format!("{}-cursor", view_key(terminal_id)))
                        .absolute(
                            PADDING + f32::from(col) * cell_w,
                            PADDING + f32::from(row) * cell_h,
                        )
                        .w(cell_w)
                        .h(cell_h)
                        .fill(palette.foreground.alpha(0.5)),
                );
            }
            if focused {
                screen = ime(screen, terminal_id, view, &palette);
            }
        }
        Some(view) => {
            let message = view.error.clone().unwrap_or_default();
            screen = screen.child(
                text(message)
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .absolute(PADDING, PADDING),
            );
        }
        None if !state.is_connected() => {
            screen = screen.child(
                text(tr(state.settings.lang(), "ホストが接続されていません"))
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .absolute(PADDING, PADDING),
            );
        }
        None => {}
    }
    let layout_id = terminal_id.to_owned();
    let key_id = terminal_id.to_owned();
    let wheel_id = terminal_id.to_owned();
    let drag_id = terminal_id.to_owned();
    let hover_id = terminal_id.to_owned();
    let focus_id = terminal_id.to_owned();
    screen
        .key(view_key(terminal_id))
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .fill(palette.background)
        .clip_rounded(0.0)
        .focusable(true)
        .on_layout(move |state: &mut State, [_, _, w, h]| {
            let (cell_w, cell_h) = cell_size();
            let fits = |extent: f32, cell: f32| {
                (((extent - 2.0 * PADDING) / cell).floor().max(1.0) as u32).min(u32::from(u16::MAX))
                    as u16
            };
            terminal::fit(state, &layout_id, (fits(h, cell_h), fits(w, cell_w)));
        })
        .on_focus_change(move |state: &mut State, focused, _tx| {
            terminal::focus_changed(state, &focus_id, focused);
        })
        .on_key(move |state: &mut State, event, tx| on_key(state, &key_id, event, tx))
        .on_wheel(move |state: &mut State, event, tx| {
            tx.instant();
            terminal::wheel(
                state,
                &wheel_id,
                event.dy,
                [event.x, event.y],
                event.mods,
                metrics(),
            )
        })
        // Ctrl+click is a modified left press for the program, not a context menu.
        .control_click_presses()
        .pointer_buttons([PointerButton::Middle, PointerButton::Secondary])
        .on_drag(move |state: &mut State, drag: &mut Drag, tx| {
            let press = terminal::Press {
                phase: drag.phase,
                at: [drag.x, drag.y],
                button: tx.button(),
                mods: if drag.phase == rune::Phase::Down {
                    drag.press_mods()
                } else {
                    tx.mods()
                },
                clicks: drag.clicks,
            };
            terminal::press(state, &drag_id, press, metrics());
            // The selection follows the pointer at once.
            tx.instant();
        })
        .on_pointer_move_local(move |state: &mut State, pointer, tx| {
            if !pointer.pressing {
                terminal::hover(
                    state,
                    &hover_id,
                    [pointer.x, pointer.y],
                    tx.mods(),
                    metrics(),
                );
            }
        })
}

/// The input method's caret at the terminal cursor, and the composition drawn over the cells
/// there: underlined, its converting clause or selection marked, its caret a bar. Wide
/// characters take two cells.
fn ime(mut screen: El, terminal_id: &str, view: &terminal::View, palette: &Palette) -> El {
    let style = type_scale::code();
    let (cell_w, cell_h) = cell_size();
    let (row, col) = view.screen.ime_cell();
    let x = PADDING + f32::from(col) * cell_w;
    let y = PADDING + f32::from(row) * cell_h;
    let mut width = cell_w;
    if let Some(preedit) = &view.preedit {
        width = f32::from(preedit.width().max(1)) * cell_w;
        screen = screen.child(
            el().key(format!("{}-preedit", view_key(terminal_id)))
                .absolute(x, y)
                .w(width)
                .h(cell_h)
                .fill(palette.background),
        );
        let marked = preedit
            .target
            .clone()
            .or_else(|| preedit.cursor.filter(|(a, b)| a != b).map(|(a, b)| a..b));
        if let Some(range) = marked {
            let from = preedit.col_at(range.start);
            let to = preedit.col_at(range.end);
            screen = screen.child(
                el().absolute(x + f32::from(from) * cell_w, y)
                    .w(f32::from(to.saturating_sub(from)) * cell_w)
                    .h(cell_h)
                    .fill(palette.selection),
            );
        }
        for (_, c, at, _) in preedit.cells() {
            let glyph = c.to_string();
            let span = Span::new(0, glyph.len()).underline(palette.foreground);
            screen = screen.child(
                text(glyph)
                    .font(style)
                    .color(palette.foreground)
                    .spans(vec![span])
                    .nowrap()
                    .absolute(x + f32::from(at) * cell_w, y),
            );
        }
        if let Some((a, b)) = preedit.cursor
            && a == b
        {
            screen = screen.child(
                el().absolute(x + f32::from(preedit.col_at(a)) * cell_w, y)
                    .w(1.5)
                    .h(cell_h)
                    .fill(palette.foreground),
            );
        }
    }
    // The candidate window opens at this rect: the cursor cell, or the whole composition.
    screen.child(
        el().key(format!("{}-ime", view_key(terminal_id)))
            .absolute(x, y)
            .w(width)
            .h(cell_h)
            .ime_cursor()
            .ime_option_as_alt(true)
            .ime_purpose(ImePurpose::Terminal),
    )
}

fn on_key(state: &mut State, terminal_id: &str, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    let mac = cfg!(target_os = "macos");
    // ⌘C on macOS copies the selection; elsewhere Ctrl+C does while something is selected
    // (else it is ^C, as upstream), and Ctrl+Shift+C always takes the chord.
    if event.is_command('c') {
        if let Some(text) = terminal::selected_text(state, terminal_id) {
            tx.copy(text);
            return true;
        }
        if mac || event.mods.shift {
            return !mac;
        }
    }
    // ⌘V on macOS, Ctrl+V or Ctrl+Shift+V elsewhere (upstream's terminal paste chords).
    if event.is_command('v') {
        let id = terminal_id.to_owned();
        tx.read_clipboard(move |state: &mut State, content, _tx| {
            let bracketed = state
                .terminals
                .views
                .get(&id)
                .is_some_and(|view| view.screen.bracketed_paste());
            let text = content.text();
            if !text.is_empty() {
                terminal::input(state, &id, terminal::paste_data(text, bracketed));
            }
        });
        return true;
    }
    if matches!(event.key, Key::Modifier { .. }) {
        return false;
    }
    let application_cursor = state
        .terminals
        .views
        .get(terminal_id)
        .is_some_and(|view| view.screen.application_cursor());
    match terminal::encode_key(event, tx.key_base(), application_cursor) {
        Some(data) => {
            terminal::input(state, terminal_id, data);
            true
        }
        None => false,
    }
}
