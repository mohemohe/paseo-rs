//! Workspace header, split groups, tab rails and selected content (upstream
//! `screens/workspace/workspace-screen.tsx` and `workspace-desktop-tabs-row.tsx`).

#[path = "file_tab.rs"]
mod file_tab;

use std::collections::HashMap;
use std::f32::consts::FRAC_PI_2;

use crate::agent_chat::Place;
use crate::composer;
use rune::{Color, El, Icon, Tx, col, el, icon, row, spacer, text};
use rune_kit::{Kit, Menu, MenuEntry, MenuItem, Placement, TextInput};

use super::sidebar::{connection_status, sidebar_toggle};
use super::{
    Chrome, ScrollBarExt, error_banner, header_actions, icon_button, pane_key, plugin_controls,
    session, with_tab_wheel_scroll,
};
use crate::composer::{NewWorkspaceForm, WorkspaceIsolation, choose_workspace_isolation};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::import_session::{self, ImportSessionSource};
use crate::plugin_view::{PluginPalette, plugin_panel_tab};
use crate::state::{
    ActiveTab, AgentSession, AgentStatus, ComposerDraftKey, Pane, ShellMenu, SplitDirection,
    SplitNode, State, Workspace, WorkspaceTab, WorkspaceTabSlot, open_new_agent_tab,
    open_plugin_panel_tab, select_agent, select_workspace_tab, set_open_menu,
};
use crate::theme::{Theme, metrics, type_scale};

pub(super) fn main_pane(
    state: &State,
    t: &Theme,
    kit: &Kit,
    chrome: Chrome,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let mut pane = col()
        .key("main-pane")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(t.surface0);
    let split = state
        .selected_workspace_layout()
        .filter(|l| matches!(l.root, SplitNode::Group { .. }));
    let show_tabs = split.is_some()
        || state.selected_workspace().is_some()
            && !matches!(
                state.active_tab,
                ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
            );
    if !state.focus_mode() {
        pane.push_child(header(state, t, kit, chrome, layer));
    } else if !show_tabs {
        pane.push_child(focus_bar(t, lang, chrome));
    }
    let Some(workspace) = state.selected_workspace() else {
        if let Some(banner) = error_banner(state, t) {
            pane.push_child(banner);
        }
        if state.standalone_form() {
            return pane.child(draft_pane(
                state,
                None,
                "new-workspace-form",
                tr(lang, NEW_WORKSPACE),
                t,
                chrome,
                layer,
            ));
        }
        return pane.child(empty_state(
            None,
            "empty-session",
            tr(lang, "ワークスペースが選択されていません"),
            t,
        ));
    };
    let overlay = chrome.window_width < 600.0;
    state.narrow_window.set(Some(overlay));
    if show_tabs
        && state.explorer_open
        && overlay
        && let Some(target) = state.explorer_sheet()
    {
        let body = match target {
            WorkspaceTab::File { path } => file_tab::panel(state, path, t, kit, None),
            WorkspaceTab::WorkingDiff => super::diff::panel(state, t, kit, layer),
            _ => unreachable!(),
        };
        let close = icon_button(
            "explorer-sheet-close",
            &icons::X,
            tr(lang, "閉じる"),
            metrics::HEADER_BUTTON,
            metrics::ICON_MD,
            t.foreground_muted,
            t,
        )
        .on_press(State::close_explorer_sheet);
        return pane.child(
            col()
                .grow(1.)
                .min_h(0.)
                .w_full()
                .child(super::explorer::panel(state, t, kit, layer, None).inert())
                .child(
                    col()
                        .key("explorer-sheet")
                        .role("dialog")
                        .absolute(0., 0.)
                        .w_full()
                        .h_full()
                        .fill(t.surface0)
                        .child(row().w_full().px(8.).child(spacer()).child(close))
                        .child(body),
                ),
        );
    }
    let view = WorkspaceView {
        state,
        t,
        kit,
        chrome,
        workspace,
    };
    let content = if let Some(layout) = split {
        if let Some(leaf) = state.maximized_pane() {
            view.node(leaf, layout.focused_pane_id, layer)
                .w_full()
                .grow(1.)
        } else {
            view.node(&layout.root, layout.focused_pane_id, layer)
        }
    } else {
        // Preserve the original hierarchy, including the full-width rail above the explorer.
        if show_tabs {
            pane.push_child(view.tab_rail(None, true, layer));
        } else {
            crate::tab_menu::dialogs(state, t, kit, layer);
        }
        if let Some(banner) = error_banner(state, t) {
            pane.push_child(banner);
        }
        state.chats.place.set(Place::Tab(None));
        let content = view.content(None, true, layer);
        state.chats.place.set(Place::Aside);
        content
    };
    if show_tabs && state.explorer_open {
        let available = (!overlay).then(|| {
            let sidebar = if state.sidebar_visible_at(chrome.window_width) {
                state.visible_sidebar_width()
            } else {
                0.
            };
            chrome.window_width - sidebar
        });
        let content = if overlay { content.inert() } else { content };
        return pane.child(
            row()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(
                    col()
                        .key("workspace-content")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .h_full()
                        .child(content),
                )
                .child(super::explorer::panel(state, t, kit, layer, available)),
        );
    }
    pane.child(content)
}

struct WorkspaceView<'a> {
    state: &'a State,
    t: &'a Theme,
    kit: &'a Kit,
    chrome: Chrome,
    workspace: &'a Workspace,
}

impl WorkspaceView<'_> {
    fn node(&self, node: &SplitNode, focus: u64, layer: &mut Vec<El>) -> El {
        match node {
            SplitNode::Pane(pane) => {
                let id = pane.id;
                let focused = id == focus;
                let mut leaf = col()
                    .key(format!("pane-{id}"))
                    .min_w(0.)
                    .min_h(0.)
                    .clip_rounded(0.);
                if !focused {
                    // Rune's passive observer runs before child controls, including right-clicks.
                    // An inactive composer toolbar focuses its pane on the button's click instead,
                    // so the pressed control keeps its key across the focus swap until release.
                    leaf = leaf.on_any_press(move |s: &mut State, _, p, _| {
                        if !(0.0..p.w).contains(&p.x) || !(0.0..p.h).contains(&p.y) {
                            return;
                        }
                        if s.compose.pane_toolbar_press.take() == Some(id) {
                            return;
                        }
                        s.focus_pane(id);
                    });
                    // Tab into this pane's composer from outside focuses the pane too. Focus
                    // rescued within the pane (a decided button handing focus on) stays put.
                    if let Some(owner) = pane_composer_owner(&self.workspace.id, pane) {
                        let input_key = self.state.composer_input_key(&owner);
                        leaf = leaf.on_focus_within_change(move |state: &mut State, within, tx| {
                            if within && tx.focus_within(&input_key) {
                                state.focus_composer_owner(&owner);
                            }
                        });
                    }
                }
                leaf.push_child(self.tab_rail(Some(pane), focused, layer));
                if focused && let Some(banner) = error_banner(self.state, self.t) {
                    leaf.push_child(banner);
                }
                let place = &self.state.chats.place;
                place.set(Place::Tab(Some(id)));
                let content = self.content(Some(pane), focused, layer);
                place.set(Place::Aside);
                leaf.child(content)
            }
            SplitNode::Group {
                id,
                direction,
                children,
                sizes,
            } => {
                let horizontal = *direction == SplitDirection::Horizontal;
                let key = format!("split-group-{id}");
                let extent = rune::memo::layout(&key).map_or(0., |rect| {
                    (if horizontal { rect[2] } else { rect[3] })
                        - DIVIDER * (sizes.len() - 1) as f32
                });
                let mut group = if horizontal { row() } else { col() }
                    .key(key)
                    .w_full()
                    .h_full()
                    .min_w(0.)
                    .min_h(0.)
                    .grow(1.)
                    .items_stretch();
                for (i, (child, size)) in children.iter().zip(sizes).enumerate() {
                    if i > 0 {
                        group.push_child(divider(
                            self.state.settings.lang(),
                            *id,
                            i - 1,
                            horizontal,
                            sizes,
                            extent,
                            self.t,
                        ));
                    }
                    group.push_child(self.node(child, focus, layer).grow(*size as f32));
                }
                group
            }
        }
    }

    fn content(&self, pane: Option<&Pane>, focused: bool, layer: &mut Vec<El>) -> El {
        let Self {
            state,
            t,
            kit,
            chrome,
            workspace,
        } = *self;
        let lang = state.settings.lang();
        let id = pane.map(|p| p.id);
        let selected = pane.and_then(|p| p.selected.as_ref());
        let other = if focused {
            match &state.active_tab {
                ActiveTab::Agent if state.compose.pending_selection.is_some() => {
                    return empty_state(id, "pending-agent", tr(lang, CREATING_AGENT), t);
                }
                ActiveTab::Agent => {
                    return match state.selected_agent() {
                        Some(agent) => {
                            // A plugin's chat beside the pane may own the composer.
                            let owner = ComposerDraftKey::new(&workspace.id, &agent.id);
                            let access = match state.chat_composer_key() {
                                Some(_) => session::SessionAccess::Unfocused { composer: &owner },
                                None => session::SessionAccess::Focused,
                            };
                            session::session_content(state, agent, t, chrome, layer, access, id)
                        }
                        None => draft_pane(
                            state,
                            id,
                            "empty-session",
                            tr(lang, "このワークスペースにはエージェントがありません"),
                            t,
                            chrome,
                            layer,
                        ),
                    };
                }
                ActiveTab::Other(tab) => tab,
            }
        } else {
            match selected {
                Some(WorkspaceTabSlot::Agent(agent_id)) => {
                    if let Some(agent) = workspace.agents.iter().find(|a| a.id == *agent_id) {
                        let composer = ComposerDraftKey::new(&workspace.id, &agent.id);
                        return session::session_content(
                            state,
                            agent,
                            t,
                            chrome,
                            layer,
                            session::SessionAccess::Unfocused {
                                composer: &composer,
                            },
                            id,
                        );
                    }
                    return empty_state(id, "pending-agent", tr(lang, CREATING_AGENT), t);
                }
                Some(WorkspaceTabSlot::PendingAgent(_)) => {
                    return empty_state(id, "pending-agent", tr(lang, CREATING_AGENT), t);
                }
                Some(WorkspaceTabSlot::Other(tab)) => tab,
                None => return empty_state(id, "empty-session", tr(lang, NEW_AGENT), t),
            }
        };
        match other {
            WorkspaceTab::ArchivedAgent { agent_id } => {
                let agent = &state.history_controls.archived_tabs[agent_id].session;
                // Archived panes stay passive: no composer, permissions or turn actions.
                session::session_content(
                    state,
                    agent,
                    t,
                    chrome,
                    layer,
                    session::SessionAccess::ReadOnly,
                    id,
                )
                .child(
                    text(tr(lang, "このエージェントはアーカイブされています"))
                        .key(pane_key(id, "archived-agent-indicator"))
                        .color(t.foreground_muted),
                )
            }
            WorkspaceTab::ProviderSubagent { parent, id: child } => {
                // Its history stays readable once the parent is archived.
                let archived;
                let agent = match workspace.agents.iter().find(|agent| agent.id == *parent) {
                    Some(agent) => agent,
                    None => {
                        archived = AgentSession {
                            id: parent.clone(),
                            ..Default::default()
                        };
                        &archived
                    }
                };
                match state.child_timeline(parent, child) {
                    Some(timeline) => session::session_content(
                        state,
                        agent,
                        t,
                        chrome,
                        layer,
                        session::SessionAccess::Child { timeline },
                        id,
                    ),
                    None => empty_state(
                        id,
                        "subagent-pane-empty",
                        tr(lang, "サブエージェントの履歴を表示できません"),
                        t,
                    ),
                }
            }
            WorkspaceTab::NewWorkspace { .. } if focused => draft_pane(
                state,
                id,
                "new-workspace-form",
                tr(lang, NEW_WORKSPACE),
                t,
                chrome,
                layer,
            ),
            WorkspaceTab::NewAgent { .. } if focused => draft_pane(
                state,
                id,
                "new-agent-title",
                tr(lang, NEW_AGENT),
                t,
                chrome,
                layer,
            ),
            WorkspaceTab::NewWorkspace { id: tab_id } => {
                let owner = ComposerDraftKey::draft_tab(&workspace.id, *tab_id);
                draft_pane_for(
                    state,
                    id,
                    Some(&owner),
                    false,
                    "new-workspace-form",
                    tr(lang, NEW_WORKSPACE),
                    true,
                    t,
                    chrome,
                    layer,
                )
            }
            WorkspaceTab::NewAgent { id: tab_id } => {
                let owner = ComposerDraftKey::draft_tab(&workspace.id, *tab_id);
                draft_pane_for(
                    state,
                    id,
                    Some(&owner),
                    false,
                    "new-agent-title",
                    tr(lang, NEW_AGENT),
                    false,
                    t,
                    chrome,
                    layer,
                )
            }
            WorkspaceTab::Setup => {
                super::setup::panel(state, t).key(pane_key(id, "workspace-setup-panel"))
            }
            WorkspaceTab::WorkingDiff => super::diff::panel(state, t, kit, layer),
            WorkspaceTab::PullRequest => super::pull_request::tab(state, t),
            WorkspaceTab::File { path } => file_tab::panel(state, path, t, kit, id),
            WorkspaceTab::Browser { browser_id } => {
                browser_tab(state, browser_id, t, kit, id, layer)
            }
            WorkspaceTab::Terminal { terminal_id } => super::terminal::panel(state, terminal_id, t),
            WorkspaceTab::PluginPanel {
                plugin_id,
                panel_id,
                agent_id,
            } => plugin_panel_tab(
                state,
                plugin_id,
                panel_id,
                agent_id.as_deref(),
                PluginPalette::new(t),
                id,
            ),
        }
    }
}

