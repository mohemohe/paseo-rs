//! Support dialogs share Rune's modal focus boundary and Escape handling.
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::{Dialog, Kit};

use crate::diagnostics::{self, Dialog as Kind};
use crate::state::State;
use crate::theme::{Theme, type_scale};

use super::action_button;

fn heading(label: String, t: &Theme) -> El {
    text(label)
        .w_full()
        .wrap()
        .font(type_scale::base())
        .color(t.foreground)
        .py(6.0)
}

pub(super) fn overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let Some(kind) = state.support.dialog else {
        return;
    };
    let mut content = col().w_full().gap(6.0).padding(16.0);
    let mut actions = row().gap(8.0);
    let (key, title) = match kind {
        Kind::Shortcuts => {
            let mut previous = None;
            for (group, label, chord) in crate::shortcuts::help_rows() {
                if previous != Some(group) {
                    content = content.child(heading(group.to_owned(), t));
                    previous = Some(group);
                }
                content = content.child(
                    row()
                        .w_full()
                        .gap(12.0)
                        .child(
                            text(label)
                                .grow(1.0)
                                .font(type_scale::sm())
                                .color(t.foreground_muted),
                        )
                        .child(text(chord).font(type_scale::sm()).color(t.foreground)),
                );
            }
            ("keyboard-shortcuts-dialog", "キーボードショートカット")
        }
        Kind::Diagnostics => {
            for (section, body) in diagnostics::sections(state) {
                content = content.child(heading(section, t)).child(
                    text(body)
                        .w_full()
                        .wrap()
                        .font(type_scale::sm())
                        .color(t.foreground_muted),
                );
            }
            actions = actions
                .child(action_button(
                    "diagnostics-retry",
                    "再試行",
                    "再試行",
                    true,
                    t.surface3,
                    t.foreground,
                    |state, _| diagnostics::collect(state),
                ))
                .child(action_button(
                    "diagnostics-copy",
                    "レポートをコピー",
                    "レポートをコピー",
                    true,
                    t.surface3,
                    t.foreground,
                    |state, tx| {
                        tx.copy(diagnostics::report_text(state));
                        crate::sidebar_archive::toast(state, "レポートをコピーしました");
                    },
                ));
            ("diagnostics-dialog", "診断")
        }
    };
    actions = actions.child(action_button(
        "support-close",
        "閉じる",
        "閉じる",
        true,
        t.surface3,
        t.foreground,
        |state, _| diagnostics::close(state),
    ));
    Dialog::new(key, title)
        .open(true)
        .width(620.0)
        .fit()
        .child(
            col()
                .key("support-scroll")
                .w_full()
                .max_h(420.0)
                .scroll(ScrollSpec::default())
                .child(content),
        )
        .footer(actions)
        .on_close(diagnostics::close)
        .build(kit, layer);
}
