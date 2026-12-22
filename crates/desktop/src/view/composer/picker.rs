//! Search stays focused while the list tracks its active descendant.
use super::*;
use crate::agent_profile_appearance::{profile_color, profile_glyph};
use crate::model_browser::{self, FoldKind, Item, Pane, PickerInput, Projection, RailItem, Status};
use crate::state::SettingsSection;
use rune::ScrollSpec;
use rune_kit::{Popover, TextInput};
use std::rc::Rc;

/// Upstream `model-browser-panes` sizes.
const TWO_PANE_WIDTH: f32 = 560.;
const SINGLE_PANE_WIDTH: f32 = 360.;
const RAIL_WIDTH: f32 = 192.;
const ROW_HEIGHT: f32 = 36.;
const HEADING_HEIGHT: f32 = 32.;
const SEARCH_KEY: &str = "composer-picker-search";

pub(super) fn toggle(state: &mut State, menu: ShellMenu, owner: &ComposerDraftKey, tx: &mut Tx) {
    toggle_menu(state, menu, owner);
    if menu_is_open(state, menu, owner) {
        tx.focus(SEARCH_KEY, false);
    }
}

enum Leading {
    Icon(&'static Icon),
    Warning,
}

type Action = Rc<dyn Fn(&mut State)>;

enum Line {
    Static(El),
    Item { index: usize, el: El, fill: Color },
}

struct List<'a> {
    lines: Vec<Line>,
    actions: Vec<(String, Action)>,
    theme: &'a Theme,
    keys: Keys,
}

/// The model picker's rail, for keys that move between it and the list.
#[derive(Clone)]
struct Nav {
    rail: Vec<String>,
    rail_key: String,
    rail_focus: bool,
    /// Browsing two panes without a query, where Left and Right move between them.
    browsing: bool,
}

/// How the popover around the list is laid out.
struct Frame {
    active: Option<usize>,
    width: f32,
    /// A fixed height keeps the popover still while its content changes.
    height: Option<f32>,
    rail: Option<El>,
    header: Option<El>,
    /// An empty, loading or error state under the rows.
    footer: Option<El>,
    nav: Option<Nav>,
}

impl Frame {
    fn new(width: f32, active: Option<usize>) -> Self {
        Self {
            active,
            width,
            height: None,
            rail: None,
            header: None,
            footer: None,
            nav: None,
        }
    }
}

fn step(current: Option<usize>, count: usize, down: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    Some(match (current, down) {
        (None, true) => 0,
        (None, false) => count - 1,
        (Some(i), true) => (i + 1) % count,
        (Some(i), false) => (i + count - 1) % count,
    })
}

