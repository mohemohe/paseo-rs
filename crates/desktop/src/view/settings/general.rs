use super::*;

pub(super) fn general_page(t: &Theme) -> El {
    page("settings-general", "一般", None, t)
        .child(section("settings-general-section", "一般", t).child(card(
            "settings-general-card",
            vec![setting_row(
                "言語",
                Some("アプリの言語。このビルドの表示は日本語のみです".to_owned()),
                Some(value_text("settings-language", "日本語", t)),
                t,
            )],
            t,
        )))
        .child(
            section("settings-setup-section", "セットアップ", t).child(card(
                "settings-setup-card",
                vec![setting_row(
                    "セットアップ",
                    Some("ようこそガイドをもう一度開く".to_owned()),
                    Some(crate::view::action_button(
                        "settings-setup-show",
                        "表示",
                        "表示",
                        true,
                        t.surface2,
                        t.foreground,
                        |state, _| state.onboarding = crate::state::Onboarding::Appearance,
                    )),
                    t,
                )],
                t,
            )),
        )
}
