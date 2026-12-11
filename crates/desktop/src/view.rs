//! Deterministic Rune view tree for the desktop MVP.
//!
//! Every interactive control has a stable key plus an explicit role or label where the
//! role alone is not self-describing. The visible copy repeatedly marks the mock
//! boundary so a successful local transition is never presented as daemon delivery.

use rune::tok::{self, Theme, type_};
use rune::{Color, Cx, El, ScrollSpec, Tx, col, edit_access, el, row, text, text_input};

use crate::plugin_view::{PluginPalette, live_plugin_panels};
use crate::state::{
    AgentSession, AgentStatus, ConnectionStatus, PermissionRequest, PluginActionState,
    PluginActionStatus, PluginInstallation, PluginLogRequestState, PluginLogStream, State,
    TimelineEntry, TimelineKind, VisibleError, dismiss_error, increment_plugin_counter,
    interrupt_selected_agent, reload_plugin, respond_to_permission, select_agent, select_plugin,
    select_workspace, submit_prompt, toggle_plugin,
};

#[derive(Clone, Copy)]
struct Palette {
    theme: Theme,
    accent: Color,
    green: Color,
    orange: Color,
    pink: Color,
}

impl Palette {
    fn new(dark: bool) -> Self {
        Self {
            theme: tok::theme(dark),
            accent: tok::accent(0, dark),
            green: tok::accent(4, dark),
            orange: tok::accent(3, dark),
            pink: tok::accent(2, dark),
        }
    }
}

/// Renders the complete deterministic desktop shell.
pub fn view(state: &State, cx: &mut Cx<State>) -> El {
    let palette = Palette::new(cx.system_dark());
    let body = row()
        .key("desktop-body")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .child(navigation_pane(state, palette))
        .child(session_pane(state, palette))
        .child(plugin_pane(state, palette));

    let mut root = col()
        .key("paseo-root")
        .role("main")
        .label("Paseo desktop")
        .w_full()
        .h_full()
        .fill(palette.theme.bg);
    root.push_child(header(state, palette));
    if let Some(error) = &state.visible_error {
        root.push_child(error_banner(error, palette));
    }
    root.push_child(body);
    root
}

fn action_button(
    key: impl Into<String>,
    visible_text: impl Into<String>,
    a11y_label: impl Into<String>,
    enabled: bool,
    fill: Color,
    ink: Color,
    handler: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let visible_text = visible_text.into();
    let a11y_label = a11y_label.into();
    let fill = if enabled { fill } else { fill.alpha(0.35) };
    let ink = if enabled { ink } else { ink.alpha(0.55) };
    let button = el()
        .key(key)
        .role("button")
        .label(a11y_label)
        .disabled(!enabled)
        .focusable(enabled)
        .h(40.0)
        .px(14.0)
        .center()
        .radius(10.0)
        .fill(fill)
        .border(1.0, fill)
        .child(text(visible_text).font(type_::LABEL).color(ink));
    if enabled {
        button.on_press_tx(handler)
    } else {
        button
    }
}

fn nav_option(
    key: impl Into<String>,
    title: impl Into<String>,
    detail: Option<String>,
    selected: bool,
    indent: f32,
    palette: Palette,
    handler: impl Fn(&mut State) + 'static,
) -> El {
    let title = title.into();
    let accessible = detail
        .as_ref()
        .map(|detail| format!("{title}, {detail}"))
        .unwrap_or_else(|| title.clone());
    let mut content = col().w_full().gap(2.0);
    content.push_child(
        text(title)
            .font(type_::LABEL)
            .color(palette.theme.text)
            .w_full()
            .truncate(),
    );
    if let Some(detail) = detail {
        content.push_child(
            text(detail)
                .font(type_::MONO_CAPTION)
                .color(palette.theme.text_secondary)
                .w_full()
                .truncate(),
        );
    }
    el().key(key)
        .role("option")
        .label(accessible)
        .checked(selected)
        .focusable(true)
        .w_full()
        .pl(10.0 + indent)
        .pr(10.0)
        .py(8.0)
        .radius(8.0)
        .fill(if selected {
            palette.accent.alpha(0.18)
        } else {
            Color::TRANSPARENT
        })
        .child(content)
        .on_press(handler)
}

