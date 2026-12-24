//! The controls plugins put on the composer's toolbar and on the New workspace screen (upstream
//! `ComposerControl` on its `toolbar` and `field` surfaces).

use paseo_plugin_ui::{ComposerSurface, HostComponentKind, NeutralNode, NeutralUiTree, PluginIcon};
use rune::{Color, El, Tx, col, icon, row, text};
use rune_kit::{Menu, MenuItem, Placement, TextInput};
use serde::Deserialize;
use serde_json::{Value, json};

use super::composer::{PillParts, control_pill, labelled_width, palette, toolbar_button};
use super::plugin_pills::component;
use super::workspace::picker_trigger;
use crate::i18n::{tr, trf};
use crate::icons;
use crate::plugin_composer::OpenControl;
use crate::plugin_composers;
use crate::plugin_view::tree_nodes;
use crate::state::{
    PluginRuntimeSnapshot, ShellMenu, State, dispatch_plugin_ui_event_with_payload, set_open_menu,
};
use crate::theme::{self, Theme, metrics, type_scale};

/// Upstream `palette.blue[400]`, a toggle that is on.
const ON: &str = "#60a5fa";
const TOOLBAR_LABEL_MAX: f32 = 160.0;
const SEARCH: &str = "plugin-control-search";

#[derive(Deserialize)]
struct Choice {
    value: String,
    label: String,
    #[serde(default)]
    description: Option<String>,
}

/// One node a plugin's item draws.
pub(super) struct Part<'a> {
    plugin: &'a PluginRuntimeSnapshot,
    surface: &'a ComposerSurface,
    tree: &'a NeutralUiTree,
    node: &'a NeutralNode,
    index: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Toolbar { labels: bool },
    Field,
}

/// What the plugins' items draw on the shown composer's toolbar, or as fields of the New
/// workspace screen.
pub(super) fn parts(state: &State, fields: bool) -> Vec<Part<'_>> {
    let mut parts = Vec::new();
    let shown = if fields {
        plugin_composers::new_workspace(state).map(|(_, target)| target)
    } else {
        plugin_composers::shown(state).map(|key| plugin_composers::composer_id(&key))
    };
    let Some(shown) = shown else { return parts };
    for plugin in &state.plugin_runtime_snapshots {
        let composer = &plugin.composer;
        let ids = if fields {
            &composer.new_workspace_items
        } else {
            &composer.toolbar_items
        };
        for id in ids {
            let (id, place) = (id.clone(), shown.clone());
            let surface = if fields {
                ComposerSurface::NewWorkspace { id, target: place }
            } else {
                ComposerSurface::Toolbar {
                    id,
                    composer: place,
                }
            };
            let Some((surface, Ok(tree))) = composer.surfaces.get_key_value(&surface) else {
                continue;
            };
            let mut nodes = Vec::new();
            flatten(&tree.root, &mut nodes);
            for (index, node) in nodes.into_iter().enumerate() {
                parts.push(Part {
                    plugin,
                    surface,
                    tree,
                    node,
                    index,
                });
            }
        }
    }
    parts
}

fn flatten<'a>(root: &'a NeutralNode, nodes: &mut Vec<&'a NeutralNode>) {
    for node in tree_nodes(root) {
        match node {
            NeutralNode::Empty => {}
            NeutralNode::Element {
                component: HostComponentKind::View,
                children,
                ..
            } if has_control(node) => children.iter().for_each(|child| flatten(child, nodes)),
            node => nodes.push(node),
        }
    }
}

fn has_control(node: &NeutralNode) -> bool {
    matches!(node, NeutralNode::Element { component, children, .. }
        if *component == HostComponentKind::ComposerControl || children.iter().any(has_control))
}

/// The toolbar width the parts take, each with the `gap` before it.
pub(super) fn width(parts: &[Part<'_>], labels: bool, gap: f32) -> f32 {
    let width = |part: &Part<'_>| match Control::of(part) {
        Some(control) if labels && control.lists() => {
            labelled_width(&control.current(), true).min(TOOLBAR_LABEL_MAX)
        }
        _ => metrics::TOOLBAR_BUTTON,
    };
    parts.iter().map(|part| gap + width(part)).sum()
}

pub(super) fn toolbar_control(
    state: &State,
    part: &Part<'_>,
    labels: bool,
    locked: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    draw(state, part, Place::Toolbar { labels }, locked, t, layer)
}

pub(super) fn field(
    state: &State,
    part: &Part<'_>,
    locked: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    draw(state, part, Place::Field, locked, t, layer)
}

fn draw(
    state: &State,
    part: &Part<'_>,
    place: Place,
    locked: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    match Control::of(part) {
        Some(control) => control.draw(state, place, locked, t, layer),
        None => {
            let tree = part.tree_of(part.node);
            component(state, &tree, &part.plugin.plugin_id, &part.key(), t)
        }
    }
}

