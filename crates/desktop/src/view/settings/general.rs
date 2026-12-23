use super::*;
use crate::view::action_button;
use rune_kit::{Dialog, Kit};

pub(super) fn general_page(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    if state.confirm_plugin_approval_bypass {
        plugin_bypass_dialog(lang, t, kit, layer);
    }
    let bypass = state.prefs.plugin_approval_bypass();
    let bypass_label = tr(lang, "確認せずにプラグインを実行");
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
                vec![
                    setting_row(
                        label,
                        Some(tr(lang, "アプリの言語").to_owned()),
                        Some(control),
                        t,
                    ),
                    setting_row(
                        bypass_label,
                        Some(tr(lang, "接続中のどのホストも Paseo 内でプラグインコードを実行し、他のホストにアクセスできます").to_owned()),
                        Some(switch(
                            "settings-plugin-execution-bypass",
                            bypass_label,
                            bypass,
                            false,
                            t,
                            move |state| {
                                if bypass {
                                    state.set_plugin_approval_bypass(false);
                                } else {
                                    state.confirm_plugin_approval_bypass = true;
                                }
                            },
                        )),
                        t,
                    ),
                    external_app_links_row(state, t),
                ],
                t,
            )),
        )
        .child(
            section("settings-setup-section", tr(lang, "セットアップ"), t).child(card(
                "settings-setup-card",
                vec![setting_row(
                    tr(lang, "セットアップ"),
                    Some(tr(lang, "ようこそガイドをもう一度開く").to_owned()),
                    Some(action_button(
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

/// The schemes whose links open in another application without asking (upstream
/// `ExternalAppLinksRow`).
fn external_app_links_row(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let allowed = state.prefs.external_protocols();
    let hint = if allowed.is_empty() {
        tr(lang, "カスタムアプリリンクを開く前に確認する").to_owned()
    } else {
        trf(lang, "常に許可: {0}", &[&allowed.join(", ")])
    };
    let reset = tr(lang, "リセット");
    setting_row(
        tr(lang, "外部アプリリンク"),
        Some(hint),
        Some(action_button(
            "settings-external-app-links-reset",
            reset,
            reset,
            !allowed.is_empty(),
            t.surface2,
            t.foreground,
            |state, _| {
                let message = if state.prefs.reset_external_protocols() {
                    "外部アプリリンクの許可をリセットしました"
                } else {
                    "許可された外部アプリリンクをリセットできませんでした"
                };
                let message = tr(state.settings.lang(), message);
                crate::sidebar_archive::toast(state, message);
            },
        )),
        t,
    )
}

fn plugin_bypass_dialog(lang: Lang, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let title = tr(lang, "確認せずにプラグインを実行しますか？");
    let cancel = tr(lang, "キャンセル");
    let confirm = tr(lang, "オンにする");
    let dismiss = |s: &mut State| s.confirm_plugin_approval_bypass = false;
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "plugin-execution-bypass-cancel",
            cancel,
            cancel,
            true,
            t.surface3,
            t.foreground,
            move |s, _| dismiss(s),
        ))
        .child(action_button(
            "plugin-execution-bypass-confirm",
            confirm,
            confirm,
            true,
            t.destructive,
            Color::WHITE,
            move |s, _| {
                dismiss(s);
                s.set_plugin_approval_bypass(true);
            },
        ));
    Dialog::new("plugin-execution-bypass-confirm-modal", title)
        .open(true)
        .width(460.0)
        .fit()
        .header(false)
        .child(
            col()
                .w_full()
                .padding(20.0)
                .gap(12.0)
                .child(
                    text(title)
                        .w_full()
                        .wrap()
                        .font(type_scale::xl())
                        .color(t.foreground),
                )
                .child(
                    text(tr(lang, "接続中のどのホストも Paseo 内でプラグインコードを実行し、接続中の他のホストにアクセスできます。接続するすべてのホストを信頼する場合にのみオンにしてください。"))
                        .w_full()
                        .wrap()
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                ),
        )
        .footer(actions)
        .on_close(dismiss)
        .build(kit, layer);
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
