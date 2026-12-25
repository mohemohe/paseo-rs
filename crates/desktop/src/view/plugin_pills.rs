//! Plugin pills above the composer (upstream `PluginComposerPillItems` and
//! `PluginComposerPills`) and buttons in the header (`PluginHeaderButtons`), with the menus and
//! popovers they open.

use paseo_plugin_ui::{
    ComposerPillBehavior, ComposerPillContribution, ComposerPillMenuEntry, ComposerSurface,
    HostComponentKind, NeutralNode, NeutralUiTree, PluginComposerPillItem, PluginIcon,
};
use rune::{Color, El, Shadow, Spring, SpringPair, Transition, Tx, col, el, icon, row, text};
use rune_kit::headless::{FloatingPlacement, Tooltip};
use rune_kit::{Menu, MenuEntry, MenuItem, Placement, Popover};

use super::composer::pill;
use super::tracks::PillPane;
use crate::i18n::tr;
use crate::icons;
use crate::plugin_composer::{OpenPill, PillOwner, behavior_at};
use crate::plugin_view::{PluginPalette, render_panel_tree, tree_nodes};
use crate::state::{
    PluginRuntimeSnapshot, ShellMenu, State, dispatch_plugin_ui_event, press_plugin_composer_pill,
    set_open_menu,
};
use crate::theme::{self, Theme, metrics, type_scale};

/// Upstream `PANEL_OFFSET`: a panel is parked over the composer, not hung off its pill.
pub(super) const PANEL_GUTTER: f32 = 12.0;
pub(super) const PANEL_MAX_HEIGHT: f32 = 440.0;
pub(super) const POPOVER_WIDTH: (f32, f32) = (280.0, 420.0);
/// Upstream `PILL_ICON_SIZE`.
const ICON: f32 = 14.0;

/// The pills above the composer of `owner`.
pub(super) fn append(
    state: &State,
    owner: PillOwner<'_>,
    pane: PillPane,
    t: &Theme,
    layer: &mut Vec<El>,
    pills: &mut Vec<El>,
) {
    for plugin in state.plugins_on(owner.server) {
        for item in &plugin.composer.items {
            item_pills(state, plugin, item, owner.agent, pane, t, layer, pills);
        }
    }
    let plugins = state.plugins_on(owner.server);
    for (plugin, contribution) in buttons(plugins, owner.workspace, Some(owner.agent)) {
        let place = Place::Composer(pane);
        pills.push(button(state, plugin, contribution, place, t, layer));
    }
}

/// What plugins of `server` draw at the end of an agent's chat (upstream
/// `PluginChatFooterItems`).
pub(super) fn chat_footers(
    state: &State,
    server: &str,
    agent: &str,
    pane_key: impl Fn(&str) -> String,
    t: &Theme,
) -> Option<El> {
    let mut items = Vec::new();
    for plugin in state.plugins_on(server) {
        let id = &plugin.plugin_id;
        for item in &plugin.composer.chat_footer_items {
            let surface = ComposerSurface::ChatFooter {
                id: item.clone(),
                agent: agent.to_owned(),
            };
            let key = pane_key(&format!("plugin-chat-footer-{id}-{item}"));
            match plugin.composer.surfaces.get(&surface) {
                Some(Ok(tree)) if tree.root != NeutralNode::Empty => {
                    items.push(component(state, tree, id, &key, t));
                }
                Some(Err(error)) => {
                    let lang = state.settings.lang();
                    let message = "プラグインパネルの描画に失敗しました: {0}";
                    items.push(
                        text(crate::i18n::trf(lang, message, &[error]))
                            .key(key)
                            .font(type_scale::base())
                            .color(t.status_danger)
                            .wrap()
                            .px(16.0)
                            .py(16.0),
                    );
                }
                _ => {}
            }
        }
    }
    (!items.is_empty()).then(|| {
        col()
            .key(pane_key("plugin-chat-footer-items"))
            .w_full()
            .min_w(0.0)
            .children(items)
    })
}

