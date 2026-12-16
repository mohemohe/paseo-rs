use super::*;
use crate::sidebar_actions::{DISCORD_URL, GITHUB_ISSUE_URL, open_help_link};

pub(super) fn about_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let link = |key: &str, title: &str, url: &'static str| {
        row()
            .w_full()
            .key(key.to_owned())
            .role("link")
            .label(title.to_owned())
            .focusable(true)
            .padding(16.0)
            .radius(6.)
            .hover_fill(t.surface_hover)
            .child(
                text(title.to_owned())
                    .color(t.accent)
                    .font(type_scale::base()),
            )
            .on_press(move |state: &mut State| open_help_link(state, url))
    };
    page("settings-about", tr(lang, "アプリ情報"), None, t)
        .child(
            section("settings-about-section", tr(lang, "このデバイス"), t).child(card(
                "settings-about-card",
                vec![setting_row(
                    tr(lang, "アプリバージョン"),
                    None,
                    Some(value_text(
                        "settings-app-version",
                        env!("CARGO_PKG_VERSION"),
                        t,
                    )),
                    t,
                )],
                t,
            )),
        )
        .child(
            section("settings-community", tr(lang, "コミュニティ"), t).child(card(
                "settings-community-card",
                vec![
                    link("settings-github", "GitHub", GITHUB_ISSUE_URL),
                    link("settings-discord", "Discord", DISCORD_URL),
                ],
                t,
            )),
        )
}
