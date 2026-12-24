//! Support dialogs share Rune's modal focus boundary and Escape handling.
use crate::i18n::tr;
use rune::{El, ScrollSpec, col, row, text};
use rune_kit::{Dialog, Kit};

use crate::diagnostics::{self, Dialog as Kind};
use crate::state::State;
use crate::theme::{Theme, type_scale};

use super::{ScrollBarExt, action_button};

fn heading(label: String, t: &Theme) -> El {
    text(label)
        .w_full()
        .wrap()
        .font(type_scale::base())
        .color(t.foreground)
        .py(6.0)
}

pub(super) fn overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let Some(kind) = state.support.dialog else {
        return;
    };
    let mut content = col().w_full().gap(6.0).padding(16.0);
    let mut actions = row().gap(8.0);
    let (key, title) = match kind {
        Kind::Shortcuts => {
            let mut previous = None;
            for binding in crate::shortcuts::rows() {
                let (group, label) = (binding.section, binding.label);
                let labels = binding
                    .labels(&state.prefs)
                    .unwrap_or_else(|| vec![tr(lang, "未設定").to_owned()]);
                let chord = if let [single] = labels.as_slice() {
                    text(single.clone())
                        .font(type_scale::sm())
                        .color(t.foreground)
                } else {
                    super::sidebar::shortcut_chord(labels, t)
                };
                if previous != Some(group) {
                    content = content.child(heading(tr(lang, group).to_owned(), t));
                    previous = Some(group);
                }
                content = content.child(
                    row()
                        .w_full()
                        .gap(12.0)
                        .child(
                            text(tr(lang, label))
                                .grow(1.0)
                                .font(type_scale::sm())
                                .color(t.foreground_muted),
                        )
                        .child(chord),
                );
            }
            for plugin in crate::plugin_shortcuts::sections(state) {
                content = content.child(heading(plugin.title.to_owned(), t));
                for binding in &plugin.rows {
                    let labels = binding.labels();
                    let labels = labels.unwrap_or_else(|| vec![tr(lang, "未設定").to_owned()]);
                    content = content.child(
                        row()
                            .w_full()
                            .gap(12.0)
                            .child(
                                text(binding.action.title.clone())
                                    .grow(1.0)
                                    .font(type_scale::sm())
                                    .color(t.foreground_muted),
                            )
                            .child(super::sidebar::shortcut_chord(labels, t)),
                    );
                }
            }
            (
                "keyboard-shortcuts-dialog",
                tr(lang, "キーボードショートカット"),
            )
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
                    tr(lang, "再試行"),
                    tr(lang, "再試行"),
                    true,
                    t.surface3,
                    t.foreground,
                    |state, _| diagnostics::collect(state),
                ))
                .child(action_button(
                    "diagnostics-copy",
                    tr(lang, "レポートをコピー"),
                    tr(lang, "レポートをコピー"),
                    true,
                    t.surface3,
                    t.foreground,
                    move |state, tx| {
                        tx.copy(diagnostics::report_text(state));
                        crate::sidebar_archive::toast(state, tr(lang, "レポートをコピーしました"));
                    },
                ));
            ("diagnostics-dialog", tr(lang, "診断"))
        }
    };
    actions = actions.child(action_button(
        "support-close",
        tr(lang, "閉じる"),
        tr(lang, "閉じる"),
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
                .child(content)
                .with_scroll_bar(t),
        )
        .footer(actions)
        .on_close(diagnostics::close)
        .build(kit, layer);
}