fn header(state: &State, palette: Palette) -> El {
    let connection_label = state.connection.label();
    let status_color = match state.connection {
        ConnectionStatus::Connected { .. } => palette.green,
        ConnectionStatus::Connecting { .. } => palette.orange,
        ConnectionStatus::Disconnected { .. } => palette.pink,
    };
    let connection_pill = el()
        .key("connection-status")
        .role("status")
        .label(connection_label.clone())
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(16.0)
        .fill(status_color.alpha(0.14))
        .border(1.0, status_color.alpha(0.55))
        .child(
            row()
                .center_y()
                .gap(7.0)
                .child(el().size(8.0, 8.0).radius(4.0).fill(status_color))
                .child(
                    text(connection_label)
                        .font(type_::LABEL)
                        .color(palette.theme.text),
                ),
        );

    row()
        .key("app-header")
        .role("toolbar")
        .label("Paseo connection and mode")
        .w_full()
        .h(56.0)
        .px(16.0)
        .center_y()
        .gap(12.0)
        .fill(palette.theme.card)
        .border(1.0, palette.theme.separator)
        .child(text("Paseo").font(type_::TITLE).color(palette.theme.text))
        .child(connection_pill)
        .child(
            text(if state.live_mode {
                "Live daemon bridge"
            } else {
                "Deterministic mock UI · no daemon attached"
            })
            .key("mock-mode-label")
            .font(type_::LABEL)
            .color(palette.theme.text_secondary)
            .grow(1.0)
            .truncate(),
        )
}

