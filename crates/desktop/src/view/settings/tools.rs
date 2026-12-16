use super::*;
use crate::view::action_button;
use rune_kit::{Kit, TextArea};
use serde_json::json;

pub(super) fn tools_page(state: &State, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let disabled = config_disabled(state);
    let enabled = state
        .host_config_bool("/tools/enabled")
        .or_else(|| state.host_config_bool("/mcp/injectIntoAgents"))
        .unwrap_or(true);
    let label = tr(lang, "ツールを有効にする");
    let mut rows = vec![setting_row(
        label,
        Some(
            tr(
                lang,
                "Paseo とプラグインからエージェントへツールを提供します。",
            )
            .into(),
        ),
        Some(switch(
            "settings-tools-enabled",
            label,
            enabled,
            disabled,
            t,
            move |s| {
                s.set_host_daemon_config(json!({"tools":{"enabled": !enabled}}));
            },
        )),
        t,
    )];
    for (group, title, hint) in [
        (
            "orchestration",
            tr(lang, "オーケストレーション"),
            tr(
                lang,
                "ワークスペース、エージェント、ターミナル、スクリプトを管理します",
            ),
        ),
        (
            "schedules",
            tr(lang, "スケジュール"),
            tr(lang, "スケジュールとハートビートを作成・管理します"),
        ),
        (
            "changeRequests",
            tr(lang, "PRの監視"),
            tr(lang, "プルリクエストやマージリクエストの更新を監視します"),
        ),
        (
            "browser",
            tr(lang, "ブラウザ"),
            tr(
                lang,
                "ログイン状態を含む Paseo のブラウザタブを操作します。信頼できるエージェントにのみ有効にしてください。",
            ),
        ),
    ] {
        let checked = state
            .host_config_bool(&format!("/tools/groups/{group}"))
            .unwrap_or_else(|| {
                group != "browser" || state.host_config_bool("/browserTools/enabled") == Some(true)
            });
        rows.push(setting_row(
            title,
            Some(hint.into()),
            Some(switch(
                format!("settings-tools-{group}"),
                title,
                checked,
                disabled || !enabled,
                t,
                move |s| {
                    s.set_host_daemon_config(json!({"tools":{"groups":{(group): !checked}}}));
                },
            )),
            t,
        ));
    }
    col()
        .w_full()
        .child(
            section(
                "settings-instructions",
                match lang {
                    Lang::Ja => tr(lang, "指示"),
                    Lang::En => tr(lang, "指示事項"),
                },
                t,
            )
            .child(prompt_card(state, t, kit)),
        )
        .child(
            section("settings-agent-tools", tr(lang, "エージェントツール"), t).child(card(
                "settings-tools-card",
                rows,
                t,
            )),
        )
}

fn prompt_card(state: &State, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let disabled = config_disabled(state);
    let draft = &state.remote_settings.append_system_prompt;
    let persisted = state
        .host_config_str("/appendSystemPrompt")
        .unwrap_or_default();
    let label = tr(lang, "システムプロンプト");
    let reset = tr(lang, "リセット");
    let save = tr(lang, "保存");
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "settings-system-prompt-reset",
            reset,
            reset,
            !disabled && (!draft.text.is_empty() || !persisted.is_empty()),
            t.surface3,
            t.foreground,
            |s, _| {
                s.remote_settings.append_system_prompt = rune::TextEdit::new("");
                s.set_host_daemon_config(json!({"appendSystemPrompt": ""}));
            },
        ))
        .child(action_button(
            "settings-system-prompt-save",
            save,
            save,
            !disabled && draft.text != persisted,
            t.surface3,
            t.foreground,
            |s, _| {
                s.set_host_daemon_config(
                    json!({"appendSystemPrompt": s.remote_settings.append_system_prompt.text}),
                );
            },
        ));
    let input = TextArea::new(draft)
        .width(None)
        .rows(4)
        .read_only(disabled)
        .return_inserts_newline(true)
        .placeholder(tr(lang, "常に返答を簡潔にしてください。"))
        .label(label)
        .on_edit(|s: &mut State| &mut s.remote_settings.append_system_prompt)
        .build(kit)
        .key("settings-system-prompt")
        .disabled(disabled)
        .w_full();
    let header = setting_row(
        label,
        Some(tr(lang, "すべてのエージェントにシステムプロンプトを追加します").into()),
        Some(actions),
        t,
    );
    card(
        "settings-instructions-card",
        vec![
            col()
                .w_full()
                .child(header)
                .child(col().w_full().px(16.0).mb(16.0).child(input)),
        ],
        t,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;

    #[test]
    fn switches_use_defaults_and_send_only_the_changed_key() {
        for (key, patch) in [
            ("enabled", json!({"enabled": false})),
            ("orchestration", json!({"groups":{"orchestration": false}})),
            ("schedules", json!({"groups":{"schedules": false}})),
            (
                "changeRequests",
                json!({"groups":{"changeRequests": false}}),
            ),
            ("browser", json!({"groups":{"browser": true}})),
        ] {
            let (mut rt, rx) = config_runtime(SettingsSection::Tools, json!({}));
            rt.click(&format!("settings-tools-{key}"));
            assert_eq!(
                rx.try_recv().unwrap(),
                BridgeCommand::SetHostDaemonConfig {
                    server_id: "test-host".into(),
                    patch: json!({"tools":patch}),
                }
            );
        }
    }

    #[test]
    fn legacy_settings_apply_only_when_modern_values_are_missing() {
        let mut config = json!({"mcp":{"injectIntoAgents":false}, "browserTools":{"enabled":true}});
        let (mut rt, rx) = config_runtime(SettingsSection::Tools, config.clone());
        rt.click("settings-tools-browser");
        assert!(rx.try_recv().is_err());
        rt.click("settings-tools-enabled");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"tools":{"enabled":true}}),
            }
        );
        for (groups, next) in [(json!({}), false), (json!({"browser":false}), true)] {
            config["tools"] = json!({"enabled":true, "groups":groups});
            let (mut rt, rx) = config_runtime(SettingsSection::Tools, config.clone());
            rt.click("settings-tools-browser");
            assert_eq!(
                rx.try_recv().unwrap(),
                BridgeCommand::SetHostDaemonConfig {
                    server_id: "test-host".into(),
                    patch: json!({"tools":{"groups":{"browser":next}}}),
                }
            );
        }
    }

    #[test]
    fn save_multiline_prompt_and_reset_to_empty() {
        let prompt = "簡潔に\n回答してください";
        let (mut rt, rx) = config_runtime(SettingsSection::Tools, json!({"appendSystemPrompt":""}));
        rt.click("settings-system-prompt");
        rt.paste(prompt);
        rt.click("settings-system-prompt-save");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"appendSystemPrompt":prompt}),
            }
        );
        let (mut rt, rx) =
            config_runtime(SettingsSection::Tools, json!({"appendSystemPrompt":prompt}));
        assert_eq!(rt.state.remote_settings.append_system_prompt.text, prompt);
        rt.click("settings-system-prompt-reset");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"appendSystemPrompt":""}),
            }
        );
    }
}
