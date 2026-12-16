use super::*;
use crate::view::action_button;
use rune::TextEdit;
use rune_kit::TextArea;
use serde_json::{Value, json};

pub(super) fn workspaces_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let enabled = state.host_config_bool("/autoArchiveAfterMerge") == Some(true);
    let label = tr(lang, "マージ済みPRのワークスペースをアーカイブ");
    let archive = setting_row(
        label,
        Some(
            tr(
                lang,
                "PRのマージ後、未コミットの変更がないPaseoワークスペースを自動でアーカイブします",
            )
            .into(),
        ),
        Some(switch(
            "settings-auto-archive-after-merge",
            label,
            enabled,
            config_disabled(state),
            t,
            move |s| {
                s.set_host_daemon_config(json!({"autoArchiveAfterMerge": !enabled}));
            },
        )),
        t,
    );
    col()
        .w_full()
        .child(
            section("settings-workspaces-section", tr(lang, "ワークスペース"), t).child(card(
                "settings-workspaces-card",
                vec![archive],
                t,
            )),
        )
        .child(metadata_card(state, t))
}

fn configured(state: &State) -> &[Value] {
    state
        .remote_settings
        .daemon_config
        .as_ref()
        .and_then(|c| c.pointer("/metadataGeneration/providers"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn metadata_card(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let manual = state.remote_settings.metadata_manual_pending || !configured(state).is_empty();
    let description = tr(
        lang,
        "ワークスペースのタイトル、ブランチ名、コミットメッセージ、プルリクエストの下書きに使うモデルと指示を設定します",
    );
    let mode = sidebar_choices(
        lang,
        "metadata-mode",
        tr(lang, "モデルの選択"),
        manual,
        &[(false, "automatic", "自動"), (true, "manual", "手動")],
        |s, manual| {
            if config_disabled(s) {
                return;
            }
            s.remote_settings.metadata_manual_pending = manual && configured(s).is_empty();
            if !manual {
                s.remote_settings.metadata_picker_open = false;
                s.set_host_daemon_config(json!({"metadataGeneration":{"providers":[]}}));
            }
        },
        t,
    );
    let hint = if manual {
        tr(lang, "Paseoが使用するモデルを選びます")
    } else {
        tr(lang, "Paseoが利用可能な高速モデルを選びます")
    };
    let mut rows = vec![
        setting_row(
            tr(lang, "メタデータ生成"),
            Some(description.into()),
            None,
            t,
        ),
        col()
            .w_full()
            .child(mode)
            .child(value_text("metadata-hint", hint, t).px(16.).mb(16.)),
    ];
    if manual {
        rows.push(model_picker(state, t));
    }
    if state.settings_supports("metadataGenerationInstructions") {
        rows.push(instructions(state, t));
    }
    card("metadata-generation", rows, t)
}

fn pick(state: &mut State, provider: &str, model: &str) {
    let mut first = json!({"provider":provider});
    if !model.is_empty() {
        first["model"] = json!(model);
    }
    let mut providers = vec![first];
    providers.extend(configured(state).iter().skip(1).cloned());
    state.remote_settings.metadata_picker_open = false;
    state.set_host_daemon_config(json!({"metadataGeneration":{"providers":providers}}));
}

fn model_picker(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let default = tr(lang, "デフォルト");
    let label = tr(lang, "モデル");
    let selected = configured(state).first().map_or_else(
        || tr(lang, "選択").to_owned(),
        |entry| {
            let provider = entry["provider"].as_str().unwrap_or_default();
            let model = entry["model"].as_str().unwrap_or(default);
            format!("{provider} · {model}")
        },
    );
    let enabled = !config_disabled(state);
    let mut picker = col().w_full().child(setting_row(
        label,
        Some(
            tr(
                lang,
                "このモデルのみを使用します。失敗しても別のモデルは試しません",
            )
            .into(),
        ),
        Some(action_button(
            "metadata-model",
            selected,
            label,
            enabled,
            t.surface2,
            t.foreground,
            |s, _| s.remote_settings.metadata_picker_open = !s.remote_settings.metadata_picker_open,
        )),
        t,
    ));
    if !state.remote_settings.metadata_picker_open {
        return picker;
    }
    let mut choices = col().w_full().padding(16.).gap(6.);
    let available =
        |p: &crate::state::HostProviderView| p.enabled.unwrap_or(true) && p.status == "ready";
    let providers = match &state.host_providers {
        Some(Ok(entries)) if entries.iter().any(available) => entries,
        other => {
            let message = match other {
                None => tr(lang, "読み込み中…"),
                Some(Err(error)) => error.as_str(),
                _ => tr(lang, "このホストで利用できるプロバイダーがありません"),
            };
            return picker.child(choices.child(value_text("metadata-catalog", message, t)));
        }
    };
    for p in providers.iter().filter(|p| available(p)) {
        for (id, name) in
            std::iter::once((String::new(), default.to_owned())).chain(p.models.iter().cloned())
        {
            let provider = p.id.clone();
            let title = format!("{} · {name}", p.label);
            choices.push_child(action_button(
                format!("metadata-model-{provider}-{id}"),
                title.clone(),
                title,
                enabled,
                t.surface2,
                t.foreground,
                move |s, _| pick(s, &provider, &id),
            ));
        }
    }
    picker.push_child(choices);
    picker
}

fn saved(state: &State) -> &str {
    state
        .host_config_str("/metadataGeneration/instructions")
        .unwrap_or_default()
}

fn instructions(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let label = tr(lang, "指示事項");
    let draft = &state.remote_settings.metadata_instructions;
    let disabled = config_disabled(state);
    let save = tr(lang, "保存");
    let cancel = tr(lang, "キャンセル");
    let buttons = row()
        .gap(8.)
        .child(action_button(
            "metadata-cancel",
            cancel,
            cancel,
            !disabled && draft.text != saved(state),
            t.surface2,
            t.foreground,
            |s, _| s.remote_settings.metadata_instructions = TextEdit::new(saved(s)),
        ))
        .child(action_button(
            "metadata-save",
            save,
            save,
            !disabled && draft.text.trim() != saved(state),
            t.surface3,
            t.foreground,
            |s, _| {
                let value = s.remote_settings.metadata_instructions.text.trim();
                if value != saved(s) {
                    let patch = json!({"metadataGeneration":{"instructions":value}});
                    s.set_host_daemon_config(patch);
                }
            },
        ));
    let placeholder = tr(
        lang,
        "例：中国語の簡体字で書いてください。タイトルとコミットで表現を統一し、長いダッシュは使わないでください。",
    );
    let input = TextArea::new(draft)
        .width(None)
        .rows(4)
        .read_only(disabled)
        .return_inserts_newline(true)
        .placeholder(placeholder)
        .label(label)
        .on_edit(|s: &mut State| &mut s.remote_settings.metadata_instructions)
        .build(&crate::theme::kit(t.dark))
        .key("metadata-instructions")
        .disabled(disabled)
        .w_full();
    col()
        .w_full()
        .child(setting_row(
            label,
            Some(tr(lang, "このホストで生成するすべてのメタデータに適用されます").into()),
            Some(buttons),
            t,
        ))
        .child(col().w_full().px(16.).mb(16.).child(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;

    #[test]
    fn archive_switch_sends_only_auto_archive_after_merge() {
        let (mut rt, rx) = config_runtime(
            SettingsSection::Workspaces,
            json!({"autoArchiveAfterMerge":true}),
        );
        rt.click("settings-auto-archive-after-merge");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"autoArchiveAfterMerge":false}),
            }
        );
    }

    fn expected(patch: Value) -> BridgeCommand {
        BridgeCommand::SetHostDaemonConfig {
            server_id: "test-host".into(),
            patch,
        }
    }

    #[test]
    fn automatic_clears_only_providers() {
        let (mut rt, rx) = config_runtime(
            SettingsSection::Workspaces,
            json!({"metadataGeneration":{"providers":[{"provider":"claude"}],"instructions":"keep"}}),
        );
        rt.click("metadata-mode-automatic");
        assert_eq!(
            rx.try_recv().unwrap(),
            expected(json!({"metadataGeneration":{"providers":[]}}))
        );
    }

    #[test]
    fn manual_replaces_first_and_preserves_tail() {
        let tail = json!({"provider":"other","model":"m","thinkingOptionId":"high","future":true});
        let (mut rt, rx) = config_runtime(
            SettingsSection::Workspaces,
            json!({"metadataGeneration":{"providers":[{"provider":"old","thinkingOptionId":"low"},tail]}}),
        );
        let mut mock = State::default();
        crate::state::request_host_providers(&mut mock);
        rt.update(|s, _| s.host_providers = mock.host_providers.clone());
        rt.frame(0.);
        rt.click("metadata-model");
        rt.click("metadata-model-claude-sonnet");
        assert_eq!(
            rx.try_recv().unwrap(),
            expected(
                json!({"metadataGeneration":{"providers":[{"provider":"claude","model":"sonnet"},tail]}})
            )
        );
    }

    #[test]
    fn metadata_picker_keeps_unavailable_selection_but_only_offers_ready_providers() {
        let (mut rt, _rx) = config_runtime(
            SettingsSection::Workspaces,
            json!({"metadataGeneration":{"providers":[{"provider":"old","model":"legacy"}]}}),
        );
        let mut mock = State::default();
        crate::state::request_host_providers(&mut mock);
        let mut entries = mock.host_providers.unwrap().unwrap();
        entries[0].enabled = None;
        let mut old = entries[0].clone();
        old.id = "old".into();
        old.status = "unavailable".into();
        let mut disabled = entries[0].clone();
        disabled.id = "disabled".into();
        disabled.enabled = Some(false);
        entries.extend([old, disabled]);
        rt.update(|s, _| s.host_providers = Some(Ok(entries.clone())));
        rt.frame(0.);
        rt.click("metadata-model");
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("old · legacy"))
        );
        assert!(rt.find("metadata-model-claude-sonnet").is_some());
        assert!(rt.find("metadata-model-old-").is_none());
        assert!(rt.find("metadata-model-disabled-sonnet").is_none());
    }

    #[test]
    fn manual_waits_for_selection_and_omits_default_model() {
        let (mut rt, rx) = config_runtime(SettingsSection::Workspaces, json!({}));
        let mut mock = State::default();
        crate::state::request_host_providers(&mut mock);
        rt.update(|s, _| s.host_providers = mock.host_providers.clone());
        rt.frame(0.);
        assert!(rt.find("metadata-model").is_none());
        rt.click("metadata-mode-manual");
        rt.click("metadata-model");
        assert!(rx.try_recv().is_err());
        rt.click("metadata-model-claude-");
        assert_eq!(
            rx.try_recv().unwrap(),
            expected(json!({"metadataGeneration":{"providers":[{"provider":"claude"}]}}))
        );
    }

    #[test]
    fn instructions_require_feature_and_save_trimmed_changes_only() {
        let (mut rt, rx) = config_runtime(
            SettingsSection::Workspaces,
            json!({"metadataGeneration":{"instructions":"original"}}),
        );
        assert!(rt.find("metadata-instructions").is_none());
        rt.update(|s, _| {
            s.server_info
                .as_mut()
                .unwrap()
                .features
                .insert("metadataGenerationInstructions".into());
            s.remote_settings.metadata_instructions = TextEdit::new(" original ");
        });
        rt.frame(0.);
        assert!(rt.find("metadata-instructions").is_some());
        rt.click("metadata-save");
        assert!(rx.try_recv().is_err());
        rt.click("metadata-cancel");
        rt.update(|s, _| assert_eq!(s.remote_settings.metadata_instructions.text, "original"));
        rt.update(|s, _| {
            s.remote_settings.metadata_instructions = TextEdit::new(
                "  title
branch  ",
            )
        });
        rt.frame(0.);
        rt.click("metadata-save");
        assert_eq!(
            rx.try_recv().unwrap(),
            expected(json!({"metadataGeneration":{"instructions":"title
branch"}}))
        );
    }
}
