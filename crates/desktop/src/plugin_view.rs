//! Rune rendering for owned live plugin workspace-panel trees.
//!
//! The input trees contain no Boa values. This module maps their JSON-compatible layout subset
//! into Rune elements and turns opaque event handler IDs into bridge commands.

use std::collections::BTreeMap;

use paseo_plugin_ui::{HostComponentKind, NeutralNode, NeutralUiTree};
use rune::{Align, Color, El, ScrollSpec, Tx, col, el, row, text};
use serde_json::Value;

use crate::i18n::{Lang, tr, trf};
use crate::state::{
    MOCK_COUNTER_PANEL_ID, MOCK_COUNTER_PLUGIN_ID, PluginRuntimeSnapshot, PluginScreenRoute,
    PluginWorkspacePanelSnapshot, State, dispatch_plugin_ui_event, increment_plugin_counter,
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
        .child(content)
        .with_scroll_bar(&palette.theme)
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
                plugin_runtime_content(state.settings.lang(), plugin, screen, &palette, None),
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
        tree,
        &panel.plugin_id,
        &PluginPalette::new(t),
        &format!("sidebar-plugin-{}-{}", panel.plugin_id, panel.panel_id),
        Some(state),
    ))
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
    render_panel_tree(tree, plugin_id, palette, "root")
}

pub(crate) fn render_panel_tree(
    tree: &NeutralUiTree,
    plugin_id: &str,
    palette: &PluginPalette,
    path: &str,
) -> El {
    render_tree(tree, plugin_id, palette, path, None)
}

fn render_tree(
    tree: &NeutralUiTree,
    plugin_id: &str,
    palette: &PluginPalette,
    path: &str,
    sidebar: Option<&State>,
) -> El {
    neutral_node(
        &tree.root,
        NeutralContext {
            tree,
            sidebar,
            plugin_id,
            palette,
            path: path.to_owned(),
            ink: palette.theme.foreground,
            parent_size: [None; 2],
        },
        0,
    )
}