const DIVIDER: f32 = 5.0;

fn divider(
    lang: Lang,
    group: u64,
    index: usize,
    horizontal: bool,
    sizes: &[f64],
    extent: f32,
    t: &Theme,
) -> El {
    let (handle, line) = if horizontal {
        (
            el().w(DIVIDER).h_full().cursor(rune::Cursor::ResizeEw),
            el().w(1.).h_full(),
        )
    } else {
        (
            el().h(DIVIDER).w_full().cursor(rune::Cursor::ResizeNs),
            el().h(1.).w_full(),
        )
    };
    let sizes = sizes.to_vec();
    handle
        .key(format!("split-divider-{group}-{index}"))
        .role("separator")
        .label(tr(lang, "ペインのサイズを変更"))
        .hit()
        .center()
        .hover_fill(t.interaction_highlight)
        .child(line.fill(t.border))
        .claims_drag_axis(horizontal)
        .on_drag(move |s: &mut State, drag, _| {
            if drag.phase == rune::Phase::Down {
                drag.data = sizes[index] as f32;
                return;
            }
            if extent <= 0. {
                return;
            }
            let delta = if drag.cancelled() {
                0.
            } else if horizontal {
                drag.dx
            } else {
                drag.dy
            };
            let pair = sizes[index] + sizes[index + 1];
            let min = 0.05_f64.min(0.5 / sizes.len() as f64).min(pair / 2.);
            let left = f64::from(drag.data + delta / extent).clamp(min, pair - min);
            let mut next = sizes.clone();
            next[index] = left;
            next[index + 1] = pair - left;
            s.resize_split(group, &next);
        })
}

fn browser_profile_picker(
    state: &State,
    browser_id: &str,
    t: &Theme,
    kit: &Kit,
    id: Option<u64>,
    layer: &mut Vec<El>,
) -> El {
    let browser = &state.browsers[browser_id];
    let lang = state.settings.lang();
    let title = tr(lang, "プロファイル");
    let target = browser_id.to_owned();
    let open = browser.profile_input.is_some();
    let label = if browser.profile.len() > 12 {
        format!("{}…", &browser.profile[..11])
    } else {
        browser.profile.clone()
    };
    let trigger = super::action_button(
        pane_key(id, "browser-profile"),
        label,
        format!("{title} {}", browser.profile),
        true,
        t.surface2,
        t.foreground,
        move |state, _| {
            if let Some(b) = state.browsers.get_mut(&target) {
                b.profile_input = (!open).then(|| rune::TextEdit::new(""));
            }
        },
    )
    .expanded(open)
    .hover_fill(t.surface3);
    let close = browser_id.to_owned();
    let mut panel = rune_kit::Popover::new(pane_key(id, "browser-profile-picker"))
        .trigger(trigger)
        .title(title)
        .open(open)
        .placement(Placement::BottomEnd)
        .width(340.)
        .on_close(move |state: &mut State| {
            if let Some(b) = state.browsers.get_mut(&close) {
                b.profile_input = None;
            }
        });
    if let Some(input) = &browser.profile_input {
        let edit = browser_id.to_owned();
        let submit = edit.clone();
        let hint = tr(lang, "新しいプロファイル");
        let field = TextInput::new(input)
            .label(hint)
            .placeholder(hint)
            .width(None)
            .on_edit(move |state: &mut State| {
                state
                    .browsers
                    .get_mut(&edit)
                    .unwrap()
                    .profile_input
                    .get_or_insert_with(|| rune::TextEdit::new(""))
            })
            .on_submit(move |state: &mut State, tx| {
                if let Some(slug) = state
                    .browsers
                    .get(&submit)
                    .and_then(|b| b.profile_input.as_ref())
                    .map(|input| input.text.clone())
                    && crate::browser::normalize_profile(&slug) == slug
                {
                    state.set_browser_profile(&submit, &slug);
                    tx.blur();
                }
            })
            .build(kit)
            .key(pane_key(id, "browser-profile-input"))
            .w_full();
        let mut profiles: std::collections::BTreeSet<_> = state
            .browsers
            .values()
            .map(|b| b.profile.as_str())
            .collect();
        profiles.remove(crate::browser::DEFAULT_PROFILE);
        let mut list = col()
            .w_full()
            .max_h(240.)
            .scroll(rune::ScrollSpec::default());
        for slug in std::iter::once(crate::browser::DEFAULT_PROFILE).chain(profiles) {
            let target = browser_id.to_owned();
            let value = slug.to_owned();
            let selected = browser.profile == slug;
            list.push_child(
                el().key(pane_key(id, &format!("browser-profile-option-{slug}")))
                    .role("button")
                    .focusable(true)
                    .label(value.clone())
                    .w_full()
                    .px(8.)
                    .py(6.)
                    .radius(6.)
                    .hover_fill(t.surface2)
                    .child(
                        text(value.clone())
                            .font(type_scale::sm())
                            .color(if selected { t.accent } else { t.foreground }),
                    )
                    .on_press(move |state: &mut State| state.set_browser_profile(&target, &value)),
            );
        }
        panel = panel.child(
            col()
                .gap(6.)
                .w_full()
                .child(field)
                .child(list.with_scroll_bar(t)),
        );
    }
    panel.build(kit, layer)
}

