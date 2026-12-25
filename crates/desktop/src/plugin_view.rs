//! Rune rendering for owned live plugin workspace-panel trees.
//!
//! The input trees contain no Boa values. This module maps their JSON-compatible layout subset
//! into Rune elements and turns opaque event handler IDs into bridge commands.

use std::collections::{BTreeMap, BTreeSet};

use paseo_plugin_ui::{HostComponentKind, NeutralNode, NeutralUiTree, PluginLegacySidebarItem};
use rune::{Align, Color, El, ScrollSpec, TextEdit, Tx, col, el, icon, row, text};
use serde_json::Value;

use crate::i18n::{Lang, tr, trf};
use crate::state::{
    MOCK_COUNTER_PANEL_ID, MOCK_COUNTER_PLUGIN_ID, Page, PluginRuntimeSnapshot, PluginScreenRoute,
    PluginTextInputState, PluginWorkspacePanelSnapshot, State, dispatch_plugin_ui_event,
    dispatch_plugin_ui_event_with_payload, increment_plugin_counter,
};
use crate::theme::{self, Theme, type_scale};
use crate::view::{ScrollBarExt, pane_key};

/// The shell colours the plugin panel adapter draws with.
#[derive(Clone, Copy)]
pub(crate) struct PluginPalette {
    theme: Theme,
}

impl PluginPalette {
    pub(crate) fn new(theme: &Theme) -> Self {
        Self { theme: *theme }
    }
}

/// The content of a plugin panel tab: the panel itself, filling the pane as upstream mounts a
/// plugin's panel component as the tab body, with only the runtime's errors, diagnostics and
/// loading states as inline messages above it. Outside live mode it is the mock counter panel.
pub(crate) fn plugin_panel_tab(
    state: &State,
    plugin_id: &str,
    panel_id: &str,
    agent_id: Option<&str>,
    palette: PluginPalette,
    pane: Option<u64>,
) -> El {
    let lang = state.settings.lang();
    let content = if agent_id.is_some_and(|id| !state.plugin_agent_available(id)) {
        inline_messages(vec![loading_text(
            pane_key(pane, "live-plugin-panels-empty"),
            tr(lang, "プラグインを利用できません"),
            &palette,
        )])
    } else if !state.live_mode
        && plugin_id == MOCK_COUNTER_PLUGIN_ID
        && panel_id == MOCK_COUNTER_PANEL_ID
    {
        mock_counter_panel(state, &palette)
    } else {
        let root = col()
            .key(pane_key(pane, "live-plugin-panels"))
            .role("group")
            .label(tr(lang, "実行中のプラグインのワークスペースパネル"))
            .w_full()
            .grow(1.0)
            .min_h(0.0);
        match state
            .plugin_runtime_snapshots
            .iter()
            .find(|plugin| plugin.plugin_id == plugin_id)
        {
            Some(plugin) => root.children(plugin_runtime_content(
                state,
                lang,
                plugin,
                state.plugin_panel(plugin_id, panel_id, agent_id, "workspace"),
                &palette,
                pane,
            )),
            None => root.child(inline_messages(vec![
                text(tr(lang, "このプラグインパネルは実行されていません"))
                    .key(pane_key(pane, "live-plugin-panels-empty"))
                    .role("status")
                    .font(type_scale::base())
                    .color(palette.theme.foreground_muted)
                    .w_full()
                    .wrap(),
            ])),
        }
    };
    col()
        .key(pane_key(pane, "session-pane"))
        .role("region")
        .label(tr(lang, "プラグインパネル"))
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .on_pointer_move_local(keep_pointer)
        .child(content)
        .with_scroll_bar(&palette.theme)
}

/// Scrolling can bring a control under a pointer that does not move, and Rune does not tell the
/// control where that is.
pub(crate) fn keep_pointer(state: &mut State, pointer: rune::PointerEvent, tx: &mut Tx) {
    state.plugin_pointer = Some([pointer.window_x, pointer.window_y]);
    tx.live_only();
}

pub(crate) fn screen_content(
    state: &State,
    route: &PluginScreenRoute,
    t: &Theme,
) -> (String, Vec<El>) {
    let palette = PluginPalette::new(t);
    let plugin = state
        .plugin_runtime_snapshots
        .iter()
        .find(|plugin| plugin.plugin_id == route.plugin_id);
    if let Some(plugin) = plugin {
        let screen = state.plugin_surfaces.iter().find(|panel| {
            panel.plugin_id == route.plugin_id
                && panel.location == "screen"
                && panel.panel_id == route.screen_id
        });
        if screen.is_some() || plugin.error.is_some() {
            return (
                screen.map_or_else(|| route.screen_id.clone(), |panel| panel.title.clone()),
                plugin_runtime_content(
                    state,
                    state.settings.lang(),
                    plugin,
                    screen,
                    &palette,
                    None,
                ),
            );
        }
    }
    (
        route.screen_id.clone(),
        vec![inline_messages(vec![loading_text(
            "plugin-screen-unavailable".into(),
            tr(state.settings.lang(), "プラグインを利用できません"),
            &palette,
        )])],
    )
}

/// The pre-0.11 `addSidebarItem` that opened `route`, whose title and icon head the page.
pub(crate) fn screen_sidebar_item<'a>(
    state: &'a State,
    route: &PluginScreenRoute,
) -> Option<&'a PluginLegacySidebarItem> {
    let id = route.sidebar_item.as_ref()?;
    state
        .plugin_runtime_snapshots
        .iter()
        .find(|plugin| plugin.plugin_id == route.plugin_id)?
        .sidebar_items
        .iter()
        .find(|item| &item.id == id)
}

/// An `addSidebarItem` row (upstream `LegacyPluginSidebarRow`): the app draws it, so it needs no
/// component tree from the plugin.
pub(crate) fn legacy_sidebar_item(
    state: &State,
    plugin_id: &str,
    item: &PluginLegacySidebarItem,
    t: &Theme,
) -> El {
    let route = PluginScreenRoute {
        plugin_id: plugin_id.to_owned(),
        screen_id: item.surface.clone(),
        sidebar_item: Some(item.id.clone()),
        params: BTreeMap::new(),
    };
    let active = matches!(&state.page, Page::PluginScreen(shown) if *shown == route);
    let key = format!("sidebar-plugin-{plugin_id}-{}", item.id);
    crate::view::nav_row_with_icon(&key, &item.title, active, t, |ink| {
        item.icon
            .as_ref()
            .map(|icon| crate::plugin_icons::glyph(state, Some(icon), theme::metrics::ICON_MD, ink))
    })
    .expanded(active)
    .on_press(move |state: &mut State| state.open_plugin_screen(route.clone()))
}

pub(crate) fn sidebar_item(
    state: &State,
    panel: &PluginWorkspacePanelSnapshot,
    t: &Theme,
) -> Option<El> {
    if let Some(error) = &panel.error {
        return Some(error_text(
            format!(
                "sidebar-plugin-error-{}-{}",
                panel.plugin_id, panel.panel_id
            ),
            panel_error(state.settings.lang(), error),
            &PluginPalette::new(t),
        ));
    }
    let tree = panel.tree.as_ref()?;
    if tree.root == NeutralNode::Empty {
        return None;
    }
    Some(render_tree(
        Some(state),
        tree,
        &panel.plugin_id,
        &PluginPalette::new(t),
        &format!("sidebar-plugin-{}-{}", panel.plugin_id, panel.panel_id),
    ))
}

/// An `addSidebarFooterIcon` item: one button on the footer's icon line, or a row of its overflow
/// menu.
pub(crate) struct FooterIcon<'a> {
    pub(crate) panel: &'a PluginWorkspacePanelSnapshot,
    revision: u64,
    props: &'a BTreeMap<String, Value>,
    /// What the plugin drew instead of a declared icon.
    drawn: &'a [NeutralNode],
    label: &'a str,
    press: Option<u64>,
}

impl<'a> FooterIcon<'a> {
    /// `None` while the plugin draws no icon, or drew it wrong.
    pub(crate) fn of(panel: &'a PluginWorkspacePanelSnapshot) -> Option<Self> {
        // Upstream throws, and so draws nothing, for a second icon or a row in the icon's place.
        fn find<'n>(node: &'n NeutralNode, found: &mut Vec<&'n NeutralNode>) -> bool {
            let NeutralNode::Element {
                component,
                children,
                ..
            } = node
            else {
                return true;
            };
            match component {
                HostComponentKind::SidebarFooterIcon => {
                    found.push(node);
                    found.len() == 1
                }
                HostComponentKind::SidebarRow => false,
                _ => children.iter().all(|child| find(child, found)),
            }
        }
        let tree = panel.tree.as_ref()?;
        let mut icon = Vec::new();
        if !find(&tree.root, &mut icon) {
            return None;
        }
        let NeutralNode::Element {
            props,
            accessibility_label,
            events,
            children,
            ..
        } = icon.pop()?
        else {
            return None;
        };
        Some(Self {
            panel,
            revision: tree.revision,
            props,
            drawn: children,
            label: accessibility_label.as_deref().unwrap_or(&panel.title),
            press: events.get("onPress").copied(),
        })
    }

    fn key(&self) -> String {
        format!(
            "sidebar-footer-plugin-{}-{}",
            self.panel.plugin_id, self.panel.panel_id
        )
    }

    fn glyph(&self, state: &State, size: f32, ink: Color, t: &Theme) -> Option<El> {
        if let Some(icon) = self.props.get("icon") {
            let icon = serde_json::from_value(icon.clone()).ok();
            return Some(crate::plugin_icons::glyph(state, icon.as_ref(), size, ink));
        }
        let tree = self.panel.tree.as_ref()?;
        let node = self.drawn.first()?;
        let context = NeutralContext {
            tree,
            state: Some(state),
            plugin_id: &self.panel.plugin_id,
            palette: &PluginPalette::new(t),
            path: format!("{}-icon", self.key()),
            node_path: "icon".into(),
            ink,
            parent_size: [None; 2],
        };
        Some(neutral_node(node, context, 0))
    }

    fn badge(&self, t: &Theme) -> Option<El> {
        let label = style_string(self.props, "badge")?;
        let (fill, ink) = match style_string(self.props, "badgeTone") {
            Some("default") => (t.surface3, t.foreground),
            Some("warning") => (t.status_warning, t.surface0),
            // Upstream `destructiveForeground`.
            Some("danger") => (
                t.destructive,
                if t.dark { t.surface0 } else { Color::WHITE },
            ),
            _ => (t.accent, t.accent_foreground),
        };
        Some(
            row()
                .min_w(14.0)
                .max_w(32.0)
                .px(3.0)
                .center()
                .radius(7.0)
                .fill(fill)
                .child(
                    text(label.to_owned())
                        .font(rune::TextStyle::new(10.0, 600.0).lh(14.0))
                        .color(ink)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                ),
        )
    }

    fn press(&self) -> impl Fn(&mut State) + 'static {
        let (plugin, panel) = (self.panel.plugin_id.clone(), self.panel.panel_id.clone());
        let (revision, press) = (self.revision, self.press);
        move |state| {
            if let Some(handler) = press {
                dispatch_plugin_ui_event(state, &plugin, &panel, revision, handler);
            }
        }
    }

    pub(crate) fn button(&self, state: &State, t: &Theme) -> El {
        let size = theme::metrics::TOOLBAR_BUTTON;
        let active = self.props.get("active") == Some(&Value::Bool(true));
        let ink = if active {
            t.foreground
        } else {
            t.foreground_muted
        };
        el().key(self.key())
            .role("button")
            .label(self.label.to_owned())
            .help(style_string(self.props, "label").unwrap_or(self.label))
            .focusable(true)
            .size(size, size)
            .center()
            .radius(size / 2.0)
            .hover_group()
            .fill(if active {
                t.interaction_highlight
            } else {
                Color::TRANSPARENT
            })
            .hover_fill(t.interaction_highlight)
            .children(
                self.glyph(state, theme::metrics::ICON_MD, ink, t)
                    .map(|glyph| glyph.group_color(t.foreground)),
            )
            .children(self.badge(t).map(|badge| {
                let corner = row().absolute(0.0, 0.0).size(size, size);
                corner.items_start().justify_end().child(badge)
            }))
            .on_press(self.press())
    }

    pub(crate) fn menu_item(&self, state: &State, t: &Theme) -> rune_kit::MenuItem {
        let press = self.press();
        let label = style_string(self.props, "label").unwrap_or(self.label);
        let mut item = rune_kit::MenuItem::new(label)
            .key(self.key())
            .a11y_label(self.label);
        if let Some(glyph) = self.glyph(state, theme::metrics::ICON_SM, t.foreground_muted, t) {
            item = item.lead(glyph);
        }
        if let Some(badge) = style_string(self.props, "badge") {
            item = item.badge(badge);
        }
        // The menu stays open, for pressing again; opening a screen closes it.
        item.on_select(move |state: &mut State| press(state))
    }
}

/// The nodes a component returned: one, or several from a fragment.
pub(crate) fn tree_nodes(root: &NeutralNode) -> &[NeutralNode] {
    match root {
        NeutralNode::Element {
            component: HostComponentKind::View,
            props,
            style,
            children,
            ..
        } if props.is_empty() && style.is_empty() => children.as_slice(),
        root => std::slice::from_ref(root),
    }
}

/// What a plugin's row badge item draws on one workspace's meta line: usually one badge, or
/// several from a fragment. Nodes that draw nothing are left out, so they leave no gap.
pub(crate) fn row_badges(
    state: &State,
    tree: &NeutralUiTree,
    plugin_id: &str,
    path: &str,
    t: &Theme,
) -> Vec<El> {
    let nodes = tree_nodes(&tree.root);
    let palette = PluginPalette::new(t);
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| **node != NeutralNode::Empty)
        .map(|(index, node)| {
            let context = NeutralContext {
                tree,
                state: Some(state),
                plugin_id,
                palette: &palette,
                path: format!("{path}-{index}"),
                node_path: index.to_string(),
                ink: t.foreground_muted,
                parent_size: [None; 2],
            };
            neutral_node(node, context, 0).shrink().min_w(0.0)
        })
        .collect()
}

/// The runtime messages shown above a plugin tab's panel.
fn inline_messages(messages: Vec<El>) -> El {
    col().w_full().px(16.0).py(12.0).gap(8.0).children(messages)
}

/// The deterministic mock local-plugin counter panel.
fn mock_counter_panel(state: &State, palette: &PluginPalette) -> El {
    let t = &palette.theme;
    let workspace_name = state
        .selected_workspace()
        .map(|workspace| workspace.name.clone())
        .unwrap_or_else(|| "Unknown workspace".to_owned());
    let handled_by = state
        .counter
        .handled_by
        .clone()
        .unwrap_or_else(|| "The RPC has not run yet.".to_owned());
    let counter_enabled = state
        .plugins
        .iter()
        .find(|plugin| plugin.id == MOCK_COUNTER_PLUGIN_ID)
        .is_some_and(|plugin| plugin.enabled);
    col()
        .key("plugin-counter-panel")
        .role("region")
        .label("Plugin counter workspace panel")
        .w_full()
        .grow(1.0)
        .padding(24.0)
        .gap(8.0)
        .fill(t.surface0)
        .child(
            text("Plugin counter")
                .font(type_scale::xl())
                .color(t.foreground),
        )
        .child(
            text("Workspace panel surface for the approved local-plugin slice")
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
        )
        .child(
            text(format!("Workspace: {workspace_name}"))
                .key("counter-workspace")
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .wrap(),
        )
        .child(
            text(format!("Handled by: {handled_by}"))
                .key("counter-handled-by")
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
        )
        .child(row().child(crate::view::action_button(
            "plugin-counter-increment",
            format!("RPC counter: {}", state.counter.value),
            format!(
                "Increment plugin counter, currently {}",
                state.counter.value
            ),
            counter_enabled,
            t.accent,
            t.accent_foreground,
            |state, _| increment_plugin_counter(state),
        )))
        .child(
            text("Local mock: increment events are recorded in UI state only.")
                .key("counter-mock-note")
                .font(type_scale::sm())
                .color(t.status_warning)
                .w_full()
                .wrap(),
        )
}