fn error_banner(error: &VisibleError, palette: Palette) -> El {
    let label = format!("{}: {}", error.title, error.message);
    row()
        .key("visible-error")
        .role("alert")
        .label(label.clone())
        .w_full()
        .px(16.0)
        .py(10.0)
        .center_y()
        .gap(12.0)
        .fill(palette.pink.alpha(0.14))
        .border(1.0, palette.pink.alpha(0.5))
        .child(
            col()
                .grow(1.0)
                .gap(2.0)
                .child(
                    text(error.title.clone())
                        .font(type_::LABEL)
                        .color(palette.theme.text),
                )
                .child(
                    text(error.message.clone())
                        .font(type_::BODY)
                        .color(palette.theme.text_secondary)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(action_button(
            "dismiss-error",
            "Dismiss",
            "Dismiss error",
            true,
            palette.theme.control_off,
            palette.theme.text,
            |state, _| dismiss_error(state),
        ))
}

fn navigation_pane(state: &State, palette: Palette) -> El {
    let mut list = col()
        .key("workspace-agent-list")
        .role("listbox")
        .label("Workspaces and agent sessions")
        .w_full()
        .gap(4.0);

    for workspace in &state.workspaces {
        let workspace_key = format!("workspace-{}", workspace.id);
        let workspace_id = workspace.id.clone();
        list.push_child(nav_option(
            workspace_key,
            workspace.name.clone(),
            Some(workspace.path.clone()),
            workspace.id == state.selected_workspace,
            0.0,
            palette,
            move |state| select_workspace(state, workspace_id.as_str()),
        ));

        for agent in &workspace.agents {
            let agent_workspace_id = workspace.id.clone();
            let agent_id = agent.id.clone();
            let title = format!("{} · {}", agent.provider, agent.title);
            list.push_child(nav_option(
                agent.id.clone(),
                title,
                Some(agent.status.label().to_owned()),
                agent.id == state.selected_agent,
                18.0,
                palette,
                move |state| select_agent(state, agent_workspace_id.as_str(), agent_id.as_str()),
            ));
        }
    }

    col()
        .key("navigation-pane")
        .role("navigation")
        .label("Workspace and agent navigation")
        .w(284.0)
        .h_full()
        .fill(palette.theme.card)
        .border(1.0, palette.theme.separator)
        .child(
            col()
                .padding(14.0)
                .gap(4.0)
                .child(
                    text("Workspaces")
                        .font(type_::SECTION)
                        .color(palette.theme.text),
                )
                .child(
                    text(if state.live_mode {
                        "Agent sessions streamed from the daemon"
                    } else {
                        "Agent sessions use deterministic mock data"
                    })
                    .font(type_::LABEL)
                    .color(palette.theme.text_secondary)
                    .w_full()
                    .wrap(),
                ),
        )
        .child(
            col()
                .key("navigation-scroll")
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .px(8.0)
                .pb(10.0)
                .scroll(ScrollSpec::default())
                .child(list),
        )
}

fn session_pane(state: &State, palette: Palette) -> El {
    let mut pane = col()
        .key("session-pane")
        .role("region")
        .label("Agent session")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .padding(16.0)
        .gap(12.0)
        .fill(palette.theme.bg);

    let Some(agent) = state.selected_agent() else {
        return pane.center().child(
            text("No agent session selected")
                .key("empty-session")
                .font(type_::BODY)
                .color(palette.theme.text_secondary),
        );
    };

    pane.push_child(session_header(agent, state, palette));

    let mut entries = col().key("timeline-entries").w_full().gap(10.0).py(4.0);
    for entry in &agent.timeline {
        entries.push_child(timeline_entry(entry, palette, state.live_mode));
    }
    pane.push_child(
        col()
            .key("timeline-scroll")
            .role("log")
            .label("Agent timeline")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .px(2.0)
            .scroll(ScrollSpec { stick_bottom: true })
            .child(entries),
    );

    if let Some(request) = state.selected_permission_request() {
        pane.push_child(permission_card(request, palette));
    }

    pane.push_child(composer_row(state, palette));
    pane
}

fn session_header(agent: &AgentSession, state: &State, palette: Palette) -> El {
    let status_color = match agent.status {
        AgentStatus::Idle => palette.theme.text_secondary,
        AgentStatus::Streaming => palette.accent,
        AgentStatus::WaitingForPermission => palette.orange,
        AgentStatus::Error => palette.pink,
    };
    let can_interrupt = matches!(
        agent.status,
        AgentStatus::Streaming | AgentStatus::WaitingForPermission
    );
    let workspace_name = state
        .selected_workspace()
        .map(|workspace| workspace.name.clone())
        .unwrap_or_else(|| "Unknown workspace".to_owned());
    let provider = agent.provider.as_str();
    let status_label = agent.status.label();

    row()
        .key("session-header")
        .w_full()
        .center_y()
        .gap(12.0)
        .child(
            col()
                .grow(1.0)
                .gap(3.0)
                .child(
                    text(agent.title.clone())
                        .key("session-title")
                        .font(type_::TITLE)
                        .color(palette.theme.text)
                        .w_full()
                        .truncate(),
                )
                .child(
                    text(format!("{provider} · {workspace_name} · {status_label}"))
                        .key("session-subtitle")
                        .font(type_::LABEL)
                        .color(status_color)
                        .w_full()
                        .truncate(),
                ),
        )
        .child(action_button(
            "interrupt",
            "Interrupt",
            "Interrupt agent session",
            can_interrupt,
            palette.theme.control_off,
            palette.theme.text,
            |state, _| interrupt_selected_agent(state),
        ))
}

fn timeline_entry(entry: &TimelineEntry, palette: Palette, live_mode: bool) -> El {
    let fill = match entry.kind {
        TimelineKind::User => palette.accent.alpha(0.16),
        TimelineKind::Assistant => palette.theme.card,
        TimelineKind::System => palette.theme.control_track,
        TimelineKind::Tool => palette.theme.control_off,
    };
    let border = if entry.streaming {
        palette.accent
    } else {
        palette.theme.card_border
    };
    let mut card = col()
        .key(format!("timeline-entry-{}", entry.id))
        .role("article")
        .label(format!("{}: {}", entry.title, entry.body))
        .w_full()
        .padding(12.0)
        .gap(7.0)
        .radius(12.0)
        .fill(fill)
        .border(1.0, border);

    card.push_child(
        row()
            .w_full()
            .center_y()
            .justify_between()
            .gap(8.0)
            .child(
                text(entry.title.clone())
                    .font(type_::LABEL)
                    .color(palette.theme.text),
            )
            .child(
                text(entry.time.clone())
                    .font(type_::MONO_CAPTION)
                    .color(palette.theme.text_secondary),
            ),
    );
    card.push_child(
        text(entry.body.clone())
            .font(type_::BODY)
            .color(palette.theme.text)
            .w_full()
            .wrap(),
    );
    if entry.streaming {
        let (indicator, label) = if live_mode {
            ("Streaming", "Streaming live agent output")
        } else {
            (
                "Streaming (deterministic mock state)",
                "Streaming deterministic mock response",
            )
        };
        card.push_child(
            text(indicator)
                .key(format!("stream-indicator-{}", entry.id))
                .role("status")
                .label(label)
                .font(type_::LABEL)
                .color(palette.accent),
        );
    }
    card
}

fn permission_card(request: &PermissionRequest, palette: Palette) -> El {
    col()
        .key("permission-card")
        .role("group")
        .label(format!(
            "Pending permission request for {}",
            request.tool_name
        ))
        .w_full()
        .padding(12.0)
        .gap(10.0)
        .radius(12.0)
        .fill(palette.orange.alpha(0.13))
        .border(1.0, palette.orange)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    text("Permission requested")
                        .font(type_::TITLE)
                        .color(palette.theme.text),
                )
                .child(
                    text(request.tool_name.clone())
                        .key("permission-tool")
                        .font(type_::MONO_CAPTION)
                        .color(palette.orange),
                ),
        )
        .child(
            text(request.summary.clone())
                .key("permission-summary")
                .font(type_::BODY)
                .color(palette.theme.text)
                .w_full()
                .wrap(),
        )
        .child(
            text(request.detail.clone())
                .key("permission-detail")
                .font(type_::MONO_CAPTION)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(action_button(
                    "permission-deny",
                    "Deny",
                    "Deny permission request",
                    true,
                    palette.pink,
                    Color::WHITE,
                    |state, _| respond_to_permission(state, false),
                ))
                .child(action_button(
                    "permission-approve",
                    "Approve",
                    "Approve permission request",
                    true,
                    palette.green,
                    Color::WHITE,
                    |state, _| respond_to_permission(state, true),
                )),
        )
}