fn browser_tab(
    state: &State,
    browser_id: &str,
    t: &Theme,
    kit: &Kit,
    id: Option<u64>,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let Some(browser) = state.browsers.get(browser_id) else {
        return empty_state(
            id,
            "browser-unavailable",
            tr(lang, "ブラウザタブを復元できませんでした"),
            t,
        );
    };
    let edit = browser_id.to_owned();
    let submit = edit.clone();
    let launch = edit.clone();
    let input = TextInput::new(&browser.address)
        .label(tr(lang, "ブラウザURL"))
        .placeholder(tr(lang, "URLを入力"))
        .width(None)
        .text_style(type_scale::base())
        .on_edit(move |s: &mut State| &mut s.browsers.entry(edit.clone()).or_default().address)
        .on_submit(move |s: &mut State, tx| {
            s.commit_browser_address(&submit);
            tx.blur();
        })
        .build(kit)
        .key(pane_key(id, &format!("browser-address-{browser_id}")))
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    let enabled = !browser.url.is_empty();
    let control = |key: &str, glyph: &'static Icon, label: &str, action: fn(&mut State, &str)| {
        let button = icon_button(
            pane_key(id, key),
            glyph,
            label,
            metrics::HEADER_BUTTON,
            metrics::ICON_MD,
            t.foreground,
            t,
        );
        if enabled {
            let target = browser_id.to_owned();
            button.on_press(move |s: &mut State| action(s, &target))
        } else {
            button.disabled(true).focusable(false).opacity(0.45)
        }
    };
    let back = control(
        "browser-back",
        &icons::ARROW_LEFT,
        tr(lang, "戻る"),
        State::browser_back,
    );
    let forward = control(
        "browser-forward",
        &icons::ARROW_LEFT,
        tr(lang, "進む"),
        State::browser_forward,
    )
    .rotate(std::f32::consts::PI);
    let reload = if browser.loading {
        control(
            "browser-reload",
            &icons::LOADER_CIRCLE,
            tr(lang, "再読み込み中…"),
            State::browser_reload,
        )
        .sequence(rune::Sequence::new(RING_TURN).repeating().fps(30.0))
    } else {
        control(
            "browser-reload",
            &icons::ROTATE_CW,
            tr(lang, "再読み込み"),
            State::browser_reload,
        )
    };
    let open = tr(lang, "システムブラウザで開く");
    let mut toolbar = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(back)
        .child(forward)
        .child(reload)
        .child(input);
    if crate::browser::available_profile(
        &browser.profile,
        crate::browser_webview::named_profiles_supported(),
    )
    .is_some()
    {
        toolbar.push_child(browser_profile_picker(state, browser_id, t, kit, id, layer));
    }
    toolbar.push_child(super::action_button(
        pane_key(id, "browser-open"),
        open,
        open,
        enabled,
        t.accent,
        t.accent_foreground,
        move |s, _| s.launch_browser(&launch),
    ));
    let mut pane = col()
        .key(pane_key(id, "browser-tab"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(16.0)
        .py(16.0)
        .gap(8.0)
        .child(toolbar);
    if let Some(error) = &browser.error {
        pane.push_child(
            text(error.clone())
                .key(pane_key(id, "browser-address-error"))
                .role("alert")
                .font(type_scale::sm())
                .color(t.destructive),
        );
    }
    if let Some(error) = &browser.webview_error {
        pane.push_child(
            text(trf(lang, "ページを表示できませんでした: {0}", &[error]))
                .key(pane_key(id, "browser-webview-error"))
                .role("alert")
                .font(type_scale::sm())
                .color(t.destructive),
        );
    }
    if state.browser_webview_available {
        return pane.child(
            el().key(pane_key(id, &format!("browser-viewport-{browser_id}")))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .fill(t.surface0),
        );
    }
    // While editing, keep the button's actual destination visible.
    if !browser.url.is_empty() && browser.address.text != browser.url {
        pane.push_child(
            text(trf(lang, "開くURL: {0}", &[&browser.url]))
                .font(type_scale::sm())
                .color(t.foreground)
                .truncate(),
        );
    }
    pane.child(
        text(tr(
            lang,
            "EnterでURLを確定します。このビルドではアプリ内でのページ表示に対応していません。",
        ))
        .font(type_scale::sm())
        .color(t.foreground_muted),
    )
}

/// The composer owner a split pane's selected tab shows, matching `State`'s pane lookup.
fn pane_composer_owner(workspace_id: &str, pane: &Pane) -> Option<ComposerDraftKey> {
    match &pane.selected {
        Some(WorkspaceTabSlot::Agent(agent_id)) => {
            Some(ComposerDraftKey::new(workspace_id, agent_id))
        }
        Some(WorkspaceTabSlot::Other(
            WorkspaceTab::NewAgent { id } | WorkspaceTab::NewWorkspace { id },
        )) => Some(ComposerDraftKey::draft_tab(workspace_id, *id)),
        None if pane.slots.is_empty() => Some(ComposerDraftKey::empty_workspace(workspace_id)),
        _ => None,
    }
}

fn empty_state(id: Option<u64>, key: &str, message: &str, t: &Theme) -> El {
    col()
        .key(pane_key(id, "session-pane"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .child(
            text(message.to_owned())
                .key(pane_key(id, key))
                .font(type_scale::base())
                .color(t.foreground_muted),
        )
}

/// A draft agent (a "新しいエージェント" tab, or a workspace without agents): an empty
/// conversation over the composer, whose first message creates the agent. While the agent is
/// being created the conversation shows the prompt it was sent with (upstream's draft
/// timeline); otherwise it is empty, as upstream's, and only named for assistive technology.
fn draft_pane(
    state: &State,
    id: Option<u64>,
    key: &str,
    title: &str,
    t: &Theme,
    chrome: Chrome,
    layer: &mut Vec<El>,
) -> El {
    let owner = state.workspace_composer_key();
    let new_workspace = matches!(
        state.active_tab,
        ActiveTab::Other(WorkspaceTab::NewWorkspace { .. })
    );
    draft_pane_for(
        state,
        id,
        owner.as_ref(),
        // A plugin's chat beside the pane may own the composer.
        state.chat_composer_key().is_none(),
        key,
        title,
        new_workspace,
        t,
        chrome,
        layer,
    )
}

/// A draft pane's conversation and composer. `live` is false for a split pane's unfocused
/// draft tab, which draws its own `owner`'s TextArea in the same layout and keys.
#[allow(clippy::too_many_arguments)]
fn draft_pane_for(
    state: &State,
    id: Option<u64>,
    owner: Option<&ComposerDraftKey>,
    live: bool,
    key: &str,
    title: &str,
    new_workspace: bool,
    t: &Theme,
    chrome: Chrome,
    layer: &mut Vec<El>,
) -> El {
    if !live
        && let Some(owner) = owner
        && let Some(editor) =
            super::composer::inactive_fullscreen_editor(state, owner, id, t, chrome)
    {
        return editor;
    }
    let draft = owner.cloned();
    let fork = draft
        .as_ref()
        .and_then(|key| state.compose.drafts.get(key)?.fork.as_deref());
    let mut conversation = col()
        .key(pane_key(id, key))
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
            state,
            layer,
            form,
            key,
            state.compose.creating.contains_key(key),
            t,
        ));
    }
    if let Some(creation) = draft
        .as_ref()
        .and_then(|key| state.compose.creating.get(key))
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
        conversation.push_child(super::content_width(row()).px(12.0).pt(8.0).child(pill));
    }
    let composer = match (owner, live) {
        (Some(_), true) => super::composer::composer(state, t, chrome, layer, id),
        (Some(owner), false) => {
            super::composer::inactive_composer(state, owner, id, t, chrome, layer)
        }
        _ => el(),
    };
    let mut pane = col()
        .key(pane_key(id, "session-pane"))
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
        .child(composer);
    if new_workspace {
        pane.push_child(
            super::content_width(row()).child(
                row()
                    .key("new-workspace-import-session")
                    .role("button")
                    .label(import_session::TITLE)
                    .focusable(true)
                    .h(32.0)
                    .px(12.0)
                    .gap(6.0)
                    .center_y()
                    .radius(16.0)
                    .border(1.0, t.border_accent)
                    .hover_group()
                    .hover_fill(t.interaction_highlight)
                    .child(
                        icon(&icons::DOWNLOAD, metrics::ICON_SM)
                            .color(t.foreground_muted)
                            .group_color(t.foreground),
                    )
                    .child(
                        text(import_session::TITLE)
                            .font(type_scale::base())
                            .color(t.foreground_muted)
                            .group_color(t.foreground),
                    )
                    .on_press(|state: &mut State| {
                        state.open_import_session(ImportSessionSource::NewWorkspace)
                    }),
            ),
        );
    }
    if live {
        super::composer::file_drop_zone(pane, state, t)
    } else if let Some(owner) = owner {
        super::composer::file_drop_zone_for_owner(pane, state, owner.clone(), id, t)
    } else {
        pane
    }
}

