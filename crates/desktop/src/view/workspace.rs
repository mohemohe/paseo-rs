//! The main pane: the workspace header, the tab rail and the active tab's content (upstream
//! `screens/workspace/workspace-screen.tsx` and `workspace-desktop-tabs-row.tsx`).

use std::collections::HashMap;
use std::f32::consts::FRAC_PI_2;

use rune::{Color, El, Icon, Tx, col, el, icon, row, spacer, text};
use rune_kit::{Kit, Menu, MenuItem};

use super::sidebar::sidebar_toggle;
use super::{Chrome, error_banner, header_actions, icon_button, session};
use crate::composer::{NewWorkspaceForm, WorkspaceIsolation, choose_workspace_isolation};
use crate::icons;
use crate::plugin_view::{PluginPalette, plugin_panel_tab};
use crate::state::{
    ActiveTab, AgentSession, AgentStatus, ComposerDraftKey, ShellMenu, State, Workspace,
    WorkspaceTab, WorkspaceTabSlot, close_workspace_tab, open_new_agent_tab, open_plugin_panel_tab,
    select_agent, select_workspace_tab, set_open_menu,
};
use crate::theme::{Theme, metrics, type_scale};

pub(super) fn main_pane(
    state: &State,
    t: &Theme,
    kit: &Kit,
    chrome: Chrome,
    layer: &mut Vec<El>,
) -> El {
    let mut pane = col()
        .key("main-pane")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(t.surface0)
        .child(header(state, t, kit, chrome, layer));
    let Some(workspace) = state.selected_workspace() else {
        if let Some(error) = &state.visible_error {
            pane.push_child(error_banner(error, t));
        }
        return pane.child(empty_state(
            "empty-session",
            "ワークスペースが選択されていません",
            t,
        ));
    };
    if !matches!(
        state.active_tab,
        ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
    ) {
        pane.push_child(tab_rail(state, workspace, t, kit, layer));
    }
    if let Some(error) = &state.visible_error {
        pane.push_child(error_banner(error, t));
    }
    let content = match &state.active_tab {
        ActiveTab::Agent if state.compose.pending_selection.is_some() => {
            empty_state("pending-agent", CREATING_AGENT, t)
        }
        ActiveTab::Agent => match state.selected_agent() {
            Some(agent) => session::session_content(state, agent, t, chrome, layer),
            None => draft_pane(
                state,
                "empty-session",
                "このワークスペースにはエージェントがありません",
                t,
                chrome,
                layer,
            ),
        },
        ActiveTab::Other(WorkspaceTab::NewWorkspace { .. }) => {
            draft_pane(state, "new-workspace-form", NEW_WORKSPACE, t, chrome, layer)
        }
        ActiveTab::Other(WorkspaceTab::NewAgent { .. }) => draft_pane(
            state,
            "new-agent-title",
            "新しいエージェント",
            t,
            chrome,
            layer,
        ),
        ActiveTab::Other(WorkspaceTab::PluginPanel {
            plugin_id,
            panel_id,
        }) => plugin_panel_tab(state, plugin_id, panel_id, PluginPalette::new(t)),
    };
    pane.child(content)
}

fn empty_state(key: &str, message: &str, t: &Theme) -> El {
    col()
        .key("session-pane")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .child(
            text(message.to_owned())
                .key(key)
                .font(type_scale::BASE)
                .color(t.foreground_muted),
        )
}

