//! Rune rendering for owned live plugin workspace-panel trees.
//!
//! The input trees contain no Boa values. This module maps their JSON-compatible layout subset
//! into Rune elements and turns opaque event handler IDs into bridge commands.

use std::collections::BTreeMap;

use paseo_plugin_ui::{HostComponentKind, NeutralNode, NeutralUiTree};
use rune::{Align, Color, El, ScrollSpec, Tx, col, el, row, text};
use serde_json::Value;

use crate::state::{
    MOCK_COUNTER_PANEL_ID, MOCK_COUNTER_PLUGIN_ID, PluginRuntimeSnapshot, State,
    dispatch_plugin_ui_event, increment_plugin_counter,
};
use crate::theme::{Theme, type_scale};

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
    palette: PluginPalette,
) -> El {
    let content = if !state.live_mode
        && plugin_id == MOCK_COUNTER_PLUGIN_ID
        && panel_id == MOCK_COUNTER_PANEL_ID
    {
        mock_counter_panel(state, &palette)
    } else {
        let root = col()
            .key("live-plugin-panels")
            .role("group")
            .label("Live plugin workspace panels")
            .w_full()
            .grow(1.0)
            .min_h(0.0);
        match state
            .plugin_runtime_snapshots
            .iter()
            .find(|plugin| plugin.plugin_id == plugin_id)
        {
            Some(plugin) => root.children(plugin_runtime_content(plugin, panel_id, &palette)),
            None => root.child(inline_messages(vec![
                text("このプラグインパネルは実行されていません")
                    .key("live-plugin-panels-empty")
                    .role("status")
                    .font(type_scale::base())
                    .color(palette.theme.foreground_muted)
                    .w_full()
                    .wrap(),
            ])),
        }
    };
    col()
        .key("session-pane")
        .role("region")
        .label("Plugin panel")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(content)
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
    plugin: &PluginRuntimeSnapshot,
    panel_id: &str,
    palette: &PluginPalette,
) -> Vec<El> {
    let panel = plugin
        .panels
        .iter()
        .find(|panel| panel.panel_id == panel_id);
    let mut messages = Vec::new();
    if let Some(error) = &plugin.error {
        messages.push(error_text(
            format!("live-plugin-error-{}", plugin.plugin_id),
            format!("プラグインクライアントのエラー: {error}"),
            palette,
        ));
    }
    for (index, diagnostic) in plugin.diagnostics.iter().take(3).enumerate() {
        messages.push(error_text(
            format!(
                "live-plugin-diagnostic-{}-{index}-{}-{}",
                plugin.plugin_id, diagnostic.phase, diagnostic.message
            ),
            format!(
                "プラグインの診断（{}）: {}",
                diagnostic.phase, diagnostic.message
            ),
            palette,
        ));
    }
    if plugin.diagnostics.len() > 3 {
        messages.push(
            text(format!(
                "ほかに {} 件の診断があります",
                plugin.diagnostics.len() - 3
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
            "プラグインのワークスペースパネルを待っています",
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
                    error.clone(),
                    palette,
                ));
            } else if panel.tree.is_none() {
                messages.push(loading_text(
                    format!(
                        "live-plugin-panel-loading-{}-{}",
                        panel.plugin_id, panel.panel_id
                    ),
                    "パネルはワークスペースの入力を待っています",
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
                .label(format!("Plugin workspace panel {}", panel.title))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(render_neutral_tree(tree, &panel.plugin_id, palette)),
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

fn render_neutral_tree(tree: &NeutralUiTree, plugin_id: &str, palette: &PluginPalette) -> El {
    neutral_node(
        &tree.root,
        NeutralContext {
            tree,
            plugin_id,
            palette,
            path: "root".to_owned(),
        },
        0,
    )
}

struct NeutralContext<'a> {
    tree: &'a NeutralUiTree,
    plugin_id: &'a str,
    palette: &'a PluginPalette,
    path: String,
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
    let tree = context.tree;
    let palette = context.palette;
    let plugin_id = context.plugin_id;
    let child_context = |index: usize| NeutralContext {
        tree,
        plugin_id,
        palette,
        path: format!("{path}-{index}"),
    };

    let mut element = match component {
        HostComponentKind::Text => {
            let content = plain_text(children);
            let mut font = text_font(style);
            let mut rendered = text(content).key(path.clone()).font(font).w_full().wrap();
            if let Some(color) = style_color(style, "color") {
                rendered = rendered.color(color);
            } else {
                rendered = rendered.color(palette.theme.foreground);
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
            let content = markdown_text(&plain_text(children));
            text(content)
                .key(path.clone())
                .font(type_scale::base())
                .color(palette.theme.foreground)
                .w_full()
                .wrap()
        }
        HostComponentKind::ExternalLink => {
            let content = plain_text(children);
            let href = props
                .get("href")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut rendered = text(content)
                .key(path.clone())
                .font(text_font(style))
                .color(palette.theme.accent)
                .w_full()
                .wrap();
            if !href.is_empty() {
                rendered = rendered.label(format!("External link: {href}"));
            }
            rendered
        }
        HostComponentKind::View | HostComponentKind::Pressable => {
            let horizontal = style_string(style, "flexDirection")
                .is_some_and(|direction| direction.starts_with("row"));
            let mut container = if horizontal { row() } else { col() };
            container = container.key(path.clone()).w_full();
            for (index, child) in children.iter().enumerate() {
                let child_element = neutral_node(child, child_context(index), depth + 1);
                container.push_child(child_element);
            }
            container
        }
    };

    if component != HostComponentKind::Text {
        element = apply_layout_style(element, style);
    }
    if let Some(role) = accessibility_role.and_then(static_accessibility_role) {
        element = element.role(role);
    } else {
        element = match component {
            HostComponentKind::Pressable => element.role("button"),
            HostComponentKind::ExternalLink => element.role("link"),
            HostComponentKind::View => element.role("group"),
            HostComponentKind::Text | HostComponentKind::Markdown => element.role("text"),
        };
    }
    if let Some(label) = accessibility_label {
        element = element.label(label.to_owned());
    }

    if component == HostComponentKind::Pressable
        && let Some(handler_id) = events.get("onPress").copied()
    {
        let plugin_id = plugin_id.to_owned();
        let panel_id = tree.panel_id.clone();
        let revision = tree.revision;
        element = element
            .focusable(true)
            .on_press_tx(move |state: &mut State, _tx: &mut Tx| {
                dispatch_plugin_ui_event(state, &plugin_id, &panel_id, revision, handler_id);
            });
    }
    element
}

fn static_accessibility_role(role: &str) -> Option<&'static str> {
    match role {
        "alert" => Some("alert"),
        "button" => Some("button"),
        "group" => Some("group"),
        "header" => Some("header"),
        "image" => Some("image"),
        "link" => Some("link"),
        "status" => Some("status"),
        "text" => Some("text"),
        _ => None,
    }
}

fn apply_layout_style(mut element: El, style: &BTreeMap<String, Value>) -> El {
    if let Some(value) = style_number(style, "flex").or_else(|| style_number(style, "flexGrow"))
        && value > 0.0
    {
        element = element.grow(value);
    }
    if let Some(width) = style_number(style, "width") {
        element = element.w(width);
    }
    if let Some(height) = style_number(style, "height") {
        element = element.h(height);
    }
    if let Some(width) = style_number(style, "maxWidth") {
        element = element.max_w(width);
    }
    if let Some(height) = style_number(style, "maxHeight") {
        element = element.max_h(height);
    }
    if let Some(height) = style_number(style, "minHeight") {
        element = element.min_h(height);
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
    if let Some(margin) = style_number(style, "margin") {
        element = element.mx(margin).my(margin);
    }
    if let Some(margin) = style_number(style, "marginHorizontal") {
        element = element.mx(margin);
    }
    if let Some(margin) = style_number(style, "marginVertical") {
        element = element.my(margin);
    }
    if let Some(margin) = style_number(style, "marginTop") {
        element = element.mt(margin);
    }
    if let Some(margin) = style_number(style, "marginBottom") {
        element = element.mb(margin);
    }
    if let Some(margin) = style_number(style, "marginLeft") {
        element = element.ml(margin);
    }
    if let Some(margin) = style_number(style, "marginRight") {
        element = element.mr(margin);
    }
    if let Some(gap) = style_number(style, "gap") {
        element = element.gap(gap);
    }
    if let Some(gap) = style_number(style, "rowGap") {
        element = element.gap(gap);
    }

    if let Some(fill) = style_color(style, "backgroundColor") {
        element = element.fill(fill);
    }
    if let Some(radius) = style_number(style, "borderRadius") {
        element = element.radius(radius);
    }
    if let Some(width) = style_number(style, "borderWidth") {
        let color = style_color(style, "borderColor").unwrap_or(Color::TRANSPARENT);
        element = element.border(width, color);
    }
    element
}

fn style_number(style: &BTreeMap<String, Value>, key: &str) -> Option<f32> {
    let value = style.get(key)?;
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<f64>().ok()))
        .and_then(|value| (value.is_finite() && value >= 0.0).then_some(value as f32))
}

fn style_string<'a>(style: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    style.get(key).and_then(Value::as_str)
}

fn style_color(style: &BTreeMap<String, Value>, key: &str) -> Option<Color> {
    style_string(style, key).and_then(rune::color::hex)
}

fn text_font(style: &BTreeMap<String, Value>) -> rune::TextStyle {
    let size = style_number(style, "fontSize").unwrap_or(type_scale::base().size);
    let weight = style
        .get("fontWeight")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|value| value.parse::<f64>().ok()))
        })
        .unwrap_or(f64::from(type_scale::base().weight)) as f32;
    rune::TextStyle::new(size, weight)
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

fn markdown_text(source: &str) -> String {
    source
        .replace("**", "")
        .replace('`', "")
        .lines()
        .map(|line| {
            line.trim_start()
                .trim_start_matches('#')
                .trim_start_matches('#')
                .trim_start()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One line per kind of non-panel contribution a live plugin registered (command-center items,
/// composer pills), naming their titles.
pub(crate) fn contribution_lines(plugin: &PluginRuntimeSnapshot) -> Vec<String> {
    let mut lines = Vec::new();
    if !plugin.command_center_items.is_empty() {
        lines.push(format!(
            "Command-center items: {}",
            plugin
                .command_center_items
                .iter()
                .map(|item| item.title.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !plugin.composer_pills.is_empty() {
        lines.push(format!(
            "Composer pills: {}",
            plugin
                .composer_pills
                .iter()
                .map(|pill| pill.title.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines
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