fn composer_row(state: &State, palette: Palette) -> El {
    let connected = state.is_connected();
    let can_send =
        connected && !state.composer.text.trim().is_empty() && state.selected_agent().is_some();
    let composer = text_input(&state.composer, type_::BODY)
        .key("composer")
        .label("Prompt composer")
        .placeholder(
            "Message the selected agent session",
            palette.theme.text_secondary,
        )
        .color(palette.theme.text)
        .disabled(!connected)
        .grow(1.0)
        .h(52.0)
        .padding(12.0)
        .radius(12.0)
        .fill(palette.theme.card)
        .border(1.0, palette.theme.card_border)
        .on_edit(edit_access(|state: &mut State| {
            state.selected_composer_mut()
        }))
        .on_submit(submit_prompt);

    row()
        .key("composer-row")
        .role("form")
        .label("Prompt composer and submission controls")
        .w_full()
        .center_y()
        .gap(8.0)
        .child(composer)
        .child(action_button(
            "send",
            "Send",
            "Send prompt",
            can_send,
            palette.accent,
            Color::WHITE,
            submit_prompt,
        ))
}

fn plugin_pane(state: &State, palette: Palette) -> El {
    let mut content = col().w_full().gap(12.0).padding(14.0);
    content.push_child(
        col()
            .gap(4.0)
            .child(
                text("Plugins")
                    .font(type_::SECTION)
                    .color(palette.theme.text),
            )
            .child(
                text(if state.live_mode {
                    "Installed plugins reported by the daemon"
                } else {
                    "Settings and workspace panels are deterministic mocks"
                })
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
            ),
    );

    for plugin in &state.plugins {
        content.push_child(plugin_card(
            plugin,
            state.selected_plugin == plugin.id,
            state.plugin_actions.get(&plugin.id),
            state.live_mode,
            state.is_connected(),
            palette,
        ));
    }
    if state.live_mode && state.plugins.is_empty() {
        content.push_child(
            text("No plugins are installed on this daemon")
                .key("plugin-list-empty")
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        );
    }

    if state.live_mode {
        content.push_child(live_plugin_panels(
            state,
            PluginPalette::new(palette.theme, palette.accent, palette.orange, palette.pink),
        ));
        content.push_child(plugin_logs_panel(state, palette));
    } else {
        content.push_child(counter_panel(state, palette));
        content.push_child(mock_boundary_card(state, palette));
    }

    col()
        .key("plugin-panel")
        .role("complementary")
        .label("Plugin settings and workspace panels")
        .w(314.0)
        .h_full()
        .fill(palette.theme.card)
        .border(1.0, palette.theme.separator)
        .child(
            col()
                .key("plugin-scroll")
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(content),
        )
}

