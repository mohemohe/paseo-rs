use super::*;
use crate::view::action_button;
use rune::TextEdit;
use rune_kit::{Kit, Menu, MenuItem, TextArea, TextInput};
use serde_json::{Value, json};

#[derive(Default)]
pub(crate) struct AgentProfileEdit {
    open: bool,
    id: Option<String>,
    name: TextEdit,
    provider: String,
    model: TextEdit,
    mode: TextEdit,
    thinking: TextEdit,
    prompt: TextEdit,
    notes: TextEdit,
    menu: Option<&'static str>,
}

fn profiles(state: &State) -> &[Value] {
    state
        .remote_settings
        .daemon_config
        .as_ref()
        .and_then(|c| c["agentProfiles"].as_array())
        .map_or(&[], Vec::as_slice)
}

fn providers(state: &State) -> &[crate::state::HostProviderView] {
    match &state.host_providers {
        Some(Ok(entries)) => entries,
        _ => &[],
    }
}

fn edit(state: &mut State, profile: &Value) {
    let field = |key: &str| TextEdit::new(profile[key].as_str().unwrap_or_default());
    state.remote_settings.agent_profile = AgentProfileEdit {
        open: true,
        id: profile["id"].as_str().map(str::to_owned),
        name: field("name"),
        provider: profile["provider"]
            .as_str()
            .or_else(|| providers(state).first().map(|p| p.id.as_str()))
            .unwrap_or_default()
            .into(),
        model: field("model"),
        mode: field("modeId"),
        thinking: field("thinkingOptionId"),
        prompt: field("systemPrompt"),
        notes: field("notes"),
        menu: None,
    };
}

fn save(state: &mut State) {
    let draft = &state.remote_settings.agent_profile;
    let mut list = profiles(state).to_vec();
    let profile = if let Some(id) = &draft.id {
        let Some(entry) = list.iter_mut().find(|p| p["id"] == id.as_str()) else {
            return;
        };
        if entry["provider"] != draft.provider.as_str() {
            // Upstream sends explicit empty options and omits the legacy patch.
            entry["options"] = json!({});
            entry.as_object_mut().unwrap().remove("featureValues");
        }
        entry
    } else {
        list.push(json!({"id":profile_id("agent_profile")}));
        list.last_mut().unwrap()
    };
    profile["name"] = json!(draft.name.text.trim());
    profile["provider"] = json!(draft.provider);
    for (key, field) in [
        ("model", &draft.model),
        ("modeId", &draft.mode),
        ("thinkingOptionId", &draft.thinking),
        ("systemPrompt", &draft.prompt),
        ("notes", &draft.notes),
    ] {
        let value = field.text.trim();
        // Omitting a stored prompt tells the daemon to retain it. Clear it explicitly.
        if value.is_empty() && !(key == "systemPrompt" && profile[key].is_string()) {
            profile.as_object_mut().unwrap().remove(key);
        } else {
            profile[key] = json!(value);
        }
    }
    state.set_host_daemon_config(json!({"agentProfiles":list}));
    if state.remote_settings.daemon_config_saving {
        state.remote_settings.agent_profile = AgentProfileEdit::default();
    }
}

pub(super) fn agent_profiles_page(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let enabled = !config_disabled(state);
    if state.remote_settings.agent_profile.open {
        return form(state, t, kit, layer);
    }
    let add = tr(lang, "新しいプロファイル");
    let edit_label = tr(lang, "プロファイルを編集");
    let remove = tr(lang, "削除");
    let mut content = col()
        .w_full()
        .gap(12.)
        .child(row().w_full().justify_end().child(action_button(
            "agent-profile-add",
            add,
            add,
            enabled && !providers(state).is_empty(),
            t.surface3,
            t.foreground,
            |s, _| edit(s, &Value::Null),
        )));
    if providers(state).is_empty() {
        let message = match &state.host_providers {
            None => tr(lang, "読み込み中…"),
            Some(Err(error)) => error.as_str(),
            _ => tr(lang, "このホストで利用できるプロバイダーがありません"),
        };
        content.push_child(value_text("agent-profile-providers", message, t));
    }
    let rows = profiles(state)
        .iter()
        .map(|p| {
            let id = p["id"].as_str().unwrap_or_default().to_owned();
            let editing = id.clone();
            let actions = row()
                .gap(8.)
                .child(action_button(
                    format!("agent-profile-edit-{id}"),
                    edit_label,
                    edit_label,
                    enabled,
                    t.surface3,
                    t.foreground,
                    move |s, _| {
                        if let Some(entry) =
                            profiles(s).iter().find(|p| p["id"] == editing).cloned()
                        {
                            edit(s, &entry);
                        }
                    },
                ))
                .child(action_button(
                    format!("agent-profile-delete-{id}"),
                    remove,
                    remove,
                    enabled,
                    t.surface3,
                    t.destructive,
                    move |s, _| {
                        let mut list = profiles(s).to_vec();
                        list.retain(|p| p["id"] != id);
                        s.set_host_daemon_config(json!({"agentProfiles":list}));
                    },
                ));
            let provider = p["provider"].as_str().unwrap_or_default();
            let model = p["model"].as_str().unwrap_or(tr(lang, "デフォルト"));
            setting_row(
                p["name"].as_str().unwrap_or_default(),
                Some(format!("{provider} · {model}")),
                Some(actions),
                t,
            )
        })
        .collect::<Vec<_>>();
    if !rows.is_empty() {
        content.push_child(card("agent-profile-list", rows, t));
    }
    content
}

