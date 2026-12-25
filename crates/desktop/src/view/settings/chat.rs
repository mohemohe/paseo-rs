use super::*;
use crate::preferences::{
    OpenSource, PullRequestLocation, SendBehavior, SendShortcut, ServiceUrlBehavior,
    TurnDisplayMode,
};
use crate::state::update_settings;

pub(super) fn segments<T: Copy + Eq + 'static, const N: usize>(
    key: &'static str,
    label: &'static str,
    current: T,
    options: [(T, &'static str, &'static str); N],
    select: fn(&mut State, T),
    t: &Theme,
) -> El {
    // Stack longer choices so the description still fits in narrow windows.
    let group = if N > 2 { col() } else { row() };
    group
        .key(key)
        .role("radiogroup")
        .label(label)
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2)
        .children(options.into_iter().map(|(preference, slug, title)| {
            let selected = preference == current;
            el().key(format!("{key}-{slug}"))
                .role("radio")
                .label(format!("{label}: {title}"))
                .checked(selected)
                .focusable(true)
                .min_h(28.0)
                .px(12.0)
                .center()
                .radius(6.0)
                .fill(if selected {
                    t.surface3
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if selected {
                    t.surface3
                } else {
                    t.surface_hover
                })
                .child(
                    text(title)
                        .font(type_scale::sm_medium())
                        .color(if selected {
                            t.foreground
                        } else {
                            t.foreground_muted
                        }),
                )
                .on_press(move |state: &mut State| select(state, preference))
        }))
}