/// A draft agent (a "新しいエージェント" tab, or a workspace without agents): an empty
/// conversation over the composer, whose first message creates the agent. While the agent is
/// being created the conversation shows the prompt it was sent with (upstream's draft
/// timeline); otherwise it is empty, as upstream's, and only named for assistive technology.
fn draft_pane(
    state: &State,
    key: &str,
    title: &str,
    t: &Theme,
    chrome: Chrome,
    layer: &mut Vec<El>,
) -> El {
    let draft = state.selected_composer_key();
    let fork = draft
        .as_ref()
        .and_then(|key| state.compose.drafts.get(key)?.fork.as_deref());
    let mut conversation = col()
        .key(key.to_owned())
        .label(title.to_owned())
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_center()
        .justify_end();
    if let Some(key) = &draft
        && let Some(form) = fork.and_then(|fork| fork.new_workspace.as_ref())
    {
        conversation.push_child(workspace_source(
            form,
            key,
            state.compose.creating.contains_key(key),
            t,
        ));
    }
    if let Some(creation) = state
        .selected_composer_key()
        .and_then(|key| state.compose.creating.get(&key))
        .filter(|creation| !creation.prompt.is_empty() || !creation.attachments.is_empty())
    {
        conversation.push_child(session::pending_prompt(state, creation, t));
    }
    if let Some(key) = draft
        && let Some(history) = fork.and_then(|fork| fork.history.as_ref())
    {
        let locked = state.compose.creating.contains_key(&key);
        let title = history
            .title
            .as_value()
            .map_or("Chat history", String::as_str);
        let mut pill = el()
            .key("composer-chat-history-attachment-pill")
            .label(title.to_owned())
            .role("group")
            .hover_group()
            .child(super::composer::file_label(
                title,
                "Previous conversation".to_owned(),
                t.foreground_muted,
                t,
            ));
        if !locked {
            pill.push_child(
                el().key("composer-chat-history-remove")
                    .role("button")
                    .label("Remove chat history attachment")
                    .focusable(true)
                    .pin(Some(-8.0), Some(-8.0), None, None)
                    .size(24.0, 24.0)
                    .center()
                    .radius(12.0)
                    .fill(t.surface2)
                    .border(1.0, t.border)
                    .child(icon(&icons::X, 12.0).color(t.foreground_muted))
                    .group_opacity(0.0, 1.0)
                    .on_press(move |state: &mut State| {
                        crate::composer::remove_chat_history(state, &key)
                    }),
            );
        }
        conversation.push_child(
            row()
                .w_full()
                .max_w(metrics::CONTENT_MAX_WIDTH)
                .px(12.0)
                .pt(8.0)
                .child(pill),
        );
    }
    let pane = col()
        .key("session-pane")
        .role("region")
        .label(title.to_owned())
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .px(16.0)
        .pb(16.0)
        .gap(12.0)
        .items_center()
        .child(conversation)
        .child(super::composer::composer(
            state,
            t,
            chrome.composer_toolbar,
            layer,
        ));
    super::composer::file_drop_zone(pane, state, t)
}

fn workspace_source(
    form: &NewWorkspaceForm,
    key: &ComposerDraftKey,
    locked: bool,
    t: &Theme,
) -> El {
    let project = &form.project;
    let mut fields = col()
        .key("fork-workspace-source")
        .w_full()
        .max_w(metrics::CONTENT_MAX_WIDTH)
        .gap(8.0)
        .pb(16.0)
        .child(
            text(NEW_WORKSPACE)
                .font(type_scale::PAGE_TITLE)
                .color(t.foreground),
        )
        .child(
            text("プロジェクト")
                .font(type_scale::SM_MEDIUM)
                .color(t.foreground_muted),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(icon(&icons::FOLDER, metrics::ICON_MD).color(t.foreground_muted))
                .child(
                    text(project.name.clone())
                        .font(type_scale::BASE_MEDIUM)
                        .color(t.foreground)
                        .shrink()
                        .truncate(),
                )
                .child(
                    text(project.checkout.clone())
                        .font(type_scale::SM)
                        .color(t.foreground_muted)
                        .shrink()
                        .truncate()
                        .help(project.checkout.clone()),
                ),
        );
    if !project.is_git {
        return fields;
    }
    let mut choices = row().role("radiogroup").label("分離方法").gap(8.0);
    for (choice, id, label, glyph) in [
        (
            WorkspaceIsolation::Directory,
            "new-workspace-local",
            "プロジェクトディレクトリ",
            &icons::FOLDER,
        ),
        (
            WorkspaceIsolation::Worktree,
            "new-workspace-worktree",
            "新しいワークツリー",
            &icons::GIT_BRANCH,
        ),
    ] {
        let selected = form.isolation == choice;
        let key = key.clone();
        choices.push_child(
            row()
                .key(id)
                .role("radio")
                .label(label)
                .checked(selected)
                .disabled(locked)
                .focusable(!locked)
                .center_y()
                .gap(6.0)
                .px(10.0)
                .h(32.0)
                .radius(8.0)
                .border(1.0, if selected { t.border_focus } else { t.border })
                .fill(if selected {
                    t.surface_selected
                } else {
                    t.surface1
                })
                .hover_fill(t.surface_hover)
                .child(icon(glyph, metrics::ICON_SM).color(t.foreground_muted))
                .child(text(label).font(type_scale::BASE).color(t.foreground))
                .on_press(move |state: &mut State| choose_workspace_isolation(state, &key, choice)),
        );
    }
    fields.push_child(
        text("分離方法")
            .font(type_scale::SM_MEDIUM)
            .color(t.foreground_muted),
    );
    fields.push_child(choices);
    if form.isolation == WorkspaceIsolation::Worktree
        && let Some(branch) = &project.branch
    {
        fields.push_child(
            text(format!("開始Ref  {branch}"))
                .font(type_scale::SM)
                .color(t.foreground_muted)
                .truncate(),
        );
    }
    fields
}

