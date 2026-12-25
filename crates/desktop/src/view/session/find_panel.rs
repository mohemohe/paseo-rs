//! The pane-local conversation search widget, above the scrolling transcript.

use rune::{El, el, row, text};

use crate::State;
use crate::find::Find;
use crate::i18n::{Lang, tr};
use crate::theme::{Theme, type_scale};
use crate::view::pane_find::PaneFind;

pub(super) fn panel(find: &Find, lang: Lang, t: &Theme) -> El {
    let mut panel = PaneFind {
        key: "timeline-find",
        placeholder: tr(lang, "ペイン内を検索"),
        input: &find.input,
        edit: |state| &mut state.find.input,
        changed: State::find_query_changed,
        status: find.status(lang),
        can_navigate: find.can_navigate(),
        step: State::step_find,
        close: State::close_find,
        replace: None,
    }
    .build(lang, t)
    .pin(None, Some(8.0), Some(12.0 + super::TIMELINE_PADDING), None);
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