struct Look<'a> {
    glyph: El,
    label: &'a str,
    accessible: &'a str,
    disabled: bool,
    raised: bool,
    /// Whether a press opens something, which shows a chevron.
    opens: bool,
}

/// Upstream `Pill`: a glyph, a one-line label and an optional chevron, 160 pt wide at most.
fn plugin_pill(key: String, look: Look<'_>, t: &Theme) -> El {
    let mut element = pill(key, t)
        .role("button")
        .label(look.accessible.to_owned())
        .max_w(160.0)
        .child(icon_slot(look.glyph));
    if !look.label.is_empty() {
        element.push_child(
            text(look.label.to_owned())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    if look.opens {
        element.push_child(icon(&icons::CHEVRON_UP, 12.0).color(t.foreground_muted));
        element = element.expanded(look.raised);
    }
    if look.raised {
        element = element.fill(t.surface2);
    }
    if look.disabled {
        return element.disabled(true).opacity(0.5);
    }
    element.focusable(true).hover_fill(t.surface2)
}

/// Upstream `Tooltip` around a pill: its title, over it as soon as the pointer or keyboard focus
/// arrives. `El::help` would leave a macOS window to AppKit's own delayed tooltips.
fn with_tooltip(
    state: &State,
    key: &str,
    title: &str,
    pill: El,
    place: Place,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let (hovered, focused) = (key.to_owned(), key.to_owned());
    let fade = Spring::new(0.08, 0.0);
    let (blur, alpha) = if t.dark { (8.0, 0.2) } else { (16.0, 0.04) };
    Tooltip::new(key)
        .trigger(pill)
        .open(state.plugin_pills.hinted.as_deref() == Some(key))
        .floating(FloatingPlacement::new(place.tooltip()).gap(6.0))
        .label(title)
        // The title already names the pill.
        .describe_trigger(false)
        .on_trigger_hover(move |state: &mut State, inside, _: &mut Tx| {
            state.hint_plugin_pill(&hovered, inside);
        })
        .on_trigger_focus(move |state: &mut State, inside, tx: &mut Tx| {
            state.hint_plugin_pill(&focused, inside && tx.focus_visible());
        })
        .content_with(|| {
            col()
                .max_w(280.0)
                .px(9.0)
                .py(5.0)
                .radius(12.0)
                .border(1.0, t.border_accent)
                .fill(theme::kit(t.dark).c.layer_01)
                .box_shadow(Shadow {
                    y: 4.0,
                    blur,
                    color: Color::BLACK.alpha(alpha),
                    ..Shadow::default()
                })
                .transition(Transition::opacity().springs(SpringPair::new(fade, fade)))
                .child(
                    text(title.to_owned())
                        .font(type_scale::sm())
                        .color(t.foreground)
                        .a11y_hidden()
                        .wrap(),
                )
        })
        .build(layer)
}

fn spinner(key: &str, state: &State, t: &Theme) -> El {
    super::session::history_spinner(
        format!("{key}-spinner"),
        tr(state.settings.lang(), "読み込み中"),
        t,
    )
}

pub(super) fn component(
    state: &State,
    tree: &NeutralUiTree,
    plugin_id: &str,
    path: &str,
    t: &Theme,
) -> El {
    render_panel_tree(state, tree, plugin_id, &PluginPalette::new(t), path)
}

/// Where a plugin's button is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Composer(PillPane),
    Header,
}

impl Place {
    fn icon_size(self) -> f32 {
        match self {
            Self::Composer(_) => ICON,
            Self::Header => metrics::ICON_MD,
        }
    }

    /// Where the button's menu or popover opens, and how far from it.
    fn panel(self) -> (Placement, f32) {
        match self {
            Self::Composer(_) => (Placement::TopStart, PANEL_GUTTER),
            Self::Header => (Placement::BottomEnd, 4.0),
        }
    }

    fn tooltip(self) -> Placement {
        match self {
            Self::Composer(_) => Placement::Top,
            Self::Header => Placement::Bottom,
        }
    }
}

fn button_glyph(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    contribution: &ComposerPillContribution,
    key: &str,
    size: f32,
    t: &Theme,
) -> El {
    let icon_key = format!("{key}-icon");
    if contribution.pending {
        return spinner(key, state, t);
    }
    if !contribution.component_icon {
        let source = contribution.icon.as_ref();
        return crate::plugin_icons::glyph(state, source, size, t.foreground_muted).key(icon_key);
    }
    let surface = ComposerSurface::Icon {
        key: contribution.key.clone(),
    };
    component_glyph(state, plugin, &surface, icon_key, size, t)
}

fn component_glyph(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    surface: &ComposerSurface,
    key: String,
    size: f32,
    t: &Theme,
) -> El {
    match plugin.composer.surfaces.get(surface) {
        Some(Ok(tree)) => component(state, tree, &plugin.plugin_id, &key, t),
        Some(Err(_)) => icon(&icons::CIRCLE_ALERT, size).color(t.status_danger),
        None => el().size(size, size),
    }
    .key(key)
}

fn icon_slot(glyph: El) -> El {
    el().size(16.0, 16.0)
        .center()
        .clip_rounded(0.0)
        .child(glyph)
}

/// The panel of the button, when it is the one that is open.
fn open_button<'a>(
    state: &'a State,
    plugin: &PluginRuntimeSnapshot,
    contribution: &ComposerPillContribution,
) -> Option<(&'a OpenPill, &'a [String])> {
    let open = state.open_plugin_pill()?;
    match &open.surface {
        ComposerSurface::PillPopover { key, path }
            if open.plugin_id == plugin.plugin_id && *key == contribution.key =>
        {
            Some((open, path))
        }
        _ => None,
    }
}