/// The 36 pt header: workspace name, its project in muted text, and the workspace menu.
fn header(state: &State, t: &Theme, kit: &Kit, chrome: Chrome, layer: &mut Vec<El>) -> El {
    let leading = if state.sidebar_open {
        12.0
    } else {
        chrome.content_start()
    };
    let mut bar = row()
        .key("workspace-header")
        .role("toolbar")
        .label("Workspace header")
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .pl(leading)
        .pr(12.0)
        .gap(8.0)
        .center_y()
        .fill(t.surface0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .window_drag();
    if !state.sidebar_open {
        bar.push_child(sidebar_toggle(state, t));
    }
    if let ActiveTab::Other(tab @ WorkspaceTab::NewWorkspace { .. }) = &state.active_tab {
        let tab = tab.clone();
        return bar.child(spacer()).child(
            icon_button(
                "new-workspace-close",
                &icons::X,
                "閉じる",
                metrics::HEADER_BUTTON,
                metrics::ICON_MD,
                t.foreground_muted,
                t,
            )
            .on_press(move |state: &mut State| close_workspace_tab(state, &tab)),
        );
    }
    if let Some(workspace) = state.selected_workspace() {
        bar.push_child(
            text(workspace.display_title().to_owned())
                .key("workspace-title")
                .font(type_scale::BASE_LIGHT)
                .color(t.foreground)
                .shrink()
                .truncate(),
        );
        let project = workspace.project_name.trim();
        if !project.is_empty() && !project.eq_ignore_ascii_case(workspace.display_title().trim()) {
            bar.push_child(
                text(project.to_owned())
                    .key("workspace-project")
                    .font(type_scale::BASE)
                    .color(t.foreground_muted)
                    .shrink()
                    .truncate(),
            );
        }
        bar.push_child(workspace_menu(state, workspace, t, kit, layer));
        bar.push_child(spacer());
        if let Some(editor) = header_actions::open_in_editor_button(state, t, kit, layer) {
            bar.push_child(editor);
        }
        if let Some(git) = header_actions::git_actions_button(state, workspace, t, kit, layer) {
            bar.push_child(git);
        }
        return bar;
    }
    bar.child(spacer())
}

/// The header's "…" menu. It only lists actions the desktop can perform.
fn workspace_menu(
    state: &State,
    workspace: &Workspace,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let open = state.open_menu == Some(ShellMenu::Workspace);
    let path = workspace.path.clone();
    let trigger = icon_button(
        "workspace-menu-button",
        &icons::ELLIPSIS,
        "ワークスペースアクション",
        metrics::HEADER_BUTTON,
        metrics::ICON_MD,
        t.foreground_extra_muted,
        t,
    )
    .expanded(open)
    .on_press(move |state: &mut State| toggle_menu(state, ShellMenu::Workspace));
    Menu::new("workspace-menu")
        .label("ワークスペースアクション")
        .trigger(trigger)
        .open(open)
        .min_width(220.0)
        .item(
            MenuItem::new("ワークスペースパスをコピー")
                .key("workspace-menu-copy-path")
                .icon(&icons::COPY)
                .on_select_tx(move |state: &mut State, tx: &mut Tx| {
                    tx.copy(path.clone());
                    set_open_menu(state, None);
                }),
        )
        .on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer)
}

