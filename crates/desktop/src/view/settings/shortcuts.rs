use super::*;
use crate::preferences::SendShortcut;
use crate::shortcuts::PANE_BINDINGS;

pub(crate) struct ShortcutGroup {
    pub(crate) slug: &'static str,
    pub(crate) title: &'static str,
    pub(crate) actions: &'static [(&'static str, Chord)],
}
pub(crate) enum Chord {
    Fixed(&'static [&'static str]),
    Send,
}
use Chord::{Fixed, Send};
pub(crate) const DESKTOP_SHORTCUTS: &[ShortcutGroup] = &[
    ShortcutGroup {
        slug: "general",
        title: "一般",
        actions: &[("コマンドセンターを切り替え", Fixed(&["⌘", "K"]))],
    },
    ShortcutGroup {
        slug: "workspaces",
        title: "プロジェクト＆ワークスペース",
        actions: &[
            ("新しいワークスペース", Fixed(&["⌘", "N"])),
            ("ワークスペースをアーカイブ", Fixed(&["⇧", "⌘", "⌫"])),
        ],
    },
    ShortcutGroup {
        slug: "layout",
        title: "レイアウト",
        actions: &[("左サイドバーを切り替え", Fixed(&["⌘", "B"]))],
    },
    ShortcutGroup {
        slug: "agent-input",
        title: "エージェント入力",
        actions: &[
            ("メッセージ入力にフォーカス", Fixed(&["⌘", "L"])),
            ("エージェントを中断", Fixed(&["Esc"])),
            ("メッセージを送信", Send),
        ],
    },
];
pub(super) fn shortcuts_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut content = page("settings-shortcuts", tr(lang, "ショートカット"), None, t).children(
        DESKTOP_SHORTCUTS.iter().map(|group| {
            let key = format!("settings-shortcuts-{}", group.slug);
            let rows = group
                .actions
                .iter()
                .map(|(label, chord)| {
                    let keys: &[&str] = match chord {
                        Fixed(keys) => keys,
                        Send => match state.settings.send_shortcut {
                            SendShortcut::Enter => &["↵"],
                            SendShortcut::ModEnter => &["⌘", "↵"],
                        },
                    };
                    shortcut_row(tr(lang, label), keys.iter().copied().map(String::from), t)
                })
                .collect();
            section(key.clone(), tr(lang, group.title), t).child(card(
                format!("{key}-card"),
                rows,
                t,
            ))
        }),
    );
    if cfg!(target_os = "macos") {
        let rows = PANE_BINDINGS
            .iter()
            .map(|binding| {
                shortcut_row(
                    tr(lang, binding.label),
                    binding.chord.keycaps_on(rune::KeyPlatform::Mac),
                    t,
                )
            })
            .collect();
        content = content.child(
            section("settings-shortcuts-panes", tr(lang, "タブ＆ペイン"), t).child(card(
                "settings-shortcuts-panes-card",
                rows,
                t,
            )),
        );
    }
    content
}

fn shortcut_row(label: &str, keys: impl IntoIterator<Item = String>, t: &Theme) -> El {
    let caps = row().gap(3.).children(keys.into_iter().map(|key| {
        el().px(4.)
            .py(2.)
            .radius(6.)
            .fill(t.surface3.alpha(0.5))
            .child(text(key).font(type_scale::sm()).color(t.foreground_muted))
    }));
    setting_row(label, None, Some(caps), t)
}