fn workspace_source(
    state: &State,
    layer: &mut Vec<El>,
    form: &NewWorkspaceForm,
    key: &ComposerDraftKey,
    locked: bool,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let project = &form.project;
    let mut fields = super::content_width(col().key("fork-workspace-source"))
        .gap(8.0)
        .pb(16.0)
        .child(
            text(tr(lang, NEW_WORKSPACE))
                .font(type_scale::page_title())
                .color(t.foreground),
        )
        .child(
            text(tr(lang, "プロジェクト"))
                .font(type_scale::sm_medium())
                .color(t.foreground_muted),
        )
        .child(project_picker(state, form, key, locked, t, layer));
    if !project.is_git {
        return with_plugin_fields(fields, state, locked, t, layer);
    }
    let mut choices = row()
        .role("radiogroup")
        .label(tr(lang, "分離方法"))
        .gap(8.0);
    for (choice, id, label, glyph) in [
        (
            WorkspaceIsolation::Directory,
            "new-workspace-local",
            tr(lang, "プロジェクトディレクトリ"),
            &icons::FOLDER,
        ),
        (
            WorkspaceIsolation::Worktree,
            "new-workspace-worktree",
            tr(lang, "新しいワークツリー"),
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
                .child(text(label).font(type_scale::base()).color(t.foreground))
                .on_press(move |state: &mut State| choose_workspace_isolation(state, &key, choice)),
        );
    }
    fields.push_child(
        text(tr(lang, "分離方法"))
            .font(type_scale::sm_medium())
            .color(t.foreground_muted),
    );
    fields.push_child(choices);
    if form.isolation == WorkspaceIsolation::Worktree
        && let Some(inputs) = state.compose.branches.get(key)
    {
        fields.push_child(ref_picker(state, form, key, locked, t, layer));
        if !form.worktree.checkout {
            let edit = key.clone();
            let changed = key.clone();
            fields.push_child(
                TextInput::new(&inputs.name)
                    .label(tr(lang, "ブランチ名"))
                    .placeholder(tr(lang, "ブランチ名（空欄で自動生成）"))
                    .width(None)
                    .on_edit(move |s: &mut State| {
                        &mut s.compose.branches.entry(edit.clone()).or_default().name
                    })
                    .on_change(move |s: &mut State, _| composer::query_branches(s, &changed, true))
                    .build(&crate::theme::kit(t.dark))
                    .key("new-workspace-branch-name")
                    .disabled(locked),
            );
            if let Some(Err(error)) = inputs.validation.get() {
                let message =
                    if *error == format!("Branch '{}' already exists", form.worktree.branch_name) {
                        trf(
                            lang,
                            "ブランチ「{0}」はすでに存在します",
                            &[&form.worktree.branch_name],
                        )
                    } else {
                        error.clone()
                    };
                fields.push_child(
                    text(message)
                        .key("new-workspace-branch-error")
                        .font(type_scale::sm())
                        .color(t.destructive),
                );
            }
        }
    }
    with_plugin_fields(fields, state, locked, t, layer)
}

/// The plugins' items, below the screen's own fields.
fn with_plugin_fields(
    mut fields: El,
    state: &State,
    locked: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let parts = plugin_controls::parts(state, true);
    if !parts.is_empty() {
        let mut line = row()
            .key("new-workspace-plugin-items")
            .w_full()
            .flex_wrap()
            .center_y()
            .gap(8.0);
        for part in &parts {
            line.push_child(plugin_controls::field(state, part, locked, t, layer));
        }
        fields.push_child(line);
    }
    fields
}

/// `open` is whether what a press opens is, or nothing for a plain button.
pub(super) fn picker_trigger(
    id: &str,
    label: String,
    glyph: El,
    open: Option<bool>,
    locked: bool,
    t: &Theme,
) -> El {
    let mut trigger = row()
        .key(id.to_owned())
        .role("button")
        .label(label.clone())
        .focusable(!locked)
        .disabled(locked)
        .center_y()
        .gap(6.0)
        .px(10.0)
        .h(32.0)
        .radius(8.0)
        .border(1.0, t.border)
        .fill(t.surface1)
        .hover_fill(t.surface_hover)
        .child(glyph)
        .child(
            text(label)
                .font(type_scale::base())
                .color(t.foreground)
                .shrink()
                .truncate(),
        );
    if let Some(open) = open {
        trigger = trigger
            .expanded(open)
            .child(icon(&icons::CHEVRON_DOWN, metrics::ICON_SM).color(t.foreground_muted));
    }
    trigger
}

fn project_picker(
    state: &State,
    form: &NewWorkspaceForm,
    key: &ComposerDraftKey,
    locked: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let project = &form.project;
    let open = state.open_menu == Some(ShellMenu::WorkspaceProject);
    let no_project = tr(lang, "プロジェクトなし");
    let trigger = picker_trigger(
        "new-workspace-project",
        if form.has_no_project() {
            no_project.to_owned()
        } else {
            format!("{}  {}", project.name, project.checkout)
        },
        icon(&icons::FOLDER, metrics::ICON_SM).color(t.foreground_muted),
        Some(open),
        locked,
        t,
    )
    .help(project.checkout.clone())
    .on_press(|s: &mut State| toggle_menu(s, ShellMenu::WorkspaceProject));
    let mut menu = Menu::new("new-workspace-project-menu")
        .label(tr(lang, "プロジェクト"))
        .trigger(trigger)
        .open(open)
        .min_width(320.0);
    if crate::sidebar_actions::supports_no_project(state) {
        let key = key.clone();
        menu = menu.item(
            MenuItem::new(no_project)
                .key("new-workspace-no-project")
                .checked(form.has_no_project())
                .on_select(move |s: &mut State| {
                    composer::choose_project(s, &key, "");
                    set_open_menu(s, None);
                }),
        );
    }
    for p in &state.projects {
        let id = p.id.clone();
        let key = key.clone();
        let label = crate::sidebar_model::project_display_name(&p.name, &p.root_path);
        menu = menu.item(
            MenuItem::new(format!("{label}  {}", p.root_path))
                .key(format!("new-workspace-project-{id}"))
                .checked(project.id == id)
                .on_select(move |s: &mut State| {
                    composer::choose_project(s, &key, &id);
                    set_open_menu(s, None);
                }),
        );
    }
    menu.on_close(|s: &mut State| set_open_menu(s, None))
        .build(&crate::theme::kit(t.dark), layer)
}

fn ref_picker(
    state: &State,
    form: &NewWorkspaceForm,
    key: &ComposerDraftKey,
    locked: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let kit = crate::theme::kit(t.dark);
    let inputs = &state.compose.branches[key];
    let open = state.open_menu == Some(ShellMenu::WorkspaceRef);
    let checkout = form.worktree.checkout;
    let label = if checkout {
        tr(lang, "ブランチ")
    } else {
        tr(lang, "ベース")
    };
    let resolved = form.resolved_ref();
    let current = resolved.as_deref().unwrap_or(tr(lang, "デフォルト"));
    let draft = key.clone();
    let selected_pr = form.worktree.pull_request.as_ref().map(|pr| pr.0);
    // Branch suggestions can represent a different remote with the same short name.
    let missing_base = resolved.as_ref().filter(|base| {
        !checkout
            && selected_pr.is_none()
            && inputs.search.text.is_empty()
            && matches!(inputs.suggestions.get(), Some(Ok(names)) if !names.contains(base))
    });
    let mut current_label = composer::branch_label(current).to_owned();
    if let Some(base) = missing_base
        && let Some(Ok(names)) = inputs.suggestions.get()
        && names
            .iter()
            .any(|name| composer::branch_label(name) == current_label)
    {
        if let Some((remote, _)) = base
            .strip_prefix("refs/remotes/")
            .and_then(|r| r.split_once('/'))
        {
            current_label = format!("{current_label} ({remote})");
        } else if base.starts_with("refs/heads/") {
            current_label = trf(lang, "{0}（ローカル）", &[&current_label]);
        }
    }
    let trigger = picker_trigger(
        "new-workspace-ref",
        match &form.worktree.pull_request {
            Some((number, _)) => format!("{label}  #{number}  {current}"),
            None => format!("{label}  {current_label}"),
        },
        icon(
            if form.worktree.pull_request.is_some() {
                &icons::GIT_PULL_REQUEST
            } else {
                &icons::GIT_BRANCH
            },
            metrics::ICON_SM,
        )
        .color(t.foreground_muted),
        Some(open),
        locked,
        t,
    )
    .on_press(move |s: &mut State| {
        toggle_menu(s, ShellMenu::WorkspaceRef);
        if s.open_menu == Some(ShellMenu::WorkspaceRef) {
            let inputs = s.compose.branches.entry(draft.clone()).or_default();
            inputs.pr_tab = selected_pr.is_some();
            inputs.checkout = checkout;
            inputs.search = Default::default();
            composer::query_branches(s, &draft, false);
        }
    });
    let edit = key.clone();
    let changed = key.clone();
    let placeholder = if inputs.pr_tab {
        tr(lang, "PR を検索")
    } else {
        tr(lang, "ブランチを検索")
    };
    let search = TextInput::new(&inputs.search)
        .label(placeholder)
        .placeholder(placeholder)
        .leading_icon(&icons::SEARCH)
        .width(None)
        .on_edit(move |s: &mut State| {
            &mut s.compose.branches.entry(edit.clone()).or_default().search
        })
        .on_change(move |s: &mut State, _| composer::query_branches(s, &changed, false))
        .build(&kit)
        .key("new-workspace-ref-search");
    let mut toolbar = row().w_full().px(8.0).py(4.0).gap(4.0).center_y();
    for (pr, label) in [(false, tr(lang, "ブランチ")), (true, "PR")] {
        let draft = key.clone();
        let active = inputs.pr_tab == pr;
        toolbar.push_child(
            row()
                .key(format!("new-workspace-pr-tab-{pr}"))
                .role("radio")
                .checked(active)
                .focusable(true)
                .label(label)
                .center_y()
                .px(6.0)
                .h(32.0)
                .radius(8.0)
                .fill(if active {
                    t.surface_selected
                } else {
                    t.surface1
                })
                .hover_fill(t.surface_hover)
                .child(
                    text(label)
                        .font(type_scale::sm_medium())
                        .color(t.foreground),
                )
                .on_press(move |s: &mut State| {
                    let inputs = s.compose.branches.entry(draft.clone()).or_default();
                    if inputs.pr_tab != pr {
                        inputs.pr_tab = pr;
                        inputs.checkout = if pr == selected_pr.is_some() {
                            checkout
                        } else {
                            pr
                        };
                        composer::query_branches(s, &draft, false);
                    }
                }),
        );
    }
    toolbar.push_child(spacer());
    for (mode, label, hint) in [
        (
            false,
            tr(lang, "新しいブランチ"),
            tr(lang, "ここから新しいブランチを作成します"),
        ),
        (true, tr(lang, "チェックアウト"), tr(lang, "直接作業します")),
    ] {
        let draft = key.clone();
        let selected = inputs.checkout == mode;
        toolbar.push_child(
            row()
                .key(format!("new-workspace-checkout-{mode}"))
                .role("radio")
                .checked(selected)
                .focusable(true)
                .label(label)
                .help(hint)
                .center_y()
                .px(8.0)
                .h(32.0)
                .radius(8.0)
                .fill(if selected {
                    t.surface_selected
                } else {
                    t.surface1
                })
                .hover_fill(t.surface_hover)
                .child(
                    text(label)
                        .font(type_scale::sm_medium())
                        .color(t.foreground),
                )
                .on_press(move |s: &mut State| {
                    s.compose
                        .branches
                        .entry(draft.clone())
                        .or_default()
                        .checkout = mode;
                    if selected_pr.is_some()
                        && s.compose.branches[&draft].pr_tab
                        && let Some(form) = composer::workspace_form_mut(s, &draft)
                    {
                        form.worktree.checkout = mode;
                    }
                }),
        );
    }
    let mut menu = Menu::new("new-workspace-ref-menu")
        .label(tr(lang, "開始ブランチ"))
        .placement(Placement::TopStart)
        .trigger(trigger)
        .open(open)
        .min_width(360.0)
        .custom(col().w_full().px(8.0).pt(8.0).child(search))
        .custom(toolbar);
    let checkout = inputs.checkout;
    if inputs.pr_tab {
        match inputs.prs.get() {
            Some(Ok(items)) if !items.is_empty() => {
                for item in items {
                    let draft = key.clone();
                    let item = item.clone();
                    let head = item.head_ref_name.as_value().map_or("", String::as_str);
                    menu = menu.item(
                        MenuItem::new(format!("#{} {}  ·  {head}", item.number, item.title))
                            .key(format!("new-workspace-pr-{}", item.number))
                            .checked(selected_pr == Some(item.number))
                            .on_select(move |s: &mut State| {
                                composer::choose_workspace_pr(s, &draft, item.clone(), checkout);
                                set_open_menu(s, None);
                            }),
                    );
                }
            }
            result => {
                let message = match result {
                    None => tr(lang, "検索中..."),
                    Some(Err(error)) => tr(lang, error),
                    _ => tr(lang, "一致する PR がありません。"),
                };
                menu = menu.item(MenuItem::new(message.to_owned()).disabled(true));
            }
        }
        return menu
            .on_close(|s: &mut State| set_open_menu(s, None))
            .build(&kit, layer);
    }
    if !checkout {
        let draft = key.clone();
        menu = menu.item(
            MenuItem::new(tr(lang, "デフォルト")).on_select(move |s: &mut State| {
                if let Some(form) = composer::workspace_form_mut(s, &draft) {
                    form.worktree.selected_ref = None;
                    form.worktree.checkout = false;
                }
                composer::clear_workspace_pr(s, &draft);
                set_open_menu(s, None);
            }),
        );
    }
    match inputs.suggestions.get() {
        Some(Ok(names)) if !names.is_empty() || missing_base.is_some() => {
            let mut shown = std::collections::HashSet::new();
            for reference in missing_base.into_iter().chain(names) {
                let label = if Some(reference) == missing_base {
                    current_label.as_str()
                } else {
                    composer::branch_label(reference)
                };
                let duplicate = !shown.insert(label);
                if checkout && duplicate {
                    continue;
                }
                let draft = key.clone();
                let name = if checkout {
                    label.to_owned()
                } else {
                    reference.clone()
                };
                let id = if duplicate {
                    format!("{label} (local)")
                } else {
                    label.to_owned()
                };
                menu = menu.item(
                    MenuItem::new(if duplicate {
                        trf(lang, "{0}（ローカル）", &[label])
                    } else {
                        label.to_owned()
                    })
                    .key(format!("new-workspace-ref-{id}"))
                    .checked(form.ref_checked(&name))
                    .on_select(move |s: &mut State| {
                        if let Some(form) = composer::workspace_form_mut(s, &draft) {
                            form.worktree.selected_ref = Some(name.clone());
                            form.worktree.checkout = checkout;
                        }
                        composer::clear_workspace_pr(s, &draft);
                        set_open_menu(s, None);
                    }),
                );
            }
        }
        result => {
            let message = match result {
                None => tr(lang, "検索中..."),
                Some(Err(error)) => error,
                _ => tr(lang, "一致するブランチがありません。"),
            };
            menu = menu.item(MenuItem::new(message.to_owned()).disabled(true));
        }
    }
    menu.on_close(|s: &mut State| set_open_menu(s, None))
        .build(&kit, layer)
}