fn toggle_menu(state: &mut State, menu: ShellMenu) {
    let next = (state.open_menu != Some(menu)).then_some(menu);
    set_open_menu(state, next);
}

/// Agents, drafts and panels share the same scrolling strip. The "+" menu stays in view.
fn tab_rail(state: &State, workspace: &Workspace, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let mut tabs = row()
        .key("workspace-tab-strip")
        .h_full()
        .gap(4.0)
        .center_y();
    let agents: HashMap<_, _> = workspace
        .agents
        .iter()
        .map(|agent| (&agent.id, agent))
        .collect();
    let pending = state.compose.pending_selection.as_ref().map(|(_, id)| id);
    for slot in state.selected_workspace_tabs() {
        match slot {
            WorkspaceTabSlot::Agent(id) => {
                if let Some(agent) = agents.get(id) {
                    let active = state.active_tab == ActiveTab::Agent
                        && pending.is_none()
                        && *id == state.selected_agent;
                    tabs.push_child(agent_tab(workspace, agent, active, t));
                }
            }
            WorkspaceTabSlot::PendingAgent(id) => {
                tabs.push_child(
                    tab_chip(
                        format!("tab-{id}"),
                        CREATING_AGENT.to_owned(),
                        ChipParts {
                            glyph: &icons::SQUARE_PEN,
                            status: AgentStatus::Streaming,
                            close: None,
                        },
                        pending == Some(id),
                        t,
                    )
                    .focusable(false),
                );
            }
            WorkspaceTabSlot::Other(tab) => {
                let active = matches!(&state.active_tab, ActiveTab::Other(open) if open == tab);
                tabs.push_child(other_tab(state, tab, active, t));
            }
        }
    }
    row()
        .key("workspace-tabs")
        .role("tablist")
        .label("Workspace tabs")
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .px(4.0)
        .gap(4.0)
        .center_y()
        .fill(t.surface0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .window_drag()
        .child(
            row()
                .key("workspace-tab-scroll")
                .h_full()
                .shrink()
                .min_w(0.0)
                .center_y()
                .scroll_x()
                .scroll_edge_fade(16.0)
                .child(tabs),
        )
        .child(new_tab_menu(state, t, kit, layer))
        .child(spacer())
}

pub(super) fn provider_icon(provider: &str) -> &'static Icon {
    if provider.eq_ignore_ascii_case("claude code") || provider.eq_ignore_ascii_case("claude") {
        &icons::ASTERISK
    } else {
        &icons::BOT
    }
}

/// The status a tab announces next to its title (upstream's sidebar status buckets); an idle
/// agent announces none.
fn status_text(status: AgentStatus) -> Option<&'static str> {
    match status {
        AgentStatus::Idle => None,
        AgentStatus::Streaming => Some("実行中"),
        AgentStatus::WaitingForPermission => Some("入力待ち"),
        AgentStatus::Error => Some("失敗"),
    }
}

/// Upstream `StatusIcon`'s corner mark on a 14 pt tab glyph: a running ring, the amber
/// needs-input alert, or the red failed dot, each knocked out of the chip's surface.
fn status_mark(key: &str, status: AgentStatus, backdrop: Color, t: &Theme) -> Option<El> {
    let mark = match status {
        AgentStatus::Idle => return None,
        AgentStatus::Streaming => el()
            .pin(None, None, Some(-5.0), Some(-5.0))
            .size(14.0, 14.0)
            .center()
            .radius(7.0)
            .fill(backdrop)
            .child(
                el().size(12.0, 12.0)
                    .center()
                    .radius(6.0)
                    .border(1.5, t.status_dot_running.alpha(0.3))
                    .child(el().size(6.0, 6.0).radius(3.0).fill(t.status_dot_running)),
            ),
        AgentStatus::WaitingForPermission => el()
            .pin(None, None, Some(-3.0), Some(-3.0))
            .size(12.0, 12.0)
            .center()
            .radius(6.0)
            .fill(t.status_dot_warning)
            .child(icon(&icons::CIRCLE_ALERT, 12.0).color(backdrop)),
        AgentStatus::Error => el()
            .pin(None, None, Some(-2.0), Some(-2.0))
            .size(8.0, 8.0)
            .radius(4.0)
            .fill(t.status_dot_danger)
            .border(1.0, backdrop),
    };
    Some(mark.key(format!("{key}-status")))
}

