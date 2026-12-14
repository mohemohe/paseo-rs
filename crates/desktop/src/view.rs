//! Deterministic Rune view tree for the desktop shell.
//!
//! The layout follows upstream Paseo's desktop app: a 320 pt sidebar that runs up under the
//! macOS traffic lights, and a main pane with a 36 pt header, a 36 pt tab rail and the active
//! tab's content. Settings replaces the whole shell, as upstream's settings route does. Every
//! interactive control has a stable key plus an explicit role or label where the role alone is
//! not self-describing.

mod command_center;
mod composer;
mod header_actions;
mod history;
mod session;
mod settings;
mod sidebar;
mod tracks;
mod workspace;

#[cfg(test)]
pub(crate) use workspace::RING_TURN;

use rune::{Color, Cx, El, Icon, Tx, col, el, icon, row, text};

pub(crate) use composer::COMPOSER_INPUT_KEY;

use crate::state::{Page, State, VisibleError, dismiss_error};
use crate::theme::{self, Theme, metrics, type_scale};

/// Renders the complete desktop shell.
pub fn view(state: &State, cx: &mut Cx<State>) -> El {
    let system_dark = cx.system_dark();
    let t = theme::theme(state.theme_preference.is_dark(system_dark));
    let kit = theme::kit(t.dark);
    let insets = cx.chrome_insets();
    let chrome = Chrome {
        leading: insets.leading,
        // Rounded, so the view re-runs only when the width changes by a point.
        composer_toolbar: cx.layout_with("composer-toolbar", |rect| rect[2].round()),
    };
    let mut layer = Vec::new();
    let body = match state.page {
        Page::Workspace | Page::History => {
            let sidebar = (state.sidebar_open && !state.focus_mode())
                .then(|| sidebar::sidebar(state, t, &kit, chrome, &mut layer));
            let content = if state.page == Page::History {
                let history = history::history_pane(state, t, chrome);
                if state.focus_mode() {
                    col()
                        .w_full()
                        .h_full()
                        .child(workspace::focus_bar(t))
                        .child(history)
                } else {
                    history
                }
            } else {
                workspace::main_pane(state, t, &kit, chrome, &mut layer)
            };
            row()
                .key("desktop-body")
                .w_full()
                .h_full()
                .children(sidebar)
                .child(content)
        }
        Page::Settings => settings::settings_page(state, t, chrome, system_dark),
    };
    if state.page != Page::Settings {
        command_center::command_center(state, t, &kit, &mut layer);
    }
    crate::sidebar_archive::overlay(state, t, &kit, &mut layer);
    layer.extend(crate::workspace_switcher::hud(state, t));
    let root = col()
        .key("paseo-root")
        .role("main")
        .label("Paseo desktop")
        .w_full()
        .h_full()
        .fill(t.surface0)
        .child(body);
    rune_kit::root(root, layer)
}

/// What the window's own controls take of the titlebar band.
#[derive(Clone, Copy)]
pub(crate) struct Chrome {
    /// The trailing edge of the macOS traffic lights (0 where nothing is drawn there).
    leading: f32,
    /// The composer toolbar's width at the last layout, which picks how much of it shows.
    pub(crate) composer_toolbar: Option<f32>,
}

impl Chrome {
    /// Where a titlebar control may start: past the traffic lights, as upstream pads its window
    /// chrome by the lights' width plus 12 and pulls the toggle back by 8.
    pub(crate) fn content_start(self) -> f32 {
        if self.leading > 0.0 {
            self.leading.max(metrics::TRAFFIC_LIGHT_WIDTH) + 4.0
        } else {
            8.0
        }
    }
}

/// A square icon-only button: upstream's header toggles (26 pt) and toolbar buttons (28 pt).
pub(crate) fn icon_button(
    key: impl Into<String>,
    glyph: &'static Icon,
    label: impl Into<String>,
    size: f32,
    icon_size: f32,
    ink: Color,
    t: &Theme,
) -> El {
    let label = label.into();
    el().key(key)
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .size(size, size)
        .center()
        .radius(6.0)
        .hover_fill(t.interaction_highlight)
        .child(icon(glyph, icon_size).color(ink))
}

/// A labelled text button used by cards and banners until the composer and settings rows move
/// to their upstream controls.
pub(crate) fn action_button(
    key: impl Into<String>,
    visible_text: impl Into<String>,
    a11y_label: impl Into<String>,
    enabled: bool,
    fill: Color,
    ink: Color,
    handler: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let fill = if enabled { fill } else { fill.alpha(0.35) };
    let ink = if enabled { ink } else { ink.alpha(0.55) };
    let button = el()
        .key(key)
        .role("button")
        .label(a11y_label.into())
        .disabled(!enabled)
        .focusable(enabled)
        .h(32.0)
        .px(12.0)
        .center()
        .radius(8.0)
        .fill(fill)
        .child(
            text(visible_text.into())
                .font(type_scale::BASE_MEDIUM)
                .color(ink),
        );
    if enabled {
        button.on_press_tx(handler)
    } else {
        button
    }
}

/// The recoverable error banner shown above the active content.
pub(crate) fn error_banner(error: &VisibleError, t: &Theme) -> El {
    let label = format!("{}: {}", error.title, error.message);
    row()
        .key("visible-error")
        .role("alert")
        .label(label)
        .w_full()
        .px(16.0)
        .py(10.0)
        .center_y()
        .gap(12.0)
        .fill(t.status_danger_tint)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(error.title.clone())
                        .font(type_scale::BASE_MEDIUM)
                        .color(t.foreground),
                )
                .child(
                    text(error.message.clone())
                        .font(type_scale::BASE)
                        .color(t.foreground_muted)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(action_button(
            "dismiss-error",
            "閉じる",
            "Dismiss error",
            true,
            t.surface2,
            t.foreground,
            |state, _| dismiss_error(state),
        ))
}