/// The 36 pt header: workspace name, its project in muted text, and the workspace menu.
fn header(state: &State, t: &Theme, kit: &Kit, chrome: Chrome, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let sidebar_visible = state.sidebar_visible();
    let leading = if sidebar_visible {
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
        .pr(chrome.content_end(12.0))
        .gap(8.0)
        .center_y()
        .fill(t.surface0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .window_drag();
    if !sidebar_visible {
        bar.push_child(sidebar_toggle(state, t));
        bar.push_child(connection_status(state, t));
    }
    if let ActiveTab::Other(tab @ WorkspaceTab::NewWorkspace { .. }) = &state.active_tab {
        let tab = tab.clone();
        return bar.child(spacer()).child(
            icon_button(
                "new-workspace-close",
                &icons::X,
                tr(lang, "閉じる"),
                metrics::HEADER_BUTTON,
                metrics::ICON_MD,
                t.foreground_muted,
                t,
            )
            .on_press(move |state: &mut State| {
                crate::tab_menu::close(state, WorkspaceTabSlot::Other(tab.clone()));
            }),
        );
    }
    if let Some(workspace) = state.selected_workspace() {
        bar.push_child(
            text(workspace.display_title().to_owned())
                .key("workspace-title")
                .font(type_scale::base_light())
                .color(t.foreground)
                .shrink()
                .truncate(),
        );
        let project = workspace.project_name.trim();
        if !project.is_empty() && !project.eq_ignore_ascii_case(workspace.display_title().trim()) {
            bar.push_child(
                text(project.to_owned())
                    .key("workspace-project")
                    .font(type_scale::base())
                    .color(t.foreground_muted)
                    .shrink()
                    .truncate(),
            );
        }
        let buttons = super::plugin_pills::menu_buttons(state, chrome.window_width);
        bar.push_child(workspace_menu(state, workspace, &buttons, t, kit, layer));
        bar.push_child(spacer());
        if let Some(plugins) = super::plugin_pills::header(state, chrome.window_width, t, layer) {
            bar.push_child(plugins);
        }
        if let Some(scripts) = header_actions::scripts_button(state, t, kit, layer) {
            bar.push_child(scripts);
        }
        if let Some(editor) = header_actions::open_in_editor_button(state, t, kit, layer) {
            bar.push_child(editor);
        }
        if let Some(git) = header_actions::git_actions_button(state, workspace, t, kit, layer) {
            bar.push_child(git);
        }
        let mut toggle = icon_button(
            "explorer-toggle",
            &icons::PANEL_RIGHT,
            tr(lang, "サイドパネルを切り替え"),
            metrics::HEADER_BUTTON,
            metrics::ICON_MD,
            if state.explorer_open {
                t.foreground
            } else {
                t.foreground_muted
            },
            t,
        );
        if state.explorer_open {
            toggle = toggle.fill(t.surface_selected);
        }
        bar.push_child(toggle.on_press(State::toggle_explorer));
        return bar;
    }
    bar.child(spacer())
}

/// The header's "…" menu. It only lists actions the desktop can perform.
fn workspace_menu(
    state: &State,
    workspace: &Workspace,
    buttons: &[super::plugin_pills::Button<'_>],
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    use super::plugin_pills::{button_menu_open, button_popover, button_rows, close_button_menu};
    use crate::sidebar_actions::{archived_menu, open_history_entry};
    use crate::state::HistoryState;
    let workspace_id = workspace.id.clone();
    let controls = &state.history_controls;
    let expanded = controls.archived_workspace.as_ref() == Some(&workspace_id);
    let disabled = |label: &str| {
        vec![MenuEntry::item(
            MenuItem::new(label.to_owned()).disabled(true),
        )]
    };
    let items = match &controls.archived {
        HistoryState::Loaded(rows) if rows.is_empty() => {
            disabled(tr(lang, "アーカイブ済みのエージェントはありません"))
        }
        HistoryState::Loaded(rows) => rows
            .iter()
            .map(|entry| {
                let id = entry.agent_id.clone();
                MenuEntry::item(
                    MenuItem::new(entry.title.clone())
                        .key(format!("workspace-archived-{id}"))
                        .on_select(move |s: &mut State| {
                            set_open_menu(s, None);
                            open_history_entry(s, &id, true);
                        }),
                )
            })
            .collect(),
        HistoryState::Failed(message) => disabled(message),
        _ => disabled(tr(lang, "読み込み中...")),
    };
    let open = button_menu_open(state, ShellMenu::Workspace, buttons);
    let path = workspace.path.clone();
    let trigger = icon_button(
        "workspace-menu-button",
        &icons::ELLIPSIS,
        tr(lang, "ワークスペースアクション"),
        metrics::HEADER_BUTTON,
        metrics::ICON_MD,
        t.foreground_extra_muted,
        t,
    )
    .expanded(open)
    .on_press(move |state: &mut State| {
        state.history_controls.archived_workspace = None;
        if open {
            close_button_menu(state);
        } else {
            set_open_menu(state, Some(ShellMenu::Workspace));
        }
    });
    if let Some(popover) = button_popover(state, buttons) {
        return popover.build(state, "workspace-menu", trigger, t, layer);
    }
    let mut menu = Menu::new("workspace-menu")
        .label(tr(lang, "ワークスペースアクション"))
        .trigger(trigger)
        .open(open)
        .min_width(220.0);
    for item in button_rows(state, buttons, "workspace-menu", ShellMenu::Workspace, t) {
        menu = menu.item(item);
    }
    if !buttons.is_empty() {
        menu = menu.separator();
    }
    menu = menu.item(
        MenuItem::new(tr(lang, "ワークスペースパスをコピー"))
            .key("workspace-menu-copy-path")
            .icon(&icons::COPY)
            .on_select_tx(move |state: &mut State, tx: &mut Tx| {
                tx.copy(path.clone());
                set_open_menu(state, None);
            }),
    );
    if let Some(branch) = crate::sidebar_rows::copyable_branch(workspace).map(str::to_owned) {
        menu = menu.item(
            MenuItem::new(tr(lang, "ブランチ名をコピー"))
                .key("workspace-menu-copy-branch")
                .icon(&icons::COPY)
                .on_select_tx(move |s: &mut State, tx| {
                    set_open_menu(s, None);
                    crate::sidebar_rows::copy_branch(s, tx, &branch);
                }),
        );
    }
    menu = menu.item(
        MenuItem::new(import_session::TITLE)
            .key("workspace-header-import-agent")
            .icon(&icons::DOWNLOAD)
            .on_select(|state: &mut State| {
                set_open_menu(state, None);
                state.open_import_session(ImportSessionSource::Workspace);
            }),
    );
    if state.row_actions.archived_agents_filter {
        let mut archived = MenuItem::new(tr(lang, "アーカイブ済みのエージェント"))
            .key("workspace-menu-archived")
            .icon(&icons::ARCHIVE)
            .submenu(items, expanded);
        // Rune handles hover and keyboard navigation via on_submenu. A direct click
        // needs on_select, which would close the submenu if it was already open.
        if !expanded {
            let id = workspace_id.clone();
            archived = archived.on_select(move |s: &mut State| archived_menu(s, &id, true));
        }
        menu = menu.item(archived.on_submenu(move |s: &mut State, open| {
            archived_menu(s, &workspace_id, open);
        }));
    }
    if state.show_setup(workspace) {
        menu = menu.item(
            MenuItem::new(tr(lang, "セットアップを表示"))
                .key("workspace-header-show-setup")
                .icon(&icons::SETTINGS)
                .on_select(crate::state::open_setup_tab),
        );
    }
    menu.item(
        MenuItem::new(tr(lang, "フォーカスモードを切り替え"))
            .key("workspace-menu-focus")
            .on_select(|s: &mut State| {
                set_open_menu(s, None);
                s.toggle_focus_mode();
            }),
    )
    .on_close(close_button_menu)
    .build(kit, layer)
}

fn toggle_menu(state: &mut State, menu: ShellMenu) {
    let next = (state.open_menu != Some(menu)).then_some(menu);
    set_open_menu(state, next);
}

pub(super) fn focus_bar(t: &Theme, lang: Lang, chrome: Chrome) -> El {
    row()
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .pr(chrome.content_end(0.0))
        .center_y()
        .window_drag()
        .child(spacer())
        .child(exit_focus(t, lang))
}

fn exit_focus(t: &Theme, lang: Lang) -> El {
    let label = tr(lang, "フォーカスモードを終了");
    el().key("focus-mode-exit")
        .role("button")
        .label(label)
        .focusable(true)
        .h(metrics::HEADER_BUTTON)
        .px(8.0)
        .center()
        .radius(6.0)
        .hover_fill(t.interaction_highlight)
        .child(
            text(label)
                .font(type_scale::base())
                .color(t.foreground_muted),
        )
        .on_press(State::toggle_focus_mode)
}

impl WorkspaceView<'_> {
    /// Agents, drafts and panels share the same scrolling strip. The "+" menu stays in view.
    fn tab_rail(&self, pane: Option<&Pane>, focused: bool, layer: &mut Vec<El>) -> El {
        let Self {
            state,
            workspace,
            t,
            kit,
            chrome,
        } = *self;
        let lang = state.settings.lang();
        let pane_id = pane.map(|p| p.id);
        let slots = pane.map_or_else(|| state.selected_workspace_tabs(), |p| p.slots.as_slice());
        let selected = pane.and_then(|p| p.selected.as_ref());
        let mut tabs = row()
            .key(pane_key(pane_id, "workspace-tab-strip"))
            .h_full()
            .gap(4.0)
            .center_y();
        let agents: HashMap<_, _> = workspace
            .agents
            .iter()
            .map(|agent| (&agent.id, agent))
            .collect();
        let pending = state.compose.pending_selection.as_ref().map(|(_, id)| id);
        for slot in slots {
            let selected_here = selected == Some(slot);
            match slot {
                WorkspaceTabSlot::Agent(id) => {
                    if let Some(agent) = agents.get(id) {
                        let active = if focused {
                            state.active_tab == ActiveTab::Agent
                                && pending.is_none()
                                && *id == state.selected_agent
                        } else {
                            selected_here
                        };
                        tabs.push_child(agent_tab(
                            lang, workspace, agent, active, focused, t, pane_id,
                        ));
                    }
                }
                WorkspaceTabSlot::PendingAgent(id) => {
                    tabs.push_child(
                        tab_chip(
                            lang,
                            pane_key(pane_id, &format!("tab-{id}")),
                            tr(lang, CREATING_AGENT).to_owned(),
                            ChipParts {
                                glyph: TabGlyph::Static(&icons::SQUARE_PEN),
                                status: AgentStatus::Streaming,
                                idle: IdleMark::None,
                                close: None,
                            },
                            if focused {
                                pending == Some(id)
                            } else {
                                selected_here
                            },
                            focused,
                            t,
                        )
                        .focusable(false),
                    );
                }
                WorkspaceTabSlot::Other(tab) => {
                    let active = if focused {
                        matches!(&state.active_tab, ActiveTab::Other(open) if open == tab)
                    } else {
                        selected_here
                    };
                    tabs.push_child(other_tab(state, tab, active, focused, t, pane_id));
                }
            }
        }
        let tabs = reorderable_strip(state, tabs, t, slots, pane_id);
        let tabs = crate::tab_menu::wrap(state, tabs, t, kit, layer, pane_id, focused);
        let scroll_key = pane_key(pane_id, "workspace-tab-scroll");
        let mut rail = row()
            .key(pane_key(pane_id, "workspace-tabs"))
            .role("tablist")
            .label("Workspace tabs")
            .w_full()
            .h(metrics::HEADER_HEIGHT)
            .pl(if state.focus_mode() {
                chrome.content_start()
            } else {
                4.0
            })
            .pr(if state.focus_mode() {
                chrome.content_end(4.0)
            } else {
                4.0
            })
            .gap(4.0)
            .center_y()
            .fill(t.surface0)
            .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
            .window_drag()
            .child(with_tab_wheel_scroll(
                row()
                    .key(scroll_key.clone())
                    .h_full()
                    .shrink()
                    .min_w(0.0)
                    .center_y()
                    .scroll_x()
                    .scroll_edge_fade(16.0)
                    .child(tabs),
                scroll_key,
                state,
                t,
            ))
            .child(new_tab_menu(state, t, kit, layer, pane_id, focused))
            .child(spacer());
        if focused && state.focus_mode() {
            rail.push_child(exit_focus(t, lang));
        }
        rail
    }
}

// Layout reads and Drag coordinates are both relative to the unscrolled strip once
// its origin is removed. Keep identities across updates, resolving indices only at drop.
fn reorderable_strip(
    state: &State,
    mut strip: El,
    t: &Theme,
    slots: &[WorkspaceTabSlot],
    id: Option<u64>,
) -> El {
    let origin = rune::memo::layout(&pane_key(id, "workspace-tab-strip")).map_or(0.0, |r| r[0]);
    let slots: Vec<_> = slots
        .iter()
        .filter_map(|slot| {
            let key = match slot {
                WorkspaceTabSlot::Agent(id) | WorkspaceTabSlot::PendingAgent(id) => {
                    format!("tab-{id}")
                }
                WorkspaceTabSlot::Other(tab) => tab.key(),
            };
            let [x, _, w, _] = rune::memo::layout(&pane_key(id, &key))?;
            Some((slot.clone(), x - origin, w))
        })
        .collect();
    if let Some((ws, pane, source, target)) = &state.tab_drag
        && *pane == id
        && ws == &state.selected_workspace
        && source != target
        && let Some(from) = slots.iter().position(|s| &s.0 == source)
        && let Some(to) = slots.iter().position(|s| &s.0 == target)
    {
        let (_, x, w) = slots[to];
        let edge = if to > from { x + w - 2.0 } else { x };
        strip.push_child(
            el().key(pane_key(id, "tab-drop-indicator"))
                .absolute(edge, 4.0)
                .size(2.0, metrics::TAB_HEIGHT)
                .fill(t.accent),
        );
    }
    let workspace = state.selected_workspace.clone();
    strip
        .claims_drag_axis(true)
        .on_drag(move |s: &mut State, drag, _| {
            let slot_at = |x: f32| {
                slots
                    .iter()
                    .find(|(_, left, w)| x < left + w + 2.0)
                    .or_else(|| slots.last())
            };
            match drag.phase {
                rune::Phase::Down => {
                    s.tab_drag = slot_at(drag.start_x)
                        .map(|(slot, _, _)| (workspace.clone(), id, slot.clone(), slot.clone()));
                }
                rune::Phase::Move => {
                    if let Some((_, pane, _, target)) = &mut s.tab_drag
                        && *pane == id
                        && let Some(slot) = slot_at(drag.x)
                    {
                        *target = slot.0.clone();
                    }
                }
                rune::Phase::Up => {
                    let Some((ws, pane, source, target)) = s.tab_drag.take() else {
                        return;
                    };
                    let tabs = s.selected_workspace_tabs();
                    if !drag.cancelled()
                        && ws == s.selected_workspace
                        && pane == id
                        && let Some(from) = tabs.iter().position(|slot| slot == &source)
                        && let Some(to) = tabs.iter().position(|slot| slot == &target)
                    {
                        s.move_workspace_tab(&ws, from, to);
                    }
                }
            }
        })
}

/// What an idle tab still tells.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IdleMark {
    None,
    /// An agent whose own work, or an agent it awaits, still runs.
    Waiting,
    /// A terminal whose agent finished since the user last looked.
    Finished,
}

impl IdleMark {
    fn waiting(waiting: bool) -> Self {
        if waiting { Self::Waiting } else { Self::None }
    }
}

/// The status a tab announces next to its title (upstream's sidebar status buckets); an idle
/// agent announces none.
fn status_text(lang: Lang, status: AgentStatus, idle: IdleMark) -> Option<&'static str> {
    match status {
        AgentStatus::Idle => match idle {
            IdleMark::None => None,
            IdleMark::Waiting => Some(tr(lang, "待機中")),
            IdleMark::Finished => Some(tr(lang, "レビュー待ち")),
        },
        AgentStatus::Streaming => Some(tr(lang, "実行中")),
        AgentStatus::WaitingForPermission => Some(tr(lang, "入力待ち")),
        AgentStatus::Error => Some(tr(lang, "失敗")),
    }
}

