//! Rune rendering for owned live plugin workspace-panel trees.
//!
//! The input trees contain no Boa values. This module maps their JSON-compatible layout subset
//! into Rune elements and turns opaque event handler IDs into bridge commands.

use std::collections::BTreeMap;

use paseo_plugin_ui::{HostComponentKind, NeutralNode, NeutralUiTree};
use rune::tok::{Theme, type_};
use rune::{Align, Color, El, Tx, col, el, row, text};
use serde_json::Value;

use crate::state::{
    PluginRuntimeSnapshot, PluginWorkspacePanelSnapshot, State, dispatch_plugin_ui_event,
};

/// Colours needed by the plugin panel adapter. They are copied from the shell palette by the
/// caller so this module does not depend on private view types.
pub(crate) struct PluginPalette {
    theme: Theme,
    accent: Color,
    orange: Color,
    pink: Color,
}

impl PluginPalette {
    pub(crate) fn new(theme: Theme, accent: Color, orange: Color, pink: Color) -> Self {
        Self {
            theme,
            accent,
            orange,
            pink,
        }
    }
}

/// Renders every live plugin workspace panel plus lightweight contribution metadata.
pub(crate) fn live_plugin_panels(state: &State, palette: PluginPalette) -> El {
    let mut root = col()
        .key("live-plugin-panels")
        .role("group")
        .label("Live plugin workspace panels")
        .w_full()
        .gap(12.0);

    if state.plugin_runtime_snapshots.is_empty() {
        root.push_child(
            text("No live plugin panel is running")
                .key("live-plugin-panels-empty")
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        );
        return root;
    }

    for plugin in &state.plugin_runtime_snapshots {
        root.push_child(plugin_runtime_card(plugin, &palette));
    }
    root
}

fn plugin_runtime_card(plugin: &PluginRuntimeSnapshot, palette: &PluginPalette) -> El {
    let plugin_title = plugin_title(plugin);
    let mut card = col()
        .key(format!("live-plugin-runtime-{}", plugin.plugin_id))
        .role("group")
        .label(format!("Live plugin {plugin_title}"))
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .radius(12.0)
        .fill(palette.theme.bg)
        .border(1.0, palette.theme.card_border)
        .child(
            text(plugin_title.clone())
                .font(type_::SECTION)
                .color(palette.theme.text)
                .w_full()
                .wrap(),
        );

    if let Some(error) = &plugin.error {
        card.push_child(error_text(
            format!("live-plugin-error-{}", plugin.plugin_id),
            format!("Plugin client error: {error}"),
            palette,
        ));
    }
    for (index, diagnostic) in plugin.diagnostics.iter().take(3).enumerate() {
        card.push_child(error_text(
            format!(
                "live-plugin-diagnostic-{}-{index}-{}-{}",
                plugin.plugin_id, diagnostic.phase, diagnostic.message
            ),
            format!(
                "Plugin diagnostic in {}: {}",
                diagnostic.phase, diagnostic.message
            ),
            palette,
        ));
    }
    if plugin.diagnostics.len() > 3 {
        card.push_child(
            text(format!(
                "{} more plugin diagnostics are not shown",
                plugin.diagnostics.len() - 3
            ))
            .font(type_::LABEL)
            .color(palette.orange)
            .w_full()
            .wrap(),
        );
    }

    if plugin.panels.is_empty() && plugin.error.is_none() {
        card.push_child(
            text("Waiting for the plugin workspace panel")
                .key(format!("live-plugin-loading-{}", plugin.plugin_id))
                .role("status")
                .font(type_::LABEL)
                .color(palette.orange)
                .w_full()
                .wrap(),
        );
    }
    for panel in &plugin.panels {
        card.push_child(workspace_panel_card(panel, palette));
    }

    let contribution_lines = contribution_lines(plugin);
    if !contribution_lines.is_empty() {
        card.push_child(
            col()
                .key(format!("live-plugin-contributions-{}", plugin.plugin_id))
                .role("note")
                .label("Other live plugin contributions")
                .w_full()
                .gap(2.0)
                .children(
                    contribution_lines
                        .into_iter()
                        .enumerate()
                        .map(|(index, line)| {
                            text(line)
                                .key(format!(
                                    "live-plugin-contribution-{}-{index}",
                                    plugin.plugin_id
                                ))
                                .font(type_::LABEL)
                                .color(palette.theme.text_secondary)
                                .w_full()
                                .wrap()
                        }),
                ),
        );
    }
    card
}

fn workspace_panel_card(panel: &PluginWorkspacePanelSnapshot, palette: &PluginPalette) -> El {
    let mut card = col()
        .key(format!(
            "live-plugin-panel-{}-{}",
            panel.plugin_id, panel.panel_id
        ))
        .role("region")
        .label(format!("Plugin workspace panel {}", panel.title))
        .w_full()
        .padding(8.0)
        .gap(8.0)
        .radius(10.0)
        .fill(palette.theme.card)
        .border(1.0, palette.theme.card_border)
        .child(
            text(panel.title.clone())
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        );

    if let Some(error) = &panel.error {
        card.push_child(error_text(
            format!(
                "live-plugin-panel-error-{}-{}",
                panel.plugin_id, panel.panel_id
            ),
            error.clone(),
            palette,
        ));
    }
    if let Some(tree) = &panel.tree {
        card.push_child(render_neutral_tree(tree, &panel.plugin_id, palette));
    } else if panel.error.is_none() {
        card.push_child(
            text("Panel is waiting for workspace input")
                .key(format!(
                    "live-plugin-panel-loading-{}-{}",
                    panel.plugin_id, panel.panel_id
                ))
                .role("status")
                .font(type_::LABEL)
                .color(palette.orange)
                .w_full()
                .wrap(),
        );
    }
    card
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
            .font(type_::LABEL)
            .color(context.palette.pink)
            .w_full()
            .wrap();
    }
    match node {
        NeutralNode::Empty => el().key(context.path).size(0.0, 0.0),
        NeutralNode::Text { text: value } => text(value.clone())
            .key(context.path)
            .font(type_::BODY)
            .color(context.palette.theme.text)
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
                rendered = rendered.color(palette.theme.text);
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
                .font(type_::BODY)
                .color(palette.theme.text)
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
                .color(palette.accent)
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
    let size = style_number(style, "fontSize").unwrap_or(type_::BODY.size);
    let weight = style
        .get("fontWeight")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|value| value.parse::<f64>().ok()))
        })
        .unwrap_or(f64::from(type_::BODY.weight)) as f32;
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

fn contribution_lines(plugin: &PluginRuntimeSnapshot) -> Vec<String> {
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

fn plugin_title(plugin: &PluginRuntimeSnapshot) -> String {
    plugin
        .panels
        .first()
        .map(|panel| panel.title.clone())
        .unwrap_or_else(|| plugin.plugin_id.clone())
}

fn error_text(key: String, message: String, palette: &PluginPalette) -> El {
    text(message.clone())
        .key(key)
        .role("alert")
        .label(message)
        .font(type_::LABEL)
        .color(palette.pink)
        .w_full()
        .wrap()
}