/// An `addComposerPill` or `addHeaderButton` button.
fn button(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    contribution: &ComposerPillContribution,
    place: Place,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let id = format!("{}-{}", plugin.plugin_id, contribution.id);
    let key = match place {
        Place::Composer(pane) => pane.key(&format!("composer-plugin-pill-{id}")),
        Place::Header => format!("header-plugin-button-{id}"),
    };
    let open = open_button(state, plugin, contribution);
    let opens = contribution.behavior != ComposerPillBehavior::Action;
    let disabled = contribution.disabled || contribution.pending;
    let look = Look {
        glyph: button_glyph(state, plugin, contribution, &key, place.icon_size(), t),
        label: match place {
            Place::Composer(_) => contribution.label.as_deref().unwrap_or(&contribution.title),
            Place::Header => contribution.label.as_deref().unwrap_or_default(),
        },
        accessible: &contribution.title,
        disabled,
        raised: open.is_some(),
        opens,
    };
    let mut trigger = match place {
        Place::Composer(_) => plugin_pill(key.clone(), look, t),
        Place::Header => header_button(key.clone(), look, t),
    };
    if !disabled {
        let plugin_id = plugin.plugin_id.clone();
        let pill_key = contribution.key.clone();
        let is_open = open.is_some();
        trigger = trigger.on_press(move |state: &mut State| {
            if let Place::Composer(pane) = place {
                pane.focus(state);
            }
            state.plugin_pills.hinted = None;
            if !opens {
                press_plugin_composer_pill(state, &plugin_id, &pill_key, &[]);
            } else if is_open {
                state.close_plugin_pill();
            } else {
                show_button(state, &plugin_id, &pill_key, Vec::new());
            }
        });
    }
    let path = open.map_or(&[][..], |(_, path)| path);
    let (placement, gutter) = place.panel();
    let button = match &contribution.behavior {
        ComposerPillBehavior::Action => trigger,
        // A menu item can open a popover: it takes the menu's place over the same pill.
        behavior if behavior_at(behavior, path) == Some(&ComposerPillBehavior::Popover) => popover(
            state,
            plugin,
            open.map(|(open, _)| open),
            &contribution.title,
            &key,
            trigger,
            place,
            t,
            layer,
        ),
        ComposerPillBehavior::Popover => trigger,
        ComposerPillBehavior::Menu { items } => {
            let mut menu = Menu::new(format!("{key}-menu"))
                .label(contribution.title.clone())
                .placement(placement)
                .gutter(gutter)
                .min_width(POPOVER_WIDTH.0)
                .max_width(POPOVER_WIDTH.1)
                .trigger(trigger)
                .open(open.is_some());
            if open.is_some() {
                let owner = MenuOwner {
                    plugin,
                    pill_key: &contribution.key,
                    open: path,
                };
                for entry in menu_entries(state, &owner, items, &[], t) {
                    menu = match entry {
                        MenuEntry::Item(item) => menu.item(*item),
                        _ => menu.separator(),
                    };
                }
            }
            menu.on_close(|state: &mut State| state.close_plugin_pill())
                .build(&theme::kit(t.dark), layer)
        }
    };
    with_tooltip(state, &key, &contribution.title, button, place, t, layer)
}