/// One live plugin runtime in its panel's tab: its client error and diagnostics as inline
/// messages, then the tab's panel. The plugin's other contributions are listed in Settings →
/// プラグイン.
fn plugin_runtime_content(
    state: &State,
    lang: Lang,
    plugin: &PluginRuntimeSnapshot,
    panel: Option<&PluginWorkspacePanelSnapshot>,
    palette: &PluginPalette,
    pane: Option<u64>,
) -> Vec<El> {
    let mut messages = Vec::new();
    if let Some(error) = &plugin.error {
        messages.push(error_text(
            format!("live-plugin-error-{}", plugin.plugin_id),
            trf(lang, "プラグインクライアントのエラー: {0}", &[error]),
            palette,
        ));
    }
    for (index, diagnostic) in plugin.diagnostics.iter().take(3).enumerate() {
        messages.push(error_text(
            format!(
                "live-plugin-diagnostic-{}-{index}-{}-{}",
                plugin.plugin_id, diagnostic.phase, diagnostic.message
            ),
            trf(
                lang,
                "プラグインの診断（{0}）: {1}",
                &[&diagnostic.phase, &diagnostic.message],
            ),
            palette,
        ));
    }
    if plugin.diagnostics.len() > 3 {
        messages.push(
            text(trf(
                lang,
                "ほかに {0} 件の診断があります",
                &[&(plugin.diagnostics.len() - 3).to_string()],
            ))
            .font(type_scale::sm())
            .color(palette.theme.status_warning)
            .w_full()
            .wrap(),
        );
    }
    match panel {
        None if plugin.error.is_none() => messages.push(loading_text(
            format!("live-plugin-loading-{}", plugin.plugin_id),
            tr(lang, "プラグインのワークスペースパネルを待っています"),
            palette,
        )),
        None => {}
        Some(panel) => {
            if let Some(error) = &panel.error {
                messages.push(error_text(
                    format!(
                        "live-plugin-panel-error-{}-{}",
                        panel.plugin_id, panel.panel_id
                    ),
                    panel_error(lang, error),
                    palette,
                ));
            } else if panel.tree.is_none() {
                messages.push(loading_text(
                    format!(
                        "live-plugin-panel-loading-{}-{}",
                        panel.plugin_id, panel.panel_id
                    ),
                    if panel.location == "screen" {
                        tr(lang, "読み込み中...")
                    } else {
                        tr(lang, "パネルはワークスペースの入力を待っています")
                    },
                    palette,
                ));
            }
        }
    }

    let mut content = Vec::new();
    if !messages.is_empty() {
        content.push(inline_messages(messages));
    }
    if let Some(panel) = panel
        && let Some(tree) = &panel.tree
    {
        content.push(
            col()
                .key(format!(
                    "live-plugin-panel-{}-{}",
                    panel.plugin_id, panel.panel_id
                ))
                .role("region")
                .label(if panel.location == "screen" {
                    panel.title.clone()
                } else {
                    trf(
                        lang,
                        "プラグインのワークスペースパネル {0}",
                        &[&panel.title],
                    )
                })
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(render_panel_tree(
                    state,
                    tree,
                    &panel.plugin_id,
                    palette,
                    &pane_key(
                        pane,
                        &panel
                            .agent_id
                            .as_ref()
                            .map_or_else(|| "root".to_owned(), |id| format!("root-agent-{id}")),
                    ),
                )),
        );
    }
    content
}

fn loading_text(key: String, message: &str, palette: &PluginPalette) -> El {
    text(message.to_owned())
        .key(key)
        .role("status")
        .font(type_scale::sm())
        .color(palette.theme.foreground_muted)
        .w_full()
        .wrap()
}

#[cfg(test)]
fn render_neutral_tree(tree: &NeutralUiTree, plugin_id: &str, palette: &PluginPalette) -> El {
    render_tree(None, tree, plugin_id, palette, "root")
}

pub(crate) fn render_panel_tree(
    state: &State,
    tree: &NeutralUiTree,
    plugin_id: &str,
    palette: &PluginPalette,
    path: &str,
) -> El {
    render_tree(Some(state), tree, plugin_id, palette, path)
}

fn render_tree(
    state: Option<&State>,
    tree: &NeutralUiTree,
    plugin_id: &str,
    palette: &PluginPalette,
    path: &str,
) -> El {
    neutral_node(
        &tree.root,
        NeutralContext {
            tree,
            state,
            plugin_id,
            palette,
            path: path.to_owned(),
            node_path: String::new(),
            ink: palette.theme.foreground,
            parent_size: [None; 2],
        },
        0,
    )
}

struct NeutralContext<'a> {
    state: Option<&'a State>,
    tree: &'a NeutralUiTree,
    plugin_id: &'a str,
    palette: &'a PluginPalette,
    path: String,
    /// Key- and index-based path independent of the view's root prefix, used to persist
    /// per-control editing state across views and panes.
    node_path: String,
    ink: Color,
    parent_size: [Option<f32>; 2],
}

fn plugin_text_input_key(plugin_id: &str, panel_id: &str, node_path: &str) -> String {
    format!("{plugin_id}\0{panel_id}\0{node_path}")
}

/// Keeps the desktop's per-input editing buffers aligned with the latest plugin trees. A local
/// edit wins until the plugin echoes it back, so a slow RPC response cannot move the caret or
/// discard characters typed in the meantime.
pub(crate) fn sync_plugin_text_inputs(
    snapshots: &[PluginRuntimeSnapshot],
    surfaces: &[PluginWorkspacePanelSnapshot],
    inputs: &mut BTreeMap<String, PluginTextInputState>,
) {
    let mut seen = BTreeSet::new();
    for runtime in snapshots {
        let surfaces = surfaces
            .iter()
            .filter(|panel| panel.plugin_id == runtime.plugin_id);
        let panels = runtime.panels.iter().chain(surfaces).filter_map(|panel| {
            let tree = panel.tree.as_ref()?;
            Some((&tree.panel_id, tree))
        });
        let files = runtime.file_panels.trees.values().flatten();
        for (panel_id, tree) in panels.chain(files.map(|tree| (&tree.panel_id, &**tree))) {
            sync_plugin_text_inputs_node(
                &tree.root,
                &runtime.plugin_id,
                panel_id,
                tree.revision,
                "",
                &mut seen,
                inputs,
            );
        }
    }
    inputs.retain(|key, _| seen.contains(key));
}

fn sync_plugin_text_inputs_node(
    node: &NeutralNode,
    plugin_id: &str,
    panel_id: &str,
    revision: u64,
    parent_path: &str,
    seen: &mut BTreeSet<String>,
    inputs: &mut BTreeMap<String, PluginTextInputState>,
) {
    let NeutralNode::Element {
        component,
        key,
        props,
        events,
        children,
        ..
    } = node
    else {
        return;
    };
    let node_path = match key.as_deref() {
        Some(key) if !key.is_empty() => format!("{parent_path}-{key}"),
        _ => parent_path.to_owned(),
    };
    if matches!(component, HostComponentKind::TextInput) {
        let value = props
            .get("value")
            .and_then(Value::as_str)
            .or_else(|| props.get("initialValue").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        let target = events
            .get("onChangeText")
            .or_else(|| events.get("onChange"))
            .copied()
            .map(|handler_id| crate::state::PluginInputTarget {
                plugin_id: plugin_id.to_owned(),
                panel_id: panel_id.to_owned(),
                revision,
                handler_id,
            });
        let input_key = plugin_text_input_key(plugin_id, panel_id, &node_path);
        seen.insert(input_key.clone());
        match inputs.get_mut(&input_key) {
            Some(entry) => {
                if entry.plugin_value != value {
                    if entry.pending_edit {
                        if entry.edit.text == value {
                            entry.plugin_value = value;
                            entry.pending_edit = false;
                        }
                    } else {
                        if entry.edit.text != value {
                            entry.edit.replace_text(value.clone());
                        }
                        entry.plugin_value = value;
                    }
                }
                if let Some(flight) = &entry.in_flight
                    && (flight.plugin_id != plugin_id
                        || flight.panel_id != panel_id
                        || flight.revision != revision)
                {
                    entry.in_flight = None;
                }
                entry.target = target;
            }
            None => {
                inputs.insert(
                    input_key,
                    PluginTextInputState {
                        edit: TextEdit::new(&value),
                        plugin_value: value,
                        pending_edit: false,
                        target,
                        in_flight: None,
                    },
                );
            }
        }
    }
    for (index, child) in children.iter().enumerate() {
        sync_plugin_text_inputs_node(
            child,
            plugin_id,
            panel_id,
            revision,
            &format!("{node_path}-{}", child_slot(children, index)),
            seen,
            inputs,
        );
    }
}

fn neutral_node(node: &NeutralNode, context: NeutralContext<'_>, depth: usize) -> El {
    if depth > 64 {
        return text("Plugin UI is too deeply nested")
            .key(format!("{}-depth", context.path))
            .font(type_scale::sm())
            .color(context.palette.theme.status_danger)
            .w_full()
            .wrap();
    }
    match node {
        NeutralNode::Empty => el().key(context.path).size(0.0, 0.0),
        NeutralNode::Text { text: value } => text(value.clone())
            .key(context.path)
            .font(type_scale::base())
            .color(context.palette.theme.foreground)
            .w_full()
            .wrap(),
        NeutralNode::Element {
            component,
            key,
            props,
            style,
            accessibility_role,
            accessibility_label,
            events,
            children,
        } => neutral_element(
            ElementParts {
                component: *component,
                neutral_key: key.as_deref(),
                props,
                style,
                accessibility_role: accessibility_role.as_deref(),
                accessibility_label: accessibility_label.as_deref(),
                events,
                children,
            },
            context,
            depth,
        ),
    }
}

/// Borrowed fields of one `NeutralNode::Element`.
struct ElementParts<'a> {
    component: HostComponentKind,
    neutral_key: Option<&'a str>,
    props: &'a BTreeMap<String, Value>,
    style: &'a BTreeMap<String, Value>,
    accessibility_role: Option<&'a str>,
    accessibility_label: Option<&'a str>,
    events: &'a BTreeMap<String, u64>,
    children: &'a [NeutralNode],
}