fn plugin_card(
    plugin: &PluginInstallation,
    selected: bool,
    operation: Option<&PluginActionState>,
    live_mode: bool,
    connected: bool,
    palette: Palette,
) -> El {
    let select_id = plugin.id.clone();
    let toggle_id = plugin.id.clone();
    let reload_id = plugin.id.clone();
    let display_title = if plugin.version.is_empty() {
        plugin.title.clone()
    } else {
        format!("{} · {}", plugin.title, plugin.version)
    };
    let in_flight = operation.is_some_and(PluginActionState::in_flight);
    let controls_disabled = live_mode && (!connected || in_flight);
    let mut card = col()
        .key(format!("plugin-card-{}", plugin.id))
        .role("group")
        .label(format!("Plugin {}", plugin.title))
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .radius(12.0)
        .fill(palette.theme.bg)
        .border(1.0, palette.theme.card_border);

    card.push_child(nav_option(
        format!("plugin-select-{}", plugin.id),
        display_title,
        Some(plugin.source.clone()),
        selected,
        0.0,
        palette,
        move |state| select_plugin(state, select_id.as_str()),
    ));

    if live_mode {
        card.push_child(
            text(format!(
                "ID: {} · Status: {} · {}",
                plugin.id,
                plugin.status.label(),
                if plugin.enabled {
                    "Enabled"
                } else {
                    "Disabled"
                }
            ))
            .key(format!("plugin-status-{}", plugin.id))
            .font(type_::LABEL)
            .color(palette.theme.text_secondary)
            .w_full()
            .wrap(),
        );
        card.push_child(
            text(format!("Directory: {}", plugin.directory))
                .key(format!("plugin-directory-{}", plugin.id))
                .font(type_::MONO_CAPTION)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        );
        if let Some(error) = &plugin.error {
            card.push_child(
                text(format!("Last error: {error}"))
                    .key(format!("plugin-error-{}", plugin.id))
                    .font(type_::LABEL)
                    .color(palette.pink)
                    .w_full()
                    .wrap(),
            );
        }
    }

    if let Some(operation) = operation {
        let (status_text, status_color) = match &operation.status {
            PluginActionStatus::InFlight => (
                format!("{} in progress", operation.action.label()),
                palette.orange,
            ),
            PluginActionStatus::Succeeded => (
                format!("{} succeeded", operation.action.label()),
                palette.green,
            ),
            PluginActionStatus::Failed { code, message } => (
                match code {
                    Some(code) => format!("{} failed: {code}: {message}", operation.action.label()),
                    None => format!("{} failed: {message}", operation.action.label()),
                },
                palette.pink,
            ),
        };
        card.push_child(
            text(status_text.clone())
                .key(format!("plugin-operation-{}", plugin.id))
                .role("status")
                .label(format!("Plugin operation status: {status_text}"))
                .font(type_::LABEL)
                .color(status_color)
                .w_full()
                .wrap(),
        );
    }

    let toggle_label = format!(
        "{} {}",
        if plugin.enabled { "Disable" } else { "Enable" },
        plugin.title
    );
    let toggle = el()
        .key(format!("plugin-toggle-{}", plugin.id))
        .role("switch")
        .label(toggle_label)
        .checked(plugin.enabled)
        .disabled(controls_disabled)
        .focusable(!controls_disabled)
        .h(36.0)
        .px(10.0)
        .center()
        .radius(9.0)
        .fill(if plugin.enabled {
            palette.green.alpha(0.2)
        } else {
            palette.theme.control_off
        })
        .border(
            1.0,
            if plugin.enabled {
                palette.green
            } else {
                palette.theme.card_border
            },
        )
        .child(
            text(if in_flight {
                "Working"
            } else if plugin.enabled {
                "Enabled"
            } else {
                "Disabled"
            })
            .font(type_::LABEL)
            .color(palette.theme.text),
        );
    let toggle = if controls_disabled {
        toggle
    } else {
        toggle.on_press(move |state| toggle_plugin(state, toggle_id.as_str()))
    };

    let reload_label = if live_mode {
        format!("Reload {}", plugin.title)
    } else {
        format!("Reload {} (mock)", plugin.title)
    };
    card.push_child(row().w_full().gap(8.0).child(toggle).child(action_button(
        format!("plugin-reload-{}", plugin.id),
        "Reload",
        reload_label,
        !controls_disabled,
        palette.theme.control_off,
        palette.theme.text,
        move |state, _| reload_plugin(state, reload_id.as_str()),
    )));
    card
}