impl<'a> List<'a> {
    fn new(theme: &'a Theme, keys: Keys) -> Self {
        Self {
            lines: vec![],
            actions: vec![],
            theme,
            keys,
        }
    }
    fn push(&mut self, key: String, el: El, fill: Color, action: Action) {
        self.lines.push(Line::Item {
            index: self.actions.len(),
            el,
            fill,
        });
        self.actions.push((key, action));
    }
    /// The highlighted row: the one the user moved to, else `fallback`, else the first.
    fn resolve(&self, moved: Option<&str>, fallback: Option<&str>) -> Option<usize> {
        let find = |key: &str| self.actions.iter().position(|(k, _)| k == key);
        moved
            .and_then(find)
            .or_else(|| fallback.and_then(find))
            .or((!self.actions.is_empty()).then_some(0))
    }
    fn heading(&mut self, label: &str, glyph: Option<&'static Icon>) {
        let ink = self.theme.foreground_muted;
        let mut line = row().center_y().gap(8.).px(10.).h(28.);
        if let Some(g) = glyph {
            line.push_child(menu_glyph(g, ink));
        }
        self.lines.push(Line::Static(
            line.child(text(label.to_owned()).font(type_scale::sm()).color(ink)),
        ));
    }
    fn item(
        &mut self,
        key: String,
        label: String,
        glyph: Option<Leading>,
        checked: bool,
        trailing: Option<El>,
        action: impl Fn(&mut State) + 'static,
    ) {
        let t = self.theme;
        let action: Action = Rc::new(action);
        let mut line = row().center_y().w_full().radius(6.).hover_fill(t.surface2);
        let press = action.clone();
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
                press(s);
                if s.open_menu.is_some() {
                    tx.focus(SEARCH_KEY, false);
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
        if let Some(trailing) = trailing {
            line.push_child(trailing);
        }
        self.push(key, line, t.surface2, action);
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
            self.lines.push(Line::Static(
                text(tr(view.lang, "読み込み中"))
                    .key(self.keys.get("composer-thinking-loading"))
                    .disabled(true)
                    .color(self.theme.foreground_muted)
                    .px(10.),
            ));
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
        frame: Frame,
    ) -> El {
        let lang = state.settings.lang();
        let model = state.open_menu == Some(ShellMenu::ComposerModel);
        let keys = self.keys;
        let t = self.theme;
        let actions = self.actions;
        let active = frame.active;
        let nav = frame.nav;
        let flush = frame.height.is_some();
        let body = col()
            .w_full()
            .role("listbox")
            .gap(if flush { 0. } else { 2. })
            .children(self.lines.into_iter().map(|line| match line {
                Line::Static(el) => el,
                Line::Item { index, el, fill } if Some(index) == active => el.fill(fill),
                Line::Item { el, .. } => el,
            }));
        let input = TextInput::new(&state.compose.picker.query)
            .placeholder(placeholder.to_owned())
            .label(placeholder.to_owned())
            .leading_icon(&icons::SEARCH)
            .plain()
            .width(None)
            .autofocus()
            .active_descendant(active.and_then(|i| actions.get(i)).map(|a| a.0.clone()))
            .on_edit(|s: &mut State| &mut s.compose.picker.query)
            .on_change(|s: &mut State, tx| {
                composer::search::edited(s, tx);
                s.compose.picker.active = None;
                tx.scroll_into_view("picker-top");
            })
            .on_key(move |s: &mut State, e, tx| {
                let p = &mut s.compose.picker;
                let n = actions.len();
                let rail = nav.as_ref().filter(|nav| nav.rail_focus);
                match e.key {
                    Key::Escape if model && !p.query.text.is_empty() => {
                        p.query.replace_text("");
                        tx.focus(SEARCH_KEY, false);
                        p.active = None;
                        tx.scroll_into_view("picker-top");
                    }
                    Key::Escape => set_open_menu(s, None),
                    Key::Down | Key::Up => {
                        let down = e.key == Key::Down;
                        if let Some(nav) = rail {
                            let current = nav.rail.iter().position(|k| *k == nav.rail_key);
                            let Some(next) = step(current, nav.rail.len(), down) else {
                                return false;
                            };
                            p.rail = Some(nav.rail[next].clone());
                            p.active = None;
                        } else {
                            let Some(next) = step(active, n, down) else {
                                return false;
                            };
                            p.active = Some(actions[next].0.clone());
                            tx.scroll_into_view(actions[next].0.clone());
                        }
                    }
                    Key::Enter if rail.is_some() => {
                        if n > 0 {
                            p.rail_focus = false;
                            p.active = None;
                        }
                    }
                    Key::Enter => {
                        if let Some((_, action)) = active.and_then(|i| actions.get(i)) {
                            action(s);
                        }
                    }
                    Key::Right if rail.is_some() && n > 0 => {
                        p.rail_focus = false;
                        p.active = None;
                    }
                    Key::Left
                        if nav
                            .as_ref()
                            .is_some_and(|nav| nav.browsing && !nav.rail_focus) =>
                    {
                        p.rail_focus = true;
                        p.active = None;
                    }
                    _ => return false,
                }
                true
            })
            .build(kit)
            .key(SEARCH_KEY);
        let mut scroll = col()
            .w_full()
            .shrink()
            .min_h(0.)
            .scroll(ScrollSpec::default())
            .child(body.key("picker-top"))
            .children(frame.footer);
        scroll = if flush {
            scroll.grow(1.).pb(8.)
        } else {
            scroll.max_h(720.).padding(6.)
        };
        let pane = col()
            .grow(1.)
            .shrink()
            .min_w(0.)
            .min_h(0.)
            .children(frame.header)
            .child(scroll.with_scroll_bar(t));
        let content = match frame.rail {
            Some(rail) => row()
                .w_full()
                .grow(1.)
                .shrink()
                .min_h(0.)
                .child(rail)
                .child(pane),
            None => pane,
        };
        let mut body = col()
            .on_escape(|s: &mut State, _| set_open_menu(s, None))
            .w_full()
            .shrink()
            .min_h(0.)
            .child(
                row()
                    .px(8.)
                    .py(6.)
                    .border_sides([0., 0., 1., 0.], t.border)
                    .child(input),
            )
            .child(content);
        if let Some(height) = frame.height {
            body = body.h(height);
        }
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
        .width(frame.width)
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
    let mut list = List::new(t, keys);
    list.modes(view, &state.compose.picker.query.text.trim().to_lowercase());
    if list.actions.is_empty() {
        list.heading(tr(lang, "一致なし"), None);
    }
    let active = list.resolve(state.compose.picker.active.as_deref(), None);
    list.show(
        state,
        tr(lang, "モードを検索..."),
        trigger,
        kit,
        layer,
        Frame::new(260., active),
    )
}

fn open_provider_settings(state: &mut State, provider: &str) {
    crate::state::open_settings(state);
    crate::state::select_settings_section(state, SettingsSection::Providers);
    state.provider_settings.select(Some(provider.to_owned()));
}

fn open_profile_settings(state: &mut State) {
    crate::state::open_settings(state);
    crate::state::select_settings_section(state, SettingsSection::AgentProfiles);
}

/// A ghost pencil beside a pane or section title (upstream `CustomizeProviderButton` and
/// `EditProfilesButton`).
fn pencil(key: String, label: String, t: &Theme, action: impl Fn(&mut State) + 'static) -> El {
    el().key(key)
        .role("button")
        .focusable(true)
        .label(label.clone())
        .help(label)
        .size(28., 28.)
        .center()
        .radius(6.)
        .hover_fill(t.surface2)
        .child(icon(&icons::PENCIL, metrics::ICON_SM).color(t.foreground_muted))
        .on_press(action)
}

/// The list's title bar: the open provider or Profiles, with its settings pencil.
fn pane_header(title: &str, action: Option<El>, t: &Theme) -> El {
    row()
        .w_full()
        .h(ROW_HEIGHT)
        .center_y()
        .gap(8.)
        .pl(12.)
        .pr(4.)
        .child(
            text(title.to_owned())
                .grow(1.)
                .truncate()
                .font(type_scale::sm_medium())
                .color(t.foreground),
        )
        .children(action)
}

/// A muted label above a group of rows (upstream `ModelBrowserSectionHeading`).
fn section_heading(title: &str, action: Option<El>, t: &Theme) -> El {
    row()
        .w_full()
        .h(HEADING_HEIGHT)
        .center_y()
        .gap(8.)
        .px(12.)
        .child(
            text(title.to_owned())
                .grow(1.)
                .truncate()
                .font(type_scale::sm())
                .color(t.foreground_muted),
        )
        .children(action)
}

/// A centred glyph and message for a pane with nothing to pick.
fn pane_state(key: String, glyph: &'static Icon, message: String, t: &Theme) -> El {
    col()
        .key(key)
        .w_full()
        .padding(16.)
        .gap(8.)
        .items_center()
        .child(icon(glyph, metrics::ICON_MD).color(t.foreground_muted))
        .child(
            text(message)
                .wrap()
                .font(type_scale::base())
                .color(t.foreground_muted),
        )
}

/// One picker row (upstream `ModelBrowserRow`): a 16 pt leading glyph, the label with an inline
/// muted description, and a trailing check slot for selectable rows.
struct RowParts {
    key: String,
    label: String,
    muted: bool,
    leading: El,
    tag: Option<String>,
    description: Option<String>,
    check: Option<bool>,
}

fn browser_row(parts: RowParts, t: &Theme) -> El {
    let a11y = match &parts.description {
        Some(description) => format!("{} · {description}", parts.label),
        None => parts.label.clone(),
    };
    let mut line = row()
        .key(parts.key)
        .role("option")
        .label(a11y)
        .w_full()
        .h(ROW_HEIGHT)
        .px(12.)
        .gap(8.)
        .center_y()
        .hover_fill(t.surface_selected)
        .child(row().w(16.).center().child(parts.leading))
        .child(
            text(parts.label)
                .shrink()
                .min_w(0.)
                .truncate()
                .font(type_scale::base())
                .color(if parts.muted {
                    t.foreground_muted
                } else {
                    t.foreground
                }),
        );
    if let Some(tag) = parts.tag {
        line.push_child(
            el().px(4.)
                .radius(4.)
                .fill(t.surface2)
                .child(text(tag).font(type_scale::sm()).color(t.foreground_muted)),
        );
    }
    line.push_child(
        text(parts.description.unwrap_or_default())
            .grow(1.)
            .shrink()
            .min_w(0.)
            .truncate()
            .font(type_scale::sm())
            .color(t.foreground_muted),
    );
    if let Some(checked) = parts.check {
        let mut slot = row().w(16.).center();
        if checked {
            slot.push_child(icon(&icons::CHECK, metrics::ICON_SM).color(t.foreground_muted));
        }
        line.push_child(slot);
    }
    line
}

/// A row's key; models of the current provider keep the short form.
fn item_key(item: &Item, view: &ControlsView, keys: &Keys) -> String {
    keys.get(&match item {
        Item::Model { provider, id, .. } if *provider == view.provider => {
            format!("composer-model-{id}")
        }
        Item::Model { provider, id, .. } => format!("composer-model-{provider}-{id}"),
        Item::Fold { provider, .. } => format!("composer-legacy-{provider}"),
        Item::Profile(profile) => format!("composer-profile-{}", profile.id),
        Item::CreateProfile => "composer-profile-create".to_owned(),
    })
}

fn push_item(list: &mut List, item: &Item, searching: bool, view: &ControlsView, lang: Lang) {
    let t = list.theme;
    let key = item_key(item, view, &list.keys);
    let (parts, action): (RowParts, Action) = match item.clone() {
        Item::Model {
            provider,
            provider_label,
            id,
            label,
            description,
            tag,
            selected,
        } => {
            let target = view.target.clone();
            let description = if searching {
                Some(match description {
                    Some(description) => format!("{provider_label} · {description}"),
                    None => provider_label,
                })
            } else {
                description
            };
            (
                RowParts {
                    key: key.clone(),
                    label,
                    muted: false,
                    leading: crate::plugin_icons::agent_provider_glyph(
                        &provider,
                        None,
                        metrics::ICON_SM,
                        t.foreground,
                    ),
                    tag: tag.map(|kind| {
                        tr(
                            lang,
                            match kind {
                                FoldKind::Older => "以前",
                                FoldKind::All => "すべてのモデル",
                            },
                        )
                        .to_owned()
                    }),
                    description,
                    check: Some(selected),
                },
                Rc::new(move |s: &mut State| match &target {
                    ControlTarget::Draft(_) => composer::select_draft_model(s, &provider, &id),
                    ControlTarget::Agent { .. } | ControlTarget::Remote { .. } => {
                        composer::apply_change_target(
                            s,
                            &target,
                            ConfigChange::Model(Some(id.clone())),
                        )
                    }
                }),
            )
        }
        Item::Fold {
            provider,
            kind,
            count,
            expanded,
        } => {
            let fold_key = key.clone();
            (
                RowParts {
                    key: key.clone(),
                    label: trf(
                        lang,
                        match kind {
                            FoldKind::Older => "以前のモデル ({0})",
                            FoldKind::All => "すべてのモデル ({0})",
                        },
                        &[&count.to_string()],
                    ),
                    muted: true,
                    leading: icon(
                        if expanded {
                            &icons::CHEVRON_DOWN
                        } else {
                            &icons::CHEVRON_RIGHT
                        },
                        metrics::ICON_SM,
                    )
                    .color(t.foreground_muted),
                    tag: None,
                    description: None,
                    check: None,
                },
                Rc::new(move |s: &mut State| {
                    s.compose.picker.folds.insert(provider.clone(), !expanded);
                    s.compose.picker.active = Some(fold_key.clone());
                }),
            )
        }
        Item::Profile(profile) => {
            let tint = profile
                .color
                .as_deref()
                .and_then(|key| profile_color(key, t.dark))
                .unwrap_or(t.foreground);
            let leading = profile_glyph(
                profile.icon.as_deref(),
                &profile.provider,
                None,
                metrics::ICON_SM,
                tint,
            );
            let id = profile.id.clone();
            (
                RowParts {
                    key: key.clone(),
                    label: profile.name,
                    muted: false,
                    leading,
                    tag: None,
                    description: Some(profile.summary),
                    check: None,
                },
                Rc::new(move |s: &mut State| composer::apply_profile(s, &id)),
            )
        }
        Item::CreateProfile => (
            RowParts {
                key: key.clone(),
                label: tr(lang, "プロファイルを作成").to_owned(),
                muted: true,
                leading: icon(&icons::PLUS, metrics::ICON_SM).color(t.foreground_muted),
                tag: None,
                description: None,
                check: None,
            },
            Rc::new(open_profile_settings),
        ),
    };
    let press = action.clone();
    let line = browser_row(parts, t).on_press_tx(move |s: &mut State, tx: &mut Tx| {
        press(s);
        if s.open_menu.is_some() {
            tx.focus(SEARCH_KEY, false);
        }
    });
    list.push(key, line, t.surface_selected, action);
}

fn rail(projection: &Projection, keys: &Keys, lang: Lang, t: &Theme) -> El {
    let divider = || {
        el().w_full()
            .px(12.)
            .py(4.)
            .child(el().w_full().h(1.).fill(t.border))
    };
    let mut items = col().w_full().py(4.);
    for item in &projection.rail {
        if let RailItem::Provider {
            starts_error_group: true,
            ..
        } = item
        {
            items.push_child(divider());
        }
        let selected = item.key() == projection.rail_key;
        let (key, label, leading, muted, status) = match item {
            RailItem::Profiles => (
                "composer-model-rail-profiles".to_owned(),
                tr(lang, "プロファイル").to_owned(),
                icon(&icons::LAYERS, metrics::ICON_SM).color(t.foreground_muted),
                false,
                None,
            ),
            RailItem::Provider {
                provider,
                label,
                status,
                ..
            } => (
                format!("composer-model-rail-{provider}"),
                label.clone(),
                crate::plugin_icons::agent_provider_glyph(
                    provider,
                    None,
                    metrics::ICON_SM,
                    t.foreground,
                ),
                matches!(status, Status::Error(_)),
                match status {
                    Status::Ready => None,
                    Status::Loading => Some(
                        icon(&icons::LOADER_CIRCLE, metrics::ICON_XS).color(t.foreground_muted),
                    ),
                    Status::Error(_) => Some(
                        icon(&icons::TRIANGLE_ALERT, metrics::ICON_XS).color(t.foreground_muted),
                    ),
                },
            ),
        };
        let rail_key = item.key().to_owned();
        let mut line = row()
            .key(keys.get(&key))
            .role("tab")
            .label(label.clone())
            .w_full()
            .h(ROW_HEIGHT)
            .px(12.)
            .gap(8.)
            .center_y()
            .hover_fill(t.surface_selected)
            .child(row().w(16.).center().child(leading))
            .child(
                text(label)
                    .grow(1.)
                    .shrink()
                    .min_w(0.)
                    .truncate()
                    .font(type_scale::base())
                    .color(if muted {
                        t.foreground_muted
                    } else {
                        t.foreground
                    }),
            )
            .children(status)
            .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                let p = &mut s.compose.picker;
                p.rail = Some(rail_key.clone());
                p.rail_focus = false;
                p.active = None;
                tx.focus(SEARCH_KEY, false);
            });
        if selected {
            // The open entry stays highlighted while the list has focus.
            line = line.fill(if projection.rail_focus {
                t.surface2
            } else {
                t.surface_selected
            });
        }
        items.push_child(line);
        if matches!(item, RailItem::Profiles) {
            items.push_child(divider());
        }
    }
    col()
        .key(keys.get("composer-model-rail"))
        .w(RAIL_WIDTH)
        .h_full()
        .min_h(0.)
        .border_sides([0., 1., 0., 0.], t.border)
        .scroll(ScrollSpec::default())
        .child(items)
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
    let p = &state.compose.picker;
    let query = p.query.text.trim();
    let projection = model_browser::project(
        state,
        view,
        &PickerInput {
            query,
            rail: p.rail.as_deref(),
            rail_focus: p.rail_focus,
            folds: &p.folds,
        },
    );
    let searching = projection.searching();
    let mut list = List::new(t, keys.clone());
    let edit_profiles = || {
        pencil(
            keys.get("composer-model-edit-profiles"),
            tr(lang, "エージェントプロファイルを編集").to_owned(),
            t,
            open_profile_settings,
        )
    };
    let customize = |provider: &str, label: &str| {
        let provider = provider.to_owned();
        pencil(
            keys.get(&format!("composer-model-settings-{provider}")),
            trf(lang, "{0}の設定を開く", &[label]),
            t,
            move |s| open_provider_settings(s, &provider),
        )
    };
    let mut header = None;
    let mut footer = None;
    let mut selected = None;
    match &projection.pane {
        Pane::Provider {
            provider,
            label,
            status,
            profiles,
            models,
        } => {
            if profiles.is_empty() {
                header = Some(pane_header(label, Some(customize(provider, label)), t));
            } else {
                list.lines.push(Line::Static(section_heading(
                    tr(lang, "プロファイル"),
                    Some(edit_profiles()),
                    t,
                )));
                for item in profiles {
                    push_item(&mut list, item, false, view, lang);
                }
                list.lines.push(Line::Static(section_heading(
                    label,
                    Some(customize(provider, label)),
                    t,
                )));
            }
            for item in models {
                push_item(&mut list, item, false, view, lang);
            }
            selected = models.iter().find_map(|item| match item {
                Item::Model { selected: true, .. } => Some(item_key(item, view, &keys)),
                _ => None,
            });
            footer = match status {
                Status::Ready => None,
                Status::Loading => Some(pane_state(
                    keys.get("composer-model-loading"),
                    &icons::LOADER_CIRCLE,
                    tr(lang, "読み込み中").to_owned(),
                    t,
                )),
                Status::Error(message) => Some(pane_state(
                    keys.get("composer-model-error"),
                    &icons::TRIANGLE_ALERT,
                    message.clone(),
                    t,
                )),
            };
        }
        Pane::Profiles(items) => {
            header = Some(pane_header(
                tr(lang, "プロファイル"),
                Some(edit_profiles()),
                t,
            ));
            for item in items {
                push_item(&mut list, item, false, view, lang);
            }
        }
        Pane::Search { profiles, models } => {
            if !profiles.is_empty() {
                list.lines.push(Line::Static(section_heading(
                    tr(lang, "プロファイル"),
                    None,
                    t,
                )));
                for item in profiles {
                    push_item(&mut list, item, true, view, lang);
                }
                if !models.is_empty() {
                    list.lines
                        .push(Line::Static(section_heading(tr(lang, "モデル"), None, t)));
                }
            }
            for item in models {
                push_item(&mut list, item, true, view, lang);
            }
        }
        Pane::NoMatches(_) => {}
    }
    if folded {
        if searching {
            list.modes(view, &query.to_lowercase());
        } else {
            list.settings(view);
        }
    }
    if let Pane::NoMatches(query) = &projection.pane
        && list.actions.is_empty()
    {
        footer = Some(pane_state(
            keys.get("composer-model-no-matches"),
            &icons::SEARCH,
            trf(lang, "「{0}」に一致するモデルがありません", &[query]),
            t,
        ));
    }
    let active = if projection.rail_focus {
        None
    } else {
        list.resolve(p.active.as_deref(), selected.as_deref())
    };
    let browsing = projection.two_pane && !searching;
    let mut frame = Frame::new(
        if projection.two_pane {
            TWO_PANE_WIDTH
        } else {
            SINGLE_PANE_WIDTH
        },
        active,
    );
    frame.height = Some(if folded {
        model_browser::MAX_HEIGHT
    } else {
        projection.height
    });
    frame.header = header.filter(|_| !searching);
    frame.footer = footer;
    if browsing {
        frame.rail = Some(rail(&projection, &keys, lang, t));
    }
    if projection.two_pane {
        frame.nav = Some(Nav {
            rail: projection.rail.iter().map(|r| r.key().to_owned()).collect(),
            rail_key: projection.rail_key.clone(),
            rail_focus: projection.rail_focus,
            browsing,
        });
    }
    list.show(
        state,
        if model_browser::has_profiles(state, view) {
            tr(lang, "モデルとプロファイルを検索...")
        } else {
            tr(lang, "モデルを検索...")
        },
        trigger,
        kit,
        layer,
        frame,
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
    let mut list = List::new(t, keys.clone());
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
    let active = list.resolve(state.compose.picker.active.as_deref(), None);
    list.show(
        state,
        placeholder,
        trigger,
        kit,
        layer,
        Frame::new(400., active),
    )
}
