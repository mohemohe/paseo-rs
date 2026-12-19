//! Search stays focused while the list tracks its active descendant.
use super::*;
use crate::agent_profile_appearance::{profile_color, profile_icon};
use crate::model_browser::{self, ModelRow};
use crate::view::workspace::provider_icon;
use rune::ScrollSpec;
use rune_kit::{Popover, TextInput};
use std::rc::Rc;

pub(super) fn toggle(state: &mut State, menu: ShellMenu, owner: &ComposerDraftKey, tx: &mut Tx) {
    toggle_menu(state, menu, owner);
    if menu_is_open(state, menu, owner) {
        tx.focus("composer-picker-search", false);
    }
}

enum Leading {
    Icon(&'static Icon),
    Warning,
}

type Action = Rc<dyn Fn(&mut State)>;
struct List<'a> {
    body: El,
    actions: Vec<(String, Action)>,
    active: usize,
    theme: &'a Theme,
    keys: Keys,
}

impl<'a> List<'a> {
    fn new(state: &State, theme: &'a Theme, keys: Keys) -> Self {
        Self {
            body: col().w_full().role("listbox").gap(2.),
            actions: vec![],
            active: state.compose.picker.active,
            theme,
            keys,
        }
    }
    fn heading(&mut self, label: &str, glyph: Option<&'static Icon>) {
        let ink = self.theme.foreground_muted;
        let mut line = row().center_y().gap(8.).px(10.).h(28.);
        if let Some(g) = glyph {
            line.push_child(menu_glyph(g, ink));
        }
        self.body
            .push_child(line.child(text(label.to_owned()).font(type_scale::sm()).color(ink)));
    }
    fn item(
        &mut self,
        key: String,
        label: String,
        glyph: Option<Leading>,
        checked: bool,
        star: Option<El>,
        action: impl Fn(&mut State) + 'static,
    ) {
        let t = self.theme;
        let action: Action = Rc::new(action);
        let mut line = row().center_y().w_full().radius(6.).hover_fill(t.surface2);
        if self.actions.len() == self.active {
            line = line.fill(t.surface2);
        }
        self.actions.push((key.clone(), action.clone()));
        let mut button = row()
            .key(key.clone())
            .role("option")
            .label(label.clone())
            .grow(1.)
            .shrink()
            .min_w(0.)
            .h(32.)
            .px(10.)
            .gap(8.)
            .center_y()
            .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                action(s);
                if s.open_menu.is_some() {
                    tx.focus("composer-picker-search", false);
                }
            });
        let ink = match glyph {
            Some(Leading::Warning) => {
                button.push_child(
                    menu_glyph(&icons::TRIANGLE_ALERT, t.status_warning)
                        .key(format!("{key}-warning")),
                );
                t.status_warning
            }
            Some(Leading::Icon(g)) => {
                button.push_child(menu_glyph(g, t.foreground));
                t.foreground
            }
            None => t.foreground,
        };
        button.push_child(
            text(label)
                .grow(1.)
                .truncate()
                .font(type_scale::base())
                .color(ink),
        );
        if checked {
            button.push_child(menu_glyph(&icons::CHECK, ink));
        }
        line.push_child(button);
        if let Some(star) = star {
            line.push_child(star);
        }
        self.body.push_child(line);
    }
    fn modes(&mut self, view: &ControlsView, query: &str) {
        let start = self.actions.len();
        let target = view.target.clone();
        for mode in &view.modes {
            let label = composer::mode_label(mode);
            if !label.to_lowercase().contains(query) {
                continue;
            }
            if self.actions.len() == start {
                self.heading(tr(view.lang, "モード"), None);
            }
            let id = mode.id.clone();
            let target = target.clone();
            self.item(
                self.keys.get(&format!("composer-mode-{id}")),
                label,
                Some(if mode.unattended() {
                    Leading::Warning
                } else {
                    Leading::Icon(mode_icon(&id))
                }),
                view.mode_id.as_ref() == Some(&id),
                None,
                move |s| composer::apply_change_target(s, &target, ConfigChange::Mode(id.clone())),
            );
        }
    }
    fn settings(&mut self, view: &ControlsView) {
        let target = view.target.clone();
        if view.model_loading {
            self.heading(tr(view.lang, "思考"), None);
            self.body.push_child(
                text(tr(view.lang, "読み込み中"))
                    .key(self.keys.get("composer-thinking-loading"))
                    .disabled(true)
                    .color(self.theme.foreground_muted)
                    .px(10.),
            );
        } else if !view.models.is_empty() && !view.thinking.is_empty() {
            self.heading(tr(view.lang, "思考"), None);
            for choice in &view.thinking {
                let id = choice.id.clone();
                let target = target.clone();
                self.item(
                    self.keys.get(&format!("composer-thinking-{id}")),
                    composer::localized_thinking_label(view.lang, &id, &choice.label),
                    Some(Leading::Icon(&icons::BRAIN)),
                    view.thinking_id.as_ref() == Some(&id),
                    None,
                    move |s| {
                        composer::apply_change_target(
                            s,
                            &target,
                            ConfigChange::Thinking(Some(id.clone())),
                        )
                    },
                );
            }
        }
        if !view.modes.is_empty() {
            self.modes(view, "");
        }
        if !view.toggles.is_empty() {
            self.heading(tr(view.lang, "機能"), None);
            for toggle in &view.toggles {
                let key = toggle.key.clone();
                let target = target.clone();
                let glyph = match key.as_str() {
                    "fast_mode" => &icons::ZAP,
                    "ultracode" => &icons::WORKFLOW,
                    _ => &icons::SETTINGS_2,
                };
                self.item(
                    self.keys.get(&format!("composer-feature-{key}")),
                    toggle.label.clone(),
                    Some(Leading::Icon(glyph)),
                    toggle.value,
                    None,
                    move |s| composer::toggle_option_target(s, &target, &key),
                );
            }
        }
    }
    fn show(
        self,
        state: &State,
        placeholder: &str,
        trigger: El,
        kit: &Kit,
        layer: &mut Vec<El>,
    ) -> El {
        let lang = state.settings.lang();
        let model = state.open_menu == Some(ShellMenu::ComposerModel);
        let keys = self.keys;
        let actions = self.actions;
        let input = TextInput::new(&state.compose.picker.query)
            .placeholder(placeholder.to_owned())
            .label(placeholder.to_owned())
            .leading_icon(&icons::SEARCH)
            .plain()
            .width(None)
            .autofocus()
            .active_descendant(actions.get(self.active).map(|a| a.0.clone()))
            .on_edit(|s: &mut State| &mut s.compose.picker.query)
            .on_change(|s: &mut State, tx| {
                composer::search::edited(s, tx);
                s.compose.picker.active = 0;
                tx.scroll_into_view("picker-top");
            })
            .on_key(move |s: &mut State, e, tx| {
                let p = &mut s.compose.picker;
                let n = actions.len();
                match e.key {
                    Key::Escape if model && !p.query.text.is_empty() => {
                        p.query.replace_text("");
                        tx.focus("composer-picker-search", false);
                        p.active = 0;
                        tx.scroll_into_view("picker-top");
                    }
                    Key::Escape => set_open_menu(s, None),
                    Key::Down | Key::Up if n > 0 => {
                        p.active = (p.active + if e.key == Key::Down { 1 } else { n - 1 }) % n;
                        tx.scroll_into_view(actions[p.active].0.clone());
                    }
                    Key::Enter => {
                        if let Some((_, action)) = actions.get(p.active) {
                            action(s);
                        }
                    }
                    _ => return false,
                }
                true
            })
            .build(kit)
            .key("composer-picker-search");
        let body = col()
            .on_escape(|s: &mut State, _| set_open_menu(s, None))
            .w_full()
            .shrink()
            .min_h(0.)
            .child(
                row()
                    .px(8.)
                    .py(6.)
                    .border_sides([0., 0., 1., 0.], self.theme.border)
                    .child(input),
            )
            .child(
                col()
                    .w_full()
                    .shrink()
                    .min_h(0.)
                    .max_h(720.)
                    .padding(6.)
                    .scroll(ScrollSpec::default())
                    .child(self.body.key("picker-top"))
                    .with_scroll_bar(self.theme),
            );
        let resources = state.compose.picker.resources.as_ref();
        Popover::new(keys.get(if resources.is_some() {
            "composer-resource-menu"
        } else if model {
            "composer-model-menu"
        } else {
            "composer-mode-menu"
        }))
        .label(if let Some(r) = resources {
            match &r.source {
                composer::search::Source::Forge(_) => tr(lang, "イシューまたはPRを添付").to_owned(),
                composer::search::Source::Plugin(_, source) => source.picker_title.clone(),
            }
        } else if model {
            tr(lang, "モデルを変更").to_owned()
        } else {
            tr(lang, "権限モードを変更").to_owned()
        })
        .trigger(trigger)
        .open(true)
        .placement(Placement::TopStart)
        .width(if resources.is_some() {
            400.
        } else if model {
            360.
        } else {
            260.
        })
        .padding(0.)
        .child(body)
        .on_close(|s: &mut State| set_open_menu(s, None))
        .build(kit, layer)
    }
}