// The timer controls redraws. Step the angle too, including on intervening UI frames.
pub(crate) const RING_TURN: &[rune::Beat] = &[
    rune::Beat::new(0.0),
    rune::Beat::new(0.9)
        .rotate(std::f32::consts::TAU)
        .easing(rune::Easing::Steps(27, rune::StepPosition::End)),
];

pub(super) fn running_ring(key: &str, size: f32, t: &Theme) -> El {
    let dot = size - 6.0;
    el().size(size, size)
        .center()
        .radius(size / 2.0)
        .border(1.5, t.status_dot_running.alpha(0.3))
        .child(
            el().size(dot, dot)
                .radius(dot / 2.0)
                .fill(t.status_dot_running),
        )
        .child(
            icon(&icons::RUNNING_ARC, size)
                .key(format!("{key}-running-arc"))
                .absolute(0.0, 0.0)
                .color(t.status_dot_running.alpha(0.9))
                .sequence(rune::Sequence::new(RING_TURN).repeating().fps(30.0)),
        )
}

/// The still, dashed ring of something waiting on work it started.
pub(super) fn waiting_ring(t: &Theme) -> El {
    icon(&icons::WAITING_MARK, 10.0).color(t.status_dot_running)
}

/// Upstream `StatusIcon`'s corner mark on a 14 pt tab glyph: a running or waiting ring, the amber
/// needs-input alert, the green finished dot, or the red failed dot, each knocked out of the
/// chip's surface.
fn status_mark(
    key: &str,
    status: AgentStatus,
    idle: IdleMark,
    backdrop: Color,
    t: &Theme,
) -> Option<El> {
    let mark = match status {
        AgentStatus::Idle if idle == IdleMark::Waiting => el()
            .pin(None, None, Some(-5.0), Some(-5.0))
            .size(14.0, 14.0)
            .center()
            .radius(7.0)
            .fill(backdrop)
            .child(waiting_ring(t)),
        AgentStatus::Idle if idle == IdleMark::Finished => el()
            .pin(None, None, Some(-2.0), Some(-2.0))
            .size(8.0, 8.0)
            .radius(4.0)
            .fill(t.status_dot_success)
            .border(1.0, backdrop),
        AgentStatus::Idle => return None,
        AgentStatus::Streaming => el()
            .pin(None, None, Some(-5.0), Some(-5.0))
            .size(14.0, 14.0)
            .center()
            .radius(7.0)
            .fill(backdrop)
            .child(running_ring(key, 12.0, t)),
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

enum TabGlyph<'a> {
    Static(&'static Icon),
    Plugin(&'a State, Option<&'a paseo_plugin_ui::PluginIcon>),
    Provider(&'a str, Option<&'a str>),
}

/// What a tab chip shows besides its title.
struct ChipParts<'a> {
    glyph: TabGlyph<'a>,
    status: AgentStatus,
    idle: IdleMark,
    /// The tab the close control closes, and the control's label, for tabs that can be closed.
    close: Option<(WorkspaceTabSlot, String)>,
}

/// A 28 pt tab chip: 14 pt glyph (with the agent's status mark), truncated title,
/// `surfaceSelected` while active. A closable chip shows its close control only while hovered
/// or focused, over a fade at its trailing edge, so the title keeps the chip's whole width.
fn tab_chip(
    lang: Lang,
    key: String,
    label: String,
    parts: ChipParts<'_>,
    active: bool,
    focused: bool,
    t: &Theme,
) -> El {
    // Upstream keeps the selected tab in a background pane at its hover fill.
    let selected = if focused {
        t.surface_selected
    } else {
        t.surface_hover
    };
    let ink = if active && focused {
        t.foreground
    } else {
        t.foreground_muted
    };
    let accessible = match status_text(lang, parts.status, parts.idle) {
        Some(status) => format!("{label}, {status}"),
        None => label.clone(),
    };
    let rest = if active { selected } else { t.surface0 };
    let mut glyph = el()
        .size(metrics::ICON_SM, metrics::ICON_SM)
        .center()
        .child(match parts.glyph {
            TabGlyph::Static(symbol) => icon(symbol, metrics::ICON_SM)
                .key(format!("{key}-{}", symbol.name))
                .color(ink),
            TabGlyph::Plugin(state, source) => {
                crate::plugin_icons::glyph(state, source, metrics::ICON_SM, ink)
                    .key(format!("{key}-plugin-icon"))
            }
            TabGlyph::Provider(provider, host) => {
                crate::plugin_icons::agent_provider_glyph(provider, host, metrics::ICON_SM, ink)
                    .key(format!(
                        "{key}-{}",
                        crate::plugin_icons::agent_provider_key(provider)
                    ))
            }
        });
    if let Some(mark) = status_mark(&key, parts.status, parts.idle, rest, t) {
        glyph.push_child(mark);
    }
    let mut chip = row()
        .key(key.clone())
        .role("tab")
        .label(accessible)
        .checked(active)
        .focusable(true)
        .h(metrics::TAB_HEIGHT.max(type_scale::base().line_height + 4.0))
        .min_w(metrics::TAB_MIN_WIDTH)
        .max_w(metrics::TAB_MAX_WIDTH)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .radius(6.0)
        .fill(if active { selected } else { Color::TRANSPARENT })
        .hover_fill(if active { selected } else { t.surface_hover })
        .child(glyph)
        .child(
            text(label)
                .font(type_scale::base())
                .color(ink)
                .shrink()
                .truncate(),
        );
    if let Some((tab, close_label)) = parts.close {
        // The chip's fill under the pointer: what the fade blends the title into.
        let backdrop = if active { selected } else { t.surface_hover };
        let target = tab.clone();
        chip = chip
            .on_secondary_press(move |s: &mut State, point, _| {
                crate::tab_menu::open(s, target.clone(), point)
            })
            .hover_group()
            .child(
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
                            .on_press(move |state: &mut State| {
                                crate::tab_menu::close(state, tab.clone());
                            }),
                    ),
            );
    }
    chip
}