pub(super) fn chat_page(state: &State, t: &Theme, kit: &rune_kit::Kit, layer: &mut Vec<El>) -> El {
    let s = &state.settings;
    let lang = s.lang();
    let shortcut = segments(
        "settings-send-shortcut",
        tr(lang, "送信ショートカット"),
        s.send_shortcut,
        [
            (SendShortcut::Enter, "enter", "Enter"),
            (SendShortcut::ModEnter, "mod-enter", "⌘+Enter"),
        ],
        |state, value| update_settings(state, |s| s.send_shortcut = value),
        t,
    );
    let behavior = segments(
        "settings-send-behavior",
        tr(lang, "デフォルトの送信"),
        s.send_behavior,
        [
            (SendBehavior::Interrupt, "interrupt", tr(lang, "中断")),
            (SendBehavior::Steer, "steer", tr(lang, "指示")),
            (SendBehavior::Queue, "queue", tr(lang, "キュー")),
        ],
        |state, value| update_settings(state, |s| s.send_behavior = value),
        t,
    );
    let (key, suffix) = match s.send_shortcut {
        SendShortcut::Enter if !state.supports_agent_message_queue() => ("Enter", ""),
        SendShortcut::Enter if s.send_behavior == SendBehavior::Queue => {
            ("Enter", tr(lang, "Command/Ctrl+Enterで送信。"))
        }
        SendShortcut::Enter => ("Enter", tr(lang, "Command/Ctrl+Enterでキューに追加。")),
        SendShortcut::ModEnter => ("⌘+Enter", tr(lang, "Enterで改行します。")),
    };
    let hint = match s.send_behavior {
        SendBehavior::Interrupt => trf(
            lang,
            "エージェント実行中、{0}で中断します。{1}",
            &[key, suffix],
        ),
        SendBehavior::Steer => trf(
            lang,
            "エージェント実行中、{0}で現在のターンに指示を送ります。{1}",
            &[key, suffix],
        ),
        SendBehavior::Queue if !state.supports_agent_message_queue() => tr(
            lang,
            "キュー非対応のホストでは現在のターンに指示を送ります。",
        )
        .into(),
        SendBehavior::Queue => trf(
            lang,
            "エージェント実行中、{0}でキューに追加します。{1}",
            &[key, suffix],
        ),
    };
    let label = tr(lang, "常に思考プロセスを展開");
    let reasoning = switch(
        "settings-auto-expand-reasoning",
        label,
        s.auto_expand_reasoning,
        false,
        t,
        |state| {
            update_settings(state, |s| {
                s.auto_expand_reasoning = !s.auto_expand_reasoning
            })
        },
    );
    let display = segments(
        "settings-chat-display",
        tr(lang, "チャットの表示"),
        s.turn_display_mode,
        [
            (TurnDisplayMode::All, "full", tr(lang, "すべて")),
            (
                TurnDisplayMode::CollapseToolCalls,
                "tools",
                tr(lang, "ツール呼び出しを折りたたむ"),
            ),
            (
                TurnDisplayMode::CollapseTurns,
                "turns",
                tr(lang, "ターンを折りたたむ"),
            ),
        ],
        |state, value| update_settings(state, |s| s.turn_display_mode = value),
        t,
    );
    let outline_label = tr(lang, "チャットのアウトライン");
    let outline = switch(
        "settings-chat-outline",
        outline_label,
        s.chat_outline_enabled,
        false,
        t,
        |state| update_settings(state, |s| s.chat_outline_enabled = !s.chat_outline_enabled),
    );
    let vim_label = tr(lang, "Vim キーバインド");
    let vim = switch(
        "settings-vim-keybindings",
        vim_label,
        s.vim_keybindings,
        false,
        t,
        |state| update_settings(state, |s| s.vim_keybindings = !s.vim_keybindings),
    );
    let pull_request_label = tr(
        lang,
        "エクスプローラーサイドバーのプルリクエストをクリックしたとき",
    );
    let pull_requests = segments(
        "settings-pull-request-location",
        pull_request_label,
        s.pull_request_location,
        [
            (PullRequestLocation::Main, "main", tr(lang, "メインパネル")),
            (PullRequestLocation::Side, "side", tr(lang, "サイドパネル")),
            (
                PullRequestLocation::Explorer,
                "explorer",
                tr(lang, "エクスプローラーサイドバー"),
            ),
        ],
        |state, value| update_settings(state, |s| s.pull_request_location = value),
        t,
    );
    let sources = OpenSource::ALL.map(|source| {
        let (key, label) = match source {
            OpenSource::ExplorerFiles => (
                "settings-open-explorer-files",
                "エクスプローラーサイドバーのファイルをクリックしたとき",
            ),
            OpenSource::Diffs => (
                "settings-open-diffs",
                "エクスプローラーサイドバーまたはチャットの変更をクリックしたとき",
            ),
            OpenSource::ChatFiles => (
                "settings-open-chat-files",
                "エージェントチャットのファイルをクリックしたとき",
            ),
            OpenSource::DiffFiles => (
                "settings-open-diff-files",
                "差分のファイルをクリックしたとき",
            ),
            OpenSource::Subagents => (
                "settings-open-subagents",
                "エージェントチャットのサブエージェントをクリックしたとき",
            ),
        };
        let label = tr(lang, label);
        let choice = segments(
            key,
            label,
            (source, s.open_in_side_pane.contains(&source)),
            [
                ((source, false), "main", tr(lang, "メインパネル")),
                ((source, true), "side", tr(lang, "サイドパネル")),
            ],
            |state, (source, side)| {
                update_settings(state, |s| {
                    if side {
                        s.open_in_side_pane.insert(source);
                    } else {
                        s.open_in_side_pane.remove(&source);
                    }
                })
            },
            t,
        );
        setting_row(label, None, Some(choice), t)
    });
    let service_label = tr(lang, "スクリプトのサービスURLをクリックしたとき");
    let service_urls = segments(
        "settings-service-url",
        service_label,
        s.service_url_behavior,
        [
            (ServiceUrlBehavior::Ask, "ask", tr(lang, "確認する")),
            (ServiceUrlBehavior::InApp, "in-app", tr(lang, "Paseoで")),
            (
                ServiceUrlBehavior::External,
                "external",
                tr(lang, "外部ブラウザ"),
            ),
        ],
        |state, value| update_settings(state, |s| s.service_url_behavior = value),
        t,
    );
    let files = crate::file_panels::settings(state, t, kit, layer);
    let content = page("settings-chat", tr(lang, "チャットとペイン"), None, t)
        .child(section("settings-sending", tr(lang, "送信"), t).child(card(
            "settings-sending-card",
            vec![
                setting_row(tr(lang, "送信ショートカット"), None, Some(shortcut), t),
                setting_row(tr(lang, "デフォルトの送信"), Some(hint), Some(behavior), t),
            ],
            t,
        )))
        .child(
            section("settings-detail-level", tr(lang, "詳細レベル"), t).child(card(
                "settings-detail-level-card",
                vec![
                    setting_row(
                        label,
                        Some(
                            tr(lang, "デフォルトでAIのエージェント思考・推論ブロックを完全に展開して表示します")
                                .into(),
                        ),
                        Some(reasoning),
                        t,
                    ),
                    setting_row(
                        tr(lang, "チャットの表示"),
                        Some(tr(lang, "チャットに表示するエージェントの作業量").into()),
                        Some(display),
                        t,
                    ),
                    setting_row(
                        outline_label,
                        Some(tr(lang, "プロンプト間を移動するためのアウトラインを表示します").into()),
                        Some(outline),
                        t,
                    ),
                ],
                t,
            )),
        )
        .child(section("settings-open-location", tr(lang, "開く場所"), t).child(card(
            "settings-open-location-card",
            sources
                .into_iter()
                .chain([
                    setting_row(pull_request_label, None, Some(pull_requests), t),
                    setting_row(service_label, None, Some(service_urls), t),
                ])
                .collect(),
            t,
        )))
        .child(section("settings-editor", tr(lang, "エディター"), t).child(card(
            "settings-editor-card",
            vec![setting_row(
                vim_label,
                Some(tr(lang, "Web とデスクトップのソースファイルに適用されます。").into()),
                Some(vim),
                t,
            )],
            t,
        )));
    if files.is_empty() {
        return content;
    }
    content.child(
        section("settings-files", tr(lang, "ファイル"), t).child(card(
            "settings-files-card",
            files,
            t,
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    #[test]
    fn settings_device_navigation_and_chat() {
        let mut state = State::default();
        state.settings.send_behavior = SendBehavior::Queue;
        state.settings.send_shortcut = SendShortcut::Enter;
        let mut rt = Runtime::new(state, crate::view, (1280., 1600.), Env::new(true, 1.));
        rt.frame(0.);
        rt.click("sidebar-settings");
        for slug in ["shortcuts", "notifications", "about", "chat"] {
            rt.click(&format!("settings-nav-{slug}"));
            assert!(rt.find(&format!("settings-{slug}")).is_some());
        }
        for (slug, mode) in [
            ("full", TurnDisplayMode::All),
            ("tools", TurnDisplayMode::CollapseToolCalls),
            ("turns", TurnDisplayMode::CollapseTurns),
        ] {
            rt.click(&format!("settings-chat-display-{slug}"));
            assert_eq!(rt.state.settings.turn_display_mode, mode);
            assert_eq!(rt.state.prefs.app_settings().turn_display_mode, mode);
        }
        rt.click("settings-service-url-in-app");
        assert_eq!(
            rt.state.prefs.app_settings().service_url_behavior,
            ServiceUrlBehavior::InApp
        );
        rt.click("settings-pull-request-location-main");
        assert_eq!(
            rt.state.prefs.app_settings().pull_request_location,
            PullRequestLocation::Main
        );
        rt.click("settings-pull-request-location-side");
        assert_eq!(
            rt.state.prefs.app_settings().pull_request_location,
            PullRequestLocation::Side
        );
        rt.click("settings-open-diffs-side");
        rt.click("settings-open-subagents-side");
        rt.click("settings-open-diffs-main");
        assert_eq!(
            Vec::from_iter(rt.state.prefs.app_settings().open_in_side_pane),
            [OpenSource::Subagents]
        );
        rt.click("settings-chat-outline");
        assert!(!rt.state.settings.chat_outline_enabled);
        assert!(!rt.state.prefs.app_settings().chat_outline_enabled);
        rt.click("settings-vim-keybindings");
        assert!(rt.state.prefs.app_settings().vim_keybindings);
        let before = rt.state.settings.auto_expand_reasoning;
        rt.click("settings-auto-expand-reasoning");
        assert_ne!(before, rt.state.settings.auto_expand_reasoning);
        rt.click("settings-send-shortcut-mod-enter");
        assert_eq!(rt.state.settings.send_shortcut, SendShortcut::ModEnter);
        assert_eq!(rt.state.settings.send_behavior, SendBehavior::Queue);
        rt.click("settings-send-behavior-steer");
        assert_eq!(rt.state.settings.send_behavior, SendBehavior::Steer);
        rt.click("settings-send-behavior-queue");
        assert_eq!(rt.state.settings.send_behavior, SendBehavior::Queue);
    }
}
