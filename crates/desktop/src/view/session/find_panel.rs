//! The pane-local conversation search widget, above the scrolling transcript.

use rune::{Color, El, col, el, icon, row, text};
use rune_kit::TextInput;

use crate::find::Find;
use crate::i18n::{Lang, tr};
use crate::theme::{self, Theme, metrics, type_scale};
use crate::{State, icons};

pub(super) fn panel(find: &Find, lang: Lang, t: &Theme) -> El {
    let mut field = TextInput::new(&find.input)
        .placeholder(tr(lang, "ペイン内を検索"))
        .label(tr(lang, "ペイン内を検索"))
        .plain()
        .text_style(type_scale::sm())
        .height(28.0)
        .width(None)
        .autofocus()
        .on_edit(|state: &mut State| &mut state.find.input)
        .on_change(State::find_query_changed)
        .trailing(
            text(find.status(lang))
                .key("timeline-find-status")
                .role("status")
                .label(tr(lang, "検索結果"))
                .font(type_scale::sm())
                .color(t.foreground_muted),
        )
        .build(&theme::kit(t.dark))
        .key("timeline-find-input")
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
    let up = icon(&icons::ARROW_UP, metrics::ICON_SM);
    let down = icon(&icons::ARROW_UP, metrics::ICON_SM).rotate(std::f32::consts::PI);
    let close = icon(&icons::X, metrics::ICON_SM);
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
            button("timeline-find-previous", tr(lang, "前の一致"), up, enabled)
                .on_press_tx(|state: &mut State, tx| state.step_find(true, tx)),
        )
        .child(
            button("timeline-find-next", tr(lang, "次の一致"), down, enabled)
                .on_press_tx(|state: &mut State, tx| state.step_find(false, tx)),
        )
        .child(
            button("timeline-find-close", tr(lang, "検索を閉じる"), close, true)
                .on_press_tx(State::close_find),
        );

    let mut panel = col()
        .key("timeline-find")
        .role("search")
        .label(tr(lang, "検索"))
        .pin(None, Some(8.0), Some(12.0 + super::TIMELINE_PADDING), None)
        .w_full()
        .max_w(340.0)
        .child(controls);
    if let Some(message) = find.failure(lang) {
        panel.push_child(
            row()
                .w_full()
                .items_center()
                .padding(8.0)
                .fill(t.surface1)
                .child(
                    text(message)
                        .role("alert")
                        .font(type_scale::sm())
                        .color(t.foreground)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    el().key("timeline-find-retry")
                        .role("button")
                        .label(tr(lang, "再試行"))
                        .focusable(true)
                        .center()
                        .h(28.0)
                        .px(8.0)
                        .radius(6.0)
                        .hover_fill(t.interaction_highlight)
                        .child(
                            text(tr(lang, "再試行"))
                                .font(type_scale::sm())
                                .color(t.foreground),
                        )
                        .on_press_tx(State::retry_find),
                ),
        );
    }
    panel
}