fn plugin_logs_panel(state: &State, palette: Palette) -> El {
    let selected_plugin = state
        .plugins
        .iter()
        .find(|plugin| plugin.id == state.selected_plugin);
    let title = selected_plugin
        .map(|plugin| format!("Recent logs · {}", plugin.title))
        .unwrap_or_else(|| "Recent logs".to_owned());
    let mut panel = col()
        .key("plugin-logs-panel")
        .role("group")
        .label("Plugin logs")
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .radius(12.0)
        .fill(palette.theme.bg)
        .border(1.0, palette.theme.card_border)
        .child(
            text(title)
                .font(type_::SECTION)
                .color(palette.theme.text)
                .w_full()
                .wrap(),
        );

    let Some(plugin) = selected_plugin else {
        panel.push_child(
            text("No installed plugin is selected")
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        );
        return panel;
    };

    let mut loading = false;
    let mut failed = false;
    if let Some(log_state) = state.plugin_log_states.get(&plugin.id) {
        match log_state {
            PluginLogRequestState::Loading => {
                loading = true;
                panel.push_child(
                    text("Loading recent logs")
                        .key(format!("plugin-logs-loading-{}", plugin.id))
                        .role("status")
                        .font(type_::LABEL)
                        .color(palette.orange)
                        .w_full()
                        .wrap(),
                );
            }
            PluginLogRequestState::Failed { code, message } => {
                failed = true;
                let message = match code {
                    Some(code) => format!("Log request failed: {code}: {message}"),
                    None => format!("Log request failed: {message}"),
                };
                panel.push_child(
                    text(message)
                        .key(format!("plugin-logs-error-{}", plugin.id))
                        .role("alert")
                        .font(type_::LABEL)
                        .color(palette.pink)
                        .w_full()
                        .wrap(),
                );
            }
        }
    }

    if let Some(entries) = state.plugin_logs.get(&plugin.id) {
        if entries.is_empty() && !loading && !failed {
            panel.push_child(
                text("No recent logs")
                    .key(format!("plugin-logs-empty-{}", plugin.id))
                    .font(type_::LABEL)
                    .color(palette.theme.text_secondary)
                    .w_full()
                    .wrap(),
            );
        }
        for entry in entries {
            let stream_color = match entry.stream {
                PluginLogStream::Stdout => palette.theme.text_secondary,
                PluginLogStream::Stderr => palette.pink,
            };
            panel.push_child(
                text(format!(
                    "{} {} {}",
                    entry.timestamp,
                    entry.stream.label(),
                    entry.message
                ))
                .key(format!("plugin-log-{}-{}", plugin.id, entry.sequence))
                .role("log")
                .font(type_::MONO_CAPTION)
                .color(stream_color)
                .w_full()
                .wrap(),
            );
        }
    } else if !loading && !failed {
        panel.push_child(
            text("Logs have not been requested")
                .key(format!("plugin-logs-unrequested-{}", plugin.id))
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        );
    }

    panel
}