fn show_button(state: &mut State, plugin_id: &str, pill_key: &str, path: Vec<String>) {
    let surface = ComposerSurface::PillPopover {
        key: pill_key.to_owned(),
        path,
    };
    state.show_plugin_pill(plugin_id, surface, None);
}

/// Closes the menu of a button, also the one that lists it for want of room in the header.
pub(super) fn close_button_menu(state: &mut State) {
    state.close_plugin_pill();
    if matches!(
        state.open_menu,
        Some(ShellMenu::PluginHeader | ShellMenu::Workspace)
    ) {
        set_open_menu(state, None);
    }
}

fn header_frame(key: String, label: &str, raised: bool, t: &Theme) -> El {
    let frame = row()
        .key(key)
        .role("button")
        .label(label.to_owned())
        .h(metrics::HEADER_BUTTON.max(type_scale::base().line_height + 4.0))
        .min_w(metrics::HEADER_BUTTON)
        .max_w(160.0)
        .center()
        .gap(4.0)
        .radius(6.0)
        .border(1.0, t.border_accent);
    if raised {
        frame.fill(t.surface2)
    } else {
        frame
    }
}

/// Upstream `ButtonControl` in a header: 26 pt high with a border.
fn header_button(key: String, look: Look<'_>, t: &Theme) -> El {
    let mut element = header_frame(key, look.accessible, look.raised, t)
        .px(8.0)
        .child(icon_slot(look.glyph));
    if !look.label.is_empty() {
        element.push_child(
            text(look.label.to_owned())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    if look.opens {
        element = element.expanded(look.raised);
        element.push_child(icon(&icons::CHEVRON_DOWN, 12.0).color(t.foreground_muted));
    }
    if look.disabled {
        return element.disabled(true).opacity(0.5);
    }
    element.focusable(true).hover_fill(t.surface2)
}

pub(super) type Button<'a> = (&'a PluginRuntimeSnapshot, &'a ComposerPillContribution);

/// The buttons of a workspace for `agent`, or for its header, in the order the plugins registered
/// them.
fn buttons<'a>(
    plugins: impl Iterator<Item = &'a PluginRuntimeSnapshot>,
    workspace: &str,
    agent: Option<&str>,
) -> Vec<Button<'a>> {
    let mut buttons: Vec<_> = plugins
        .flat_map(|plugin| plugin.composer_pills.iter().map(move |pill| (plugin, pill)))
        .filter(|(_, button)| {
            button.agent() == agent && !button.hidden && button.workspace_id == workspace
        })
        .collect();
    buttons.sort_by_key(|(_, button)| button.order);
    buttons
}

fn header_buttons(state: &State) -> Vec<Button<'_>> {
    buttons(state.workspace_plugins(), &state.selected_workspace, None)
}

/// The buttons that a compact header leaves to the workspace's menu.
pub(super) fn menu_buttons(state: &State, window_width: f32) -> Vec<Button<'_>> {
    if super::is_compact(window_width) {
        header_buttons(state)
    } else {
        Vec::new()
    }
}