impl Part<'_> {
    fn key(&self) -> String {
        let (place, id) = match self.surface {
            ComposerSurface::NewWorkspace { id, .. } => ("field", id.as_str()),
            ComposerSurface::Toolbar { id, .. } => ("toolbar", id.as_str()),
            _ => ("", ""),
        };
        let plugin = &self.plugin.plugin_id;
        format!("plugin-{place}-{plugin}-{id}-{}", self.index)
    }

    fn tree_of(&self, node: &NeutralNode) -> NeutralUiTree {
        NeutralUiTree {
            root: node.clone(),
            ..self.tree.clone()
        }
    }
}

struct Control<'a> {
    part: &'a Part<'a>,
    title: &'a str,
}

/// Sends an event of a control to its plugin.
#[derive(Clone)]
struct Event {
    plugin_id: String,
    panel_id: String,
    revision: u64,
    handler: Option<u64>,
}

impl Event {
    fn send(&self, state: &mut State, payload: Option<Value>) {
        if let Some(handler) = self.handler {
            let (plugin_id, panel_id) = (&self.plugin_id, &self.panel_id);
            let revision = self.revision;
            dispatch_plugin_ui_event_with_payload(
                state, plugin_id, panel_id, revision, handler, payload,
            );
        }
    }
}

/// Closes the open list of a control, which hears of it.
fn close(state: &mut State, open_change: &Event) {
    let open = state.plugin_controls.open.take().is_some();
    if state.open_menu == Some(ShellMenu::PluginControl) {
        set_open_menu(state, None);
    }
    if open {
        open_change.send(state, Some(json!(false)));
    }
}

impl<'a> Control<'a> {
    fn of(part: &'a Part<'a>) -> Option<Self> {
        let NeutralNode::Element {
            component: HostComponentKind::ComposerControl,
            props,
            ..
        } = part.node
        else {
            return None;
        };
        let title = props.get("title").and_then(Value::as_str);
        Some(Self {
            part,
            title: title.unwrap_or_default(),
        })
    }

