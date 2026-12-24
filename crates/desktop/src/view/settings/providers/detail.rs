use super::*;
use crate::bridge::BridgeCommand;
use crate::state::send_host_command;
use crate::view::action_button;
use rune_kit::{Dialog, Kit, TextInput};
use serde_json::{Value, json};

fn send(state: &mut State, command: BridgeCommand) {
    let lang = state.settings.lang();
    if state.settings_target_server_id().is_none() || !state.settings_online() {
        state.provider_settings.error = Some(tr(lang, "ホストが利用できません").into());
        return;
    }
    if state.provider_settings.busy {
        return;
    }
    let sent = send_host_command(state, command);
    state.provider_settings.busy = sent;
    state.provider_settings.error = (!sent).then(|| tr(lang, "ホストが利用できません").into());
}

fn patch(state: &mut State, value: Value) {
    let server_id = state
        .settings_target_server_id()
        .unwrap_or_default()
        .to_owned();
    let patch = serde_json::from_value(value).expect("provider patch");
    send(
        state,
        BridgeCommand::PatchHostProviders { server_id, patch },
    );
}

fn update(state: &mut State, fields: Value) {
    if let Some(id) = state.provider_settings.selected.clone() {
        patch(state, json!({"providers":{(id):fields}}));
    }
}

pub(super) fn render(
    state: &State,
    p: &HostProviderView,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let settings = &state.provider_settings;
    let feature = |name: &str| state.settings_supports(name);
    let config = settings.config.as_ref().and_then(|all| all.get(&p.id));
    let enabled = p.enabled.unwrap_or(true);
    let mut summary_rows = vec![
        provider_row(state, lang, p, t),
        setting_row(
            tr(lang, "有効"),
            None,
            Some(switch(
                "provider-enabled",
                tr(lang, "有効"),
                enabled,
                settings.busy,
                t,
                move |s| update(s, json!({"enabled":!enabled})),
            )),
            t,
        ),
    ];
    if let Some(extends) = config
        .and_then(|c| c["extends"].as_str())
        .filter(|s| !s.is_empty())
    {
        summary_rows.push(setting_row(
            tr(lang, "継承元"),
            Some(extends.to_owned()),
            None,
            t,
        ));
    }
    if let Some(cmd) = config.and_then(|c| c["command"].as_array()) {
        let joined = cmd
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            summary_rows.push(setting_row(tr(lang, "コマンド"), Some(joined), None, t));
        }
    }
    let mut body = page("provider-detail", &p.label, p.description.as_deref(), t)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .child(action_button(
                    "provider-back",
                    tr(lang, "← プロバイダー"),
                    tr(lang, "プロバイダーに戻る"),
                    true,
                    t.surface1,
                    t.foreground,
                    |s, _| s.provider_settings.select(None),
                ))
                .child(action_button(
                    "provider-refresh",
                    tr(lang, "再読み込み"),
                    tr(lang, "再読み込み"),
                    !settings.busy,
                    t.surface1,
                    t.foreground,
                    |s, _| {
                        let server_id =
                            s.settings_target_server_id().unwrap_or_default().to_owned();
                        if let Some(provider) = s.provider_settings.selected.clone() {
                            send(
                                s,
                                BridgeCommand::RefreshHostProvider {
                                    server_id,
                                    provider,
                                },
                            );
                        }
                    },
                )),
        )
        .children(
            settings
                .error
                .as_ref()
                .map(|e| message_row("provider-error".into(), e.clone(), t.status_danger, true)),
        )
        .child(card("provider-summary", summary_rows, t))
        .children(account::render(state, p, t, kit, layer));

    if enabled
        && !matches!(
            p.status.as_str(),
            "unavailable" | "not-installed" | "notInstalled"
        )
        && settings.config.is_some()
    {
        let overrides = config.unwrap_or(&Value::Null);
        let additional = configured_models(state, "additionalModels");
        if feature("providerShownModels") && p.status != "error" && !p.models.is_empty() {
            body = body.child(discovered(state, p, overrides, t));
        }
        body = body.child(custom(state, p, additional, t, kit));
    }
    if feature("providerRemoval")
        && p.source.as_deref() == Some("custom")
        && config.is_some_and(|c| {
            c["extends"].as_str().is_some_and(|v| !v.is_empty())
                || matches!(p.id.as_str(), "fx" | "goose" | "hermes" | "hoplite")
        })
    {
        if settings.confirm_remove {
            confirm(lang, &p.label, t, kit, layer);
        }
        body = body.child(row().justify_end().child(action_button(
            "provider-remove",
            tr(lang, "プロバイダーを削除"),
            tr(lang, "プロバイダーを削除"),
            !settings.busy,
            t.destructive,
            Color::WHITE,
            |s, _| s.provider_settings.confirm_remove = true,
        )));
    }
    body
}

fn configured_models(state: &State, key: &str) -> Vec<Value> {
    let settings = &state.provider_settings;
    settings
        .selected
        .as_ref()
        .and_then(|id| settings.config.as_ref()?[id][key].as_array())
        .cloned()
        .unwrap_or_default()
}