fn form(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let draft = &state.remote_settings.agent_profile;
    let disabled = config_disabled(state);
    let input = |key: &str,
                 label: &'static str,
                 field: &TextEdit,
                 access: fn(&mut AgentProfileEdit) -> &mut TextEdit,
                 multiline: bool| {
        let control = if multiline {
            TextArea::new(field)
                .width(None)
                .auto_grow(2, 5)
                .label(label)
                .return_inserts_newline(true)
                .read_only(disabled)
                .on_edit(move |s: &mut State| access(&mut s.remote_settings.agent_profile))
                .build(kit)
                .w_full()
        } else {
            TextInput::new(field)
                .label(label)
                .width(Some(320.))
                .text_style(type_scale::base())
                .read_only(disabled)
                .on_edit(move |s: &mut State| access(&mut s.remote_settings.agent_profile))
                .build(kit)
        }
        .key(format!("agent-profile-{key}"))
        .disabled(disabled)
        .shrink()
        .min_w(0.);
        if multiline {
            col()
                .w_full()
                .padding(16.)
                .gap(8.)
                .child(text(label).font(type_scale::base()).color(t.foreground))
                .child(control)
        } else {
            setting_row(label, None, Some(control), t)
        }
    };
    let mut choice =
        |key: &'static str, label: &'static str, current: &str, options: Vec<(String, String)>| {
            let open = draft.menu == Some(key);
            let display = options
                .iter()
                .find(|(id, _)| id == current)
                .map_or(current, |(_, name)| name);
            let trigger = row()
                .key(format!("agent-profile-{key}"))
                .role("button")
                .label(label)
                .focusable(!disabled)
                .disabled(disabled)
                .center_y()
                .gap(8.)
                .px(12.)
                .py(6.)
                .radius(6.)
                .fill(t.surface2)
                .hover_fill(t.surface_hover)
                .child(
                    text(display.to_owned())
                        .font(type_scale::base())
                        .color(t.foreground)
                        .shrink()
                        .min_w(0.)
                        .truncate(),
                )
                .child(icon(&icons::CHEVRON_DOWN, 16.).color(t.foreground_muted))
                .on_press(move |s: &mut State| {
                    s.remote_settings.agent_profile.menu = (!open).then_some(key)
                });
            let mut menu = Menu::new(format!("agent-profile-{key}-menu"))
                .label(label)
                .trigger(trigger)
                .open(open && !disabled)
                .min_width(190.);
            for (id, name) in options {
                menu = menu.item(
                    MenuItem::new(name)
                        .key(format!("agent-profile-{key}-{id}"))
                        .checked(id == current)
                        .on_select(move |s: &mut State| {
                            let draft = &mut s.remote_settings.agent_profile;
                            draft.menu = None;
                            if key == "model" {
                                draft.model = TextEdit::new(&id);
                            } else if draft.provider != id {
                                draft.provider.clone_from(&id);
                                draft.model = TextEdit::default();
                                draft.mode = TextEdit::default();
                                draft.thinking = TextEdit::default();
                            }
                        }),
                );
            }
            let control = menu
                .on_close(|s: &mut State| s.remote_settings.agent_profile.menu = None)
                .build(kit, layer);
            setting_row(label, None, Some(control), t)
        };
    let providers = providers(state);
    let provider = choice(
        "provider",
        match lang {
            Lang::Ja => tr(lang, "プロバイダー"),
            Lang::En => tr(lang, "プロバイダー名"),
        },
        &draft.provider,
        providers
            .iter()
            .map(|p| (p.id.clone(), p.label.clone()))
            .collect(),
    );
    let model = if let Some(p) = providers
        .iter()
        .find(|p| p.id == draft.provider && !p.models.is_empty())
    {
        let mut options = vec![(String::new(), tr(lang, "デフォルト").to_owned())];
        options.extend_from_slice(&p.models);
        choice("model", tr(lang, "モデル"), &draft.model.text, options)
    } else {
        input(
            "model",
            tr(lang, "モデル"),
            &draft.model,
            |d| &mut d.model,
            false,
        )
    };
    let cancel = tr(lang, "キャンセル");
    let submit = tr(lang, "保存");
    let actions = row()
        .w_full()
        .justify_end()
        .gap(8.)
        .child(action_button(
            "agent-profile-cancel",
            cancel,
            cancel,
            !disabled,
            t.surface3,
            t.foreground,
            |s, _| s.remote_settings.agent_profile = AgentProfileEdit::default(),
        ))
        .child(action_button(
            "agent-profile-save",
            submit,
            submit,
            !disabled && !draft.name.text.trim().is_empty() && !draft.provider.is_empty(),
            t.surface3,
            t.foreground,
            |s, _| save(s),
        ));
    col()
        .w_full()
        .gap(12.)
        .child(card(
            "agent-profile-form",
            vec![
                input(
                    "name",
                    tr(lang, "名前"),
                    &draft.name,
                    |d| &mut d.name,
                    false,
                ),
                provider,
                model,
                input(
                    "mode",
                    tr(lang, "モード"),
                    &draft.mode,
                    |d| &mut d.mode,
                    false,
                ),
                input(
                    "thinking",
                    tr(lang, "思考"),
                    &draft.thinking,
                    |d| &mut d.thinking,
                    false,
                ),
                input(
                    "prompt",
                    tr(lang, "システムプロンプト"),
                    &draft.prompt,
                    |d| &mut d.prompt,
                    true,
                ),
                input(
                    "notes",
                    tr(lang, "使用する場面"),
                    &draft.notes,
                    |d| &mut d.notes,
                    true,
                ),
            ],
            t,
        ))
        .child(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;

    #[test]
    fn create_edit_delete_keep_the_full_array_and_unknown_fields() {
        let original = json!({
            "id":"a", "name":"Review", "provider":"claude", "icon":"star",
            "color":"red", "featureValues":{"a":true},"options":{"b":1},"future":[1],
            "systemPrompt":"Clear me"
        });
        let other = json!({"id":"b","name":"Build","provider":"codex","model":"m"});
        let config = json!({"agentProfiles":[original,other]});
        let (mut rt, rx) = config_runtime(SettingsSection::AgentProfiles, config);
        rt.set_viewport((1280., 1400.), 1.);
        let mut mock = State::default();
        crate::state::request_host_providers(&mut mock);
        rt.update(|s, _| s.host_providers = mock.host_providers.clone());
        rt.frame(0.);
        let next = || {
            let BridgeCommand::SetHostDaemonConfig { server_id, patch } = rx.try_recv().unwrap()
            else {
                panic!("expected profile patch")
            };
            assert_eq!(server_id, "test-host");
            patch
        };
        rt.click("agent-profile-add");
        rt.click("agent-profile-name");
        rt.paste("Test");
        rt.click("agent-profile-model");
        rt.click("agent-profile-model-sonnet");
        rt.click("agent-profile-save");
        let patch = next();
        let id = patch["agentProfiles"][2]["id"].as_str().unwrap();
        assert!(id.starts_with("agent_profile_"));
        assert_eq!(
            patch,
            json!({"agentProfiles":[original,other,{
                "id":id,"name":"Test","provider":"claude","model":"sonnet"
            }]})
        );

        rt.update(|s, _| s.remote_settings.daemon_config_saving = false);
        rt.frame(0.);
        rt.click("agent-profile-edit-a");
        rt.update(|s, _| {
            let draft = &mut s.remote_settings.agent_profile;
            draft.name = TextEdit::new("Updated");
            draft.mode = TextEdit::new("plan");
            draft.thinking = TextEdit::new("high");
            draft.prompt = TextEdit::default();
            draft.notes = TextEdit::new("Review changes");
        });
        rt.frame(0.);
        rt.click("agent-profile-save");
        let mut edited = original;
        edited["name"] = json!("Updated");
        edited["modeId"] = json!("plan");
        edited["thinkingOptionId"] = json!("high");
        edited["systemPrompt"] = json!("");
        edited["notes"] = json!("Review changes");
        assert_eq!(next(), json!({"agentProfiles":[edited,other]}));

        rt.update(|s, _| s.remote_settings.daemon_config_saving = false);
        rt.frame(0.);
        rt.click("agent-profile-edit-a");
        rt.update(|s, _| s.remote_settings.agent_profile.provider = "codex".into());
        rt.frame(0.);
        rt.click("agent-profile-save");
        assert_eq!(next(), json!({"agentProfiles":[{
            "id":"a","name":"Review","provider":"codex","icon":"star",
            "color":"red","options":{},"future":[1],"systemPrompt":"Clear me"
        },other]}));

        rt.update(|s, _| s.remote_settings.daemon_config_saving = false);
        rt.frame(0.);
        rt.click("agent-profile-delete-a");
        assert_eq!(next(), json!({"agentProfiles":[other]}));
    }
}