struct NeutralContext<'a> {
    sidebar: Option<&'a State>,
    tree: &'a NeutralUiTree,
    plugin_id: &'a str,
    palette: &'a PluginPalette,
    path: String,
    ink: Color,
    parent_size: [Option<f32>; 2],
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
    let child_context = |index: usize| NeutralContext {
        sidebar: context.sidebar,
        tree,
        plugin_id,
        palette,
        path: format!("{path}-{index}"),
        ink: style_color(style, "color").unwrap_or(context.ink),
        parent_size: dimensions.map(|d| d.points),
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
            let mut section = crate::view::settings::section(path.clone(), title, t);
            if let Some(description) =
                style_string(props, "description").or_else(|| style_string(props, "info"))
            {
                section.push_child(
                    text(description.to_owned())
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .mb(12.0)
                        .wrap(),
                );
            }
            for (index, child) in children.iter().enumerate() {
                section.push_child(neutral_node(child, child_context(index), depth + 1));
            }
            section
        }
        HostComponentKind::SettingsAction | HostComponentKind::SettingsSwitch => {
            let t = &palette.theme;
            let label = style_string(props, "label").unwrap_or_default();
            let hint = style_string(props, "hint")
                .or_else(|| style_string(props, "description"))
                .map(str::to_owned);
            let is_switch = component == HostComponentKind::SettingsSwitch;
            let handler = events
                .get(if is_switch {
                    "onValueChange"
                } else {
                    "onPress"
                })
                .copied();
            let disabled = handler.is_none() || props.get("disabled") == Some(&Value::Bool(true));
            let plugin_id = plugin_id.to_owned();
            let panel_id = tree.panel_id.clone();
            let revision = tree.revision;
            let press = move |state: &mut State| {
                if let Some(id) = handler {
                    dispatch_plugin_ui_event(state, &plugin_id, &panel_id, revision, id);
                }
            };
            let key = format!("{path}-control");
            let action_label = style_string(props, "actionLabel");
            let control = if is_switch {
                crate::view::settings::switch(
                    key,
                    label,
                    props.get("value") == Some(&Value::Bool(true)),
                    disabled,
                    t,
                    press,
                )
            } else {
                let caption = action_label.unwrap_or(label);
                let ink = if props.get("destructive") == Some(&Value::Bool(true)) {
                    t.status_danger
                } else {
                    t.foreground
                };
                crate::view::action_button(
                    key,
                    caption,
                    caption,
                    !disabled,
                    t.surface1,
                    ink,
                    move |state, _| press(state),
                )
                .border(1.0, t.border)
            };
            let mut container = col().key(path.clone()).w_full();
            if is_switch || action_label.is_some() {
                container.push_child(crate::view::settings::setting_row(
                    label,
                    hint,
                    Some(control),
                    t,
                ));
            } else {
                container.push_child(control);
            }
            if let Some(error) = style_string(props, "error") {
                container.push_child(
                    text(error.to_owned())
                        .font(type_scale::sm())
                        .color(t.status_danger)
                        .wrap(),
                );
            }
            container
        }
        HostComponentKind::SidebarRow => {
            let label = style_string(props, "label").unwrap_or_default();
            let active = props.get("active") == Some(&Value::Bool(true));
            if let Some(state) = context.sidebar {
                let glyph = props
                    .get("icon")
                    .and_then(|value| serde_json::from_value(value.clone()).ok());
                crate::view::nav_row_with_icon(&path, label, active, &palette.theme, |ink| {
                    glyph.as_ref().map(|icon| {
                        crate::plugin_icons::glyph(state, Some(icon), theme::metrics::ICON_SM, ink)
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
            for (index, child) in children.iter().enumerate() {
                let child_element = neutral_node(child, child_context(index), depth + 1);
                container.push_child(child_element);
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
            HostComponentKind::ProviderIcon => element.role("img"),
            HostComponentKind::Pressable | HostComponentKind::SidebarRow => element.role("button"),
            HostComponentKind::ExternalLink => element.role("link"),
            HostComponentKind::View
            | HostComponentKind::SettingsSection
            | HostComponentKind::SettingsAction
            | HostComponentKind::SettingsSwitch => element.role("group"),
            HostComponentKind::Text | HostComponentKind::Markdown => element.role("text"),
        };
    }
    if let Some(label) = accessibility_label {
        element = element.label(label.to_owned());
    }

    if matches!(
        component,
        HostComponentKind::Pressable | HostComponentKind::SidebarRow
    ) && let Some(handler_id) = events.get("onPress").copied()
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
    // Keep the entire trailing slot, including gaps, outside the row's press target.
    if matches!(component, HostComponentKind::SidebarRow) && !children.is_empty() {
        let mut wrapper = row().w_full().center_y();
        if context.sidebar.is_some() {
            wrapper = wrapper.pr(8.0).gap(8.0);
        }
        wrapper.push_child(element.w(0.0).grow(1.0).min_w(0.0));
        for (index, child) in children.iter().enumerate() {
            wrapper.push_child(neutral_node(child, child_context(index), depth + 1));
        }
        element = wrapper;
    }
    apply_layout_style(element, style, dimensions)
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

fn apply_layout_style(
    mut element: El,
    style: &BTreeMap<String, Value>,
    [width, height]: [Dimension; 2],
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
    if widths.iter().any(|&v| v > 0.0) {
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
    element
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
    rune::TextStyle::new(
        size,
        font_weight(style).unwrap_or(type_scale::base().weight),
    )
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
    if !plugin.composer_pills.is_empty() {
        let titles = plugin
            .composer_pills
            .iter()
            .map(|pill| pill.title.as_str())
            .collect::<Vec<_>>()
            .join(tr(lang, "、"));
        lines.push(trf(lang, "入力欄のピル: {0}", &[&titles]));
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
            AgentEventSink, AgentListInvocation, ClientPluginBundle, HostCallError, HostCompletion,
            PanelRenderInput, PluginClientHost, PluginUiRuntime, RpcInvocation,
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

            fn list_agents(
                &self,
                _: AgentListInvocation,
                _: AgentEventSink,
                _: HostCompletion<Result<(), HostCallError>>,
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
                };
                render_tree(
                    &tree,
                    "test",
                    &PluginPalette::new(theme::theme(true)),
                    "root",
                    Some(state),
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
