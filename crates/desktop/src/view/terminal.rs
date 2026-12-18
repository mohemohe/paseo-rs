//! A terminal tab's screen (upstream `panels/terminal-panel.tsx` and
//! `components/terminal-pane.tsx`): the emulator's cells in the code font on the terminal
//! palette, typed keys and pastes sent to the host, and wheel scrollback.

use rune::{El, Key, Span, el, text};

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

pub(super) fn panel(state: &State, terminal_id: &str, t: &Theme) -> El {
    let style = type_scale::code();
    let (cell_w, cell_h) = cell_size();
    let palette = Palette::new(t.surface0, t.foreground, t.dark);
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
        .on_key(move |state: &mut State, event, tx| on_key(state, &key_id, event, tx))
        .on_wheel(move |state: &mut State, event, _tx| {
            let Some(view) = state.terminals.views.get_mut(&wheel_id) else {
                return false;
            };
            let (_, cell_h) = cell_size();
            view.wheel += event.dy;
            let lines = (view.wheel / cell_h).trunc();
            if lines != 0.0 {
                view.wheel -= lines * cell_h;
                view.screen.scroll(lines as isize);
            }
            true
        })
}

fn on_key(state: &mut State, terminal_id: &str, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    let mac = cfg!(target_os = "macos");
    // ⌘V on macOS, Ctrl+Shift+V elsewhere (upstream's terminal paste chords).
    let paste = event.is_command('v') && (mac || event.mods.shift);
    if paste {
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