fn neutral_element(parts: ElementParts<'_>, context: NeutralContext<'_>, depth: usize) -> El {
    let ElementParts {
        component,
        neutral_key,
        props,
        style,
        accessibility_role,
        accessibility_label,
        events,
        children,
    } = parts;
    let path = match neutral_key {
        Some(key) if !key.is_empty() => format!("{}-{}", context.path, key),
        _ => context.path.clone(),
    };
    let node_path = match neutral_key {
        Some(key) if !key.is_empty() => format!("{}-{}", context.node_path, key),
        _ => context.node_path.clone(),
    };
    let tree = context.tree;
    let palette = context.palette;
    let plugin_id = context.plugin_id;
    let dimensions = [
        dimension(
            style,
            ["width", "minWidth", "maxWidth"],
            context.parent_size[0],
        ),
        dimension(
            style,
            ["height", "minHeight", "maxHeight"],
            context.parent_size[1],
        ),
    ];
    let child_context = |index: usize| {
        let slot = child_slot(children, index);
        NeutralContext {
            state: context.state,
            tree,
            plugin_id,
            palette,
            path: format!("{path}-{slot}"),
            node_path: format!("{node_path}-{slot}"),
            ink: style_color(style, "color").unwrap_or(context.ink),
            parent_size: dimensions.map(|d| d.points),
        }
    };

    let mut element = match component {
        HostComponentKind::ProviderIcon => {
            let Some(provider) = style_string(props, "provider") else {
                return el().size(0., 0.);
            };
            crate::plugin_icons::provider_glyph(
                provider,
                style_string(props, "hostId"),
                style_number(props, "size").unwrap_or(24.),
                style_color(props, "color").unwrap_or(context.ink),
            )
            .key(path.clone())
        }
        HostComponentKind::ProjectIcon => {
            let Some(state) = context.state else {
                return el().size(0., 0.);
            };
            crate::view::plugin_project_icon(
                state,
                style_string(props, "hostId").unwrap_or_default(),
                style_string(props, "projectId").unwrap_or_default(),
                style_string(props, "displayName"),
                style_number(props, "size").unwrap_or(16.),
            )
            .key(path.clone())
        }
        HostComponentKind::Shortcut => {
            let keys = style_string(props, "action")
                .and_then(|action| crate::plugin_shortcuts::frame_labels(plugin_id, action));
            let Some(keys) = keys else {
                return el().size(0., 0.);
            };
            crate::view::shortcut_chord(keys, &palette.theme).key(path.clone())
        }
        HostComponentKind::Text => {
            let mut content = String::new();
            let mut spans = Vec::new();
            let mut font = text_font(style);
            let color = style_color(style, "color").unwrap_or(palette.theme.foreground);
            collect_runs(
                children,
                rune::Span::default()
                    .color(color)
                    .weight(font.weight)
                    .size(font.size),
                style,
                &mut content,
                &mut spans,
            );
            let mut rendered = text(content)
                .key(path.clone())
                .font(font)
                .color(color)
                .spans(spans)
                .wrap();
            if props.get("selectable") == Some(&Value::Bool(true)) {
                rendered = rendered.selectable(true);
            }
            if let Some(lines) = props
                .get("numberOfLines")
                .and_then(Value::as_u64)
                .filter(|&lines| lines > 0)
            {
                rendered = rendered.max_lines(lines as usize);
            }
            if let Some(align) = text_align(style) {
                rendered = rendered.align(align);
            }
            if let Some(line_height) = style_number(style, "lineHeight")
                && line_height > 0.0
            {
                font = font.lh(line_height);
                rendered = rendered.font(font);
            }
            rendered
        }
        HostComponentKind::Markdown => {
            let kit = theme::kit(palette.theme.dark);
            let source = plain_text(children);
            // Rune renders headings as descendants. Keep a standalone heading's
            // accessible name on the keyed plugin element as well.
            let heading = source.trim().split_once(' ').and_then(|(prefix, title)| {
                ((1..=6).contains(&prefix.len())
                    && prefix.bytes().all(|c| c == b'#')
                    && !title.contains('\n'))
                .then(|| title.trim().to_owned())
            });
            let rendered = rune_kit::Markdown::new(source)
                .selectable(true)
                .copy_source(true)
                .on_link_tx(|state: &mut State, href, tx| {
                    crate::sidebar_actions::open_plugin_link(state, tx, href)
                })
                .render(&theme::markdown_style(&palette.theme, &kit))
                .key(path.clone());
            match heading {
                Some(title) => rendered.label(title),
                None => rendered,
            }
        }
        HostComponentKind::ExternalLink => {
            static ARROW: rune::Icon = rune::Icon {
                name: "plugin-arrow-up-right",
                view: 24.0,
                body: r#"<path d="M5 19L19 5M6 5H19V18" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
            };
            let content = if children.iter().all(|n| matches!(n, NeutralNode::Empty)) {
                style_string(props, "label").unwrap_or_default().to_owned()
            } else {
                plain_text(children)
            };
            let href = style_string(props, "href").unwrap_or_default().to_owned();
            rune_kit::Link::new(content)
                .font(text_font(style))
                .color(palette.theme.accent)
                .trailing_icon(&ARROW)
                .help(href.clone())
                .on_press_tx(move |state: &mut State, tx| {
                    crate::sidebar_actions::open_plugin_link(state, tx, &href)
                })
                .build(&theme::kit(palette.theme.dark))
                .key(path.clone())
        }
        HostComponentKind::SettingsSection => {
            let t = &palette.theme;
            let title = style_string(props, "title").unwrap_or_default();
            let info = style_string(props, "info").or_else(|| style_string(props, "description"));
            let trailing_index = children.iter().position(is_settings_section_trailing);
            let mut title_row = row().center_y().gap(8.0);
            title_row.push_child(
                text(title.to_owned())
                    .font(type_scale::sm())
                    .color(t.foreground_muted),
            );
            if let Some(info) = info {
                title_row.push_child(
                    icon(&crate::icons::INFO, theme::metrics::ICON_SM)
                        .color(t.foreground_muted)
                        .role("button")
                        .label(format!("About {title}"))
                        .help(info.to_owned()),
                );
            }
            let mut header = row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(8.0)
                .mb(12.0)
                .ml(4.0)
                .child(title_row);
            if let Some(index) = trailing_index {
                header.push_child(col().h(0.0).justify_center().shrink().child(neutral_node(
                    &children[index],
                    child_context(index),
                    depth + 1,
                )));
            }
            let mut content = col().w_full().gap(12.0);
            for (index, child) in children.iter().enumerate() {
                if Some(index) == trailing_index || matches!(child, NeutralNode::Empty) {
                    continue;
                }
                content.push_child(neutral_node(child, child_context(index), depth + 1));
            }
            col()
                .key(path.clone())
                .w_full()
                .mb(24.0)
                .child(header)
                .child(content)
        }
        HostComponentKind::SettingsAction => {
            let t = &palette.theme;
            let label = style_string(props, "label").unwrap_or_default();
            let hint = style_string(props, "hint").or_else(|| style_string(props, "description"));
            let error = style_string(props, "error");
            let action_label = style_string(props, "actionLabel").unwrap_or(label);
            let handler = events.get("onPress").copied();
            let disabled = handler.is_none() || props.get("disabled") == Some(&Value::Bool(true));
            let plugin_id = plugin_id.to_owned();
            let panel_id = tree.panel_id.clone();
            let revision = tree.revision;
            let press = move |state: &mut State| {
                if let Some(id) = handler {
                    dispatch_plugin_ui_event(state, &plugin_id, &panel_id, revision, id);
                }
            };
            let ink = if props.get("destructive") == Some(&Value::Bool(true)) {
                t.status_danger
            } else {
                t.foreground
            };
            let control = settings_outline_button(
                format!("{path}-control"),
                action_label,
                !disabled,
                ink,
                t,
                press,
            );
            settings_row_shell(path.clone(), label, hint, error, Some(control), false, t)
        }
        HostComponentKind::SettingsSwitch => {
            let t = &palette.theme;
            let label = style_string(props, "label").unwrap_or_default();
            let hint = style_string(props, "hint").or_else(|| style_string(props, "description"));
            let error = style_string(props, "error");
            let handler = events.get("onValueChange").copied();
            let disabled = handler.is_none() || props.get("disabled") == Some(&Value::Bool(true));
            let enabled = props.get("value") == Some(&Value::Bool(true));
            let plugin_id = plugin_id.to_owned();
            let panel_id = tree.panel_id.clone();
            let revision = tree.revision;
            let press = move |state: &mut State| {
                if let Some(id) = handler {
                    dispatch_plugin_ui_event(state, &plugin_id, &panel_id, revision, id);
                }
            };
            let control = crate::view::settings::switch(
                format!("{path}-control"),
                label,
                enabled,
                disabled,
                t,
                press,
            );
            settings_row_shell(path.clone(), label, hint, error, Some(control), false, t)
        }
        HostComponentKind::SidebarRow => {
            let label = style_string(props, "label").unwrap_or_default();
            let active = props.get("active") == Some(&Value::Bool(true));
            if let Some(state) = context.state {
                let glyph = props
                    .get("icon")
                    .and_then(|value| serde_json::from_value(value.clone()).ok());
                crate::view::nav_row_with_icon(&path, label, active, &palette.theme, |ink| {
                    glyph.as_ref().map(|icon| {
                        crate::plugin_icons::glyph(state, Some(icon), theme::metrics::ICON_MD, ink)
                    })
                })
                .expanded(active)
            } else {
                row()
                    .w_full()
                    .key(path.clone())
                    .label(label.to_owned())
                    .child(
                        text(label.to_owned())
                            .font(type_scale::base())
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .color(context.ink),
                    )
            }
        }
        HostComponentKind::TextInput => {
            let t = &palette.theme;
            let label = style_string(props, "label")
                .map(str::to_owned)
                .or_else(|| accessibility_label.map(str::to_owned));
            let hint = style_string(props, "hint");
            let error = style_string(props, "error");
            let value = style_string(props, "value")
                .or_else(|| style_string(props, "initialValue"))
                .unwrap_or_default()
                .to_owned();
            let placeholder = style_string(props, "placeholder")
                .unwrap_or_default()
                .to_owned();
            let disabled = props.get("disabled") == Some(&Value::Bool(true))
                || props.get("editable") == Some(&Value::Bool(false));
            let secure = props.get("secure") == Some(&Value::Bool(true))
                || props.get("secureTextEntry") == Some(&Value::Bool(true));
            let invalid = props.get("invalid") == Some(&Value::Bool(true)) || error.is_some();
            let multiline = props.get("multiline") == Some(&Value::Bool(true));
            let input_key = plugin_text_input_key(plugin_id, &tree.panel_id, &node_path);
            let edit = context
                .state
                .and_then(|state| state.plugin_text_inputs.get(&input_key))
                .map(|entry| entry.edit.clone())
                .unwrap_or_else(|| TextEdit::new(&value));
            let ink = style_color(style, "color").unwrap_or(t.foreground);
            let mut raw = rune::text_input(&edit, text_font(style))
                .key(format!("{path}-editor"))
                .color(ink)
                .placeholder(placeholder.clone(), t.foreground_muted)
                .caret(ink, t.border_focus)
                .grow(1.0)
                .shrink()
                .min_w(0.0);
            if !multiline {
                raw = raw.single_line();
            }
            let edit_key = input_key.clone();
            let initial = value.clone();
            raw = raw.on_edit(rune::edit_access(move |state: &mut State| {
                &mut state
                    .plugin_text_inputs
                    .entry(edit_key.clone())
                    .or_insert_with(|| PluginTextInputState {
                        edit: TextEdit::new(&initial),
                        plugin_value: initial.clone(),
                        pending_edit: false,
                        target: None,
                        in_flight: None,
                    })
                    .edit
            }));
            let change_key = input_key.clone();
            raw = raw.on_input_change(move |state: &mut State, _tx: &mut Tx| {
                if let Some(entry) = state.plugin_text_inputs.get_mut(&change_key) {
                    entry.pending_edit = true;
                }
                state
                    .plugin_ui_revision
                    .set(state.plugin_ui_revision.get().wrapping_add(1));
                state.send_plugin_text_input(&change_key);
            });
            if let Some(handler) = events.get("onSubmitEditing").copied() {
                let plugin_id_owned = plugin_id.to_owned();
                let panel_id_owned = tree.panel_id.clone();
                let revision = tree.revision;
                raw = raw.on_submit(move |state: &mut State, _tx: &mut Tx| {
                    dispatch_plugin_ui_event(
                        state,
                        &plugin_id_owned,
                        &panel_id_owned,
                        revision,
                        handler,
                    );
                });
            }
            let mut field = rune_kit::headless::TextField::wrap(raw)
                .multiline(multiline)
                .label_opt(label.clone())
                .placeholder_text(placeholder)
                .disabled(disabled)
                .invalid(invalid)
                .secure(secure);
            if let Some(handler) = events.get("onBlur").copied() {
                let plugin_id_owned = plugin_id.to_owned();
                let panel_id_owned = tree.panel_id.clone();
                let revision = tree.revision;
                field = field.on_blur(move |state: &mut State, _tx: &mut Tx| {
                    dispatch_plugin_ui_event(
                        state,
                        &plugin_id_owned,
                        &panel_id_owned,
                        revision,
                        handler,
                    );
                });
            }
            if let Some(handler) = events.get("onFocus").copied() {
                let plugin_id_owned = plugin_id.to_owned();
                let panel_id_owned = tree.panel_id.clone();
                let revision = tree.revision;
                field =
                    field.on_focus_change(move |state: &mut State, focused: bool, _tx: &mut Tx| {
                        if focused {
                            dispatch_plugin_ui_event(
                                state,
                                &plugin_id_owned,
                                &panel_id_owned,
                                revision,
                                handler,
                            );
                        }
                    });
            }
            let field = field.build();
            let mut container = row()
                .key(path.clone())
                .w_full()
                .min_h(32.0)
                .center_y()
                .child(field);
            if multiline {
                container = container.items_start();
            }
            if disabled {
                container = container.opacity(0.5);
            }
            if props.contains_key("label") {
                settings_row_shell(
                    path.clone(),
                    label.as_deref().unwrap_or_default(),
                    hint,
                    error,
                    Some(container),
                    true,
                    t,
                )
            } else {
                container
            }
        }
        HostComponentKind::Modal => {
            if props.get("open") == Some(&Value::Bool(false)) {
                return el().size(0., 0.);
            }
            let t = &palette.theme;
            let title = style_string(props, "title").unwrap_or_default();
            let close_handler = events.get("onOpenChange").copied();
            let mut container = col()
                .key(path.clone())
                .w_full()
                .radius(12.0)
                .fill(t.surface0)
                .border(1.0, t.border_accent)
                .clip_rounded(12.0);
            if !title.is_empty() || close_handler.is_some() {
                let mut header = row()
                    .w_full()
                    .px(16.0)
                    .py(12.0)
                    .gap(8.0)
                    .center_y()
                    .justify_between();
                if !title.is_empty() {
                    header = header.child(
                        text(title.to_owned())
                            .font(type_scale::base_medium())
                            .color(t.foreground)
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .wrap(),
                    );
                } else {
                    header = header.child(col().grow(1.0));
                }
                if let Some(handler) = close_handler {
                    let plugin_id_owned = plugin_id.to_owned();
                    let panel_id_owned = tree.panel_id.clone();
                    let revision = tree.revision;
                    header = header.child(
                        row()
                            .key(format!("{path}-close"))
                            .role("button")
                            .label("Close")
                            .focusable(true)
                            .size(24.0, 24.0)
                            .center()
                            .radius(12.0)
                            .hover_fill(t.interaction_highlight)
                            .child(
                                icon(&crate::icons::X, theme::metrics::ICON_SM)
                                    .color(t.foreground_muted),
                            )
                            .on_press(move |state: &mut State| {
                                dispatch_plugin_ui_event_with_payload(
                                    state,
                                    &plugin_id_owned,
                                    &panel_id_owned,
                                    revision,
                                    handler,
                                    Some(Value::Bool(false)),
                                );
                            }),
                    );
                }
                container = container.child(header);
            }
            let mut body = col().w_full().px(16.0).pb(16.0).gap(12.0);
            if title.is_empty() {
                body = body.pt(16.0);
            }
            for (index, child) in children.iter().enumerate() {
                body.push_child(neutral_node(child, child_context(index), depth + 1));
            }
            container.child(body)
        }
        HostComponentKind::SettingsCard => {
            let t = &palette.theme;
            let mut container = col()
                .key(path.clone())
                .w_full()
                .radius(8.0)
                .fill(t.surface1)
                .border(1.0, t.border)
                .clip_rounded(8.0);
            let visible: Vec<(usize, &NeutralNode)> = children
                .iter()
                .enumerate()
                .filter(|(_, child)| !matches!(child, NeutralNode::Empty))
                .collect();
            for (position, (index, child)) in visible.into_iter().enumerate() {
                let rendered = neutral_node(child, child_context(index), depth + 1);
                if position == 0 {
                    container.push_child(rendered);
                } else {
                    container.push_child(rendered.border_sides([1.0, 0.0, 0.0, 0.0], t.border));
                }
            }
            container
        }
        HostComponentKind::SettingsRow => {
            let t = &palette.theme;
            let label = style_string(props, "label").unwrap_or_default();
            let hint = style_string(props, "hint");
            let error = style_string(props, "error");
            let mut rendered_children = Vec::new();
            for (index, child) in children.iter().enumerate() {
                if matches!(child, NeutralNode::Empty) {
                    continue;
                }
                rendered_children.push(neutral_node(child, child_context(index), depth + 1));
            }
            let control = if rendered_children.is_empty() {
                None
            } else {
                let mut control_col = col().shrink().gap(4.0);
                for child in rendered_children {
                    control_col.push_child(child);
                }
                Some(control_col)
            };
            settings_row_shell(path.clone(), label, hint, error, control, false, t)
        }
        HostComponentKind::SettingsSelect => {
            let t = &palette.theme;
            let label = style_string(props, "label").unwrap_or_default();
            let hint = style_string(props, "hint");
            let error = style_string(props, "error");
            let value = style_string(props, "value").unwrap_or_default();
            let options = props
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let selected_label = options
                .iter()
                .find_map(|option| {
                    (option.get("value").and_then(Value::as_str) == Some(value))
                        .then(|| option.get("label").and_then(Value::as_str))
                        .flatten()
                })
                .unwrap_or(value);
            let disabled = props.get("disabled") == Some(&Value::Bool(true))
                || !events.contains_key("onValueChange");
            let open = context
                .state
                .is_some_and(|state| state.plugin_select_open.as_deref() == Some(path.as_str()));
            let toggle_path = path.clone();
            let trigger = row()
                .key(format!("{path}-control"))
                .role("button")
                .label(format!("{label}: {selected_label}"))
                .disabled(disabled)
                .focusable(!disabled)
                .h(32.0)
                .px(16.0)
                .center_y()
                .gap(8.0)
                .radius(16.0)
                .fill(Color::TRANSPARENT)
                .border(1.0, t.border_accent)
                .hover_fill(t.interaction_highlight)
                .opacity(if disabled { 0.5 } else { 1.0 })
                .child(
                    text(selected_label.to_owned())
                        .font(type_scale::base_medium())
                        .color(t.foreground)
                        .shrink()
                        .truncate(),
                )
                .child(
                    icon(&crate::icons::CHEVRON_DOWN, theme::metrics::ICON_SM)
                        .color(t.foreground_muted),
                );
            let trigger = if disabled {
                trigger
            } else {
                trigger.on_press(move |state: &mut State| {
                    if state.plugin_select_open.as_deref() == Some(toggle_path.as_str()) {
                        state.plugin_select_open = None;
                    } else {
                        state.plugin_select_open = Some(toggle_path.clone());
                    }
                    state
                        .plugin_ui_revision
                        .set(state.plugin_ui_revision.get().wrapping_add(1));
                })
            };
            let mut control = col().items_end().gap(4.0).child(trigger);
            if open && !disabled {
                let mut menu = col()
                    .key(format!("{path}-menu"))
                    .w(220.0)
                    .max_h(260.0)
                    .radius(8.0)
                    .fill(t.surface1)
                    .border(1.0, t.border)
                    .clip_rounded(8.0)
                    .scroll(ScrollSpec::default());
                let handler = events.get("onValueChange").copied();
                for (index, option) in options.iter().enumerate() {
                    let option_value = option
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let option_label = option
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or(&option_value)
                        .to_owned();
                    let selected = option_value == value;
                    let plugin_id_owned = plugin_id.to_owned();
                    let panel_id_owned = tree.panel_id.clone();
                    let revision = tree.revision;
                    let dispatch_value = option_value.clone();
                    let mut row_el = row()
                        .key(format!("{path}-option-{index}"))
                        .role("button")
                        .label(option_label.clone())
                        .focusable(true)
                        .w_full()
                        .px(12.0)
                        .py(8.0)
                        .gap(8.0)
                        .center_y()
                        .fill(if selected {
                            t.surface2
                        } else {
                            Color::TRANSPARENT
                        })
                        .hover_fill(t.surface2)
                        .child(
                            text(option_label)
                                .font(type_scale::base())
                                .color(t.foreground)
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0)
                                .truncate(),
                        );
                    if selected {
                        row_el = row_el.child(
                            icon(&crate::icons::CHECK, theme::metrics::ICON_SM).color(t.foreground),
                        );
                    }
                    menu.push_child(row_el.on_press(move |state: &mut State| {
                        state.plugin_select_open = None;
                        state
                            .plugin_ui_revision
                            .set(state.plugin_ui_revision.get().wrapping_add(1));
                        if let Some(handler) = handler {
                            dispatch_plugin_ui_event_with_payload(
                                state,
                                &plugin_id_owned,
                                &panel_id_owned,
                                revision,
                                handler,
                                Some(Value::String(dispatch_value.clone())),
                            );
                        }
                    }));
                }
                control = control.child(menu.with_scroll_bar(t));
            }
            settings_row_shell(path.clone(), label, hint, error, Some(control), false, t)
        }
        HostComponentKind::Icon => {
            let size = style_number(props, "size")
                .or_else(|| style_number(style, "fontSize"))
                .unwrap_or(theme::metrics::ICON_MD);
            let color = style_color(props, "color")
                .or_else(|| style_color(style, "color"))
                .unwrap_or(context.ink);
            let inline = props
                .get("icon")
                .and_then(|icon| serde_json::from_value(icon.clone()).ok())
                .zip(context.state)
                .map(|(source, state): (paseo_plugin_ui::PluginIcon, _)| {
                    crate::plugin_icons::glyph(state, Some(&source), size, color)
                });
            let named = || {
                let name = style_string(props, "name").or_else(|| style_string(props, "icon"))?;
                Some(icon(crate::icons::find(name)?, size).color(color))
            };
            // An unusable icon draws nothing.
            let Some(glyph) = inline.or_else(named) else {
                return el().size(0., 0.);
            };
            glyph.key(path.clone())
        }
        HostComponentKind::WorkspaceRowBadge => {
            let t = &palette.theme;
            let ink = match style_string(props, "tone") {
                Some("success") => t.status_success,
                Some("warning") => t.status_warning,
                Some("danger") => t.status_danger,
                Some("info") => t.status_dot_running,
                _ => t.foreground_muted,
            };
            let glyph = props
                .get("icon")
                .and_then(|icon| serde_json::from_value(icon.clone()).ok())
                .map(|source: paseo_plugin_ui::PluginIcon| match context.state {
                    Some(state) => crate::plugin_icons::glyph(
                        state,
                        Some(&source),
                        theme::metrics::ICON_XS,
                        ink,
                    ),
                    None => icon(&crate::icons::BLOCKS, theme::metrics::ICON_XS).color(ink),
                });
            row()
                .key(path.clone())
                .gap(3.0)
                .center_y()
                .children(glyph)
                .children(style_string(props, "label").map(|label| {
                    text(label.to_owned())
                        .font(type_scale::sm())
                        .color(ink)
                        .shrink()
                        .min_w(0.0)
                        .truncate()
                }))
        }
        // The footer draws its icons through `FooterIcon`, the composer its controls through
        // `view::plugin_controls`; they can only render in their own items.
        HostComponentKind::SidebarFooterIcon | HostComponentKind::ComposerControl => {
            el().key(path.clone())
        }
        HostComponentKind::DocumentFrame => crate::document_frame::element(
            context.state,
            tree,
            plugin_id,
            &node_path,
            style_string(props, "url").unwrap_or_default(),
            &palette.theme,
        ),
        HostComponentKind::AgentChat => {
            let panel = (plugin_id, &*tree.panel_id);
            crate::agent_chat::element(context.state, props, panel, &path, &palette.theme)
                .key(path.clone())
        }
        HostComponentKind::HtmlFrame => {
            crate::document_frame::html_frame(context.state, tree, plugin_id, props, &palette.theme)
        }
        HostComponentKind::ComposerPill => {
            let label = style_string(props, "label")
                .or_else(|| style_string(props, "title"))
                .unwrap_or_default();
            let handler = events.get("onPress").copied();
            let plugin_id = plugin_id.to_owned();
            let panel_id = tree.panel_id.clone();
            let revision = tree.revision;
            let press = move |state: &mut State| {
                if let Some(id) = handler {
                    dispatch_plugin_ui_event(state, &plugin_id, &panel_id, revision, id);
                }
            };
            crate::view::action_button(
                format!("{path}-pill"),
                label.to_owned(),
                label.to_owned(),
                true,
                palette.theme.surface1,
                palette.theme.foreground,
                move |state, _| press(state),
            )
        }
        HostComponentKind::View | HostComponentKind::Pressable => {
            let scroll = props.get("scrollEnabled") == Some(&Value::Bool(true));
            let horizontal_scroll = scroll && props.get("horizontal") == Some(&Value::Bool(true));
            let horizontal = horizontal_scroll
                || style_string(style, "flexDirection")
                    .is_some_and(|direction| direction.starts_with("row"));
            let mut container = if horizontal { row() } else { col() };
            container = container.key(path.clone()).items_stretch();
            if horizontal_scroll {
                container = container.scroll_x();
            } else if scroll {
                container = container.scroll(ScrollSpec::default());
            }
            if scroll {
                container = container.on_pointer_move_local(keep_pointer);
            }
            let content_children: Vec<El> = children
                .iter()
                .enumerate()
                .map(|(index, child)| neutral_node(child, child_context(index), depth + 1))
                .collect();
            // A `ScrollView` keeps its content container while `scrollEnabled` is off.
            if let Some(content_style) = props
                .get("contentContainerStyle")
                .and_then(Value::as_object)
            {
                let content_style: BTreeMap<String, Value> = content_style
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                let mut inner = if horizontal { row() } else { col() };
                inner = inner.w_full().items_stretch().children(content_children);
                inner = apply_layout_style(
                    inner,
                    &content_style,
                    [Dimension::default(); 2],
                    [None, None],
                );
                container.push_child(inner);
            } else {
                container = container.children(content_children);
            }
            if let Some(image) = props
                .get("src")
                .and_then(|source| source.get("uri").unwrap_or(source).as_str())
                .and_then(|uri| match context.state {
                    Some(state) if crate::file_links::is_web_link(uri) => {
                        state.compose.frame_images.resolver(0, None, "", state)(uri)
                    }
                    _ => crate::plugin_icons::source_image(uri),
                })
            {
                let fit = match style_string(props, "resizeMode") {
                    Some("contain" | "center") => rune::SurfaceFit::Fit,
                    _ => rune::SurfaceFit::Fill,
                };
                container = container.pixels_fit(image.pixels(), fit);
            }
            if horizontal_scroll {
                container.with_scroll_bar_x(&palette.theme)
            } else if scroll {
                container.with_scroll_bar(&palette.theme)
            } else {
                container
            }
        }
    };

    if let Some(role) = accessibility_role.and_then(static_accessibility_role) {
        element = element.role(role);
    } else {
        element = match component {
            HostComponentKind::ProviderIcon | HostComponentKind::ProjectIcon => element.role("img"),
            HostComponentKind::Pressable
            | HostComponentKind::SidebarRow
            | HostComponentKind::SidebarFooterIcon
            | HostComponentKind::ComposerControl
            | HostComponentKind::ComposerPill => element.role("button"),
            HostComponentKind::ExternalLink => element.role("link"),
            HostComponentKind::Text
            | HostComponentKind::Markdown
            | HostComponentKind::Icon
            | HostComponentKind::Shortcut
            | HostComponentKind::WorkspaceRowBadge => element.role("text"),
            HostComponentKind::View
            | HostComponentKind::DocumentFrame
            | HostComponentKind::HtmlFrame
            | HostComponentKind::AgentChat
            | HostComponentKind::TextInput
            | HostComponentKind::Modal
            | HostComponentKind::SettingsSection
            | HostComponentKind::SettingsCard
            | HostComponentKind::SettingsRow
            | HostComponentKind::SettingsSelect
            | HostComponentKind::SettingsAction
            | HostComponentKind::SettingsSwitch => element.role("group"),
        };
    }
    if let Some(label) = accessibility_label {
        element = element.label(label.to_owned());
    }

    let accessibility_state = props.get("accessibilityState");
    let disabled = props.get("disabled") == Some(&Value::Bool(true))
        || props.get("aria-disabled") == Some(&Value::Bool(true))
        || accessibility_state
            .and_then(|state| state.get("disabled"))
            .and_then(Value::as_bool)
            == Some(true);
    let pressable_disabled = component == HostComponentKind::Pressable && disabled;
    if component == HostComponentKind::Pressable {
        if pressable_disabled {
            element = element.disabled(true);
        } else {
            let color = |state: &str, name: &str| {
                let value = props.get(state)?.get(name)?.clone();
                style_color(&BTreeMap::from([(name.to_owned(), value)]), name)
            };
            if let Some(fill) = color("hoverStyle", "backgroundColor") {
                element = element.hover_fill(fill);
            }
            if let Some(fill) = color("pressStyle", "backgroundColor") {
                element = element.press_fill(fill);
            }
            if let Some(border) = color("hoverStyle", "borderColor") {
                element = element.hover_border(border);
            }
            if let Some(border) = color("pressStyle", "borderColor") {
                element = element.press_border(border);
            }
        }
        if let Some(checked) = accessibility_state
            .and_then(|state| state.get("checked"))
            .and_then(Value::as_bool)
            .or_else(|| props.get("aria-checked").and_then(Value::as_bool))
        {
            element = element.checked(checked);
        }
        if let Some(expanded) = accessibility_state
            .and_then(|state| state.get("expanded"))
            .and_then(Value::as_bool)
            .or_else(|| props.get("aria-expanded").and_then(Value::as_bool))
        {
            element = element.expanded(expanded);
        }
    }

    if matches!(
        component,
        HostComponentKind::Pressable
            | HostComponentKind::SidebarRow
            | HostComponentKind::ComposerPill
    ) && !pressable_disabled
        && let Some(handler_id) = events.get("onPress").copied()
    {
        let plugin_id = plugin_id.to_owned();
        let panel_id = tree.panel_id.clone();
        let revision = tree.revision;
        element = element
            .focusable(true)
            .on_press_tx(move |state: &mut State, tx: &mut Tx| {
                let point = tx.press_point();
                let payload = point.filter(|_| component == HostComponentKind::Pressable);
                let payload = payload.map(|point| {
                    serde_json::json!({
                        "x": point.window_x, "y": point.window_y,
                        "localX": point.x, "localY": point.y,
                    })
                });
                dispatch_plugin_ui_event_with_payload(
                    state, &plugin_id, &panel_id, revision, handler_id, payload,
                );
            });
    }
    // A state that began before the control was disabled still ends.
    let state_changed = |event: &str| {
        let handler_id = events.get(event).copied()?;
        let plugin_id = plugin_id.to_owned();
        let panel_id = tree.panel_id.clone();
        let revision = tree.revision;
        Some(
            move |state: &mut State, on: bool, point: Option<[f32; 4]>| {
                if on && pressable_disabled {
                    return;
                }
                dispatch_plugin_ui_event_with_payload(
                    state,
                    &plugin_id,
                    &panel_id,
                    revision,
                    handler_id,
                    Some(match point {
                        Some([x, y, local_x, local_y]) => serde_json::json!({
                            "on": on, "x": x, "y": y, "localX": local_x, "localY": local_y,
                        }),
                        None => on.into(),
                    }),
                );
            },
        )
    };
    if let Some(changed) = state_changed(paseo_plugin_ui::HOVERED_EVENT) {
        let (moved, hovered) = (path.clone(), path.clone());
        // Rune tells where the pointer is before it tells of the hovering.
        element = element
            .on_pointer_move_local(move |state: &mut State, pointer, tx| {
                let point = [pointer.window_x, pointer.window_y, pointer.x, pointer.y];
                state.plugin_hover_points.insert(moved.clone(), point);
                tx.live_only();
            })
            .on_hover_change(move |state: &mut State, on, tx| {
                let point = if on {
                    state.plugin_hover_points.get(&hovered).copied()
                } else {
                    state.plugin_hover_points.remove(&hovered)
                };
                let Some([x, y]) = state.plugin_pointer.filter(|_| point.is_none()) else {
                    return changed(state, on, point);
                };
                let changed = changed.clone();
                tx.read_layout(hovered.clone(), move |state: &mut State, rect, _| {
                    let [left, top] = rect.map_or([x, y], |[left, top, ..]| [left, top]);
                    changed(state, on, Some([x, y, x - left, y - top]));
                });
            });
    }
    if let Some(changed) = state_changed(paseo_plugin_ui::FOCUSED_EVENT) {
        element = element
            .focusable(!pressable_disabled)
            .on_focus_change(move |state: &mut State, on, _| changed(state, on, None));
    }
    // Space presses it, and holds it until the key comes up.
    for on in [true, false] {
        let Some(changed) = state_changed(paseo_plugin_ui::PRESSED_EVENT) else {
            break;
        };
        let path = path.clone();
        let press = move |state: &mut State, key: &rune::KeyEvent, tx: &mut Tx| {
            // Keys of a control inside it come here too. A release may come after focus moved.
            let own = !on || tx.focused() == Some(&path);
            if own && key.key == rune::Key::Text(" ".into()) && !tx.key_repeat() {
                changed(state, on, None);
            }
            false
        };
        element = if on {
            element.on_key(press)
        } else {
            element.on_key_up(press)
        };
    }
    let pressed = state_changed(paseo_plugin_ui::PRESSED_EVENT);
    let pan = events.get(paseo_plugin_ui::PAN_GESTURE_EVENT).copied();
    if pressed.is_some() || pan.is_some() {
        let plugin_id = plugin_id.to_owned();
        let panel_id = tree.panel_id.clone();
        let revision = tree.revision;
        element = element.on_drag(move |state: &mut State, drag, _| {
            if let Some(changed) = &pressed
                && drag.phase != rune::Phase::Move
            {
                let [x, y] = drag.window_point();
                let point = [x, y, drag.x, drag.y];
                changed(state, drag.phase == rune::Phase::Down, Some(point));
            }
            let Some(handler_id) = pan else {
                return;
            };
            let phase = match drag.phase {
                rune::Phase::Down => "down",
                rune::Phase::Move => "move",
                rune::Phase::Up if drag.cancelled() => "cancel",
                rune::Phase::Up => "up",
            };
            let [x, y] = drag.window_point();
            let payload = serde_json::json!({
                "gesture": phase, "x": x, "y": y, "localX": drag.x, "localY": drag.y,
            });
            dispatch_plugin_ui_event_with_payload(
                state,
                &plugin_id,
                &panel_id,
                revision,
                handler_id,
                Some(payload),
            );
        });
    }
    // Keep the entire trailing slot, including gaps, outside the row's press target.
    if matches!(component, HostComponentKind::SidebarRow) && !children.is_empty() {
        let mut wrapper = row().w_full().center_y();
        if context.state.is_some() {
            wrapper = wrapper.pr(8.0).gap(8.0);
        }
        wrapper.push_child(element.w(0.0).grow(1.0).min_w(0.0));
        for (index, child) in children.iter().enumerate() {
            wrapper.push_child(neutral_node(child, child_context(index), depth + 1));
        }
        element = wrapper;
    }
    apply_layout_style(element, style, dimensions, context.parent_size)
}