fn counter_panel(state: &State, palette: Palette) -> El {
    let workspace_name = state
        .selected_workspace()
        .map(|workspace| workspace.name.clone())
        .unwrap_or_else(|| "Unknown workspace".to_owned());
    let handled_by = state
        .counter
        .handled_by
        .clone()
        .unwrap_or_else(|| "The RPC has not run yet.".to_owned());
    let counter_text = format!("RPC counter: {}", state.counter.value);
    let counter_label = format!(
        "Increment plugin counter, currently {}",
        state.counter.value
    );
    let counter_enabled = state
        .plugins
        .iter()
        .find(|plugin| plugin.id == state.selected_plugin)
        .is_some_and(|plugin| plugin.enabled);

    col()
        .key("plugin-counter-panel")
        .role("region")
        .label("Plugin counter workspace panel")
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .radius(12.0)
        .fill(palette.theme.bg)
        .border(1.0, palette.theme.card_border)
        .child(
            text("Plugin counter")
                .font(type_::TITLE)
                .color(palette.theme.text),
        )
        .child(
            text("Workspace panel surface for the approved local-plugin slice")
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        )
        .child(
            text(format!("Workspace: {workspace_name}"))
                .key("counter-workspace")
                .font(type_::BODY)
                .color(palette.theme.text)
                .w_full()
                .wrap(),
        )
        .child(
            text(format!("Handled by: {handled_by}"))
                .key("counter-handled-by")
                .font(type_::LABEL)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        )
        .child(action_button(
            "plugin-counter-increment",
            counter_text,
            counter_label,
            counter_enabled,
            palette.accent,
            Color::WHITE,
            |state, _| increment_plugin_counter(state),
        ))
        .child(
            text("Local mock: increment events are recorded in UI state only.")
                .key("counter-mock-note")
                .font(type_::LABEL)
                .color(palette.orange)
                .w_full()
                .wrap(),
        )
}

fn mock_boundary_card(state: &State, palette: Palette) -> El {
    col()
        .key("mock-boundary")
        .role("note")
        .label("Mock integration boundary")
        .w_full()
        .padding(12.0)
        .gap(5.0)
        .radius(12.0)
        .fill(palette.orange.alpha(0.1))
        .border(1.0, palette.orange.alpha(0.5))
        .child(text("Mock integration boundary").font(type_::LABEL).color(palette.theme.text))
        .child(
            text("Recorded actions stay in this UI process; nothing reached a daemon, agent process, or plugin subprocess.")
                .font(type_::BODY)
                .color(palette.theme.text_secondary)
                .w_full()
                .wrap(),
        )
        .child(
            text(format!("Recorded mock actions: {}", state.outgoing_actions.len()))
                .key("mock-action-count")
                .font(type_::LABEL)
                .color(palette.theme.text),
        )
        .child(
            text(format!("Plugin counter events: {}", state.plugin_events.len()))
                .key("plugin-event-count")
                .font(type_::LABEL)
                .color(palette.theme.text),
        )
}