pub(super) fn modes(
    state: &State,
    view: &ControlsView,
    trigger: El,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
) -> El {
    let lang = state.settings.lang();
    let mut list = List::new(state, t, keys);
    list.modes(view, &state.compose.picker.query.text.trim().to_lowercase());
    if list.actions.is_empty() {
        list.heading(tr(lang, "一致なし"), None);
    }
    list.show(state, tr(lang, "モードを検索..."), trigger, kit, layer)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn models(
    state: &State,
    view: &ControlsView,
    folded: bool,
    trigger: El,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
) -> El {
    let lang = state.settings.lang();
    let mut list = List::new(state, t, keys.clone());
    let p = &state.compose.picker;
    let query = p.query.text.trim();
    let profiles = model_browser::profile_rows(state, view, query);
    if !profiles.is_empty() {
        list.heading(tr(lang, "プロファイル"), None);
    }
    for profile in profiles {
        let key = keys.get(&format!("composer-profile-{}", profile.id));
        let id = profile.id.clone();
        let active = list.actions.len() == list.active;
        let glyph = profile
            .icon
            .as_deref()
            .and_then(profile_icon)
            .unwrap_or_else(|| provider_icon(&profile.provider));
        let tint = profile
            .color
            .as_deref()
            .and_then(|key| profile_color(key, t.dark))
            .unwrap_or(t.foreground);
        // Reserve a leading glyph beside the existing 48 pt option's text column.
        list.body.push_child(
            profile_option(key.clone(), profile, active, t)
                .pl(10. + metrics::ICON_MD + 8.)
                .child(menu_glyph(glyph, tint).absolute(10., (48. - metrics::ICON_MD) / 2.)),
        );
        list.actions
            .push((key, Rc::new(move |s| composer::apply_profile(s, &id))));
    }
    let mut favorites = false;
    for entry in model_browser::rows(state, view, query, &p.folds) {
        match entry {
            ModelRow::Favorites => {
                favorites = true;
                list.heading(tr(lang, "お気に入り"), None);
            }
            ModelRow::Provider { provider, label } => {
                favorites = false;
                list.heading(&label, Some(provider_icon(&provider)));
            }
            ModelRow::Fold {
                provider,
                count,
                curated,
                expanded,
            } => {
                list.item(
                    keys.get(&format!("composer-legacy-{provider}")),
                    if curated {
                        trf(lang, "その他のモデル ({0})", &[&count.to_string()])
                    } else {
                        trf(lang, "以前のモデル ({0})", &[&count.to_string()])
                    },
                    Some(Leading::Icon(if expanded {
                        &icons::CHEVRON_DOWN
                    } else {
                        &icons::CHEVRON_RIGHT
                    })),
                    false,
                    None,
                    move |s| {
                        s.compose.picker.folds.insert(provider.clone(), !expanded);
                    },
                );
            }
            ModelRow::Model {
                provider,
                id,
                label,
                favorite,
                selected,
            } => {
                let key = keys.get(&if favorites {
                    format!("composer-favorite-{provider}-{id}")
                } else if view.provider == provider {
                    format!("composer-model-{id}")
                } else {
                    format!("composer-model-{provider}-{id}")
                });
                let pair = (provider.clone(), id.clone());
                let help = if favorite {
                    tr(lang, "お気に入りから削除")
                } else {
                    tr(lang, "お気に入りに追加")
                };
                let star = el()
                    .key(format!("{key}-star"))
                    .role("button")
                    .focusable(true)
                    .label(help)
                    .help(help)
                    .size(32., 32.)
                    .center()
                    .radius(6.)
                    .hover_fill(t.surface2)
                    .child(
                        text(if favorite { "★" } else { "☆" })
                            .font(type_scale::base())
                            .color(if favorite {
                                t.accent
                            } else {
                                t.foreground_muted
                            }),
                    )
                    .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                        tx.focus("composer-picker-search", false);
                        s.prefs.toggle_favorite_model(&pair.0, &pair.1);
                        s.compose.picker.active = 0;
                    });
                let target = view.target.clone();
                list.item(
                    key,
                    label,
                    (favorites || !query.is_empty())
                        .then(|| Leading::Icon(provider_icon(&provider))),
                    selected,
                    Some(star),
                    move |s| match &target {
                        ControlTarget::Draft(_) => composer::select_draft_model(s, &provider, &id),
                        ControlTarget::Agent { .. } | ControlTarget::Remote { .. } => {
                            composer::apply_change_target(
                                s,
                                &target,
                                ConfigChange::Model(Some(id.clone())),
                            )
                        }
                    },
                );
            }
        }
    }
    if folded {
        if query.is_empty() {
            list.settings(view);
        } else {
            list.modes(view, &query.to_lowercase());
        }
    }
    if !query.is_empty() && list.actions.is_empty() {
        list.heading(
            if folded || model_browser::has_profiles(state, view) {
                tr(lang, "一致なし")
            } else {
                tr(lang, "検索に一致するモデルがありません")
            },
            None,
        );
    }
    list.show(
        state,
        if model_browser::has_profiles(state, view) {
            tr(lang, "モデルとプロファイルを検索...")
        } else if model_browser::can_switch(state, view) {
            tr(lang, "すべてのモデルを検索...")
        } else {
            tr(lang, "モデルを検索...")
        },
        trigger,
        kit,
        layer,
    )
}

