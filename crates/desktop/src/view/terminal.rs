//! A terminal tab's screen (upstream `panels/terminal-panel.tsx` and
//! `components/terminal-pane.tsx`): the emulator's cells in the code font on the terminal
//! palette, typed keys and pastes sent to the host, wheel scrollback, mouse reports, text
//! selection and the input method's composition.

use rune::{Color, Drag, El, ImePurpose, Key, PointerButton, Span, col, el, icon, row, text};
use rune_kit::TextInput;

use crate::i18n::tr;
use crate::icons;
use crate::state::State;
use crate::terminal::{self, Palette, view_key};
use crate::theme::{self, Theme, metrics as theme_metrics, type_scale};

/// Inset of the grid inside the pane (upstream's terminal container padding).
const PADDING: f32 = 8.0;

/// The line under a link the pointer is on.
const LINK_UNDERLINE: f32 = 1.0;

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
            if state.terminals.find.open_for(terminal_id) {
                let (rows, _) = view.screen.size();
                for (index, m) in state.terminals.find.matches.iter().enumerate() {
                    let active = index == state.terminals.find.current;
                    let fill = if active {
                        t.accent.alpha(0.45)
                    } else {
                        t.accent.alpha(0.18)
                    };
                    for &(abs_line, from, to) in &m.spans {
                        for vis_row in 0..rows {
                            if view.screen.line_at(vis_row) == abs_line && from < to {
                                screen = screen.child(
                                    el().absolute(
                                        PADDING + f32::from(from) * cell_w,
                                        PADDING + f32::from(vis_row) * cell_h,
                                    )
                                    .w(f32::from(to - from) * cell_w)
                                    .h(cell_h)
                                    .fill(fill),
                                );
                            }
                        }
                    }
                }
            }
            if let Some(link) = &view.links.hovered {
                let (rows, _) = view.screen.size();
                for row in 0..rows {
                    let line = view.screen.line_at(row);
                    for &(_, from, to) in link.spans.iter().filter(|span| span.0 == line) {
                        screen = screen.child(
                            el().key(format!("{}-link-{row}", view_key(terminal_id)))
                                .absolute(
                                    PADDING + f32::from(from) * cell_w,
                                    PADDING + f32::from(row + 1) * cell_h - LINK_UNDERLINE,
                                )
                                .w(f32::from(to - from) * cell_w)
                                .h(LINK_UNDERLINE)
                                .fill(palette.foreground),
                        );
                    }
                }
                screen = screen.cursor(rune::Cursor::Pointer);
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
            if let Some(bar) = scroll_bar(terminal_id, view, t) {
                screen = screen.child(bar);
            }
            if state.terminals.find.open_for(terminal_id) {
                screen = screen.child(find_panel(&state.terminals.find, state.settings.lang(), t));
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
    let leave_id = terminal_id.to_owned();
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
        .on_hover_change(move |state: &mut State, inside, _tx| {
            if !inside {
                crate::terminal_links::point(state, &leave_id, None);
            }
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

/// The scroll bar's strip, and the thumb's width and least length (as rune-kit's bars).
const BAR_STRIP: f32 = 14.0;
const BAR_THUMB: f32 = 6.0;
const BAR_THUMB_HOVER: f32 = 10.0;
/// rune-kit's `WIDEN`: the thumb widening and changing colour under the pointer.
const BAR_WIDEN: rune::Spring = rune::Spring::new(0.12, 0.0);
const BAR_EDGE: f32 = 2.0;
const BAR_MIN_THUMB: f32 = 24.0;

/// Where the thumb sits on a `track` long strip: its top and length.
fn thumb_geometry(track: f32, rows: u16, history: usize, offset: usize) -> (f32, f32) {
    let total = history as f32 + f32::from(rows);
    let len = (track * f32::from(rows) / total).clamp(BAR_MIN_THUMB.min(track), track);
    let top = (history - offset.min(history)) as f32 / history as f32 * (track - len);
    (top, len)
}

/// The scroll offset for a thumb whose top is dragged to `top`.
fn offset_at(track: f32, len: f32, history: usize, top: f32) -> usize {
    let room = (track - len).max(1.0);
    let from_top = (top / room).clamp(0.0, 1.0) * history as f32;
    history - (from_top.round() as usize).min(history)
}

/// A scroll bar over the grid's right edge while there is history to scroll back to (the
/// alternate screen keeps none): the thumb shows where the view is, and dragging it or pressing
/// the strip scrolls there. The screen is drawn from the emulator rather than a scroll
/// viewport, so the bar is drawn here.
fn scroll_bar(terminal_id: &str, view: &terminal::View, t: &Theme) -> Option<El> {
    let (history, offset) = view.screen.history();
    if history == 0 || view.screen.alternate_screen() {
        return None;
    }
    let (rows, _) = view.screen.size();
    let track = f32::from(rows) * cell_size().1;
    let (top, len) = thumb_geometry(track, rows, history, offset);
    let kit = crate::theme::kit(t.dark);
    let wide = view.bar_hover || view.bar_held;
    let (width, fill) = if wide {
        (BAR_THUMB_HOVER, kit.c.border_strong)
    } else {
        (BAR_THUMB, kit.c.border_base)
    };
    let id = terminal_id.to_owned();
    let hover_id = terminal_id.to_owned();
    Some(
        el().key(format!("{}-scroll-bar", view_key(terminal_id)))
            .a11y_hidden()
            .pin(None, Some(PADDING), Some(0.0), None)
            .w(BAR_STRIP)
            .h(track)
            // The thumb's reach spans the strip across, as rune-kit's does.
            .child(
                el().key(format!("{}-scroll-reach", view_key(terminal_id)))
                    .absolute(0.0, top)
                    .w(BAR_STRIP)
                    .h(len)
                    .on_hover_change(move |state: &mut State, inside, tx| {
                        if let Some(view) = state.terminals.views.get_mut(&hover_id) {
                            view.bar_hover = inside;
                        }
                        tx.animated();
                    })
                    .child(
                        el().key(format!("{}-scroll-thumb", view_key(terminal_id)))
                            .absolute(BAR_STRIP - BAR_EDGE - width, 0.0)
                            .w(width)
                            .h(len)
                            .radius(width / 2.0)
                            .fill(fill)
                            .motion(BAR_WIDEN),
                    ),
            )
            .on_drag(move |state: &mut State, drag: &mut Drag, tx| {
                let Some(view) = state.terminals.views.get_mut(&id) else {
                    return;
                };
                let (history, offset) = view.screen.history();
                let (rows, _) = view.screen.size();
                let (top, len) = thumb_geometry(drag.h, rows, history, offset);
                view.bar_held = drag.phase != rune::Phase::Up;
                if drag.phase == rune::Phase::Up {
                    tx.animated();
                    return;
                }
                if drag.phase == rune::Phase::Down {
                    // Hold the thumb where it was grabbed, or centre it on a press beside it.
                    drag.data = if (top..top + len).contains(&drag.y) {
                        drag.y - top
                    } else {
                        len / 2.0
                    };
                }
                view.screen
                    .scroll_to(offset_at(drag.h, len, history, drag.y - drag.data));
                tx.instant();
            }),
    )
}

fn find_panel(find: &terminal::TerminalFind, lang: crate::i18n::Lang, t: &Theme) -> El {
    let mut field = TextInput::new(&find.input)
        .placeholder(tr(lang, "ターミナル内を検索"))
        .label(tr(lang, "ターミナル内を検索"))
        .plain()
        .text_style(type_scale::sm())
        .height(28.0)
        .width(None)
        .autofocus()
        .on_edit(|state: &mut State| &mut state.terminals.find.input)
        .on_change(terminal::find_query_changed)
        .trailing(
            text(find.status(lang))
                .key("terminal-find-status")
                .role("status")
                .label(tr(lang, "検索結果"))
                .font(type_scale::sm())
                .color(t.foreground_muted),
        )
        .build(&theme::kit(t.dark))
        .key("terminal-find-input")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .radius(6.0)
        .fill(t.surface2);
    field = if find.input.focused {
        field
            .border(1.0, t.border_focus)
            .outline(2.0, 1.0, t.accent)
    } else {
        field
            .border(1.0, Color::TRANSPARENT)
            .hover_border(t.border_accent)
    };
    let button = |key: &str, label: &str, glyph: El, enabled: bool| {
        el().key(key)
            .role("button")
            .label(label)
            .help(label)
            .help_delay(0.3)
            .focusable(enabled)
            .disabled(!enabled)
            .opacity(if enabled { 1.0 } else { 0.5 })
            .size(20.0, 20.0)
            .radius(6.0)
            .center()
            .hover_fill(t.interaction_highlight)
            .child(glyph.color(t.foreground_muted))
    };
    let enabled = find.can_navigate();
    let up = icon(&icons::ARROW_UP, theme_metrics::ICON_SM);
    let down = icon(&icons::ARROW_UP, theme_metrics::ICON_SM).rotate(std::f32::consts::PI);
    let close = icon(&icons::X, theme_metrics::ICON_SM);
    let (blur, alpha) = if t.dark { (8.0, 0.20) } else { (16.0, 0.04) };
    let controls = row()
        .w_full()
        .items_center()
        .padding(6.0)
        .gap(4.0)
        .fill(t.surface1)
        .border(1.0, t.border_accent)
        .border_layout()
        .radius(8.0)
        .shadow(4.0, blur, Color::BLACK.alpha(alpha))
        .child(field)
        .child(
            button("terminal-find-previous", tr(lang, "前の一致"), up, enabled)
                .on_press_tx(|state: &mut State, tx| terminal::step_find(state, true, tx)),
        )
        .child(
            button("terminal-find-next", tr(lang, "次の一致"), down, enabled)
                .on_press_tx(|state: &mut State, tx| terminal::step_find(state, false, tx)),
        )
        .child(
            button("terminal-find-close", tr(lang, "検索を閉じる"), close, true)
                .on_press_tx(terminal::close_find),
        );
    col()
        .key("terminal-find")
        .role("search")
        .label(tr(lang, "検索"))
        .pin(None, Some(8.0), Some(16.0), None)
        .w_full()
        .max_w(340.0)
        .child(controls)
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