fn discovered(state: &State, p: &HostProviderView, config: &Value, t: &Theme) -> El {
    let lang = state.settings.lang();
    let busy = state.provider_settings.busy;
    let shown = config["shownModels"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let hint = if shown.is_empty() {
        tr(lang, "すべてのモデルを表示").into()
    } else {
        tr(lang, "選択したモデルを優先して表示").into()
    };
    let mut rows = vec![setting_row(
        tr(lang, "モデル"),
        Some(hint),
        Some(action_button(
            "provider-reset",
            tr(lang, "リセット"),
            tr(lang, "すべてのモデルを表示"),
            !busy && !shown.is_empty(),
            t.surface3,
            t.foreground,
            |s, _| update(s, json!({"shownModels":[]})),
        )),
        t,
    )];
    for (id, label) in &p.models {
        let checked = shown.iter().any(|v| v == id);
        let model_id = id.clone();
        rows.push(setting_row(
            label,
            Some(id.clone()),
            Some(switch(
                format!("show-model-{id}"),
                label.clone(),
                checked,
                busy,
                t,
                move |s| {
                    let mut next = configured_models(s, "shownModels");
                    if checked {
                        next.retain(|v| v != &model_id);
                    } else {
                        next.push(json!(model_id));
                    }
                    update(s, json!({"shownModels":next}));
                },
            )),
            t,
        ));
    }
    card("provider-models", rows, t)
}

fn custom(state: &State, p: &HostProviderView, models: Vec<Value>, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let settings = &state.provider_settings;
    let mut rows = vec![setting_row(tr(lang, "カスタムモデル"), None, None, t)];
    for model in &models {
        let Some(id) = model["id"].as_str() else {
            continue;
        };
        let model_id = id.to_owned();
        rows.push(setting_row(
            model["label"].as_str().unwrap_or(id),
            Some(id.into()),
            Some(action_button(
                format!("delete-model-{id}"),
                tr(lang, "削除"),
                trf(lang, "{0} を削除", &[id]),
                !settings.busy,
                t.surface3,
                t.status_danger,
                move |s, _| {
                    let mut next = configured_models(s, "additionalModels");
                    next.retain(|m| m["id"] != model_id);
                    update(s, json!({"additionalModels":next}));
                },
            )),
            t,
        ));
    }
    let id = settings.model_id.text.trim();
    let duplicate =
        models.iter().any(|m| m["id"] == id) || p.models.iter().any(|(key, _)| key == id);
    let input = TextInput::new(&settings.model_id)
        .placeholder(tr(lang, "モデル ID"))
        .label(tr(lang, "モデル ID"))
        .on_edit(|s: &mut State| &mut s.provider_settings.model_id)
        .build(kit)
        .key("model-id")
        .grow(1.0)
        .min_w(0.0);
    let label = TextInput::new(&settings.model_label)
        .placeholder(tr(lang, "表示名（任意）"))
        .label(tr(lang, "表示名"))
        .on_edit(|s: &mut State| &mut s.provider_settings.model_label)
        .build(kit)
        .key("model-label")
        .grow(1.0)
        .min_w(0.0);
    rows.push(
        row()
            .w_full()
            .padding(12.0)
            .center_y()
            .gap(8.0)
            .child(input)
            .child(label)
            .child(action_button(
                "add-model",
                tr(lang, "追加"),
                tr(lang, "モデルを追加"),
                !settings.busy && !id.is_empty() && !duplicate,
                t.surface3,
                t.foreground,
                move |s, _| {
                    let id = s.provider_settings.model_id.text.trim();
                    let label = s.provider_settings.model_label.text.trim();
                    let mut next = models.clone();
                    next.push(json!({"id":id,"label":if label.is_empty(){id}else{label}}));
                    update(s, json!({"additionalModels":next}));
                },
            )),
    );
    if duplicate {
        rows.push(message_row(
            "duplicate-model".into(),
            tr(lang, "このモデル ID は登録済みです").into(),
            t.status_danger,
            true,
        ));
    }
    card("provider-custom", rows, t)
}

fn confirm(lang: Lang, label: &str, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let title = trf(lang, "{0} を削除しますか？", &[label]);
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "provider-cancel",
            tr(lang, "キャンセル"),
            tr(lang, "キャンセル"),
            true,
            t.surface3,
            t.foreground,
            |s, _| s.provider_settings.confirm_remove = false,
        ))
        .child(action_button(
            "provider-confirm",
            tr(lang, "削除"),
            tr(lang, "削除"),
            true,
            t.destructive,
            Color::WHITE,
            |s, _| {
                s.provider_settings.confirm_remove = false;
                if let Some(id) = s.provider_settings.selected.clone() {
                    patch(s, json!({"removeProviders":[id]}));
                }
            },
        ));
    Dialog::new("provider-remove-dialog", title.clone())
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
                    text(tr(
                        lang,
                        "config.json からプロバイダーを削除します。この操作は取り消せません。",
                    ))
                    .w_full()
                    .wrap()
                    .font(type_scale::base())
                    .color(t.foreground_muted),
                ),
        )
        .footer(actions)
        .on_close(|s: &mut State| s.provider_settings.confirm_remove = false)
        .build(kit, layer);
}