pub(super) fn resources(
    state: &State,
    resources: &composer::search::Resources,
    trigger: El,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
) -> El {
    use composer::search::{Items, Source, select};
    let lang = state.settings.lang();
    let mut list = List::new(state, t, keys.clone());
    let placeholder = match &resources.source {
        Source::Forge(_) => tr(lang, "イシューとPRを検索..."),
        Source::Plugin(_, source) => source.search_placeholder.as_str(),
    };
    let detail = |s: &str| {
        text(s.to_owned())
            .font(type_scale::sm())
            .color(t.foreground_muted)
            .max_w(120.)
            .truncate()
            .px(8.)
    };
    match &resources.results {
        None => list.heading(tr(lang, "検索中..."), Some(&icons::LOADER_CIRCLE)),
        Some(Err(message)) => list.heading(message, Some(&icons::CIRCLE_ALERT)),
        Some(Ok(items)) => {
            match items {
                Items::Forge(items) => {
                    for (index, item) in items.iter().enumerate() {
                        let glyph = match item.kind {
                            paseo_protocol::forge::ForgeSearchItemKind::Issue => &icons::CIRCLE_DOT,
                            _ => &icons::GIT_PULL_REQUEST,
                        };
                        list.item(
                            keys.get(&format!("composer-resource-{index}")),
                            format!("#{} {}", item.number, item.title),
                            Some(Leading::Icon(glyph)),
                            resources.selected(state, index).is_some(),
                            Some(detail(&item.state)),
                            move |s| select(s, index),
                        );
                    }
                }
                Items::Plugin(items) => {
                    for (index, item) in items.iter().enumerate() {
                        list.item(
                            keys.get(&format!("composer-resource-{index}")),
                            format!("{} {}", item.identifier, item.title),
                            Some(Leading::Icon(&icons::PLUG)),
                            resources.selected(state, index).is_some(),
                            item.subtitle.as_deref().map(detail),
                            move |s| select(s, index),
                        );
                    }
                }
            }
            if list.actions.is_empty() {
                list.heading(tr(lang, "結果が見つかりません。"), None);
            }
        }
    }
    list.show(state, placeholder, trigger, kit, layer)
}