/// Closing an agent tab archives its session.
fn agent_tab(
    lang: Lang,
    workspace: &Workspace,
    agent: &AgentSession,
    active: bool,
    focused: bool,
    t: &Theme,
    id: Option<u64>,
) -> El {
    let workspace_id = workspace.id.clone();
    let agent_id = agent.id.clone();
    let help = match status_text(lang, agent.status, IdleMark::waiting(agent.waiting_on > 0)) {
        Some(status) => format!("{} · {} · {status}", agent.provider, agent.title),
        None => format!("{} · {}", agent.provider, agent.title),
    };
    let host = (!workspace.server_id.is_empty()).then_some(workspace.server_id.as_str());
    tab_chip(
        lang,
        pane_key(id, &format!("tab-{}", agent.id)),
        agent.title.clone(),
        ChipParts {
            glyph: TabGlyph::Provider(&agent.provider, host),
            status: agent.status,
            idle: IdleMark::waiting(agent.waiting_on > 0),
            close: Some((
                WorkspaceTabSlot::Agent(agent.id.clone()),
                trf(lang, "{0}を閉じる", &[&agent.title]),
            )),
        },
        active,
        focused,
        t,
    )
    .help(help)
    .on_press(move |state: &mut State| select_agent(state, &workspace_id, &agent_id))
}

/// Upstream ja `panels.draft.newAgent` and `panels.draft.creatingAgent`.
const NEW_AGENT: &str = "新しいエージェント";
const NEW_WORKSPACE: &str = "新しいワークスペース";
const CREATING_AGENT: &str = "エージェントを作成中";