/// A child's part of its element path: its index, unless it keeps its element while it changes
/// places among its siblings. A drag that reorders a list must not lose the element it began on.
/// Nested lists are flattened, so a key can repeat.
fn child_slot(children: &[NeutralNode], index: usize) -> String {
    fn pans(node: &NeutralNode) -> bool {
        matches!(node, NeutralNode::Element { events, children, .. }
            if events.contains_key(paseo_plugin_ui::PAN_GESTURE_EVENT) || children.iter().any(pans))
    }
    fn key(node: &NeutralNode) -> Option<&str> {
        match node {
            NeutralNode::Element { key, .. } => key.as_deref().filter(|key| !key.is_empty()),
            _ => None,
        }
    }
    let moves = children.get(index).is_some_and(|child| {
        let same = |other: &&NeutralNode| key(other) == key(child);
        key(child).is_some() && pans(child) && children.iter().filter(same).count() == 1
    });
    if moves {
        "keyed".to_owned()
    } else {
        index.to_string()
    }
}

fn is_settings_section_trailing(node: &NeutralNode) -> bool {
    matches!(
        node,
        NeutralNode::Element { key: Some(key), .. }
            if key == paseo_plugin_ui::SETTINGS_SECTION_TRAILING_KEY
    )
}

fn settings_row_shell(
    path: String,
    label: &str,
    hint: Option<&str>,
    error: Option<&str>,
    control: Option<El>,
    fill_control: bool,
    t: &Theme,
) -> El {
    let lead_basis = if hint.is_some() || error.is_some() {
        120.0
    } else {
        100.0
    };
    let mut lead = col()
        .grow(if fill_control { 1.0 } else { 999.0 })
        .shrink()
        .min_w(lead_basis)
        .gap(4.0);
    if !label.is_empty() {
        lead.push_child(
            text(label.to_owned())
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .wrap(),
        );
    }
    if let Some(hint) = hint {
        lead.push_child(
            text(hint.to_owned())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
        );
    }
    if let Some(error) = error {
        lead.push_child(
            text(error.to_owned())
                .font(type_scale::sm())
                .color(t.status_danger)
                .w_full()
                .wrap(),
        );
    }
    let mut row = row()
        .key(path)
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .center_y()
        .min_h(52.0)
        .child(lead);
    if let Some(control) = control {
        let wrapper = if fill_control {
            col().w(240.0).max_w(240.0).shrink().child(control)
        } else {
            col().shrink().child(control)
        };
        row.push_child(wrapper);
    }
    row
}

