//! Plugin pills above the composer (upstream `PluginComposerPillItems` and
//! `PluginComposerPills`), with the menus and popovers they open.

use paseo_plugin_ui::{
    ComposerPillBehavior, ComposerPillContribution, ComposerPillMenuEntry, ComposerSurface,
    HostComponentKind, NeutralNode, NeutralUiTree, PluginIcon,
};
use rune::{Color, El, Shadow, Spring, SpringPair, Transition, Tx, col, el, icon, text};
use rune_kit::headless::{FloatingPlacement, Tooltip};
use rune_kit::{Menu, MenuEntry, MenuItem, Placement, Popover};

use super::composer::pill;
use crate::i18n::tr;
use crate::icons;
use crate::plugin_composer::{OpenPill, behavior_at};
use crate::plugin_view::{PluginPalette, render_panel_tree, tree_nodes};
use crate::state::{
    PluginRuntimeSnapshot, State, dispatch_plugin_ui_event, press_plugin_composer_pill,
};
use crate::theme::{self, Theme, type_scale};

/// Upstream `PANEL_OFFSET`: a panel is parked over the composer, not hung off its pill.
pub(super) const PANEL_GUTTER: f32 = 12.0;
pub(super) const PANEL_MAX_HEIGHT: f32 = 440.0;
pub(super) const POPOVER_WIDTH: (f32, f32) = (280.0, 420.0);
/// Upstream `PILL_ICON_SIZE`.
const ICON: f32 = 14.0;

pub(super) fn append(state: &State, t: &Theme, layer: &mut Vec<El>, pills: &mut Vec<El>) {
    for plugin in &state.plugin_runtime_snapshots {
        for item in &plugin.composer.items {
            item_pills(state, plugin, &item.id, &item.title, t, layer, pills);
        }
    }
    let (workspace, agent) = (&state.selected_workspace, &state.selected_agent);
    for plugin in &state.plugin_runtime_snapshots {
        for contribution in &plugin.composer_pills {
            if !contribution.hidden
                && contribution.workspace_id == *workspace
                && contribution.agent_id == *agent
            {
                pills.push(button_pill(state, plugin, contribution, t, layer));
            }
        }
    }
}