/// Upstream `PluginHeaderButtons`: the first buttons of the workspace, and the rest in a menu.
pub(super) fn header(
    state: &State,
    window_width: f32,
    t: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    if super::is_compact(window_width) {
        return None;
    }
    let buttons = header_buttons(state);
    let limit = if window_width < 1100.0 { 1 } else { 3 };
    let (shown, rest) = buttons.split_at(limit.min(buttons.len()));
    let mut children: Vec<_> = shown
        .iter()
        .map(|(plugin, contribution)| button(state, plugin, contribution, Place::Header, t, layer))
        .collect();
    if !rest.is_empty() {
        children.push(header_more(state, rest, t, layer));
    }
    (!children.is_empty()).then(|| {
        row()
            .key("header-plugin-buttons")
            .role("toolbar")
            .label(tr(state.settings.lang(), "ワークスペースアクション"))
            .center_y()
            .gap(8.0)
            .children(children)
    })
}

/// Whether the `menu` that lists the buttons is open, or something that one of them opened.
pub(super) fn button_menu_open(state: &State, menu: ShellMenu, buttons: &[Button<'_>]) -> bool {
    let mut buttons = buttons.iter();
    state.open_menu == Some(menu)
        || buttons.any(|(plugin, button)| open_button(state, plugin, button).is_some())
}

/// A popover that one of the buttons in a menu opened. It takes the menu's place.
pub(super) struct ButtonPopover<'a> {
    plugin: &'a PluginRuntimeSnapshot,
    title: &'a str,
    open: &'a OpenPill,
}

pub(super) fn button_popover<'a>(
    state: &'a State,
    buttons: &[Button<'a>],
) -> Option<ButtonPopover<'a>> {
    buttons.iter().find_map(|&(plugin, button)| {
        let (open, path) = open_button(state, plugin, button)?;
        let shown = behavior_at(&button.behavior, path)? == &ComposerPillBehavior::Popover;
        shown.then_some(ButtonPopover {
            plugin,
            title: &button.title,
            open,
        })
    })
}

impl ButtonPopover<'_> {
    pub(super) fn build(
        self,
        state: &State,
        key: &str,
        trigger: El,
        t: &Theme,
        layer: &mut Vec<El>,
    ) -> El {
        let (open, place) = (Some(self.open), Place::Header);
        popover(
            state,
            self.plugin,
            open,
            self.title,
            key,
            trigger,
            place,
            t,
            layer,
        )
    }
}