fn settings_outline_button(
    key: String,
    label: &str,
    enabled: bool,
    ink: Color,
    t: &Theme,
    press: impl Fn(&mut State) + 'static,
) -> El {
    let button = row()
        .key(key)
        .role("button")
        .label(label.to_owned())
        .disabled(!enabled)
        .focusable(enabled)
        .h(32.0)
        .px(16.0)
        .center_y()
        .justify_center()
        .radius(16.0)
        .fill(Color::TRANSPARENT)
        .border(1.0, t.border_accent)
        .opacity(if enabled { 1.0 } else { 0.5 })
        .child(
            text(label.to_owned())
                .font(type_scale::base_medium())
                .color(ink),
        );
    if enabled {
        button.on_press(press)
    } else {
        button
    }
}

fn static_accessibility_role(role: &str) -> Option<&'static str> {
    match role {
        "alert" => Some("alert"),
        "alertdialog" => Some("alertdialog"),
        "button" => Some("button"),
        "checkbox" => Some("checkbox"),
        "combobox" => Some("combobox"),
        "dialog" => Some("dialog"),
        "group" => Some("group"),
        "header" => Some("header"),
        "image" => Some("image"),
        "link" => Some("link"),
        "list" => Some("list"),
        "listitem" => Some("listitem"),
        "menu" => Some("menu"),
        "menuitem" => Some("menuitem"),
        "navigation" => Some("navigation"),
        "option" => Some("option"),
        "progressbar" => Some("progressbar"),
        "radio" => Some("radio"),
        "radiogroup" => Some("radiogroup"),
        "region" => Some("region"),
        "searchbox" => Some("searchbox"),
        "separator" => Some("separator"),
        "slider" => Some("slider"),
        "spinbutton" => Some("spinbutton"),
        "status" => Some("status"),
        "switch" => Some("switch"),
        "tab" => Some("tab"),
        "tablist" => Some("tablist"),
        "text" => Some("text"),
        "textbox" => Some("textbox"),
        "toolbar" => Some("toolbar"),
        "treeitem" => Some("treeitem"),
        _ => None,
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Dimension {
    points: Option<f32>,
    fraction: Option<f32>,
    min: Option<f32>,
    max: Option<f32>,
}

fn dimension(style: &BTreeMap<String, Value>, keys: [&str; 3], parent: Option<f32>) -> Dimension {
    let [size, min, max] = keys;
    let percent = |key| {
        let fraction = style_string(style, key)?
            .strip_suffix('%')?
            .parse::<f32>()
            .ok()?
            / 100.0;
        (fraction.is_finite() && fraction >= 0.0).then_some(fraction)
    };
    // Rune accepts fractions for sizes but only points for constraints. Resolve against
    // a known parent. Fluid parents cannot supply point bounds for percentages.
    let bound = |key| style_number(style, key).or_else(|| Some(parent? * percent(key)?));
    let points = style_number(style, size);
    let fraction = percent(size);
    Dimension {
        points,
        fraction,
        min: bound(min),
        max: bound(max),
    }
}

fn style_length(value: &Value, parent: Option<f32>) -> Option<f32> {
    if let Some(number) = value.as_f64() {
        return number.is_finite().then_some(number as f32);
    }
    let text = value.as_str()?.trim();
    if let Some(percent) = text.strip_suffix('%') {
        let fraction = percent.parse::<f32>().ok()? / 100.0;
        return (fraction.is_finite() && fraction >= 0.0)
            .then(|| parent.map(|parent| parent * fraction))
            .flatten();
    }
    let number = text.parse::<f32>().ok()?;
    number.is_finite().then_some(number)
}

fn style_transform_number(value: &Value) -> Option<f32> {
    value
        .as_f64()
        .map(|number| number as f32)
        .or_else(|| value.as_str()?.trim().parse::<f32>().ok())
        .filter(|number| number.is_finite())
}

fn style_angle(value: &Value) -> Option<f32> {
    let text = value.as_str()?.trim();
    let (number, scale) = if let Some(number) = text.strip_suffix("deg") {
        (number, std::f32::consts::PI / 180.0)
    } else if let Some(number) = text.strip_suffix("rad") {
        (number, 1.0)
    } else if let Some(number) = text.strip_suffix("turn") {
        (number, std::f32::consts::TAU)
    } else {
        (text, std::f32::consts::PI / 180.0)
    };
    number
        .trim()
        .parse::<f32>()
        .ok()
        .map(|number| number * scale)
        .filter(|number| number.is_finite())
}

fn apply_layout_style(
    mut element: El,
    style: &BTreeMap<String, Value>,
    [width, height]: [Dimension; 2],
    parent_size: [Option<f32>; 2],
) -> El {
    let flex = signed_number(style, "flex");
    // Rune grow sets a zero basis and enables shrinking. Preserve the natural
    // basis for zero/negative flex and apply explicit shrink last.
    if let Some(value) = style_number(style, "flexGrow")
        .or(flex)
        .filter(|&v| v > 0.0)
    {
        element = element.grow(value);
    }
    if let Some(value) =
        style_number(style, "flexShrink").or_else(|| flex.filter(|&v| v <= 0.0).map(f32::abs))
    {
        element = element.shrink_by(value);
    }
    element = match style_string(style, "alignItems") {
        Some("flex-start") => element.items_start(),
        Some("flex-end") => element.items_end(),
        Some("center") => element.items_center(),
        Some("stretch") => element.items_stretch(),
        _ => element,
    };
    element = match style_string(style, "alignSelf") {
        Some("flex-start") => element.self_start(),
        Some("flex-end") => element.self_end(),
        Some("center") => element.self_center(),
        Some("stretch") => element.self_stretch(),
        Some("auto") => element.self_auto(),
        _ => element,
    };
    element = match style_string(style, "justifyContent") {
        Some("flex-start") => element.justify_start(),
        Some("flex-end") => element.justify_end(),
        Some("center") => element.justify_center(),
        Some("space-around") => element.justify_around(),
        Some("space-between") => element.justify_between(),
        Some("space-evenly") => element.justify_evenly(),
        _ => element,
    };
    if style_string(style, "flexWrap") == Some("wrap") {
        element = element.flex_wrap();
    }
    if let Some(v) = style_number(style, "opacity") {
        element = element.opacity(v.min(1.0));
    }
    if let Some(v) = width.points {
        element = element.w(v);
    }
    if let Some(v) = width.fraction {
        element = element.w_frac(v);
    }
    if let Some(v) = width.min {
        element = element.min_w(v);
    }
    if let Some(v) = width.max {
        element = element.max_w(v);
    }
    if let Some(v) = height.points {
        element = element.h(v);
    }
    if let Some(v) = height.fraction {
        element = element.h_frac(v);
    }
    if let Some(v) = height.min {
        element = element.min_h(v);
    }
    if let Some(v) = height.max {
        element = element.max_h(v);
    }

    if let Some(padding) = style_number(style, "padding") {
        element = element.padding(padding);
    }
    if let Some(padding) = style_number(style, "paddingHorizontal") {
        element = element.px(padding);
    }
    if let Some(padding) = style_number(style, "paddingVertical") {
        element = element.py(padding);
    }
    if let Some(padding) = style_number(style, "paddingTop") {
        element = element.pt(padding);
    }
    if let Some(padding) = style_number(style, "paddingBottom") {
        element = element.pb(padding);
    }
    if let Some(padding) = style_number(style, "paddingLeft") {
        element = element.pl(padding);
    }
    if let Some(padding) = style_number(style, "paddingRight") {
        element = element.pr(padding);
    }
    if let Some(margin) = signed_number(style, "margin") {
        element = element.mx(margin).my(margin);
    }
    if let Some(margin) = signed_number(style, "marginHorizontal") {
        element = element.mx(margin);
    }
    if let Some(margin) = signed_number(style, "marginVertical") {
        element = element.my(margin);
    }
    if let Some(margin) = signed_number(style, "marginTop") {
        element = element.mt(margin);
    }
    if let Some(margin) = signed_number(style, "marginBottom") {
        element = element.mb(margin);
    }
    if let Some(margin) = signed_number(style, "marginLeft") {
        element = element.ml(margin);
    }
    if let Some(margin) = signed_number(style, "marginRight") {
        element = element.mr(margin);
    }
    let gap = style_number(style, "gap");
    let row_gap = style_number(style, "rowGap").or(gap);
    let column_gap = style_number(style, "columnGap").or(gap);
    if row_gap.is_some() || column_gap.is_some() {
        element = element.gaps(row_gap.unwrap_or_default(), column_gap.unwrap_or_default());
    }

    if let Some(fill) = style_color(style, "backgroundColor") {
        element = element.fill(fill);
    }
    if let Some(radius) = style_number(style, "borderRadius") {
        element = element.radius(radius);
    }
    let all = style_number(style, "borderWidth").unwrap_or_default();
    let widths = [
        "borderTopWidth",
        "borderRightWidth",
        "borderBottomWidth",
        "borderLeftWidth",
    ]
    .map(|key| style_number(style, key).unwrap_or(all));
    if let Some(arcs) = circle_border(style, widths) {
        for (glyph, size, color) in arcs {
            element.push_child(icon(glyph, size).absolute(0.0, 0.0).color(color));
        }
    } else if widths.iter().any(|&v| v > 0.0) {
        // Rune draws the entire border with one ink.
        let color = style_color(style, "borderColor")
            .or_else(|| {
                [
                    "borderTopColor",
                    "borderRightColor",
                    "borderBottomColor",
                    "borderLeftColor",
                ]
                .into_iter()
                .zip(widths)
                .find_map(|(key, width)| style_color(style, key).filter(|_| width > 0.0))
            })
            .unwrap_or(Color::TRANSPARENT);
        element = element.border_sides(widths, color);
    }
    if style_string(style, "overflow") == Some("hidden") {
        element = element.clip_rounded(style_number(style, "borderRadius").unwrap_or(0.0));
    }
    if let Some(shadow_color) = style_color(style, "shadowColor") {
        let opacity = style_number(style, "shadowOpacity").unwrap_or(1.0);
        let blur = style_number(style, "shadowRadius").unwrap_or(0.0);
        let dy = style
            .get("shadowOffset")
            .and_then(|offset| offset.get("height"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0) as f32;
        if opacity > 0.0 && blur > 0.0 {
            element = element.shadow(dy, blur, shadow_color.alpha(opacity.min(1.0)));
        }
    }
    if style_string(style, "position") == Some("absolute") {
        let inset = |key: &str, parent: Option<f32>| {
            style.get(key).and_then(|value| style_length(value, parent))
        };
        element = element.pin(
            inset("left", parent_size[0]),
            inset("top", parent_size[1]),
            inset("right", parent_size[0]),
            inset("bottom", parent_size[1]),
        );
    }
    if let Some(entries) = style.get("transform").and_then(Value::as_array) {
        let (mut translate_x, mut translate_y) = (0.0, 0.0);
        let (mut scale, mut scale_x, mut scale_y) = (1.0, 1.0, 1.0);
        let mut rotate = 0.0;
        for entry in entries {
            let Some(object) = entry.as_object() else {
                continue;
            };
            for (name, value) in object {
                match name.as_str() {
                    "translateX" => {
                        translate_x += style_length(value, parent_size[0]).unwrap_or(0.0);
                    }
                    "translateY" => {
                        translate_y += style_length(value, parent_size[1]).unwrap_or(0.0);
                    }
                    "scale" => {
                        scale *= style_transform_number(value).unwrap_or(1.0);
                    }
                    "scaleX" => {
                        scale_x *= style_transform_number(value).unwrap_or(1.0);
                    }
                    "scaleY" => {
                        scale_y *= style_transform_number(value).unwrap_or(1.0);
                    }
                    "rotate" => {
                        rotate += style_angle(value).unwrap_or(0.0);
                    }
                    _ => {}
                }
            }
        }
        if translate_x != 0.0 || translate_y != 0.0 {
            element = element.offset(translate_x, translate_y);
        }
        let uniform_scale = scale * ((scale_x + scale_y) * 0.5);
        if (uniform_scale - 1.0).abs() > f32::EPSILON {
            element = element.scale(uniform_scale);
        }
        if rotate != 0.0 {
            element = element.rotate(rotate);
        }
    }
    element
}

/// A circle whose sides have their own colors, the usual way to draw a progress ring or spinner
/// without SVG: each side is the quarter centred on it. `None` for any other border.
fn circle_border(
    style: &BTreeMap<String, Value>,
    widths: [f32; 4],
) -> Option<Vec<(&'static rune::Icon, f32, Color)>> {
    let size = style_number(style, "width")?;
    let circle = style_number(style, "height") == Some(size)
        && size > 0.0
        && style_number(style, "borderRadius")? * 2.0 >= size;
    let keys = [
        "borderTopColor",
        "borderRightColor",
        "borderBottomColor",
        "borderLeftColor",
    ];
    if !circle
        || widths[0] <= 0.0
        || widths.iter().any(|width| *width != widths[0])
        || !keys.iter().any(|key| style.contains_key(*key))
    {
        return None;
    }
    let base = style_color(style, "borderColor").unwrap_or(Color::TRANSPARENT);
    let colors = keys.map(|key| style_color(style, key).unwrap_or(base));
    let mut arcs = Vec::new();
    for (side, color) in colors.iter().enumerate() {
        if *color == Color::TRANSPARENT || colors[..side].contains(color) {
            continue;
        }
        let sides = colors.map(|other| other == *color);
        arcs.push((arc_icon(sides, widths[0] / size)?, size, *color));
    }
    Some(arcs)
}

/// The quarters `sides` (top, right, bottom, left) of a ring whose stroke is `stroke` of its
/// size. Icons live as long as the app, so only so many distinct ones are made.
fn arc_icon(sides: [bool; 4], stroke: f32) -> Option<&'static rune::Icon> {
    const LIMIT: usize = 256;
    type Arcs = BTreeMap<([bool; 4], u32), &'static rune::Icon>;
    static ARCS: std::sync::Mutex<Arcs> = std::sync::Mutex::new(BTreeMap::new());
    let stroke = (stroke.min(0.5) * 24.0 * 100.0).round() as u32;
    let mut arcs = ARCS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(icon) = arcs.get(&(sides, stroke)) {
        return Some(icon);
    }
    if arcs.len() >= LIMIT {
        return None;
    }
    let width = stroke as f32 / 100.0;
    let radius = 12.0 - width / 2.0;
    let point = |quarter: usize| {
        // The top quarter starts at north-west.
        let angle = (quarter as f32 * 90.0 - 135.0).to_radians();
        let (x, y) = (12.0 + radius * angle.cos(), 12.0 + radius * angle.sin());
        format!("{x:.3} {y:.3}")
    };
    let mut path = String::new();
    for side in 0..4 {
        if !sides[side] {
            continue;
        }
        // Neighbours continue one stroke, so no seam shows between them.
        if path.is_empty() || !sides[side - 1] {
            path.push_str(&format!("M{}", point(side)));
        }
        path.push_str(&format!(
            "A{radius:.3} {radius:.3} 0 0 1 {}",
            point(side + 1)
        ));
    }
    let mask: String = sides
        .map(|side| if side { '1' } else { '0' })
        .iter()
        .collect();
    let icon: &'static rune::Icon = Box::leak(Box::new(rune::Icon {
        name: Box::leak(format!("plugin-arc-{mask}-{stroke}").into_boxed_str()),
        view: 24.0,
        body: Box::leak(
            format!(
                r#"<path d="{path}" fill="none" stroke="currentColor" stroke-width="{width}"/>"#
            )
            .into_boxed_str(),
        ),
    }));
    arcs.insert((sides, stroke), icon);
    Some(icon)
}

