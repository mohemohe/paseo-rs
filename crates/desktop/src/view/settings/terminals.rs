use super::*;
use crate::view::action_button;
use rune::TextEdit;
use rune_kit::{Kit, TextInput};
use serde_json::{Value, json};

#[derive(Default)]
pub(crate) struct TerminalProfileEdit {
    open: bool,
    id: Option<String>,
    removing: Option<String>,
    fields: [TextEdit; 3],
}

fn profiles(state: &State) -> Vec<Value> {
    // As in host-page.tsx, an absent list uses the built-ins, while [] stays empty.
    state
        .remote_settings
        .daemon_config
        .as_ref()
        .and_then(|c| c["terminalProfiles"].as_array())
        .cloned()
        .unwrap_or_else(|| {
            [
                ("claude", "Claude Code", "{{{prompt}}}"),
                ("codex", "Codex", "{{{prompt}}}"),
                ("opencode", "OpenCode", "--prompt={{{prompt}}}"),
                ("pi", "Pi", "{{{prompt}}}"),
            ]
            .into_iter()
            .map(|(id, name, arg)| {
                json!({
                    "id":id, "name":name, "command":id, "args":[arg], "icon":id
                })
            })
            .collect()
        })
}

fn args_line(profile: &Value) -> String {
    profile["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

fn save(state: &mut State) {
    let mut entries = profiles(state);
    let form = &state.remote_settings.terminal_profile;
    if let Some(id) = &form.removing {
        entries.retain(|p| p["id"].as_str() != Some(id));
    } else {
        let [name, command, args] = &form.fields;
        let entry = if let Some(id) = &form.id {
            let Some(entry) = entries.iter_mut().find(|p| p["id"].as_str() == Some(id)) else {
                return;
            };
            entry
        } else {
            entries.push(json!({"id": profile_id("profile")}));
            entries.last_mut().unwrap()
        };
        entry["name"] = json!(name.text.trim());
        entry["command"] = json!(command.text.trim());
        // Editing only the name must not split an existing argv element containing spaces.
        if args.text != args_line(entry) {
            let parts: Vec<_> = args.text.split_whitespace().collect();
            if parts.is_empty() {
                entry.as_object_mut().unwrap().remove("args");
            } else {
                entry["args"] = json!(parts);
            }
        }
    }
    state.set_host_daemon_config(json!({"terminalProfiles":entries}));
    if state.remote_settings.daemon_config_saving {
        state.remote_settings.terminal_profile = Default::default();
    }
}

pub(super) fn terminals_page(state: &State, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let disabled = config_disabled(state);
    let label = tr(lang, "ターミナルエージェントのフックを有効にする");
    let enabled = state.host_config_bool("/enableTerminalAgentHooks") == Some(true);
    let hooks = setting_row(
        label,
        Some(tr(lang, "ターミナルエージェントから通知とステータスを受け取ります。エージェントの設定ファイルにフックをインストールします。").into()),
        Some(switch("settings-terminal-hooks", label, enabled, disabled, t,
            move |s| s.set_host_daemon_config(json!({"enableTerminalAgentHooks": !enabled})))),
        t,
    );
    let form = &state.remote_settings.terminal_profile;
    let add = tr(lang, "ターミナルプロファイルを追加");
    let edit = tr(lang, "プロファイルを編集");
    let remove = tr(lang, "削除");
    let cancel = tr(lang, "キャンセル");
    let cancel_button = || {
        action_button(
            "terminal-profile-cancel",
            cancel,
            cancel,
            !disabled,
            t.surface3,
            t.foreground,
            |s, _| s.remote_settings.terminal_profile = Default::default(),
        )
    };
    let mut rows = vec![];
    let title = if form.open {
        let labels = [tr(lang, "名前"), tr(lang, "コマンド"), tr(lang, "引数")];
        for (i, key) in [
            "terminal-profile-name",
            "terminal-profile-command",
            "terminal-profile-args",
        ]
        .into_iter()
        .enumerate()
        {
            let input = TextInput::new(&form.fields[i])
                .label(labels[i])
                .width(Some(280.0))
                .text_style(type_scale::base())
                .read_only(disabled)
                .on_edit(move |s: &mut State| &mut s.remote_settings.terminal_profile.fields[i])
                .build(kit)
                .key(key)
                .disabled(disabled)
                .shrink()
                .min_w(0.0);
            rows.push(setting_row(
                labels[i],
                (i == 2).then(|| tr(lang, "コマンドに渡すスペース区切りの引数").into()),
                Some(input),
                t,
            ));
        }
        let valid = form.fields[..2].iter().all(|f| !f.text.trim().is_empty());
        let submit = tr(lang, "保存");
        rows.push(
            row()
                .padding(16.)
                .gap(8.)
                .child(cancel_button())
                .child(action_button(
                    "terminal-profile-save",
                    submit,
                    submit,
                    !disabled && valid,
                    t.surface3,
                    t.foreground,
                    |s, _| save(s),
                )),
        );
        if form.id.is_some() {
            tr(lang, "ターミナルプロファイルを編集")
        } else {
            add
        }
    } else {
        let active = !disabled && form.removing.is_none();
        rows.push(row().padding(16.).child(action_button(
            "terminal-profile-add",
            add,
            add,
            active,
            t.surface3,
            t.foreground,
            |s, _| s.remote_settings.terminal_profile.open = true,
        )));
        for entry in profiles(state) {
            let Some(id) = entry["id"].as_str() else {
                continue;
            };
            let name = entry["name"].as_str().unwrap_or_default();
            let command = entry["command"].as_str().unwrap_or_default();
            let args = args_line(&entry);
            let mut hint = format!("{command} {args}").trim_end().to_owned();
            let controls = if form.removing.as_deref() == Some(id) {
                hint = tr(lang, "プロファイルを削除しますか？").into();
                row().gap(8.).child(cancel_button()).child(action_button(
                    "terminal-profile-confirm",
                    remove,
                    remove,
                    !disabled,
                    t.surface3,
                    t.destructive,
                    |s, _| save(s),
                ))
            } else {
                let edit_id = id.to_owned();
                let delete_id = id.to_owned();
                let draft_name = name.to_owned();
                let draft_command = command.to_owned();
                row()
                    .gap(8.)
                    .child(action_button(
                        format!("terminal-profile-edit-{id}"),
                        edit,
                        edit,
                        active,
                        t.surface3,
                        t.foreground,
                        move |s, _| {
                            s.remote_settings.terminal_profile = TerminalProfileEdit {
                                open: true,
                                id: Some(edit_id.clone()),
                                removing: None,
                                fields: [
                                    TextEdit::new(draft_name.clone()),
                                    TextEdit::new(draft_command.clone()),
                                    TextEdit::new(args.clone()),
                                ],
                            }
                        },
                    ))
                    .child(action_button(
                        format!("terminal-profile-remove-{id}"),
                        remove,
                        remove,
                        active,
                        t.surface3,
                        t.destructive,
                        move |s, _| {
                            s.remote_settings.terminal_profile.removing = Some(delete_id.clone())
                        },
                    ))
            };
            rows.push(setting_row(name, Some(hint), Some(controls), t));
        }
        tr(lang, "ターミナルプロファイル")
    };
    col()
        .w_full()
        .gap(24.)
        .child(card("settings-terminal-hooks-card", vec![hooks], t))
        .child(section("settings-terminal-profiles", title, t).child(card(
            "terminal-profiles-card",
            rows,
            t,
        )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;

    #[test]
    fn missing_profiles_use_upstream_defaults_but_empty_stays_empty() {
        let mut state = State::default();
        state.remote_settings.apply_config(json!({}));
        let defaults = profiles(&state);
        assert_eq!(defaults.len(), 4);
        assert_eq!(defaults[2]["args"], json!(["--prompt={{{prompt}}}"]));
        state
            .remote_settings
            .apply_config(json!({"terminalProfiles":[]}));
        assert!(profiles(&state).is_empty());
    }

    #[test]
    fn terminal_hooks_send_only_changed_key() {
        let (mut rt, rx) = config_runtime(
            SettingsSection::Terminals,
            json!({"enableTerminalAgentHooks":false}),
        );
        rt.click("settings-terminal-hooks");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"enableTerminalAgentHooks":true})
            }
        );
    }

    #[test]
    fn profile_edits_replace_list_and_keep_other_fields() {
        let first = json!({"id":"a","name":"Alpha","command":"sh","args":["a b"],"icon":"shell","extra":42});
        let second = json!({"id":"b","name":"Beta","command":"fish","other":true});
        let setup = || {
            config_runtime(
                SettingsSection::Terminals,
                json!({"terminalProfiles":[first,second]}),
            )
        };
        let (mut rt, rx) = setup();
        rt.click("terminal-profile-add");
        for (key, value) in [
            ("terminal-profile-name", " Shell "),
            ("terminal-profile-command", " bash "),
            ("terminal-profile-args", "-i   -l"),
        ] {
            rt.click(key);
            rt.paste(value);
        }
        rt.click("terminal-profile-save");
        let BridgeCommand::SetHostDaemonConfig { server_id, patch } = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(server_id, "test-host");
        let id = patch["terminalProfiles"][2]["id"].as_str().unwrap();
        assert!(id.starts_with("profile_"));
        assert_eq!(
            patch,
            json!({"terminalProfiles":[first,second,{"id":id,"name":"Shell","command":"bash","args":["-i","-l"]}]})
        );

        let (mut rt, rx) = setup();
        rt.click("terminal-profile-edit-a");
        rt.update(|s, _| s.remote_settings.terminal_profile.fields[0] = TextEdit::new("Gamma"));
        rt.frame(0.);
        rt.click("terminal-profile-save");
        let mut edited = first.clone();
        edited["name"] = json!("Gamma");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"terminalProfiles":[edited,second]})
            }
        );

        let (mut rt, rx) = setup();
        rt.click("terminal-profile-remove-a");
        assert!(rx.try_recv().is_err());
        rt.click("terminal-profile-confirm");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"terminalProfiles":[second]})
            }
        );
    }
}
