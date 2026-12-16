use super::*;

pub(super) fn general_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let current = match state.settings.language.as_str() {
        "en" => "en",
        "ja" => "ja",
        _ => "system",
    };
    let label = tr(lang, "言語");
    let choices = chat::segments(
        "settings-language-choice",
        label,
        current,
        [
            ("system", "system", tr(lang, "システム")),
            ("en", "en", "English"),
            ("ja", "ja", "日本語"),
        ],
        |state, value| crate::state::update_settings(state, |s| s.set_language(value)),
        t,
    );
    let mut control = row().center_y().gap(12.);
    if current == "system" {
        control.push_child(value_text(
            "settings-language",
            match lang {
                Lang::En => "English",
                Lang::Ja => "日本語",
            },
            t,
        ));
    }
    control.push_child(choices);
    page("settings-general", tr(lang, "一般"), None, t)
        .child(
            section("settings-general-section", tr(lang, "一般"), t).child(card(
                "settings-general-card",
                vec![setting_row(
                    label,
                    Some(tr(lang, "アプリの言語").to_owned()),
                    Some(control),
                    t,
                )],
                t,
            )),
        )
        .child(
            section("settings-setup-section", tr(lang, "セットアップ"), t).child(card(
                "settings-setup-card",
                vec![setting_row(
                    tr(lang, "セットアップ"),
                    Some(tr(lang, "ようこそガイドをもう一度開く").to_owned()),
                    Some(crate::view::action_button(
                        "settings-setup-show",
                        tr(lang, "表示"),
                        tr(lang, "表示"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn language_switch_updates_navigation_and_general_page() {
        let mut rt = Runtime::new(
            State::default(),
            crate::view,
            (1280., 800.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        rt.click("sidebar-settings");
        for (slug, general, label) in [
            ("en", "General", "Language"),
            ("ja", "一般", "言語"),
            ("system", "一般", "言語"),
        ] {
            rt.click(&format!("settings-language-choice-{slug}"));
            assert_eq!(rt.state.prefs.app_settings().language, slug);
            let tree = rt.accessibility_tree();
            for (key, expected) in [
                ("settings-nav-general", general),
                ("settings-general", general),
                ("settings-language-choice", label),
            ] {
                assert!(
                    tree.nodes
                        .iter()
                        .any(|(_, node)| node.author_id() == Some(key)
                            && node.label() == Some(expected)),
                    "{slug}: {key}"
                );
            }
        }
    }
}