fn style_number(style: &BTreeMap<String, Value>, key: &str) -> Option<f32> {
    signed_number(style, key).filter(|value| *value >= 0.0)
}

fn signed_number(style: &BTreeMap<String, Value>, key: &str) -> Option<f32> {
    let value = style.get(key)?;
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<f64>().ok()))
        .map(|value| value as f32)
        .filter(|value| value.is_finite())
}

fn style_string<'a>(style: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    style.get(key).and_then(Value::as_str)
}

fn style_color(style: &BTreeMap<String, Value>, key: &str) -> Option<Color> {
    let value = style_string(style, key)?.trim();
    if let Some(hex) = value.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if hex.len() == 4 {
            let expanded: String = hex.chars().flat_map(|digit| [digit, digit]).collect();
            return rune::color::hex(&format!("#{expanded}"));
        }
        return rune::color::hex(value);
    }
    let lower = value.to_ascii_lowercase();
    if lower == "transparent" {
        return Some(Color::TRANSPARENT);
    }
    let Some((name, args)) = lower.split_once('(') else {
        let index = CSS_COLORS
            .binary_search_by_key(&lower.as_str(), |&(name, _)| name)
            .ok()?;
        return rune::color::hex(CSS_COLORS[index].1);
    };
    let args = args.strip_suffix(')')?;
    let legacy = args.contains(',');
    let ([x, y, z], alpha) = if legacy {
        let mut parts = args.split(',').map(str::trim);
        let channels = [parts.next()?, parts.next()?, parts.next()?];
        let alpha = parts.next();
        if parts.next().is_some() {
            return None;
        }
        (channels, alpha)
    } else {
        let (channels, alpha) = args
            .split_once('/')
            .map_or((args, None), |(c, a)| (c, Some(a.trim())));
        let mut parts = channels.split_ascii_whitespace();
        let channels = [parts.next()?, parts.next()?, parts.next()?];
        if parts.next().is_some() {
            return None;
        }
        (channels, alpha)
    };
    let a = css_fraction(alpha.unwrap_or("1"), 1.0)?;
    let rgb = match name {
        "rgb" | "rgba" => {
            if legacy && [y, z].iter().any(|v| v.ends_with('%') != x.ends_with('%')) {
                return None;
            }
            [
                css_fraction(x, 255.0)?,
                css_fraction(y, 255.0)?,
                css_fraction(z, 255.0)?,
            ]
        }
        "hsl" | "hsla" => {
            let hue = [
                ("deg", 360.0),
                ("grad", 400.0),
                ("rad", std::f32::consts::TAU),
                ("turn", 1.0),
            ]
            .into_iter()
            .find_map(|(unit, cycle)| x.strip_suffix(unit).map(|n| (n, cycle)))
            .unwrap_or((x, 360.0));
            let h = css_number(hue.0)?.rem_euclid(hue.1) / hue.1;
            let s = (css_number(y.strip_suffix('%')?)? / 100.0).clamp(0.0, 1.0);
            let l = (css_number(z.strip_suffix('%')?)? / 100.0).clamp(0.0, 1.0);
            // CSS Color 4 HSL to sRGB conversion.
            [0.0, 8.0, 4.0].map(|offset| {
                let k = (offset + h * 12.0) % 12.0;
                l - s * l.min(1.0 - l) * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
            })
        }
        _ => return None,
    };
    let [r, g, b] = rgb.map(rune::color::srgb_decode);
    Some(Color { r, g, b, a })
}

fn css_number(value: &str) -> Option<f32> {
    let n = value.parse::<f32>().ok()?;
    (n.is_finite() && !value.ends_with('.') && !value.contains(".e")).then_some(n)
}

fn css_fraction(value: &str, scale: f32) -> Option<f32> {
    let (number, scale) = value
        .strip_suffix('%')
        .map_or((value, scale), |n| (n, 100.0));
    Some((css_number(number)? / scale).clamp(0.0, 1.0))
}

// CSS Color Module Level 4 named colours, sorted for binary search.
const CSS_COLORS: [(&str, &str); 148] = [
    ("aliceblue", "#f0f8ff"),
    ("antiquewhite", "#faebd7"),
    ("aqua", "#00ffff"),
    ("aquamarine", "#7fffd4"),
    ("azure", "#f0ffff"),
    ("beige", "#f5f5dc"),
    ("bisque", "#ffe4c4"),
    ("black", "#000000"),
    ("blanchedalmond", "#ffebcd"),
    ("blue", "#0000ff"),
    ("blueviolet", "#8a2be2"),
    ("brown", "#a52a2a"),
    ("burlywood", "#deb887"),
    ("cadetblue", "#5f9ea0"),
    ("chartreuse", "#7fff00"),
    ("chocolate", "#d2691e"),
    ("coral", "#ff7f50"),
    ("cornflowerblue", "#6495ed"),
    ("cornsilk", "#fff8dc"),
    ("crimson", "#dc143c"),
    ("cyan", "#00ffff"),
    ("darkblue", "#00008b"),
    ("darkcyan", "#008b8b"),
    ("darkgoldenrod", "#b8860b"),
    ("darkgray", "#a9a9a9"),
    ("darkgreen", "#006400"),
    ("darkgrey", "#a9a9a9"),
    ("darkkhaki", "#bdb76b"),
    ("darkmagenta", "#8b008b"),
    ("darkolivegreen", "#556b2f"),
    ("darkorange", "#ff8c00"),
    ("darkorchid", "#9932cc"),
    ("darkred", "#8b0000"),
    ("darksalmon", "#e9967a"),
    ("darkseagreen", "#8fbc8f"),
    ("darkslateblue", "#483d8b"),
    ("darkslategray", "#2f4f4f"),
    ("darkslategrey", "#2f4f4f"),
    ("darkturquoise", "#00ced1"),
    ("darkviolet", "#9400d3"),
    ("deeppink", "#ff1493"),
    ("deepskyblue", "#00bfff"),
    ("dimgray", "#696969"),
    ("dimgrey", "#696969"),
    ("dodgerblue", "#1e90ff"),
    ("firebrick", "#b22222"),
    ("floralwhite", "#fffaf0"),
    ("forestgreen", "#228b22"),
    ("fuchsia", "#ff00ff"),
    ("gainsboro", "#dcdcdc"),
    ("ghostwhite", "#f8f8ff"),
    ("gold", "#ffd700"),
    ("goldenrod", "#daa520"),
    ("gray", "#808080"),
    ("green", "#008000"),
    ("greenyellow", "#adff2f"),
    ("grey", "#808080"),
    ("honeydew", "#f0fff0"),
    ("hotpink", "#ff69b4"),
    ("indianred", "#cd5c5c"),
    ("indigo", "#4b0082"),
    ("ivory", "#fffff0"),
    ("khaki", "#f0e68c"),
    ("lavender", "#e6e6fa"),
    ("lavenderblush", "#fff0f5"),
    ("lawngreen", "#7cfc00"),
    ("lemonchiffon", "#fffacd"),
    ("lightblue", "#add8e6"),
    ("lightcoral", "#f08080"),
    ("lightcyan", "#e0ffff"),
    ("lightgoldenrodyellow", "#fafad2"),
    ("lightgray", "#d3d3d3"),
    ("lightgreen", "#90ee90"),
    ("lightgrey", "#d3d3d3"),
    ("lightpink", "#ffb6c1"),
    ("lightsalmon", "#ffa07a"),
    ("lightseagreen", "#20b2aa"),
    ("lightskyblue", "#87cefa"),
    ("lightslategray", "#778899"),
    ("lightslategrey", "#778899"),
    ("lightsteelblue", "#b0c4de"),
    ("lightyellow", "#ffffe0"),
    ("lime", "#00ff00"),
    ("limegreen", "#32cd32"),
    ("linen", "#faf0e6"),
    ("magenta", "#ff00ff"),
    ("maroon", "#800000"),
    ("mediumaquamarine", "#66cdaa"),
    ("mediumblue", "#0000cd"),
    ("mediumorchid", "#ba55d3"),
    ("mediumpurple", "#9370db"),
    ("mediumseagreen", "#3cb371"),
    ("mediumslateblue", "#7b68ee"),
    ("mediumspringgreen", "#00fa9a"),
    ("mediumturquoise", "#48d1cc"),
    ("mediumvioletred", "#c71585"),
    ("midnightblue", "#191970"),
    ("mintcream", "#f5fffa"),
    ("mistyrose", "#ffe4e1"),
    ("moccasin", "#ffe4b5"),
    ("navajowhite", "#ffdead"),
    ("navy", "#000080"),
    ("oldlace", "#fdf5e6"),
    ("olive", "#808000"),
    ("olivedrab", "#6b8e23"),
    ("orange", "#ffa500"),
    ("orangered", "#ff4500"),
    ("orchid", "#da70d6"),
    ("palegoldenrod", "#eee8aa"),
    ("palegreen", "#98fb98"),
    ("paleturquoise", "#afeeee"),
    ("palevioletred", "#db7093"),
    ("papayawhip", "#ffefd5"),
    ("peachpuff", "#ffdab9"),
    ("peru", "#cd853f"),
    ("pink", "#ffc0cb"),
    ("plum", "#dda0dd"),
    ("powderblue", "#b0e0e6"),
    ("purple", "#800080"),
    ("rebeccapurple", "#663399"),
    ("red", "#ff0000"),
    ("rosybrown", "#bc8f8f"),
    ("royalblue", "#4169e1"),
    ("saddlebrown", "#8b4513"),
    ("salmon", "#fa8072"),
    ("sandybrown", "#f4a460"),
    ("seagreen", "#2e8b57"),
    ("seashell", "#fff5ee"),
    ("sienna", "#a0522d"),
    ("silver", "#c0c0c0"),
    ("skyblue", "#87ceeb"),
    ("slateblue", "#6a5acd"),
    ("slategray", "#708090"),
    ("slategrey", "#708090"),
    ("snow", "#fffafa"),
    ("springgreen", "#00ff7f"),
    ("steelblue", "#4682b4"),
    ("tan", "#d2b48c"),
    ("teal", "#008080"),
    ("thistle", "#d8bfd8"),
    ("tomato", "#ff6347"),
    ("turquoise", "#40e0d0"),
    ("violet", "#ee82ee"),
    ("wheat", "#f5deb3"),
    ("white", "#ffffff"),
    ("whitesmoke", "#f5f5f5"),
    ("yellow", "#ffff00"),
    ("yellowgreen", "#9acd32"),
];

fn text_font(style: &BTreeMap<String, Value>) -> rune::TextStyle {
    let size = style_number(style, "fontSize").unwrap_or(type_scale::base().size);
    let font = rune::TextStyle::new(
        size,
        font_weight(style).unwrap_or(type_scale::base().weight),
    );
    let monospace = style_string(style, "fontFamily").is_some_and(|family| {
        let family = family.to_ascii_lowercase();
        family.contains("mono") || family.contains("menlo") || family.contains("courier")
    });
    if monospace { font.mono() } else { font }
}

fn font_weight(style: &BTreeMap<String, Value>) -> Option<f32> {
    match style_string(style, "fontWeight") {
        Some("bold") => Some(700.0),
        Some("normal") => Some(400.0),
        _ => style_number(style, "fontWeight"),
    }
}

fn text_align(style: &BTreeMap<String, Value>) -> Option<Align> {
    match style_string(style, "textAlign")? {
        "center" => Some(Align::Center),
        "right" | "end" => Some(Align::End),
        _ => None,
    }
}

fn plain_text(nodes: &[NeutralNode]) -> String {
    let mut output = String::new();
    collect_plain_text(nodes, &mut output);
    output
}

fn collect_plain_text(nodes: &[NeutralNode], output: &mut String) {
    for node in nodes {
        match node {
            NeutralNode::Empty => {}
            NeutralNode::Text { text } => output.push_str(text),
            NeutralNode::Element { children, .. } => collect_plain_text(children, output),
        }
    }
}

// Rune spans index UTF-8 bytes. Carry only inheritable text attributes down the tree.
fn collect_runs(
    nodes: &[NeutralNode],
    mut run: rune::Span,
    style: &BTreeMap<String, Value>,
    output: &mut String,
    spans: &mut Vec<rune::Span>,
) {
    run.color = style_color(style, "color").or(run.color);
    run.size = style_number(style, "fontSize").or(run.size);
    run.weight = font_weight(style).or(run.weight);
    if let Some(font_style) = style_string(style, "fontStyle") {
        run.italic = font_style == "italic";
    }
    if let Some(decoration) = style_string(style, "textDecorationLine") {
        run.underline = run.color.filter(|_| {
            decoration
                .split_whitespace()
                .any(|part| part == "underline")
        });
    }
    for node in nodes {
        match node {
            NeutralNode::Text { text } if !text.is_empty() => {
                let start = output.len();
                output.push_str(text);
                spans.push(rune::Span {
                    start: start as u32,
                    end: output.len() as u32,
                    ..run.clone()
                });
            }
            NeutralNode::Element {
                children, style, ..
            } => collect_runs(children, run.clone(), style, output, spans),
            _ => {}
        }
    }
}

/// One line per kind of non-panel contribution a live plugin registered (command-center items,
/// composer pills), naming their titles.
pub(crate) fn contribution_lines(lang: Lang, plugin: &PluginRuntimeSnapshot) -> Vec<String> {
    let mut lines = Vec::new();
    if !plugin.command_center_items.is_empty() {
        let titles = plugin
            .command_center_items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>()
            .join(tr(lang, "、"));
        lines.push(trf(lang, "コマンドセンターの項目: {0}", &[&titles]));
    }
    for (header, line) in [
        (false, "入力欄のピル: {0}"),
        (true, "ヘッダーのボタン: {0}"),
    ] {
        let pills = plugin.composer_pills.iter();
        let titles: Vec<_> = pills
            .filter(|pill| pill.agent().is_none() == header)
            .map(|pill| pill.title.as_str())
            .collect();
        if !titles.is_empty() {
            lines.push(trf(lang, line, &[&titles.join(tr(lang, "、"))]));
        }
    }
    lines
}

pub(crate) fn panel_error(lang: Lang, error: &str) -> String {
    match error {
        "Plugin unavailable" => tr(lang, "プラグインを利用できません"),
        other => other,
    }
    .to_owned()
}

