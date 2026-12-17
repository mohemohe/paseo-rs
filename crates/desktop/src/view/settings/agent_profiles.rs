use super::*;
use crate::agent_profile_appearance::{
    PROFILE_COLOR_KEYS, PROFILE_ICON_KEYS, profile_color, profile_icon,
};
use crate::view::action_button;
use crate::view::workspace::provider_icon;
use paseo_protocol::{AgentOptionControl, ProviderDraftConfig, ProviderOptions};
use rune::TextEdit;
use rune_kit::{Kit, Menu, MenuItem, TextArea, TextInput};
use serde_json::{Value, json};
use std::collections::BTreeSet;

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
    menu: Option<String>,
    search: TextEdit,
    drag: Option<(usize, usize)>,
    picker: bool,
    icon: Option<String>,
    color: Option<String>,
    controls: Option<Vec<AgentOptionControl>>,
    options_edited: bool,
    own: ProviderOptions,
    effective: ProviderOptions,
    drawn: BTreeSet<String>,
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

fn control_key(control: &AgentOptionControl) -> &str {
    match control {
        AgentOptionControl::Toggle { key, .. } | AgentOptionControl::Select { key, .. } => key,
    }
}

impl AgentProfileEdit {
    pub(crate) fn apply_controls(
        &mut self,
        controls: Vec<AgentOptionControl>,
        options: ProviderOptions,
    ) {
        if !self.open {
            return;
        }
        self.drawn
            .extend(controls.iter().map(|c| control_key(c).to_owned()));
        self.controls = Some(controls);
        self.effective = options;
    }

    fn options(&self) -> ProviderOptions {
        let Some(controls) = &self.controls else {
            return self.own.clone();
        };
        self.own
            .iter()
            .filter(|(key, _)| {
                !self.drawn.contains(*key)
                    || controls.iter().any(|c| control_key(c) == key.as_str())
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn select_provider(&mut self, provider: &str) {
        if self.provider != provider {
            provider.clone_into(&mut self.provider);
            self.model = TextEdit::default();
            self.mode = TextEdit::default();
            self.thinking = TextEdit::default();
            self.controls = None;
            self.own.clear();
            self.drawn.clear();
        }
    }

    fn close(&mut self) {
        *self = Self {
            search: std::mem::take(&mut self.search),
            ..Self::default()
        };
    }
}

fn request_controls(state: &mut State) {
    let draft = &mut state.remote_settings.agent_profile;
    if draft.provider.is_empty() {
        state.remote_settings.profile_controls_request = None;
        return;
    }
    let field = |e: &TextEdit| {
        let v = e.text.trim();
        (!v.is_empty()).then(|| v.to_owned())
    };
    let options = draft.options();
    draft.controls = None;
    let request = ProviderDraftConfig {
        provider: draft.provider.clone(),
        cwd: "~".into(),
        model: field(&draft.model),
        mode_id: field(&draft.mode),
        thinking_option_id: field(&draft.thinking),
        feature_values: None,
        provider_options: (!options.is_empty()).then_some(options),
    };
    state.fetch_host_provider_controls(request);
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
        search: std::mem::take(&mut state.remote_settings.agent_profile.search),
        icon: profile["icon"].as_str().map(str::to_owned),
        color: profile["color"].as_str().map(str::to_owned),
        own: ["featureValues", "options"]
            .into_iter()
            .filter_map(|key| profile[key].as_object())
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        ..Default::default()
    };
    request_controls(state);
}

fn save(state: &mut State) {
    let draft = &state.remote_settings.agent_profile;
    if draft.name.text.trim().is_empty() || draft.provider.trim().is_empty() {
        return;
    }
    let mut list = profiles(state).to_vec();
    let profile = if let Some(id) = &draft.id {
        let Some(entry) = list.iter_mut().find(|p| p["id"] == id.as_str()) else {
            return;
        };
        entry
    } else {
        list.push(json!({"id":profile_id("agent_profile")}));
        list.last_mut().unwrap()
    };
    // Some([]) is a successful fetch. Pending and failed requests leave controls unset.
    if draft.options_edited
        || draft.controls.is_some()
        || profile["provider"] != draft.provider.as_str()
    {
        profile["options"] = json!(draft.options());
        profile.as_object_mut().unwrap().remove("featureValues");
    }
    for (key, value) in [("icon", &draft.icon), ("color", &draft.color)] {
        if let Some(value) = value {
            profile[key] = json!(value);
        } else {
            profile.as_object_mut().unwrap().remove(key);
        }
    }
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
        state.remote_settings.agent_profile.close();
    }
}

fn matches_profile(profile: &Value, query: &str) -> bool {
    query.is_empty()
        || ["name", "systemPrompt", "notes", "model", "provider"]
            .iter()
            .any(|key| {
                profile[*key]
                    .as_str()
                    .is_some_and(|v| v.to_lowercase().contains(query))
            })
}

fn duplicate(state: &mut State, id: &str) {
    let mut list = profiles(state).to_vec();
    let Some(index) = list.iter().position(|p| p["id"] == id) else {
        return;
    };
    let mut copy = list[index].clone();
    copy["id"] = json!(profile_id("agent_profile"));
    copy["name"] = json!(trf(
        state.settings.lang(),
        "{0}（コピー）",
        &[copy["name"].as_str().unwrap_or_default()]
    ));
    list.insert(index + 1, copy.clone());
    state.set_host_daemon_config(json!({"agentProfiles":list}));
    if state.remote_settings.daemon_config_saving {
        edit(state, &copy);
    }
}

#[derive(Clone, Copy)]
enum Move {
    Up,
    Down,
    Top,
}

impl Move {
    fn destination(self, index: usize, len: usize) -> Option<usize> {
        match self {
            Self::Up => index.checked_sub(1),
            Self::Down => (index + 1 < len).then_some(index + 1),
            Self::Top => (index > 0).then_some(0),
        }
    }