/// What a tab chip shows besides its title.
struct ChipParts {
    glyph: &'static Icon,
    status: AgentStatus,
    /// The tab the close control closes, and the control's label, for tabs that can be closed.
    close: Option<(WorkspaceTab, String)>,
}

/// A 28 pt tab chip: 14 pt glyph (with the agent's status mark), truncated title,
/// `surfaceSelected` while active. A closable chip shows its close control only while hovered
/// or focused, over a fade at its trailing edge, so the title keeps the chip's whole width.
fn tab_chip(key: String, label: String, parts: ChipParts, active: bool, t: &Theme) -> El {
    let ink = if active {
        t.foreground
    } else {
        t.foreground_muted
    };
    let accessible = match status_text(parts.status) {
        Some(status) => format!("{label}, {status}"),
        None => label.clone(),
    };
    let rest = if active {
        t.surface_selected
    } else {
        t.surface0
    };
    let mut glyph = el()
        .size(metrics::ICON_SM, metrics::ICON_SM)
        .center()
        .child(icon(parts.glyph, metrics::ICON_SM).color(ink));
    if let Some(mark) = status_mark(&key, parts.status, rest, t) {
        glyph.push_child(mark);
    }
    let mut chip = row()
        .key(key.clone())
        .role("tab")
        .label(accessible)
        .checked(active)
        .focusable(true)
        .h(metrics::TAB_HEIGHT)
        .min_w(metrics::TAB_MIN_WIDTH)
        .max_w(metrics::TAB_MAX_WIDTH)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .radius(6.0)
        .fill(if active {
            t.surface_selected
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if active {
            t.surface_selected
        } else {
            t.surface_hover
        })
        .child(glyph)
        .child(
            text(label)
                .font(type_scale::BASE)
                .color(ink)
                .shrink()
                .truncate(),
        );
    if let Some((tab, close_label)) = parts.close {
        // The chip's fill under the pointer: what the fade blends the title into.
        let backdrop = if active {
            t.surface_selected
        } else {
            t.surface_hover
        };
        chip = chip.hover_group().child(
            el().key(format!("{key}-close-overlay"))
                .pin(None, Some(0.0), Some(0.0), Some(0.0))
                .w(48.0)
                .radius(6.0)
                .linear_gradient(
                    FRAC_PI_2,
                    [
                        (0.0, backdrop.alpha(0.0)),
                        (0.55, backdrop),
                        (1.0, backdrop),
                    ],
                )
                .group_opacity(0.0, 1.0)
                .child(
                    el().key(format!("{key}-close"))
                        .role("button")
                        .label(close_label)
                        .focusable(true)
                        .pin(None, Some(5.0), Some(4.0), None)
                        .size(18.0, 18.0)
                        .center()
                        .radius(4.0)
                        .hover_fill(t.interaction_highlight)
                        .child(icon(&icons::X, metrics::ICON_XS).color(t.foreground_muted))
                        .on_press(move |state: &mut State| close_workspace_tab(state, &tab)),
                ),
        );
    }
    chip
}

/// An agent's tab. Closing an agent tab archives the agent upstream, which the desktop cannot
/// do yet, so agent tabs have no close control.
fn agent_tab(workspace: &Workspace, agent: &AgentSession, active: bool, t: &Theme) -> El {
    let workspace_id = workspace.id.clone();
    let agent_id = agent.id.clone();
    let help = match status_text(agent.status) {
        Some(status) => format!("{} · {} · {status}", agent.provider, agent.title),
        None => format!("{} · {}", agent.provider, agent.title),
    };
    tab_chip(
        format!("tab-{}", agent.id),
        agent.title.clone(),
        ChipParts {
            glyph: provider_icon(&agent.provider),
            status: agent.status,
            close: None,
        },
        active,
        t,
    )
    .help(help)
    .on_press(move |state: &mut State| select_agent(state, &workspace_id, &agent_id))
}

/// Upstream ja `panels.draft.newAgent` and `panels.draft.creatingAgent`.
const NEW_AGENT: &str = "新しいエージェント";
const NEW_WORKSPACE: &str = "新しいワークスペース";
const CREATING_AGENT: &str = "エージェントを作成中";

fn other_tab(state: &State, tab: &WorkspaceTab, active: bool, t: &Theme) -> El {
    let mut status = AgentStatus::Idle;
    let mut help = None;
    let (title, glyph) = match tab {
        WorkspaceTab::NewAgent { id } | WorkspaceTab::NewWorkspace { id } => {
            // Upstream `buildDraftPanelDescriptor`: while its agent is being created the draft
            // is titled with its prompt and shows as running.
            let key = ComposerDraftKey::draft_tab(&state.selected_workspace, *id);
            let title = match state.compose.creating.get(&key) {
                Some(creation) => {
                    status = AgentStatus::Streaming;
                    // A chip holds one line: the prompt's first.
                    let prompt = creation.prompt.trim().lines().next().unwrap_or_default();
                    let title = if prompt.is_empty() { NEW_AGENT } else { prompt };
                    help = Some(format!("{title} · {CREATING_AGENT}"));
                    title.to_owned()
                }
                None if matches!(tab, WorkspaceTab::NewWorkspace { .. }) => {
                    NEW_WORKSPACE.to_owned()
                }
                None => NEW_AGENT.to_owned(),
            };
            (title, &icons::SQUARE_PEN)
        }
        WorkspaceTab::PluginPanel {
            plugin_id,
            panel_id,
        } => (
            state.plugin_panel_title(plugin_id, panel_id),
            &icons::BLOCKS,
        ),
    };
    let select = tab.clone();
    tab_chip(
        tab.key(),
        title.clone(),
        ChipParts {
            glyph,
            status,
            close: Some((tab.clone(), format!("{title}を閉じる"))),
        },
        active,
        t,
    )
    .help(help.unwrap_or(title))
    .on_press(move |state: &mut State| select_workspace_tab(state, &select))
}

/// The "+" button after the last tab and its new-tab menu: a draft agent tab, then the plugin
/// workspace panels available for this workspace.
fn new_tab_menu(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let open = state.open_menu == Some(ShellMenu::NewTab);
    let trigger = icon_button(
        "new-tab-button",
        &icons::PLUS,
        "新しいタブ",
        metrics::TAB_HEIGHT,
        metrics::ICON_SM,
        t.foreground_extra_muted,
        t,
    )
    .expanded(open)
    .on_press(move |state: &mut State| toggle_menu(state, ShellMenu::NewTab));
    let mut menu = Menu::new("new-tab-menu")
        .label("新しいタブ")
        .trigger(trigger)
        .open(open)
        .min_width(200.0)
        .item(
            MenuItem::new("エージェント")
                .key("new-tab-agent")
                .icon(&icons::SQUARE_PEN)
                .on_select(open_new_agent_tab),
        );
    // Upstream lists plugin panels in the same unlabelled group as the agent item.
    let panels = state.available_plugin_panels();
    if !panels.is_empty() {
        for panel in panels {
            let plugin_id = panel.plugin_id.clone();
            let panel_id = panel.panel_id.clone();
            menu = menu.item(
                MenuItem::new(panel.title.clone())
                    .key(format!(
                        "new-tab-plugin-{}-{}",
                        panel.plugin_id, panel.panel_id
                    ))
                    .icon(&icons::BLOCKS)
                    .on_select(move |state: &mut State| {
                        open_plugin_panel_tab(state, &plugin_id, &panel_id)
                    }),
            );
        }
    }
    menu.on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer)
}