/// The buttons that do not fit.
fn header_more(state: &State, buttons: &[Button<'_>], t: &Theme, layer: &mut Vec<El>) -> El {
    let key = "header-plugin-more";
    let label = tr(state.settings.lang(), "その他のアクション");
    let open = button_menu_open(state, ShellMenu::PluginHeader, buttons);
    let trigger = header_frame(key.into(), label, open, t)
        .focusable(true)
        .expanded(open)
        .hover_fill(t.surface2)
        .help(label)
        .child(icon(&icons::ELLIPSIS, metrics::ICON_MD).color(t.foreground_muted))
        .on_press(move |state: &mut State| {
            if open {
                close_button_menu(state);
            } else {
                set_open_menu(state, Some(ShellMenu::PluginHeader));
            }
        });
    if let Some(popover) = button_popover(state, buttons) {
        return popover.build(state, key, trigger, t, layer);
    }
    let (placement, gutter) = Place::Header.panel();
    let mut menu = Menu::new(format!("{key}-menu"))
        .label(label)
        .placement(placement)
        .gutter(gutter)
        .min_width(200.0)
        .max_width(POPOVER_WIDTH.1)
        .trigger(trigger)
        .open(open);
    for item in button_rows(state, buttons, key, ShellMenu::PluginHeader, t) {
        menu = menu.item(item);
    }
    menu.on_close(close_button_menu)
        .build(&theme::kit(t.dark), layer)
}

/// A row of `menu` for each button.
pub(super) fn button_rows(
    state: &State,
    buttons: &[Button<'_>],
    key: &str,
    menu: ShellMenu,
    t: &Theme,
) -> Vec<MenuItem> {
    let mut rows = Vec::new();
    for (plugin, button) in buttons {
        let row_key = format!("{key}-{}-{}", plugin.plugin_id, button.id);
        let size = Place::Header.icon_size();
        let glyph = button_glyph(state, plugin, button, &row_key, size, t);
        let mut item = MenuItem::new(button.title.clone())
            .key(row_key)
            .lead(icon_slot(glyph));
        if button.disabled || button.pending {
            rows.push(item.disabled(true));
            continue;
        }
        let (plugin_id, pill_key) = (plugin.plugin_id.clone(), button.key.clone());
        item = match &button.behavior {
            ComposerPillBehavior::Action => item.on_select(move |state: &mut State| {
                close_button_menu(state);
                press_plugin_composer_pill(state, &plugin_id, &pill_key, &[]);
            }),
            ComposerPillBehavior::Popover => item.on_select(move |state: &mut State| {
                show_button(state, &plugin_id, &pill_key, Vec::new());
            }),
            ComposerPillBehavior::Menu { items } => {
                let path = open_button(state, plugin, button).map(|(_, path)| path);
                let owner = MenuOwner {
                    plugin,
                    pill_key: &button.key,
                    open: path.unwrap_or_default(),
                };
                let entries = menu_entries(state, &owner, items, &[], t);
                if path.is_none() {
                    // A click opens it like the pointer resting there does.
                    let (plugin_id, pill_key) = (plugin_id.clone(), pill_key.clone());
                    item = item.on_select(move |state: &mut State| {
                        show_button(state, &plugin_id, &pill_key, Vec::new());
                    });
                }
                item.submenu(entries, path.is_some())
                    .on_submenu(move |state: &mut State, open| {
                        if open {
                            show_button(state, &plugin_id, &pill_key, Vec::new());
                        } else if state.open_plugin_pill().is_some() {
                            state.close_plugin_pill();
                            set_open_menu(state, Some(menu));
                        }
                    })
            }
        };
        rows.push(item);
    }
    rows
}

struct MenuOwner<'a> {
    plugin: &'a PluginRuntimeSnapshot,
    pill_key: &'a str,
    /// The path of the open submenu.
    open: &'a [String],
}

/// Upstream `visibleMenuItems`: hidden items are gone, and separators never lead, trail or
/// repeat.
fn menu_entries(
    state: &State,
    owner: &MenuOwner<'_>,
    items: &[ComposerPillMenuEntry],
    parent: &[String],
    t: &Theme,
) -> Vec<MenuEntry> {
    let mut entries = Vec::new();
    let mut separate = false;
    let plugin_id = &owner.plugin.plugin_id;
    for entry in items {
        let ComposerPillMenuEntry::Item {
            id,
            title,
            icon: glyph,
            component_icon,
            hidden: false,
            disabled,
            behavior,
        } = entry
        else {
            separate |= matches!(entry, ComposerPillMenuEntry::Separator { .. });
            continue;
        };
        if std::mem::take(&mut separate) && !entries.is_empty() {
            entries.push(MenuEntry::Separator);
        }
        let mut path = parent.to_vec();
        path.push(id.clone());
        let mut item = MenuItem::new(title.clone())
            .key(format!("plugin-pill-item-{plugin_id}-{}", path.join("/")));
        if let Some(glyph) = glyph {
            item = item.lead(menu_icon(state, glyph, t));
        } else if *component_icon {
            let surface = ComposerSurface::MenuIcon {
                key: owner.pill_key.to_owned(),
                path: path.clone(),
            };
            let key = format!("plugin-pill-item-icon-{plugin_id}-{}", path.join("/"));
            let glyph = component_glyph(state, owner.plugin, &surface, key, metrics::ICON_MD, t);
            item = item.lead(icon_slot(glyph));
        }
        if *disabled {
            entries.push(MenuEntry::item(item.disabled(true)));
            continue;
        }
        let plugin_id = plugin_id.clone();
        let pill_key = owner.pill_key.to_owned();
        item = match behavior {
            ComposerPillBehavior::Action => item.on_select(move |state: &mut State| {
                close_button_menu(state);
                press_plugin_composer_pill(state, &plugin_id, &pill_key, &path);
            }),
            ComposerPillBehavior::Popover => item.on_select(move |state: &mut State| {
                show_button(state, &plugin_id, &pill_key, path.clone());
            }),
            ComposerPillBehavior::Menu { items } => {
                let parent = parent.to_vec();
                item.submenu(
                    menu_entries(state, owner, items, &path, t),
                    owner.open.starts_with(&path),
                )
                .on_submenu(move |state: &mut State, open| {
                    // Closing the whole menu closes its submenus first.
                    if state.open_plugin_pill().is_none() {
                        return;
                    }
                    let path = if open { &path } else { &parent };
                    show_button(state, &plugin_id, &pill_key, path.clone());
                })
            }
        };
        entries.push(MenuEntry::item(item));
    }
    entries
}

fn menu_icon(state: &State, source: &PluginIcon, t: &Theme) -> El {
    crate::plugin_icons::glyph(state, Some(source), 16.0, t.foreground_muted)
}

/// What a plugin's popover shows: its component, why that failed, or that it is on its way.
pub(super) fn canvas(
    state: &State,
    drawn: Option<Result<&NeutralUiTree, &str>>,
    plugin_id: &str,
    key: &str,
    t: &Theme,
) -> El {
    let body = match drawn {
        Some(Ok(tree)) => component(state, tree, plugin_id, key, t),
        Some(Err(error)) => text(error.to_owned())
            .role("alert")
            .font(type_scale::sm())
            .color(t.status_danger)
            .w_full()
            .padding(12.0)
            .wrap(),
        None => el().w_full().h(48.0).center().child(spinner(key, state, t)),
    };
    col()
        .key(format!("{key}-canvas"))
        .w_full()
        .max_h(PANEL_MAX_HEIGHT)
        .clip_rounded(0.0)
        .child(body)
}

/// Upstream `PluginPopoverSurface`: a bounded canvas with no padding of its own.
#[allow(clippy::too_many_arguments)]
fn popover(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    open: Option<&OpenPill>,
    title: &str,
    key: &str,
    trigger: El,
    place: Place,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let (placement, gutter) = place.panel();
    let mut panel = Popover::new(format!("{key}-popover"))
        .trigger(trigger)
        .label(title.to_owned())
        .open(open.is_some())
        .placement(placement)
        .gutter(gutter)
        .padding(0.0)
        .min_width(POPOVER_WIDTH.0)
        .max_width(POPOVER_WIDTH.1)
        .on_close(|state: &mut State| state.close_plugin_pill());
    if let Some(open) = open {
        let body_key = format!("{key}-body");
        let drawn = plugin.composer.surfaces.get(&open.surface);
        let drawn = drawn.map(|drawn| drawn.as_deref().map_err(String::as_str));
        panel = panel.child(canvas(state, drawn, &plugin.plugin_id, &body_key, t));
    }
    panel.build(&theme::kit(t.dark), layer)
}

/// What an `addComposerPillItem` component draws: usually one pill, or several from a fragment.
#[allow(clippy::too_many_arguments)]
fn item_pills(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    item: &PluginComposerPillItem,
    agent: &str,
    pane: PillPane,
    t: &Theme,
    layer: &mut Vec<El>,
    pills: &mut Vec<El>,
) {
    let (item_id, title) = (&item.id, &item.title);
    let popover_surface = ComposerSurface::ItemPopover {
        id: item_id.clone(),
    };
    let open = state.open_plugin_pill().filter(|open| {
        pane.focused && open.plugin_id == plugin.plugin_id && open.surface == popover_surface
    });
    let Some(Ok(tree)) = plugin.composer.surfaces.get(&ComposerSurface::Item {
        id: item_id.clone(),
        agent: agent.to_owned(),
    }) else {
        return;
    };
    let base = pane.key(&format!(
        "composer-plugin-pill-{}-{item_id}",
        plugin.plugin_id
    ));
    let place = Place::Composer(pane);
    let nodes: Vec<_> = tree_nodes(&tree.root)
        .iter()
        .filter(|node| **node != NeutralNode::Empty)
        .collect();
    let keys: Vec<String> = (0..nodes.len())
        .map(|index| match index {
            0 => base.clone(),
            _ => format!("{base}-{index}"),
        })
        .collect();
    // The pressed pill, or the item's first one when nothing was pressed.
    let anchor = open.map(|open| {
        open.anchor
            .as_ref()
            .and_then(|anchor| keys.iter().position(|key| key == anchor))
            .unwrap_or(0)
    });
    for (index, (node, key)) in nodes.into_iter().zip(keys).enumerate() {
        let anchored = anchor == Some(index);
        let NeutralNode::Element {
            component: HostComponentKind::ComposerPill,
            props,
            ..
        } = node
        else {
            let part = NeutralUiTree {
                root: node.clone(),
                ..(**tree).clone()
            };
            pills.push(component(state, &part, &plugin.plugin_id, &key, t));
            continue;
        };
        let trigger = kit_pill(
            state,
            plugin,
            tree,
            node,
            key.clone(),
            title,
            anchored,
            pane,
            t,
        );
        let pill = if anchored {
            popover(state, plugin, open, title, &key, trigger, place, t, layer)
        } else {
            trigger
        };
        let hint = props.get("title").and_then(serde_json::Value::as_str);
        pills.push(match hint {
            Some(hint) => with_tooltip(state, &key, hint, pill, place, t, layer),
            None => pill,
        });
    }
}

/// The kit's `ComposerPill`, drawn by a pill item.
#[allow(clippy::too_many_arguments)]
fn kit_pill(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    tree: &NeutralUiTree,
    node: &NeutralNode,
    key: String,
    item_title: &str,
    raised: bool,
    pane: PillPane,
    t: &Theme,
) -> El {
    let NeutralNode::Element {
        props,
        events,
        children,
        accessibility_label,
        ..
    } = node
    else {
        return el().key(key);
    };
    let string = |name: &str| props.get(name).and_then(serde_json::Value::as_str);
    let on = |name: &str| props.get(name).and_then(serde_json::Value::as_bool) == Some(true);
    let glyph = if on("pending") {
        spinner(&key, state, t)
    } else if let Some(child) = children.first() {
        let part = NeutralUiTree {
            root: child.clone(),
            ..tree.clone()
        };
        component(state, &part, &plugin.plugin_id, &format!("{key}-icon"), t)
    } else {
        let source: Option<PluginIcon> = props
            .get("icon")
            .and_then(|source| serde_json::from_value(source.clone()).ok());
        crate::plugin_icons::glyph(state, source.as_ref(), ICON, t.foreground_muted)
    };
    let disabled = on("disabled");
    let mut element = plugin_pill(
        key.clone(),
        Look {
            glyph,
            label: string("label").unwrap_or_default(),
            accessible: accessibility_label.as_deref().unwrap_or(item_title),
            disabled,
            raised,
            opens: false,
        },
        t,
    );
    if let Some(handler) = events.get("onPress").copied().filter(|_| !disabled) {
        let plugin_id = plugin.plugin_id.clone();
        let (panel_id, revision) = (tree.panel_id.clone(), tree.revision);
        element = element.on_press(move |state: &mut State| {
            pane.focus(state);
            state.plugin_pill_pressed(key.clone());
            dispatch_plugin_ui_event(state, &plugin_id, &panel_id, revision, handler);
        });
    }
    element
}