/// What plugins draw at the end of the selected agent's chat (upstream `PluginChatFooterItems`).
pub(super) fn chat_footers(state: &State, t: &Theme) -> Option<El> {
    let mut items = Vec::new();
    for plugin in &state.plugin_runtime_snapshots {
        let id = &plugin.plugin_id;
        for item in &plugin.composer.chat_footer_items {
            let surface = ComposerSurface::ChatFooter { id: item.clone() };
            let key = format!("plugin-chat-footer-{id}-{item}");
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
            .key("plugin-chat-footer-items")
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
        .child(
            el().size(16.0, 16.0)
                .center()
                .clip_rounded(0.0)
                .child(look.glyph),
        );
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
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let (hovered, focused) = (key.to_owned(), key.to_owned());
    let fade = Spring::new(0.08, 0.0);
    let (blur, alpha) = if t.dark { (8.0, 0.2) } else { (16.0, 0.04) };
    Tooltip::new(key)
        .trigger(pill)
        .open(state.plugin_pills.hinted.as_deref() == Some(key))
        .floating(FloatingPlacement::new(Placement::Top).gap(6.0))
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

/// An `addComposerPill` button.
fn button_pill(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    contribution: &ComposerPillContribution,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let key = format!(
        "composer-plugin-pill-{}-{}",
        plugin.plugin_id, contribution.id
    );
    let icon_key = format!(
        "composer-plugin-icon-{}-{}",
        plugin.plugin_id, contribution.id
    );
    let drawn = plugin.composer.surfaces.get(&ComposerSurface::Icon {
        key: contribution.key.clone(),
    });
    let glyph = if contribution.pending {
        spinner(&key, state, t)
    } else if contribution.component_icon {
        match drawn {
            Some(Ok(tree)) => component(state, tree, &plugin.plugin_id, &icon_key, t),
            Some(Err(_)) => icon(&icons::CIRCLE_ALERT, ICON).color(t.status_danger),
            None => el().size(ICON, ICON),
        }
        .key(icon_key)
    } else {
        crate::plugin_icons::glyph(state, contribution.icon.as_ref(), ICON, t.foreground_muted)
            .key(icon_key)
    };
    let open = state.open_plugin_pill().filter(|open| {
        open.plugin_id == plugin.plugin_id
            && matches!(&open.surface, ComposerSurface::PillPopover { key, .. } if *key == contribution.key)
    });
    let opens = contribution.behavior != ComposerPillBehavior::Action;
    let disabled = contribution.disabled || contribution.pending;
    let mut trigger = plugin_pill(
        key.clone(),
        Look {
            glyph,
            label: contribution.label.as_deref().unwrap_or(&contribution.title),
            accessible: &contribution.title,
            disabled,
            raised: open.is_some(),
            opens,
        },
        t,
    );
    if !disabled {
        let plugin_id = plugin.plugin_id.clone();
        let pill_key = contribution.key.clone();
        let is_open = open.is_some();
        trigger = trigger.on_press(move |state: &mut State| {
            state.plugin_pills.hinted = None;
            if !opens {
                press_plugin_composer_pill(state, &plugin_id, &pill_key, &[]);
            } else if is_open {
                state.close_plugin_pill();
            } else {
                let surface = ComposerSurface::PillPopover {
                    key: pill_key.clone(),
                    path: Vec::new(),
                };
                state.show_plugin_pill(&plugin_id, surface, None);
            }
        });
    }
    let path = match open.map(|open| &open.surface) {
        Some(ComposerSurface::PillPopover { path, .. }) => path.as_slice(),
        _ => &[],
    };
    let pill = match &contribution.behavior {
        ComposerPillBehavior::Action => trigger,
        // A menu item can open a popover: it takes the menu's place over the same pill.
        behavior if behavior_at(behavior, path) == Some(&ComposerPillBehavior::Popover) => popover(
            state,
            plugin,
            open,
            &contribution.title,
            &key,
            trigger,
            t,
            layer,
        ),
        ComposerPillBehavior::Popover => trigger,
        ComposerPillBehavior::Menu { items } => {
            let mut menu = Menu::new(format!("{key}-menu"))
                .label(contribution.title.clone())
                .placement(Placement::TopStart)
                .gutter(PANEL_GUTTER)
                .min_width(POPOVER_WIDTH.0)
                .max_width(POPOVER_WIDTH.1)
                .trigger(trigger)
                .open(open.is_some());
            if open.is_some() {
                let owner = MenuOwner {
                    plugin_id: &plugin.plugin_id,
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
    with_tooltip(state, &key, &contribution.title, pill, t, layer)
}

struct MenuOwner<'a> {
    plugin_id: &'a str,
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
    for entry in items {
        let ComposerPillMenuEntry::Item {
            id,
            title,
            icon: glyph,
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
        let mut item = MenuItem::new(title.clone()).key(format!(
            "plugin-pill-item-{}-{}",
            owner.plugin_id,
            path.join("/")
        ));
        if let Some(glyph) = glyph {
            item = item.lead(menu_icon(state, glyph, t));
        }
        if *disabled {
            entries.push(MenuEntry::item(item.disabled(true)));
            continue;
        }
        let plugin_id = owner.plugin_id.to_owned();
        let pill_key = owner.pill_key.to_owned();
        item = match behavior {
            ComposerPillBehavior::Action => item.on_select(move |state: &mut State| {
                state.close_plugin_pill();
                press_plugin_composer_pill(state, &plugin_id, &pill_key, &path);
            }),
            ComposerPillBehavior::Popover => item.on_select(move |state: &mut State| {
                let surface = ComposerSurface::PillPopover {
                    key: pill_key.clone(),
                    path: path.clone(),
                };
                state.show_plugin_pill(&plugin_id, surface, None);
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
                    let surface = ComposerSurface::PillPopover {
                        key: pill_key.clone(),
                        path: if open { path.clone() } else { parent.clone() },
                    };
                    state.show_plugin_pill(&plugin_id, surface, None);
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
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let mut panel = Popover::new(format!("{key}-popover"))
        .trigger(trigger)
        .label(title.to_owned())
        .open(open.is_some())
        .placement(Placement::TopStart)
        .gutter(PANEL_GUTTER)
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
fn item_pills(
    state: &State,
    plugin: &PluginRuntimeSnapshot,
    item_id: &str,
    title: &str,
    t: &Theme,
    layer: &mut Vec<El>,
    pills: &mut Vec<El>,
) {
    let popover_surface = ComposerSurface::ItemPopover {
        id: item_id.to_owned(),
    };
    let open = state
        .open_plugin_pill()
        .filter(|open| open.plugin_id == plugin.plugin_id && open.surface == popover_surface);
    let Some(Ok(tree)) = plugin.composer.surfaces.get(&ComposerSurface::Item {
        id: item_id.to_owned(),
    }) else {
        return;
    };
    let base = format!("composer-plugin-pill-{}-{item_id}", plugin.plugin_id);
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
        let trigger = kit_pill(state, plugin, tree, node, key.clone(), title, anchored, t);
        let pill = if anchored {
            popover(state, plugin, open, title, &key, trigger, t, layer)
        } else {
            trigger
        };
        let hint = props.get("title").and_then(serde_json::Value::as_str);
        pills.push(match hint {
            Some(hint) => with_tooltip(state, &key, hint, pill, t, layer),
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
            state.plugin_pill_pressed(key.clone());
            dispatch_plugin_ui_event(state, &plugin_id, &panel_id, revision, handler);
        });
    }
    element
}