    fn prop(&self, name: &str) -> Option<&'a Value> {
        match self.part.node {
            NeutralNode::Element { props, .. } => props.get(name),
            _ => None,
        }
    }

    fn string(&self, name: &str) -> Option<&'a str> {
        self.prop(name).and_then(Value::as_str)
    }

    fn on(&self, name: &str) -> bool {
        self.prop(name) == Some(&Value::Bool(true))
    }

    fn event(&self, name: &str) -> Event {
        let handler = match self.part.node {
            NeutralNode::Element { events, .. } => events.get(name).copied(),
            _ => None,
        };
        Event {
            plugin_id: self.part.plugin.plugin_id.clone(),
            panel_id: self.part.tree.panel_id.clone(),
            revision: self.part.tree.revision,
            handler,
        }
    }

    fn searches(&self) -> bool {
        self.string("control") == Some("combobox")
    }

    fn lists(&self) -> bool {
        self.searches() || self.string("control") == Some("select")
    }

    fn choices(&self) -> Vec<Choice> {
        let options = self.prop("options").cloned();
        options
            .and_then(|options| serde_json::from_value(options).ok())
            .unwrap_or_default()
    }

    /// The label of the chosen value, or the title while there is none.
    fn current(&self) -> String {
        let value = self.string("value");
        let mut choices = self.choices().into_iter();
        choices
            .find(|choice| Some(choice.value.as_str()) == value)
            .map(|choice| choice.label)
            .or_else(|| self.string("valueLabel").map(str::to_owned))
            .unwrap_or_else(|| self.title.to_owned())
    }

    fn glyph(&self, state: &State, size: f32, ink: Color, t: &Theme) -> El {
        let NeutralNode::Element { children, .. } = self.part.node else {
            return icon(&icons::BLOCKS, size).color(ink);
        };
        if let Some(child) = children.first() {
            let tree = self.part.tree_of(child);
            let key = format!("{}-icon", self.part.key());
            return component(state, &tree, &self.part.plugin.plugin_id, &key, t);
        }
        let source: Option<PluginIcon> = self
            .prop("icon")
            .and_then(|source| serde_json::from_value(source.clone()).ok());
        crate::plugin_icons::glyph(state, source.as_ref(), size, ink)
    }

    fn draw(
        &self,
        state: &State,
        place: Place,
        locked: bool,
        t: &Theme,
        layer: &mut Vec<El>,
    ) -> El {
        let locked = locked || self.on("disabled");
        if self.lists() {
            return self.list(state, place, locked, t, layer);
        }
        let toggle = self.string("control") == Some("toggle");
        let on = toggle && self.on("on");
        let ink = if on {
            palette(ON, t.accent)
        } else {
            t.foreground_muted
        };
        let lang = state.settings.lang();
        let label = if toggle {
            let value = tr(lang, if on { "オン" } else { "オフ" });
            format!("{}: {value}", self.title)
        } else {
            self.title.to_owned()
        };
        let key = self.part.key();
        let mut button = match place {
            Place::Toolbar { .. } => {
                let glyph = self.glyph(state, metrics::ICON_MD, ink, t);
                toolbar_button(key, glyph, &label, t)
            }
            Place::Field => {
                let glyph = self.glyph(state, metrics::ICON_SM, ink, t);
                picker_trigger(&key, label, glyph, None, locked, t)
            }
        };
        if toggle {
            button = button.checked(on);
        }
        if locked {
            return button.disabled(true).opacity(0.5);
        }
        let press = self.event("onPress");
        button.on_press(move |state: &mut State| press.send(state, None))
    }

    fn list(
        &self,
        state: &State,
        place: Place,
        locked: bool,
        t: &Theme,
        layer: &mut Vec<El>,
    ) -> El {
        let key = self.part.key();
        let this = OpenControl {
            plugin_id: self.part.plugin.plugin_id.clone(),
            surface: self.part.surface.clone(),
            index: self.part.index,
        };
        let open = !locked
            && state.open_menu == Some(ShellMenu::PluginControl)
            && state.plugin_controls.open.as_ref() == Some(&this);
        let current = self.current();
        let (mut trigger, placement) = match place {
            Place::Toolbar { labels } => {
                let glyph = self.glyph(state, metrics::ICON_MD, t.foreground_muted, t);
                let parts = PillParts {
                    label: labels,
                    caret: labels,
                };
                let pill = control_pill(key.clone(), glyph, current, self.title, open, parts, t);
                (pill.max_w(TOOLBAR_LABEL_MAX), Placement::TopStart)
            }
            Place::Field => {
                let glyph = self.glyph(state, metrics::ICON_SM, t.foreground_muted, t);
                let trigger = picker_trigger(&key, current.clone(), glyph, Some(open), locked, t)
                    .label(format!("{}: {current}", self.title))
                    .help(self.title);
                (trigger, Placement::BottomStart)
            }
        };
        let open_change = self.event("onOpenChange");
        if locked {
            trigger = trigger.disabled(true).opacity(0.5);
        } else {
            let (searches, open_change) = (self.searches(), open_change.clone());
            trigger = trigger.on_press_tx(move |state: &mut State, tx: &mut Tx| {
                if open {
                    return close(state, &open_change);
                }
                set_open_menu(state, Some(ShellMenu::PluginControl));
                state.plugin_controls.open = Some(this.clone());
                state.plugin_controls.search = Default::default();
                open_change.send(state, Some(json!(true)));
                if searches {
                    tx.focus(SEARCH, false);
                }
            });
        }
        let mut menu = Menu::new(format!("{key}-menu"))
            .label(self.title)
            .trigger(trigger)
            .open(open)
            .placement(placement)
            .min_width(if self.searches() { 280.0 } else { 220.0 })
            .max_width(420.0);
        if open {
            menu = self.entries(state, menu, &key, t);
        }
        menu.on_close(move |state: &mut State| close(state, &open_change))
            .build(&theme::kit(t.dark), layer)
    }

    fn entries(&self, state: &State, mut menu: Menu, key: &str, t: &Theme) -> Menu {
        let lang = state.settings.lang();
        if self.searches() {
            let query = self.event("onQueryChange");
            let search = TextInput::new(&state.plugin_controls.search)
                .label(tr(lang, "検索"))
                .placeholder(tr(lang, "検索..."))
                .leading_icon(&icons::SEARCH)
                .width(None)
                .on_edit(|state: &mut State| &mut state.plugin_controls.search)
                .on_change(move |state: &mut State, _| {
                    let text = state.plugin_controls.search.text.clone();
                    query.send(state, Some(json!(text)));
                })
                .build(&theme::kit(t.dark))
                .key(SEARCH);
            menu = menu.custom(col().w_full().px(8.0).pt(8.0).pb(4.0).child(search));
        }
        let value = self.string("value");
        let choices = self.choices();
        if choices.is_empty() {
            let message = if let Some(error) = self.string("error") {
                trf(lang, "検索に失敗しました: {0}", &[error])
            } else if self.on("searching") {
                tr(lang, "検索中…").to_owned()
            } else {
                tr(lang, "結果がありません").to_owned()
            };
            return menu.custom(
                row().w_full().px(12.0).py(8.0).child(
                    text(message)
                        .key("plugin-control-message")
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .wrap(),
                ),
            );
        }
        for choice in choices {
            let select = self.event("onSelect");
            let mut item = MenuItem::new(choice.label)
                .key(format!("{key}-option-{}", choice.value))
                .checked(value == Some(choice.value.as_str()));
            if let Some(description) = choice.description {
                item = item.description(description);
            }
            menu = menu.item(item.on_select(move |state: &mut State| {
                // The control closes itself, once it has looked the choice up in its results.
                state.plugin_controls.open = None;
                set_open_menu(state, None);
                select.send(state, Some(json!(choice.value)));
            }));
        }
        menu
    }
}