fn other_tab(
    state: &State,
    tab: &WorkspaceTab,
    active: bool,
    focused: bool,
    t: &Theme,
    id: Option<u64>,
) -> El {
    let lang = state.settings.lang();
    let mut status = AgentStatus::Idle;
    let mut idle = IdleMark::None;
    let mut help = None;
    let subagent_provider;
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
                    let title = if prompt.is_empty() {
                        tr(lang, NEW_AGENT)
                    } else {
                        prompt
                    };
                    help = Some(format!("{title} · {}", tr(lang, CREATING_AGENT)));
                    title.to_owned()
                }
                None if matches!(tab, WorkspaceTab::NewWorkspace { .. }) => {
                    tr(lang, NEW_WORKSPACE).to_owned()
                }
                None => tr(lang, NEW_AGENT).to_owned(),
            };
            (title, TabGlyph::Static(&icons::SQUARE_PEN))
        }
        WorkspaceTab::ArchivedAgent { agent_id } => {
            let agent = &state.history_controls.archived_tabs[agent_id].session;
            (
                agent.title.clone(),
                TabGlyph::Provider(&agent.provider, None),
            )
        }
        WorkspaceTab::ProviderSubagent { parent, id } => {
            let row = state.provider_child(parent, id);
            match row.as_ref().map(|row| row.status) {
                Some("running") => status = AgentStatus::Streaming,
                Some("failed") => status = AgentStatus::Error,
                _ => {}
            }
            let (title, provider) = row.map(|row| (row.title, row.icon)).unzip();
            let provider = provider
                .or_else(|| {
                    let mut agents = state.workspaces.iter().flat_map(|ws| &ws.agents);
                    let agent = agents.find(|agent| agent.id == *parent)?;
                    Some(agent.provider.clone())
                })
                .unwrap_or_default();
            subagent_provider = provider;
            (
                title.unwrap_or_else(|| tr(lang, "サブエージェント").to_owned()),
                TabGlyph::Provider(&subagent_provider, None),
            )
        }
        WorkspaceTab::WorkingDiff => (
            tr(lang, "変更").into(),
            TabGlyph::Static(&icons::GIT_BRANCH),
        ),
        WorkspaceTab::PullRequest => (
            state
                .selected_pull_request()
                .and_then(|pull_request| pull_request.number)
                .map_or_else(
                    || tr(lang, "プルリクエストの詳細").to_owned(),
                    |number| number.to_string(),
                ),
            TabGlyph::Static(&icons::GIT_PULL_REQUEST),
        ),
        WorkspaceTab::Setup => (
            tr(lang, "セットアップ").into(),
            TabGlyph::Static(&icons::SETTINGS),
        ),
        WorkspaceTab::File { path } => {
            help = Some(path.clone());
            let file = state.file_tab(path);
            let name = file
                .and_then(|file| file.panel.title())
                .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
            let dirty = file.is_some_and(|file| file.unsaved());
            let title = if dirty {
                format!("● {name}")
            } else {
                name.into()
            };
            (title, TabGlyph::Static(&icons::FILE_TEXT))
        }
        WorkspaceTab::Browser { browser_id } => (
            state.browsers.get(browser_id).map_or_else(
                || tr(lang, "ブラウザ").to_owned(),
                |browser| browser.title(),
            ),
            TabGlyph::Static(&icons::GLOBE),
        ),
        // Upstream `terminal-panel.tsx`: the title, else the name, else "Terminal".
        WorkspaceTab::Terminal { terminal_id } => {
            match state.terminals.activity(terminal_id) {
                Some(crate::terminal::TerminalStatus::Running) => status = AgentStatus::Streaming,
                Some(crate::terminal::TerminalStatus::NeedsInput) => {
                    status = AgentStatus::WaitingForPermission
                }
                Some(crate::terminal::TerminalStatus::Finished) => idle = IdleMark::Finished,
                None => {}
            }
            let title = state
                .terminals
                .title(terminal_id)
                .unwrap_or_else(|| crate::i18n::tr_en(lang, "ターミナル", "Terminal").to_owned());
            (title, TabGlyph::Static(&icons::TERMINAL))
        }
        WorkspaceTab::PluginPanel {
            plugin_id,
            panel_id,
            agent_id,
        } => (
            state.plugin_panel_title(plugin_id, panel_id, agent_id.as_deref()),
            TabGlyph::Plugin(
                state,
                state
                    .plugin_panel(plugin_id, panel_id, agent_id.as_deref(), "workspace")
                    .and_then(|panel| panel.icon.as_ref()),
            ),
        ),
    };
    let select = tab.clone();
    tab_chip(
        lang,
        pane_key(id, &tab.key()),
        title.clone(),
        ChipParts {
            glyph,
            status,
            idle,
            close: Some((
                WorkspaceTabSlot::Other(tab.clone()),
                trf(lang, "{0}を閉じる", &[&title]),
            )),
        },
        active,
        focused,
        t,
    )
    .help(help.unwrap_or(title))
    .on_press(move |state: &mut State| select_workspace_tab(state, &select))
}

/// The "+" button after the last tab and its new-tab menu (upstream `workspace-tabs/launcher`): a
/// draft agent tab, a terminal, a browser and the plugin workspace panels available for this
/// workspace, then the host's terminal profiles.
fn new_tab_menu(
    state: &State,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    id: Option<u64>,
    focused: bool,
) -> El {
    let lang = state.settings.lang();
    let open = focused && state.open_menu == Some(ShellMenu::NewTab);
    let trigger = icon_button(
        pane_key(id, "new-tab-button"),
        &icons::PLUS,
        tr(lang, "新しいタブ"),
        metrics::TAB_HEIGHT,
        metrics::ICON_SM,
        t.foreground_extra_muted,
        t,
    )
    .expanded(open)
    .on_press(move |state: &mut State| {
        if let Some(id) = id {
            state.focus_pane(id);
        }
        toggle_menu(state, ShellMenu::NewTab);
    });
    let hint = |item: MenuItem, binding: &str| match crate::shortcuts::binding(binding)
        .keys(&state.prefs)
    {
        Some(keys) => item.shortcut(keys),
        None => item,
    };
    let creating = state.terminals.creating(&state.selected_workspace);
    let mut menu = Menu::new(pane_key(id, "new-tab-menu"))
        .label(tr(lang, "新しいタブ"))
        .trigger(trigger)
        .open(open)
        .min_width(200.0)
        .item(hint(
            MenuItem::new(tr(lang, "エージェント"))
                .key(pane_key(id, "new-tab-agent"))
                .icon(&icons::SQUARE_PEN)
                .on_select(open_new_agent_tab),
            crate::shortcuts::DRAFT_TAB,
        ))
        .item(hint(
            MenuItem::new(crate::i18n::tr_en(lang, "ターミナル", "Terminal"))
                .key(pane_key(id, "new-tab-terminal"))
                .icon(&icons::SQUARE_TERMINAL)
                .on_select(move |s: &mut State| {
                    if !creating {
                        crate::terminal::create(s, None);
                    }
                }),
            crate::shortcuts::NEW_TERMINAL,
        ))
        .item(hint(
            MenuItem::new(tr(lang, "ブラウザ"))
                .key(pane_key(id, "new-tab-browser"))
                .icon(&icons::GLOBE)
                .on_select(|s: &mut State| s.open_browser_tab(None)),
            crate::shortcuts::BROWSER_TAB,
        ));
    // Upstream lists plugin panels in the same unlabelled group as the agent item.
    let panels = state.available_plugin_panels();
    if !panels.is_empty() {
        for panel in panels {
            let plugin_id = panel.plugin_id.clone();
            let panel_id = panel.panel_id.clone();
            menu = menu.item(
                MenuItem::new(panel.title.clone())
                    .key(pane_key(
                        id,
                        &format!("new-tab-plugin-{}-{}", panel.plugin_id, panel.panel_id),
                    ))
                    .lead(crate::plugin_icons::glyph(
                        state,
                        panel.icon.as_ref(),
                        metrics::ICON_SM,
                        t.foreground,
                    ))
                    .on_select(move |state: &mut State| {
                        open_plugin_panel_tab(state, &plugin_id, &panel_id)
                    }),
            );
        }
    }
    let profiles = crate::terminal::displayed_profiles(state);
    if !profiles.is_empty() {
        menu = menu
            .separator()
            .group_label(tr(lang, "ターミナルプロファイル"));
        for profile in profiles {
            let key = pane_key(id, &format!("new-tab-terminal-profile-{}", profile.id));
            menu = menu.item(
                MenuItem::new(profile.name.clone())
                    .key(key)
                    .icon(&icons::SQUARE_TERMINAL)
                    .on_select(move |s: &mut State| {
                        if !creating {
                            crate::terminal::create(s, Some(&profile));
                        }
                    }),
            );
        }
        menu = menu.item(
            MenuItem::new(crate::i18n::tr_en(
                lang,
                "プロファイルを編集",
                "Edit profiles",
            ))
            .key(pane_key(id, "new-tab-edit-terminal-profiles"))
            .icon(&icons::SETTINGS)
            .on_select(crate::terminal::edit_profiles),
        );
    }
    menu.on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer)
}

#[test]
fn unfocused_draft_tab_draws_its_composer_as_a_text_area() {
    use crate::state::ComposerDraftKey;
    use crate::state::PaneDirection::Right;

    let mut state = State::default();
    state.sidebar_open = false;
    assert!(state.split_pane(Right));
    let draft_owner = state
        .selected_composer_key()
        .expect("the right pane's new-agent draft");
    assert!(draft_owner.is_draft());
    assert!(state.focus_pane(0));
    let other_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
    state.set_composer_text(&draft_owner, "new agent draft".to_owned());
    state.set_composer_text(&other_owner, "agent draft".to_owned());
    assert_eq!(state.selected_composer_key(), Some(other_owner.clone()));

    let mut rt = rune::Runtime::new(
        state,
        crate::view,
        (1280.0, 800.0),
        rune::Env::new(true, 1.0),
    );
    rt.frame(0.0);
    rt.settle_all();
    assert!(
        rt.find("pane-1-draft").is_none(),
        "no empty-state placeholder"
    );
    assert!(rt.find("pane-1-new-agent-title").is_some());
    assert!(rt.find("pane-1-composer").is_some());
    let input = rt
        .elements()
        .into_iter()
        .find(|element| {
            element.key.as_deref() == Some("input")
                && element.role == "textbox"
                && element.path.split('/').any(|segment| segment == "pane-1")
        })
        .expect("the unfocused draft tab's TextArea");
    assert_eq!(input.text.as_deref(), Some("new agent draft"));

    rt.update(|state, tx| {
        state.composer_mut_for(&draft_owner).insert("!");
        state.composer_changed_for(&draft_owner, tx);
    });
    rt.frame(0.0);
    assert_eq!(rt.state.composer_text(&draft_owner), "new agent draft!");
    assert_eq!(rt.state.composer_text(&other_owner), "agent draft");
}

#[test]
fn english_workspace_header() {
    let mut state = State::default();
    state.settings.set_language("en");
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    let tree = rt.accessibility_tree();
    assert!(tree.nodes.iter().any(
        |(_, node)| node.author_id() == Some("workspace-menu-button")
            && node.label() == Some("Workspace actions")
    ));
}