fn error_text(key: String, message: String, palette: &PluginPalette) -> El {
    text(message.clone())
        .key(key)
        .role("alert")
        .label(message)
        .font(type_scale::sm())
        .color(palette.theme.status_danger)
        .w_full()
        .wrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(component: HostComponentKind, style: Value, children: Vec<NeutralNode>) -> NeutralNode {
        NeutralNode::Element {
            component,
            key: None,
            props: Default::default(),
            style: serde_json::from_value(style).unwrap(),
            accessibility_role: None,
            accessibility_label: None,
            events: Default::default(),
            children,
        }
    }

    fn literal(value: &str) -> NeutralNode {
        NeutralNode::Text {
            text: value.to_owned(),
        }
    }

    #[test]
    fn css_colors_decode_to_linear_srgb() {
        let parse =
            |value: &str| style_color(&BTreeMap::from([("color".into(), json!(value))]), "color");
        for (name, hex) in CSS_COLORS {
            assert_eq!(parse(name), rune::color::hex(hex), "{name}");
        }
        for (value, hex) in [
            ("rgb(255, 0, 0)", "#f00"),
            (" RED ", "#ff0000"),
            ("#abcd", "#aabbccdd"),
            ("#abc", "#aabbcc"),
            ("#12345678", "#12345678"),
            ("transparent", "#00000000"),
            ("RebeccaPurple", "#663399"),
            ("rgb(100% 128 0 / 20%)", "#ff800033"),
            ("rgba(0%, 100%, 0%, .2)", "#00ff0033"),
            ("hsl(-120deg, 100%, 50%)", "#00f"),
            ("hsla(.5turn 100% 50% / 0.2)", "#00ffff33"),
        ] {
            assert_eq!(parse(value), rune::color::hex(hex), "{value}");
        }
        assert_eq!(
            parse("hsl(0 100% 50% / 50%)"),
            Some(parse("red").unwrap().alpha(0.5))
        );
        for value in [
            "#é1",
            "unknown",
            "rgb(1,2)",
            "rgb(1 2 3 4)",
            "rgba(0,0,0 / 1)",
            "hsl(0 1 2)",
            "rgb(NaN 0 0)",
            "rgb(0 0 0 / )",
        ] {
            assert_eq!(parse(value), None, "{value}");
        }
    }

    #[test]
    fn sidebar_trailing_flattens_fragments_and_discards_invalid_content() {
        use paseo_plugin_runtime::{RuntimeCompiledModule, RuntimeModuleGraph};
        use paseo_plugin_ui::{
            ClientPluginBundle, HostCallError, HostCompletion, PanelRenderInput, PluginClientHost,
            PluginUiRuntime, RpcInvocation,
        };

        struct Host;
        impl PluginClientHost for Host {
            fn invoke_rpc(
                &self,
                _: RpcInvocation,
                _: HostCompletion<Result<Value, HostCallError>>,
            ) {
                unreachable!()
            }
        }

        let source = r#"
            import {createElement as h, Fragment} from "react/jsx-runtime";
            import {SidebarRow} from "@getpaseo/plugin/client/ui";
            export default client => {
                const control = label => h("Pressable", {onPress() {}}, label);
                const row = (id, trailing) => client.addSidebarHeaderItem({
                    id, title: id, Component: () => h(SidebarRow, {trailing, onPress() {}})
                });
                const cleanups = [
                    row("valid", h(Fragment, null, control("A"), [null, false, control("B")])),
                    row("invalid", ["partial", h("Unsupported", {})])
                ];
                return () => cleanups.forEach(remove => remove());
            }"#;
        let module = RuntimeCompiledModule {
            source: source.into(),
            resolved_imports: BTreeMap::new(),
            hash: "test".into(),
        };
        let bundle = ClientPluginBundle {
            plugin_id: "test".into(),
            client: RuntimeModuleGraph {
                entry: "index.client.tsx".into(),
                modules: BTreeMap::from([("index.client.tsx".into(), module)]),
            },
        };
        let runtime = PluginUiRuntime::start_bundle(bundle, Host).unwrap();
        for (id, labels) in [("valid", vec!["A", "B"]), ("invalid", vec![])] {
            let tree = runtime
                .render_sidebar_header_item(id, PanelRenderInput::new("workspace", "Test"))
                .unwrap();
            let NeutralNode::Element {
                component: HostComponentKind::SidebarRow,
                children,
                events,
                props,
                ..
            } = tree.root
            else {
                panic!("missing sidebar row");
            };
            assert_eq!(props["label"], id);
            assert!(events.contains_key("onPress"));
            assert_eq!(children.len(), labels.len());
            for (child, label) in children.iter().zip(labels) {
                assert!(matches!(child, NeutralNode::Element {
                    component: HostComponentKind::Pressable, children, events, ..
                } if children == &[literal(label)] && events.contains_key("onPress")));
            }
        }
    }

    #[test]
    fn sidebar_trailing_badge_and_gap_ignore_row_press() {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.bridge_commands = Some(commands);
        let mut rt = rune::Runtime::new(
            state,
            |state, _| {
                let pressable = |kind, style, children, id| {
                    let mut n = node(kind, style, children);
                    if let NeutralNode::Element { events, .. } = &mut n {
                        events.insert("onPress".into(), id);
                    }
                    n
                };
                let badge = node(
                    HostComponentKind::View,
                    json!({"width":16,"height":20}),
                    vec![],
                );
                let trailing = pressable(
                    HostComponentKind::Pressable,
                    json!({"width":24,"height":20}),
                    vec![],
                    2,
                );
                let tree = NeutralUiTree {
                    panel_id: "sidebar".into(),
                    instance_id: 1,
                    revision: 1,
                    root: pressable(
                        HostComponentKind::SidebarRow,
                        json!({}),
                        vec![badge, trailing],
                        1,
                    ),
                    shortcuts: Default::default(),
                };
                render_tree(
                    Some(state),
                    &tree,
                    "test",
                    &PluginPalette::new(theme::theme(true)),
                    "root",
                )
            },
            (240.0, 40.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let [x, _, w, _] = rt.presented("root-1").unwrap().0;
        assert_eq!(x + w, 232.0);
        let [left, top, width, height] = rt.presented("root-0").unwrap().0;
        assert!(left + width < x);
        for px in [left + width / 2.0, (left + width + x) / 2.0] {
            rt.pointer_down(px, top + height / 2.0);
            rt.pointer_up(px, top + height / 2.0);
        }
        for (key, expected) in [("root-1", 2), ("root", 1)] {
            rt.click(key);
            let ids: Vec<_> = received
                .try_iter()
                .filter_map(|cmd| match cmd {
                    crate::bridge::BridgeCommand::DispatchPluginUiEvent { handler_id, .. } => {
                        Some(handler_id)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(ids, [expected]);
        }
    }

    #[test]
    fn settings_section_card_rows_and_action_match_upstream_chrome() {
        let text_node = |value: &str, style: Value| NeutralNode::Element {
            component: HostComponentKind::Text,
            key: None,
            props: Default::default(),
            style: serde_json::from_value(style).unwrap(),
            accessibility_role: None,
            accessibility_label: None,
            events: Default::default(),
            children: vec![literal(value)],
        };
        let row = |label: &str, hint: Option<&str>, child: Option<NeutralNode>| {
            let mut props = BTreeMap::from([("label".to_owned(), json!(label))]);
            if let Some(hint) = hint {
                props.insert("hint".to_owned(), json!(hint));
            }
            NeutralNode::Element {
                component: HostComponentKind::SettingsRow,
                key: None,
                props,
                style: Default::default(),
                accessibility_role: None,
                accessibility_label: None,
                events: Default::default(),
                children: child.into_iter().collect(),
            }
        };
        let card = NeutralNode::Element {
            component: HostComponentKind::SettingsCard,
            key: Some("card".into()),
            props: Default::default(),
            style: Default::default(),
            accessibility_role: None,
            accessibility_label: None,
            events: Default::default(),
            children: vec![
                row(
                    "Status",
                    None,
                    Some(text_node("Ready", json!({"color": "#6cb17b"}))),
                ),
                row(
                    "Pinned",
                    Some("Installed by this plugin release"),
                    Some(text_node(
                        "dsh 0.3.0, Node.js 24",
                        json!({"color": "#fafafa"}),
                    )),
                ),
                row(
                    "Downloads from",
                    None,
                    Some(text_node(
                        "nodejs.org and registry.npmjs.org, verified against a pinned checksum and the plugin's lockfile",
                        json!({"color": "#A1A5A4"}),
                    )),
                ),
            ],
        };
        let action = NeutralNode::Element {
            component: HostComponentKind::SettingsAction,
            key: Some("action".into()),
            props: BTreeMap::from([
                ("label".to_owned(), json!("Runtime ready")),
                ("hint".to_owned(), json!("Rewrites the Harness Profile.")),
                ("actionLabel".to_owned(), json!("Reinstall profile")),
            ]),
            style: Default::default(),
            accessibility_role: None,
            accessibility_label: None,
            events: BTreeMap::from([("onPress".to_owned(), 1)]),
            children: Vec::new(),
        };
        let tree = NeutralUiTree {
            panel_id: "settings".into(),
            instance_id: 1,
            revision: 1,
            root: NeutralNode::Element {
                component: HostComponentKind::SettingsSection,
                key: Some("section".into()),
                props: BTreeMap::from([("title".to_owned(), json!("Runtime"))]),
                style: Default::default(),
                accessibility_role: None,
                accessibility_label: None,
                events: Default::default(),
                children: vec![
                    card,
                    action,
                    NeutralNode::Element {
                        component: HostComponentKind::View,
                        key: Some(paseo_plugin_ui::SETTINGS_SECTION_TRAILING_KEY.into()),
                        props: Default::default(),
                        style: Default::default(),
                        accessibility_role: None,
                        accessibility_label: None,
                        events: Default::default(),
                        children: vec![text_node("Add", json!({"color": "#fafafa"}))],
                    },
                ],
            },
            shortcuts: Default::default(),
        };
        let palette = PluginPalette::new(theme::theme(true));
        fn view(tree: &NeutralUiTree, _: &mut rune::Cx<NeutralUiTree>) -> El {
            render_neutral_tree(tree, "test", &PluginPalette::new(theme::theme(true)))
        }
        let mut rt = rune::Runtime::new(tree, view, (739.0, 600.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        let elements = rt.elements();
        let card = elements
            .iter()
            .find(|element| {
                element
                    .key
                    .as_deref()
                    .is_some_and(|key| key.ends_with("-card"))
            })
            .expect("card element");
        assert_eq!(card.fill, palette.theme.surface1);
        assert_eq!(card.border_color, Some(palette.theme.border));
        assert_eq!(card.radius, 8.0);
        let status = elements
            .iter()
            .find(|element| element.text.as_deref() == Some("Status"))
            .expect("Status label");
        let ready = elements
            .iter()
            .find(|element| element.text.as_deref() == Some("Ready"))
            .expect("Ready value");
        assert_eq!(status.rect[0], 16.0);
        assert!(ready.rect[0] > status.rect[0] + 100.0);
        assert!((ready.rect[1] - status.rect[1]).abs() < 4.0);
        let action_button = elements
            .iter()
            .find(|element| {
                element.role == "button" && element.label.as_deref() == Some("Reinstall profile")
            })
            .expect("action button");
        assert_eq!(action_button.fill, Color::TRANSPARENT);
        assert_eq!(
            action_button.border_color,
            Some(palette.theme.border_accent)
        );
        assert_eq!(action_button.radius, 16.0);
        assert_eq!(action_button.rect[3], 32.0);
        let action_label = elements
            .iter()
            .find(|element| element.text.as_deref() == Some("Runtime ready"))
            .expect("action label");
        assert_eq!(action_label.rect[0], 16.0);
        assert!(action_label.rect[1] > card.rect[1] + card.rect[3]);
        let title = elements
            .iter()
            .find(|element| element.text.as_deref() == Some("Runtime"))
            .expect("section title");
        let trailing = elements
            .iter()
            .find(|element| element.text.as_deref() == Some("Add"))
            .expect("section trailing");
        assert!(trailing.rect[0] > title.rect[0] + 200.0);
        assert!((trailing.rect[1] - title.rect[1]).abs() < 4.0);
        assert_eq!(card.rect[1], title.rect[1] + 28.0);
        let downloads_label = elements
            .iter()
            .find(|element| element.text.as_deref() == Some("Downloads from"))
            .expect("Downloads from label");
        let downloads_value = elements
            .iter()
            .find(|element| {
                element
                    .text
                    .as_deref()
                    .is_some_and(|text| text.starts_with("nodejs.org and registry"))
            })
            .expect("Downloads from value");
        assert!(
            downloads_label.rect[2] >= 80.0,
            "label collapsed: {:?}",
            downloads_label.rect
        );
        assert!(
            downloads_value.rect[3] > 20.0,
            "long value did not wrap: {:?}",
            downloads_value.rect
        );
    }

    #[test]
    fn percentage_dimensions_and_bounds() {
        let style = serde_json::from_value(
            json!({"width":"80%", "maxWidth":"60%", "minWidth":24, "height":"auto"}),
        )
        .unwrap();
        let keys = ["width", "minWidth", "maxWidth"];
        let fluid = dimension(&style, keys, None);
        assert_eq!(fluid.fraction, Some(0.8));
        assert_eq!(fluid.max, None);
        let mut capped = BTreeMap::from([("maxWidth".to_owned(), json!("100%"))]);
        assert_eq!(dimension(&capped, keys, None), Dimension::default());
        capped.insert("width".to_owned(), json!(40));
        capped.insert("minWidth".to_owned(), json!("10%"));
        assert_eq!(
            dimension(&capped, keys, None),
            Dimension {
                points: Some(40.0),
                ..Dimension::default()
            }
        );
        assert_eq!(
            dimension(&capped, keys, Some(200.0)),
            Dimension {
                points: Some(40.0),
                min: Some(20.0),
                max: Some(200.0),
                fraction: None
            }
        );
        assert_eq!(fluid.min, Some(24.0));
        let fixed = dimension(&style, keys, Some(200.0));
        assert_eq!(fixed.fraction, Some(0.8));
        assert!((fixed.max.unwrap() - 120.0).abs() < 0.001);
        assert_eq!(
            dimension(&style, ["height", "minHeight", "maxHeight"], None),
            Dimension::default()
        );
    }

    #[test]
    fn nested_text_inherits_font_and_ink_across_utf8_runs() {
        let style =
            serde_json::from_value(json!({"color":"#cc2244","fontSize":18,"fontWeight":"bold"}))
                .unwrap();
        let children = [
            literal("日"),
            node(
                HostComponentKind::Text,
                json!({"fontStyle":"italic","textDecorationLine":"underline"}),
                vec![literal("本")],
            ),
            literal("語"),
        ];
        let mut content = String::new();
        let mut spans = vec![];
        collect_runs(
            &children,
            Default::default(),
            &style,
            &mut content,
            &mut spans,
        );
        assert_eq!(content, "日本語");
        assert_eq!((spans[1].start, spans[1].end), (3, 6));
        assert_eq!(spans[1].color, rune::color::hex("#cc2244"));
        assert_eq!(spans[1].weight, Some(700.0));
        assert_eq!(spans[1].size, Some(18.0));
        assert_eq!(spans[1].underline, spans[1].color);
        assert!(spans[1].italic && !spans[2].italic);
    }

    #[test]
    fn row_applies_alignment_padding_and_child_dimensions() {
        let tree = NeutralUiTree {
            panel_id: "layout".into(),
            instance_id: 1,
            revision: 1,
            root: node(
                HostComponentKind::View,
                json!({
                    "flexDirection":"row","alignItems":"center","justifyContent":"flex-end",
                    "paddingHorizontal":10,"paddingRight":20,
                }),
                vec![node(
                    HostComponentKind::View,
                    json!({"width":"50%","height":20,"marginRight":5}),
                    vec![],
                )],
            ),
            shortcuts: Default::default(),
        };
        let mut rt = rune::Runtime::new(
            tree,
            |tree, _| render_neutral_tree(tree, "test", &PluginPalette::new(theme::theme(true))),
            (230.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert_eq!(
            rt.presented("root-0").unwrap().0,
            [105.0, 40.0, 100.0, 20.0]
        );
    }

    #[test]
    fn secure_text_input_focuses_and_accepts_typing() {
        let tree = NeutralUiTree {
            panel_id: "form".into(),
            instance_id: 1,
            revision: 1,
            root: NeutralNode::Element {
                component: HostComponentKind::TextInput,
                key: Some("input".into()),
                props: BTreeMap::from([
                    ("value".into(), json!("")),
                    ("placeholder".into(), json!("Enter")),
                    ("secure".into(), json!(true)),
                ]),
                style: BTreeMap::new(),
                accessibility_role: None,
                accessibility_label: Some("API key".into()),
                events: BTreeMap::from([("onChangeText".into(), 7)]),
                children: vec![],
            },
            shortcuts: Default::default(),
        };
        thread_local! {
            static TEST_TREE: std::cell::RefCell<Option<NeutralUiTree>> =
                const { std::cell::RefCell::new(None) };
        }
        fn view(state: &State, _: &mut rune::Cx<State>) -> El {
            TEST_TREE.with(|cell| {
                let tree = cell.borrow();
                render_panel_tree(
                    state,
                    tree.as_ref().unwrap(),
                    "test",
                    &PluginPalette::new(theme::theme(true)),
                    "root",
                )
            })
        }
        TEST_TREE.with(|cell| *cell.borrow_mut() = Some(tree));
        let mut rt = rune::Runtime::new(
            State::default(),
            view,
            (640.0, 480.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let key = rt
            .elements()
            .into_iter()
            .find(|el| el.role == "textbox")
            .and_then(|el| el.key)
            .expect("textbox");
        rt.click(&key);
        rt.frame(0.0);
        assert_eq!(rt.presented_focus_key(), Some(key.as_str()));
        for ch in "sk-test".chars() {
            rt.key(rune::KeyEvent::from(rune::Key::Text(ch.to_string())));
            rt.frame(1.0 / 60.0);
        }
        assert!(
            rt.state
                .plugin_text_inputs
                .values()
                .any(|entry| entry.edit.text == "sk-test"),
            "secure input should record typed text"
        );
    }

    #[test]
    fn a_circle_with_side_colors_becomes_arcs() {
        let style =
            |value: Value| -> BTreeMap<String, Value> { serde_json::from_value(value).unwrap() };
        let ring = style(json!({
            "width": 14, "height": 14, "borderRadius": 7, "borderWidth": 2,
            "borderColor": "transparent", "borderTopColor": "#66cb9f", "borderRightColor": "#66cb9f"
        }));
        let arcs = circle_border(&ring, [2.0; 4]).unwrap();
        assert_eq!(arcs.len(), 1, "sides of one color share a stroke");
        assert_eq!(arcs[0].0.name, "plugin-arc-1100-343");
        assert_eq!(arcs[0].0.body.matches('M').count(), 1);
        let again = circle_border(&ring, [2.0; 4]).unwrap();
        assert!(std::ptr::eq(arcs[0].0, again[0].0));
        let plain = style(json!({
            "width": 14, "height": 14, "borderRadius": 7, "borderWidth": 2, "borderColor": "#fff"
        }));
        assert!(circle_border(&plain, [2.0; 4]).is_none());
        let square = style(json!({ "width": 14, "height": 14, "borderTopColor": "#fff" }));
        assert!(circle_border(&square, [2.0, 0.0, 0.0, 0.0]).is_none());
    }

    #[test]
    fn transform_translates_child_and_absolute_pins_inset() {
        let tree = NeutralUiTree {
            panel_id: "layout".into(),
            instance_id: 1,
            revision: 1,
            root: node(
                HostComponentKind::View,
                json!({"width": 34, "height": 20}),
                vec![
                    node(
                        HostComponentKind::View,
                        json!({"width": 16, "height": 16, "transform": [{"translateX": 14}]}),
                        vec![],
                    ),
                    node(
                        HostComponentKind::View,
                        json!({"position": "absolute", "left": 4, "top": 5, "width": 8, "height": 8}),
                        vec![],
                    ),
                ],
            ),
            shortcuts: Default::default(),
        };
        let mut rt = rune::Runtime::new(
            tree,
            |tree, _| render_neutral_tree(tree, "test", &PluginPalette::new(theme::theme(true))),
            (100.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let translated = rt.presented("root-0").unwrap().0;
        assert_eq!(translated[0], 14.0);
        let pinned = rt.presented("root-1").unwrap().0;
        assert_eq!((pinned[0], pinned[1]), (4.0, 5.0));
    }

    #[test]
    fn content_container_style_applies_without_scrolling() {
        for scroll in [true, false] {
            let mut root = node(
                HostComponentKind::View,
                json!({"width": 80, "height": 60}),
                vec![node(
                    HostComponentKind::View,
                    json!({"width": 10, "height": 10}),
                    vec![],
                )],
            );
            let NeutralNode::Element { props, .. } = &mut root else {
                unreachable!()
            };
            props.insert("scrollEnabled".into(), json!(scroll));
            props.insert("contentContainerStyle".into(), json!({"padding": 12}));
            let tree = NeutralUiTree {
                panel_id: "layout".into(),
                instance_id: 1,
                revision: 1,
                root,
                shortcuts: Default::default(),
            };
            let mut rt = rune::Runtime::new(
                tree,
                |tree, _| {
                    render_neutral_tree(tree, "test", &PluginPalette::new(theme::theme(true)))
                },
                (100.0, 100.0),
                rune::Env::new(true, 1.0),
            );
            rt.frame(0.0);
            let child = rt.presented("root-0").unwrap().0;
            assert_eq!((child[0], child[1]), (12.0, 12.0), "scroll {scroll}");
        }
    }

    #[test]
    fn a_pan_gesture_goes_on_while_its_card_changes_places() {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.bridge_commands = Some(commands);
        let mut rt = rune::Runtime::new(
            state,
            |state, _| {
                let card = |key: &str, handler: u64| NeutralNode::Element {
                    component: HostComponentKind::View,
                    key: Some(key.into()),
                    props: BTreeMap::new(),
                    style: serde_json::from_value(json!({"width": 80, "height": 24})).unwrap(),
                    accessibility_role: None,
                    accessibility_label: None,
                    events: BTreeMap::from([(paseo_plugin_ui::PAN_GESTURE_EVENT.into(), handler)]),
                    children: vec![],
                };
                let mut cards = vec![card("a", 1), card("b", 2)];
                if !state.sidebar_open {
                    cards.reverse();
                }
                let tree = NeutralUiTree {
                    panel_id: "cards".into(),
                    instance_id: 1,
                    revision: 1,
                    root: node(HostComponentKind::View, json!({}), cards),
                    shortcuts: Default::default(),
                };
                render_neutral_tree(&tree, "test", &PluginPalette::new(theme::theme(true)))
            },
            (100.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.pointer_down(10.0, 10.0);
        rt.pointer_move(10.0, 20.0);
        rt.update(|state, _| state.sidebar_open = !state.sidebar_open);
        rt.frame(0.016);
        rt.pointer_move(10.0, 34.0);
        rt.pointer_up(10.0, 34.0);
        rt.frame(0.032);
        let phases: Vec<_> = received
            .try_iter()
            .filter_map(|command| match command {
                crate::bridge::BridgeCommand::DispatchPluginUiEvent {
                    handler_id: 1,
                    payload: Some(payload),
                    ..
                } => Some((
                    payload["gesture"].as_str()?.to_owned(),
                    payload["y"].as_f64()?,
                )),
                _ => None,
            })
            .collect();
        let expected = [("down", 10.0), ("move", 20.0), ("move", 34.0), ("up", 34.0)];
        assert_eq!(phases, expected.map(|(phase, y)| (phase.to_owned(), y)));
    }

    #[test]
    fn a_control_that_scrolls_under_the_pointer_tells_where_it_is() {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.bridge_commands = Some(commands);
        let mut rt = rune::Runtime::new(
            state,
            |_, _| {
                let space = json!({"height": 100, "flexShrink": 0});
                let pressable = NeutralNode::Element {
                    component: HostComponentKind::Pressable,
                    key: None,
                    props: BTreeMap::new(),
                    style: serde_json::from_value(space.clone()).unwrap(),
                    accessibility_role: None,
                    accessibility_label: None,
                    events: BTreeMap::from([(paseo_plugin_ui::HOVERED_EVENT.to_owned(), 1)]),
                    children: vec![],
                };
                let spacer = node(HostComponentKind::View, space, vec![]);
                let mut list = node(
                    HostComponentKind::View,
                    json!({"height": 100}),
                    vec![spacer, pressable],
                );
                if let NeutralNode::Element { props, .. } = &mut list {
                    props.insert("scrollEnabled".into(), json!(true));
                }
                let tree = NeutralUiTree {
                    panel_id: "list".into(),
                    instance_id: 1,
                    revision: 1,
                    root: list,
                    shortcuts: Default::default(),
                };
                render_neutral_tree(&tree, "test", &PluginPalette::new(theme::theme(true)))
            },
            (100.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.pointer_move(10.0, 50.0);
        rt.frame(0.016);
        rt.wheel_event(rune::WheelEvent::new(0.0, -100.0).at(10.0, 50.0));
        for frame in 2..60 {
            rt.frame(f64::from(frame) * 0.016);
        }
        rt.wheel_event(rune::WheelEvent::new(0.0, 100.0).at(10.0, 50.0));
        for frame in 60..120 {
            rt.frame(f64::from(frame) * 0.016);
        }
        let told = received.try_iter().filter_map(|command| match command {
            crate::bridge::BridgeCommand::DispatchPluginUiEvent { payload, .. } => payload,
            _ => None,
        });
        let at = |on, local_y: f32| json!({"on": on, "x": 10.0, "y": 50.0, "localX": 10.0, "localY": local_y});
        assert_eq!(told.collect::<Vec<_>>(), [at(true, 50.0), at(false, -50.0)]);
    }

    #[test]
    fn a_pressable_reports_its_states_around_its_press() {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.bridge_commands = Some(commands);
        let mut rt = rune::Runtime::new(
            state,
            |state, _| {
                let events = [
                    ("onPress", 1),
                    (paseo_plugin_ui::PRESSED_EVENT, 2),
                    (paseo_plugin_ui::FOCUSED_EVENT, 3),
                    (paseo_plugin_ui::HOVERED_EVENT, 4),
                    (paseo_plugin_ui::PAN_GESTURE_EVENT, 5),
                ];
                let events = events.map(|(name, handler)| (name.to_owned(), handler));
                let mut events = BTreeMap::from(events);
                if state.settings_list {
                    events.remove("onPress");
                }
                let inner = NeutralNode::Element {
                    component: HostComponentKind::Pressable,
                    key: None,
                    props: BTreeMap::new(),
                    style: serde_json::from_value(json!({"width": 80, "height": 10})).unwrap(),
                    accessibility_role: None,
                    accessibility_label: None,
                    events: BTreeMap::from([("onPress".to_owned(), 6)]),
                    children: vec![],
                };
                let pressable = NeutralNode::Element {
                    component: HostComponentKind::Pressable,
                    key: None,
                    props: BTreeMap::from([("disabled".into(), json!(!state.sidebar_open))]),
                    style: serde_json::from_value(json!({"width": 80, "height": 24})).unwrap(),
                    accessibility_role: None,
                    accessibility_label: None,
                    events,
                    children: vec![inner],
                };
                let tree = NeutralUiTree {
                    panel_id: "form".into(),
                    instance_id: 1,
                    revision: 1,
                    root: node(HostComponentKind::View, json!({}), vec![pressable]),
                    shortcuts: Default::default(),
                };
                render_neutral_tree(&tree, "test", &PluginPalette::new(theme::theme(true)))
            },
            (100.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        let sent = || {
            let commands = received.try_iter().filter_map(|command| match command {
                crate::bridge::BridgeCommand::DispatchPluginUiEvent {
                    handler_id,
                    payload,
                    ..
                } if handler_id != 5 => Some((handler_id, payload)),
                _ => None,
            });
            commands.collect::<Vec<_>>()
        };
        let state = |handler, on: bool| (handler, Some(json!(on)));
        // The pointer comes with its place.
        let at = |on| {
            let mut point = json!({"x": 10.0, "y": 18.0, "localX": 10.0, "localY": 18.0});
            if let Some(on) = on {
                point["on"] = json!(on);
            }
            Some(point)
        };
        rt.frame(0.0);
        rt.pointer_move(10.0, 18.0);
        rt.frame(0.016);
        assert_eq!(sent(), [(4, at(Some(true)))]);
        rt.pointer_down(10.0, 18.0);
        rt.frame(0.016);
        assert_eq!(sent(), [state(3, true), (2, at(Some(true)))]);
        rt.pointer_up(10.0, 18.0);
        rt.frame(0.016);
        assert_eq!(sent(), [(2, at(Some(false))), (1, at(None))]);

        let space = || rune::KeyEvent::from(rune::Key::Text(" ".into()));
        rt.key(space());
        rt.frame(0.016);
        assert_eq!(sent(), [state(2, true), (1, None)]);
        rt.key_up(space());
        rt.frame(0.016);
        assert_eq!(sent(), [state(2, false)]);

        // The keys of a control inside it are not its own.
        rt.pointer_down(10.0, 5.0);
        rt.pointer_up(10.0, 5.0);
        rt.frame(0.016);
        sent();
        rt.key(space());
        rt.frame(0.016);
        assert_eq!(sent(), [(6, None)]);
        rt.key_up(space());
        rt.frame(0.016);

        // Disabled under the pointer, it takes nothing new and still ends what began.
        rt.update(|state, _| state.sidebar_open = !state.sidebar_open);
        rt.frame(0.016);
        rt.pointer_move(10.0, 90.0);
        rt.frame(0.016);
        let ended = sent();
        let left = json!({"on": false, "x": 10.0, "y": 5.0, "localX": 10.0, "localY": 5.0});
        assert!(ended.contains(&(4, Some(left))), "{ended:?}");
        rt.pointer_move(10.0, 18.0);
        rt.pointer_down(10.0, 18.0);
        rt.pointer_up(10.0, 18.0);
        rt.frame(0.016);
        let sent_disabled = sent();
        let began = |payload: &Option<Value>| {
            let payload = payload.as_ref().unwrap_or(&Value::Null);
            *payload == json!(true) || payload["on"] == json!(true)
        };
        assert!(!sent_disabled.iter().any(|(_, payload)| began(payload)));

        // One that only shows its states takes focus too.
        rt.update(|state, _| {
            state.sidebar_open = !state.sidebar_open;
            state.settings_list = true;
        });
        rt.frame(0.016);
        rt.pointer_down(10.0, 18.0);
        rt.pointer_up(10.0, 18.0);
        rt.frame(0.016);
        let states = sent();
        assert!(states.contains(&state(3, true)), "{states:?}");
    }

    #[test]
    fn disabled_pressable_ignores_presses_and_modal_close_reports_false() {
        let (commands, received) = std::sync::mpsc::channel();
        let mut state = State::default();
        state.live_mode = true;
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.bridge_commands = Some(commands);
        let mut rt = rune::Runtime::new(
            state,
            |state, _| {
                let pressable = NeutralNode::Element {
                    component: HostComponentKind::Pressable,
                    key: Some("disabled".into()),
                    props: BTreeMap::from([("disabled".into(), json!(true))]),
                    style: serde_json::from_value(json!({"width": 80, "height": 24})).unwrap(),
                    accessibility_role: Some("button".into()),
                    accessibility_label: Some("Disabled".into()),
                    events: BTreeMap::from([("onPress".into(), 3)]),
                    children: vec![literal("Disabled")],
                };
                let modal = NeutralNode::Element {
                    component: HostComponentKind::Modal,
                    key: Some("modal".into()),
                    props: BTreeMap::from([
                        ("title".into(), json!("Add model provider")),
                        ("open".into(), json!(true)),
                    ]),
                    style: Default::default(),
                    accessibility_role: None,
                    accessibility_label: None,
                    events: BTreeMap::from([("onOpenChange".into(), 9)]),
                    children: vec![literal("Body")],
                };
                let tree = NeutralUiTree {
                    panel_id: "form".into(),
                    instance_id: 1,
                    revision: 1,
                    root: node(
                        HostComponentKind::View,
                        json!({"width": 320, "height": 240}),
                        vec![pressable, modal],
                    ),
                    shortcuts: Default::default(),
                };
                render_tree(
                    Some(state),
                    &tree,
                    "test",
                    &PluginPalette::new(theme::theme(true)),
                    "root",
                )
            },
            (320.0, 240.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(
            rt.elements()
                .iter()
                .any(|element| element.text.as_deref() == Some("Add model provider"))
        );
        rt.click("root-0-disabled");
        assert!(received.try_iter().next().is_none());
        rt.click("root-1-modal-close");
        let commands: Vec<_> = received.try_iter().collect();
        assert!(matches!(
            commands.as_slice(),
            [crate::bridge::BridgeCommand::DispatchPluginUiEvent {
                handler_id: 9,
                payload: Some(Value::Bool(false)),
                ..
            }]
        ));
    }

    #[test]
    fn markdown_node_renders_separate_heading_and_link_label() {
        let tree = NeutralUiTree {
            panel_id: "docs".into(),
            instance_id: 1,
            revision: 1,
            root: node(
                HostComponentKind::Markdown,
                json!({}),
                vec![literal("# Heading\n\n[Read more](https://example.com)")],
            ),
            shortcuts: Default::default(),
        };
        let mut rt = rune::Runtime::new(
            tree,
            |tree, _| render_neutral_tree(tree, "test", &PluginPalette::new(theme::theme(true))),
            (640.0, 480.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for value in ["Heading", "Read more"] {
            assert!(texts.iter().any(|text| text == value), "{texts:?}");
        }
    }
}