    fn apply(self, state: &mut State, id: &str) {
        let list = profiles(state);
        if let Some(from) = list.iter().position(|p| p["id"] == id)
            && let Some(to) = self.destination(from, list.len())
        {
            reorder(state, from, to);
        }
    }
}

fn reorder(state: &mut State, from: usize, to: usize) {
    let list = profiles(state);
    let query = state.remote_settings.agent_profile.search.text.trim();
    if from == to || from >= list.len() || to >= list.len() || !query.is_empty() {
        return;
    }
    let mut list = list.to_vec();
    let item = list.remove(from);
    list.insert(to, item);
    state.set_host_daemon_config(json!({"agentProfiles":list}));
}

fn visible_profile_drop(card: [f32; 4], viewport: [f32; 4], x: f32, y: f32) -> bool {
    [card, viewport]
        .into_iter()
        .all(|[left, top, width, height]| {
            (left..left + width).contains(&x) && (top..top + height).contains(&y)
        })
}

fn drag_handle(index: usize, bottoms: std::rc::Rc<Vec<(usize, f32)>>, t: &Theme) -> El {
    let key = format!("agent-profile-drag-{index}");
    // Drag coordinates are local to the handle. Row heights vary with wrapped actions.
    let [origin_x, origin_y, _, _] = rune::memo::layout(&key).unwrap_or_default();
    let bounds =
        rune::memo::layout("agent-profile-list").zip(rune::memo::layout("settings-scroll"));
    row()
        .key(key)
        .size(24., 24.)
        .center_y()
        .child(text("⠿").color(t.foreground_muted))
        .claims_drag_axis(false)
        .on_drag(move |s: &mut State, drag, _| {
            let active = &mut s.remote_settings.agent_profile.drag;
            match drag.phase {
                rune::Phase::Down => *active = Some((index, index)),
                rune::Phase::Move => {
                    if let Some((_, target)) = active
                        && let Some(&(index, _)) = bottoms
                            .iter()
                            .find(|(_, bottom)| origin_y + drag.y < *bottom)
                            .or_else(|| bottoms.last())
                    {
                        *target = index;
                    }
                }
                rune::Phase::Up => {
                    if let Some((from, to)) = active.take()
                        && !drag.cancelled()
                        && let Some((card, viewport)) = bounds
                        && visible_profile_drop(
                            card,
                            viewport,
                            origin_x + drag.x,
                            origin_y + drag.y,
                        )
                    {
                        reorder(s, from, to);
                    }
                }
            }
        })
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
    let draft = &state.remote_settings.agent_profile;
    let query = draft.search.text.trim();
    let normalized = query.to_lowercase();
    if !profiles(state).is_empty() {
        let label = tr(lang, "プロファイルを検索");
        content.push_child(
            TextInput::new(&draft.search)
                .label(label)
                .placeholder(label)
                .width(None)
                .text_style(type_scale::base())
                .on_edit(|s: &mut State| &mut s.remote_settings.agent_profile.search)
                .build(kit)
                .key("agent-profile-search")
                .w_full(),
        );
    }
    let draggable = enabled && query.is_empty();
    let bottoms = std::rc::Rc::new(
        (0..profiles(state).len())
            .filter_map(|i| {
                rune::memo::layout(&format!("agent-profile-row-{i}")).map(|[_, y, _, h]| (i, y + h))
            })
            .collect::<Vec<_>>(),
    );
    let rows = profiles(state)
        .iter()
        .enumerate()
        .filter(|(_, p)| matches_profile(p, &normalized))
        .map(|(index, p)| {
            let id = p["id"].as_str().unwrap_or_default().to_owned();
            let editing = id.clone();
            let copying = id.clone();
            let duplicate_label = tr(lang, "複製");
            let mut actions = row()
                .flex_wrap()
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
                    format!("agent-profile-duplicate-{id}"),
                    duplicate_label,
                    duplicate_label,
                    enabled,
                    t.surface3,
                    t.foreground,
                    move |s, _| duplicate(s, &copying),
                ));
            for (direction, key, label) in [
                (Move::Up, "up", "上に移動"),
                (Move::Down, "down", "下に移動"),
                (Move::Top, "top", "先頭に移動"),
            ] {
                if direction
                    .destination(index, profiles(state).len())
                    .is_some()
                {
                    let target = id.clone();
                    let label = tr(lang, label);
                    actions.push_child(action_button(
                        format!("agent-profile-{key}-{id}"),
                        label,
                        label,
                        enabled && query.is_empty(),
                        t.surface3,
                        t.foreground,
                        move |s, _| direction.apply(s, &target),
                    ));
                }
            }
            actions.push_child(action_button(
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
            let glyph = p["icon"]
                .as_str()
                .and_then(profile_icon)
                .unwrap_or_else(|| provider_icon(provider));
            let color = p["color"]
                .as_str()
                .and_then(|key| profile_color(key, t.dark))
                .unwrap_or(t.foreground_muted);
            let key = format!("agent-profile-row-{index}");
            let mut entry = col()
                .key(key.clone())
                .w_full()
                .padding(16.)
                .gap(8.)
                .child(
                    row()
                        .center_y()
                        .gap(12.)
                        .children(draggable.then(|| drag_handle(index, bottoms.clone(), t)))
                        .child(icon(glyph, 20.).color(color))
                        .child(
                            text(p["name"].as_str().unwrap_or_default().to_owned())
                                .font(type_scale::base())
                                .color(t.foreground)
                                .shrink()
                                .wrap(),
                        )
                        .child(
                            text(format!("{provider} · {model}"))
                                .font(type_scale::sm())
                                .color(t.foreground_muted)
                                .shrink()
                                .wrap(),
                        ),
                )
                .child(actions.w_full());
            if draggable
                && let Some((from, to)) = draft.drag
                && to == index
                && from != to
                && let Some([_, _, w, h]) = rune::memo::layout(&key)
            {
                entry.push_child(
                    el().key("agent-profile-drop-indicator")
                        .absolute(0., if to > from { h - 2. } else { 0. })
                        .size(w, 2.)
                        .fill(t.accent),
                );
            }
            entry
        })
        .collect::<Vec<_>>();
    if !rows.is_empty() {
        content.push_child(card("agent-profile-list", rows, t));
    } else if !profiles(state).is_empty() {
        let clear = tr(lang, "検索をクリア");
        content.push_child(setting_row(
            &trf(lang, "「{0}」に一致するプロファイルはありません", &[query]),
            None,
            Some(action_button(
                "agent-profile-clear",
                clear,
                clear,
                enabled,
                t.surface3,
                t.foreground,
                |s, _| s.remote_settings.agent_profile.search = TextEdit::default(),
            )),
            t,
        ));
    }
    content
}

fn appearance(draft: &AgentProfileEdit, lang: Lang, disabled: bool, t: &Theme) -> El {
    let tint = draft
        .color
        .as_deref()
        .and_then(|key| profile_color(key, t.dark))
        .unwrap_or(t.foreground);
    let glyph = draft
        .icon
        .as_deref()
        .and_then(profile_icon)
        .unwrap_or_else(|| provider_icon(&draft.provider));
    let label = tr(lang, "アイコン");
    row()
        .key("agent-profile-appearance")
        .role("button")
        .label(label)
        .center_y()
        .gap(6.)
        .padding(8.)
        .radius(6.)
        .fill(t.surface2)
        .hover_fill(t.surface_hover)
        .disabled(disabled)
        .focusable(!disabled)
        .child(icon(glyph, 18.).color(tint))
        .child(text(label).font(type_scale::base()).color(t.foreground))
        .on_press(|s: &mut State| {
            let d = &mut s.remote_settings.agent_profile;
            d.picker = !d.picker;
        })
}

fn appearance_picker(draft: &AgentProfileEdit, lang: Lang, disabled: bool, t: &Theme) -> El {
    let tint = draft
        .color
        .as_deref()
        .and_then(|key| profile_color(key, t.dark))
        .unwrap_or(t.foreground);
    let cell = |kind: &str, key: Option<&'static str>, selected: bool| {
        el().key(format!("agent-profile-{kind}-{}", key.unwrap_or("none")))
            .role("button")
            .label(key.unwrap_or(tr(lang, "なし")))
            .checked(selected)
            .focusable(!disabled)
            .disabled(disabled)
            .size(32., 32.)
            .center()
            .radius(6.)
            .border(1., if selected { t.accent } else { t.border })
            .hover_fill(t.surface_hover)
    };
    let mut colors = row().gap(4.).flex_wrap();
    for key in std::iter::once(None).chain(PROFILE_COLOR_KEYS.map(Some)) {
        let sample = if let Some(color) = key.and_then(|k| profile_color(k, t.dark)) {
            el().size(18., 18.).radius(9.).fill(color)
        } else {
            icon(&icons::X, 16.).color(t.foreground_muted)
        };
        colors.push_child(
            cell("color", key, draft.color.as_deref() == key)
                .child(sample)
                .on_press(move |s: &mut State| {
                    s.remote_settings.agent_profile.color = key.map(str::to_owned)
                }),
        );
    }
    let mut picker = col().w_full().padding(16.).gap(6.).child(colors);
    let keys: Vec<_> = std::iter::once(None)
        .chain(PROFILE_ICON_KEYS.map(Some))
        .collect();
    for group in keys.chunks(5) {
        let mut line = row().gap(4.);
        for &key in group {
            let glyph = key.map_or(&icons::X, |k| {
                profile_icon(k).unwrap_or_else(|| provider_icon(&draft.provider))
            });
            line.push_child(
                cell("icon", key, draft.icon.as_deref() == key)
                    .child(icon(glyph, 18.).color(tint))
                    .on_press(move |s: &mut State| {
                        let d = &mut s.remote_settings.agent_profile;
                        d.icon = key.map(str::to_owned);
                        d.picker = false;
                    }),
            );
        }
        picker.push_child(line);
    }
    picker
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
        let refresh = matches!(key, "model" | "mode" | "thinking");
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
                .on_change(move |s: &mut State, _| {
                    if refresh {
                        request_controls(s)
                    }
                })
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
        } else if key == "name" {
            col()
                .w_full()
                .child(setting_row(
                    label,
                    None,
                    Some(
                        row()
                            .gap(8.)
                            .shrink()
                            .min_w(0.)
                            .child(control)
                            .child(appearance(draft, lang, disabled, t)),
                    ),
                    t,
                ))
                .children(
                    draft
                        .picker
                        .then(|| appearance_picker(draft, lang, disabled, t)),
                )
        } else {
            setting_row(label, None, Some(control), t)
        }
    };
    let mut choice = |key: &str,
                      label: &str,
                      hint: Option<String>,
                      current: &str,
                      options: Vec<(String, String)>| {
        let open = draft.menu.as_deref() == Some(key);
        let menu_key = key.to_owned();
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
                s.remote_settings.agent_profile.menu = (!open).then(|| menu_key.clone())
            });
        let mut menu = Menu::new(format!("agent-profile-{key}-menu"))
            .label(label)
            .trigger(trigger)
            .open(open && !disabled)
            .min_width(190.);
        for (id, name) in options {
            let key = key.to_owned();
            menu = menu.item(
                MenuItem::new(name)
                    .key(format!("agent-profile-{key}-{id}"))
                    .checked(id == current)
                    .on_select(move |s: &mut State| {
                        let draft = &mut s.remote_settings.agent_profile;
                        draft.menu = None;
                        if let Some(option) = key.strip_prefix("option-") {
                            draft.options_edited = true;
                            draft.own.insert(option.to_owned(), json!(id));
                            return;
                        }
                        if key == "model" {
                            draft.model = TextEdit::new(&id);
                        } else {
                            draft.select_provider(&id);
                        }
                        request_controls(s);
                    }),
            );
        }
        let control = menu
            .on_close(|s: &mut State| s.remote_settings.agent_profile.menu = None)
            .build(kit, layer);
        setting_row(label, hint, Some(control), t)
    };
    let providers = providers(state);
    let provider = choice(
        "provider",
        match lang {
            Lang::Ja => tr(lang, "プロバイダー"),
            Lang::En => tr(lang, "プロバイダー名"),
        },
        None,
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
        choice(
            "model",
            tr(lang, "モデル"),
            None,
            &draft.model.text,
            options,
        )
    } else {
        input(
            "model",
            tr(lang, "モデル"),
            &draft.model,
            |d| &mut d.model,
            false,
        )
    };
    let mut option_rows = Vec::new();
    if let Some(controls) = &draft.controls
        && !controls.is_empty()
    {
        let provider_name = providers
            .iter()
            .find(|p| p.id == draft.provider)
            .map_or(draft.provider.as_str(), |p| p.label.as_str());
        option_rows.push(setting_row(
            &trf(lang, "{0} のオプション", &[provider_name]),
            None,
            None,
            t,
        ));
        for control in controls {
            let key = control_key(control);
            let value = draft.own.get(key).or_else(|| draft.effective.get(key));
            let field = match control {
                AgentOptionControl::Toggle {
                    label,
                    description,
                    default_value,
                    ..
                } => {
                    let active = value
                        .and_then(Value::as_bool)
                        .or(*default_value)
                        .unwrap_or_default();
                    let key = key.to_owned();
                    let toggle = switch(
                        format!("agent-profile-option-{key}"),
                        label.clone(),
                        active,
                        disabled,
                        t,
                        move |s| {
                            let draft = &mut s.remote_settings.agent_profile;
                            draft.options_edited = true;
                            draft.own.insert(key.clone(), json!(!active));
                        },
                    );
                    setting_row(label, description.clone(), Some(toggle), t)
                }
                AgentOptionControl::Select {
                    label,
                    description,
                    default_value,
                    choices,
                    ..
                } => {
                    let current = value
                        .and_then(Value::as_str)
                        .or(default_value.as_deref())
                        .unwrap_or_default();
                    choice(
                        &format!("option-{key}"),
                        label,
                        description.clone(),
                        current,
                        choices
                            .iter()
                            .map(|c| (c.value.clone(), c.label.clone()))
                            .collect(),
                    )
                }
            };
            option_rows.push(field);
        }
    }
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
            |s, _| s.remote_settings.agent_profile.close(),
        ))
        .child(action_button(
            "agent-profile-save",
            submit,
            submit,
            !disabled && !draft.name.text.trim().is_empty() && !draft.provider.trim().is_empty(),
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
        .children((!option_rows.is_empty()).then(|| card("agent-profile-options", option_rows, t)))
        .child(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;

    fn patch(rx: &std::sync::mpsc::Receiver<BridgeCommand>) -> Value {
        rx.try_iter()
            .find_map(|cmd| match cmd {
                BridgeCommand::SetHostDaemonConfig { server_id, patch } => {
                    assert_eq!(server_id, "test-host");
                    Some(patch)
                }
                BridgeCommand::FetchHostProviderControls { .. } => None,
                other => panic!("unexpected {other:?}"),
            })
            .expect("profile patch")
    }

    #[test]
    fn search_and_duplicate_use_original_id() {
        let a = json!({"id":"a","name":"First","provider":"claude"});
        let b = json!({"id":"b","name":"Writer","provider":"codex","notes":"Layout","systemPrompt":"Focus","model":"mini","future":[true]});
        let c = json!({"id":"c","name":"Last","provider":"claude"});
        let (mut rt, rx) = config_runtime(
            SettingsSection::AgentProfiles,
            json!({"agentProfiles":[a,b,c]}),
        );
        for q in ["RIT", "CODEX", "LAY", "ocu", "INI", "missing"] {
            rt.update(|s, _| {
                s.settings.language = "en".into();
                s.remote_settings.agent_profile.search = TextEdit::new(format!("  {q} "));
            });
            rt.frame(0.);
            assert!(rt.find("agent-profile-edit-a").is_none());
            assert_eq!(rt.find("agent-profile-edit-b").is_some(), q != "missing");
            let elements = rt.elements();
            for key in ["up", "down", "top"] {
                let button = format!("agent-profile-{key}-b");
                let action = elements
                    .iter()
                    .find(|e| !e.exiting && e.key.as_deref() == Some(button.as_str()));
                assert_eq!(
                    action.map(|e| e.focusable),
                    (q != "missing").then_some(false)
                );
            }
        }
        rt.click("agent-profile-clear");
        rt.click("agent-profile-search");
        rt.paste("Writer");
        rt.frame(0.);
        assert!(rt.find("agent-profile-edit-a").is_none());
        rt.click("agent-profile-duplicate-b");
        let result = patch(&rx);
        let id = result["agentProfiles"][2]["id"].as_str().unwrap();
        assert!(id.starts_with("agent_profile_"));
        let mut copy = b.clone();
        copy["name"] = json!("Writer (copy)");
        copy["id"] = json!(id);
        assert_eq!(result, json!({"agentProfiles":[a,b,copy,c]}));
        rt.update(|s, _| assert_eq!(s.remote_settings.agent_profile.id.as_deref(), Some(id)));
    }

    #[test]
    fn moves_respect_boundaries_and_send_full_array() {
        let a = json!({"id":"a","name":"A","future":1});
        let b = json!({"id":"b","name":"B"});
        let c = json!({"id":"c","name":"C"});
        for (key, expected) in [
            ("up-b", json!([b, a, c])),
            ("down-b", json!([a, c, b])),
            ("top-c", json!([c, a, b])),
        ] {
            let (mut rt, rx) = config_runtime(
                SettingsSection::AgentProfiles,
                json!({"agentProfiles":[a,b,c]}),
            );
            for hidden in ["up-a", "top-a", "down-c"] {
                assert!(rt.find(&format!("agent-profile-{hidden}")).is_none());
            }
            rt.click(&format!("agent-profile-{key}"));
            assert_eq!(patch(&rx), json!({"agentProfiles":expected}));
        }
    }

    #[test]
    fn scrolled_profile_card_excludes_fixed_header() {
        let card = [20., -120., 400., 900.];
        let viewport = [0., 48., 500., 500.];
        assert!(!visible_profile_drop(card, viewport, 50., 47.));
        assert!(visible_profile_drop(card, viewport, 50., 48.));
        assert!(!visible_profile_drop(card, viewport, 50., 548.));
        assert!(!visible_profile_drop(card, viewport, 19., 100.));
    }

    #[test]
    fn t7_release_outside_profile_list_cancels_preview() {
        let (mut rt, rx) = config_runtime(
            SettingsSection::AgentProfiles,
            json!({"agentProfiles":[{"id":"a","name":"A"},{"id":"b","name":"B"}]}),
        );
        rt.frame(0.);
        let ([x, y, _, _], _) = rt.presented("agent-profile-drag-0").unwrap();
        let ([_, end, _, _], _) = rt.presented("agent-profile-drag-1").unwrap();
        let ([left, _, _, _], _) = rt.presented("agent-profile-list").unwrap();
        rt.pointer_down(x + 12., y + 12.);
        rt.pointer_move(x + 12., end + 12.);
        rt.frame(0.016);
        assert!(rt.find("agent-profile-drop-indicator").is_some());
        rt.pointer_up(left - 1., end + 12.);
        rt.frame(0.016);
        assert!(rt.find("agent-profile-drop-indicator").is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn drag_previews_and_saves_only_changed_unfiltered_order() {
        let a = json!({"id":"a","name":"A","future":1});
        let b = json!({"id":"b","name":"B"});
        let c = json!({"id":"c","name":"C"});
        for (from, to, expected) in [
            (0, 2, json!([b, c, a])),
            (2, 0, json!([c, a, b])),
            (1, 1, Value::Null),
        ] {
            let (mut rt, rx) = config_runtime(
                SettingsSection::AgentProfiles,
                json!({"agentProfiles":[a,b,c]}),
            );
            rt.frame(0.);
            let ([x, y, w, h], _) = rt.presented(&format!("agent-profile-drag-{from}")).unwrap();
            let ([_, end, _, _], _) = rt.presented(&format!("agent-profile-drag-{to}")).unwrap();
            let x = x + w / 2.;
            let end = end + h / 2. + 10.;
            rt.pointer_down(x, y + h / 2.);
            rt.pointer_move(x, end);
            rt.frame(0.016);
            assert_eq!(
                rt.find("agent-profile-drop-indicator").is_some(),
                from != to
            );
            assert!(rx.try_recv().is_err());
            rt.pointer_up(x, end);
            rt.frame(0.016);
            assert!(rt.find("agent-profile-drop-indicator").is_none());
            if from != to {
                assert_eq!(patch(&rx), json!({"agentProfiles":expected}));
            }
            assert!(rx.try_recv().is_err());
        }
        let (mut rt, rx) = config_runtime(
            SettingsSection::AgentProfiles,
            json!({"agentProfiles":[a,b,c]}),
        );
        rt.update(|s, _| {
            s.remote_settings.agent_profile.search = TextEdit::new("A".to_owned());
            reorder(s, 0, 2);
        });
        rt.frame(0.);
        assert!(rt.find("agent-profile-drag-0").is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn picker_sets_and_removes_both_keys() {
        let mut entry = json!({"id":"a","name":"A","provider":"claude"});
        for (color, glyph) in [("sky", "bug"), ("none", "none")] {
            let (mut rt, rx) = config_runtime(
                SettingsSection::AgentProfiles,
                json!({"agentProfiles":[entry]}),
            );
            rt.click("agent-profile-edit-a");
            rt.click("agent-profile-appearance");
            rt.click(&format!("agent-profile-color-{color}"));
            rt.click(&format!("agent-profile-icon-{glyph}"));
            assert!(rt.find("agent-profile-color-none").is_none());
            rt.click("agent-profile-save");
            entry = patch(&rx)["agentProfiles"][0].clone();
            assert_eq!(
                entry.get("color"),
                (color != "none").then(|| json!(color)).as_ref()
            );
            assert_eq!(
                entry.get("icon"),
                (glyph != "none").then(|| json!(glyph)).as_ref()
            );
        }
    }

    fn toggle(key: &str) -> AgentOptionControl {
        serde_json::from_value(json!({"type":"toggle","key":key,"label":key})).unwrap()
    }

    #[test]
    fn options_keep_owned_keys_and_edits_without_inherited_defaults() {
        let entry = json!({"id":"a","name":"A","provider":"claude","featureValues":{"legacy":true,"fast":true},"options":{"fast":false}});
        let (mut rt, rx) = config_runtime(
            SettingsSection::AgentProfiles,
            json!({"agentProfiles":[entry]}),
        );
        rt.set_viewport((1280., 1600.), 1.);
        rt.click("agent-profile-edit-a");
        let BridgeCommand::FetchHostProviderControls {
            server_id,
            draft_config,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("controls")
        };
        assert_eq!(server_id, "test-host");
        assert_eq!(
            json!(draft_config),
            json!({"provider":"claude","cwd":"~","providerOptions":{"legacy":true,"fast":false}})
        );
        rt.update(|s,_|s.remote_settings.agent_profile.apply_controls(vec![toggle("extra"),toggle("inherited"),serde_json::from_value(json!({"type":"select","key":"level","label":"Level","choices":[{"value":"high","label":"High"}]})).unwrap()],ProviderOptions::from([("inherited".into(),json!(true))])));
        rt.frame(0.);
        rt.click("agent-profile-option-extra");
        rt.click("agent-profile-option-level");
        rt.click("agent-profile-option-level-high");
        rt.update(|s, _| s.remote_settings.agent_profile.controls = None);
        rt.frame(0.);
        rt.click("agent-profile-save");
        assert_eq!(
            patch(&rx),
            json!({"agentProfiles":[{"id":"a","name":"A","provider":"claude","options":{"legacy":true,"fast":false,"extra":true,"level":"high"}}]})
        );
    }

    #[test]
    fn runtime_fields_refresh_host_draft() {
        let config = json!({"agentProfiles":[{"id":"p","name":"Plan","provider":"codex"}]});
        let (mut rt, rx) = config_runtime(SettingsSection::AgentProfiles, config);
        rt.click("agent-profile-edit-p");
        let next = || {
            let BridgeCommand::FetchHostProviderControls { draft_config, .. } =
                rx.try_recv().unwrap()
            else {
                panic!("controls")
            };
            json!(draft_config)
        };
        let mut expected = json!({"provider":"codex","cwd":"~"});
        assert_eq!(next(), expected);
        for (field, key, value) in [
            ("model", "model", "mini"),
            ("mode", "modeId", "plan"),
            ("thinking", "thinkingOptionId", "high"),
        ] {
            rt.click(&format!("agent-profile-{field}"));
            rt.paste(value);
            rt.frame(0.);
            expected[key] = json!(value);
            assert_eq!(next(), expected);
        }
    }

    #[test]
    fn pending_and_failed_controls_preserve_both_fields_only_for_unchanged_provider() {
        let entry = json!({"id":"a","name":"A","provider":"claude","featureValues":{"legacy":true},"options":{"fast":false}});
        for provider in ["claude", "codex"] {
            for failed in [false, true] {
                let (mut rt, rx) = config_runtime(
                    SettingsSection::AgentProfiles,
                    json!({"agentProfiles":[entry]}),
                );
                rt.click("agent-profile-edit-a");
                rt.update(|s, _| {
                    s.remote_settings.agent_profile.select_provider(provider);
                    request_controls(s);
                    let id = s.remote_settings.profile_controls_request.clone().unwrap();
                    if failed {
                        s.finish_host_provider_controls("test-host", &id, Err("offline".into()));
                        assert!(s.remote_settings.profile_controls_request.is_none());
                    }
                    save(s);
                });
                let expected = if provider == "claude" {
                    entry.clone()
                } else {
                    json!({"id":"a","name":"A","provider":"codex","options":{}})
                };
                assert_eq!(patch(&rx), json!({"agentProfiles":[expected]}));
            }
        }
    }

    #[test]
    fn provider_changes_clear_overrides_even_without_controls() {
        let entry = json!({"id":"a","name":"A","provider":"claude","featureValues":{"legacy":true},"options":{"fast":false}});
        for (provider, loaded, options) in [
            ("codex", false, json!({})),
            ("codex", true, json!({})),
            ("claude", true, json!({"legacy":true,"fast":false})),
        ] {
            let (mut rt, rx) = config_runtime(
                SettingsSection::AgentProfiles,
                json!({"agentProfiles":[entry]}),
            );
            rt.click("agent-profile-edit-a");
            rt.update(|s, _| {
                s.remote_settings.agent_profile.select_provider(provider);
                request_controls(s);
                if loaded {
                    let id = s.remote_settings.profile_controls_request.clone().unwrap();
                    s.finish_host_provider_controls(
                        "test-host",
                        &id,
                        Ok((Vec::new(), ProviderOptions::new())),
                    );
                }
                save(s);
            });
            assert_eq!(
                patch(&rx),
                json!({"agentProfiles":[{"id":"a","name":"A","provider":provider,"options":options}]})
            );
        }
    }

    #[test]
    fn lost_control_writes_empty_options() {
        let entry =
            json!({"id":"a","name":"A","provider":"claude","featureValues":{"legacy":true}});
        let (mut rt, rx) = config_runtime(
            SettingsSection::AgentProfiles,
            json!({"agentProfiles":[entry]}),
        );
        rt.click("agent-profile-edit-a");
        rt.update(|s, _| {
            let draft = &mut s.remote_settings.agent_profile;
            draft.apply_controls(vec![toggle("legacy")], ProviderOptions::new());
            draft.apply_controls(vec![toggle("other")], ProviderOptions::new());
            save(s);
        });
        assert_eq!(
            patch(&rx),
            json!({"agentProfiles":[{"id":"a","name":"A","provider":"claude","options":{}}]})
        );
    }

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
        let next = || patch(&rx);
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
                "id":id,"name":"Test","provider":"claude","model":"sonnet","options":{}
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
            draft.notes = TextEdit::new("  Review changes  ");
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
        rt.update(|s, _| {
            let draft = &mut s.remote_settings.agent_profile;
            draft.select_provider("codex");
            draft.apply_controls(vec![toggle("fast")], ProviderOptions::new());
        });
        rt.frame(0.);
        rt.click("agent-profile-save");
        assert_eq!(
            next(),
            json!({"agentProfiles":[{
            "id":"a","name":"Review","provider":"codex","icon":"star",
            "color":"red","options":{},"future":[1],"systemPrompt":"Clear me"
        },other]})
        );

        rt.update(|s, _| s.remote_settings.daemon_config_saving = false);
        rt.frame(0.);
        rt.click("agent-profile-delete-a");
        assert_eq!(next(), json!({"agentProfiles":[other]}));
    }
}
