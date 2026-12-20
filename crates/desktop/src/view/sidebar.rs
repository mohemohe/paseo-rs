//! The left sidebar (upstream `components/left-sidebar.tsx`): titlebar row with the sidebar
//! toggle, the navigation rows, the 固定済み section, the project-grouped workspace list, the
//! usage meters and the footer icon row.

use rune::color::hex;
use rune::{
    Color, El, Icon, PointerPress, ScrollSpec, TextStyle, Tx, col, el, icon, row, spacer, text,
};
use rune_kit::{Kit, Menu, MenuEntry, MenuItem, Placement, Popover, context_menu};

use super::{Chrome, ScrollBarExt, icon_button};
use crate::i18n::{Lang, tr, trf};
use crate::preferences::{
    SidebarChecksDisplay as Checks, SidebarWorkspaceTrailing as Trailing, UsageDisplay, UsagePin,
    WorkspaceTitleSource,
};
use crate::sidebar_actions::{
    self, PINNED_GROUP, create_workspace_in_project, open_history, open_host_workspace, open_hosts,
    open_row_menu, open_workspace, toggle_command_center, toggle_group_expanded, toggle_help_menu,
    toggle_usage_popover,
};
use crate::sidebar_layout::{Header, Section, SidebarDrag, display_blocks, reorder};
use crate::sidebar_model::{
    CheckSummary, GroupVisibility, IDENTITY_COLORS, PinnedUsageSource, PrState, ProjectGroup,
    StatusBucket, UsageGlyph, UsageReportView, UsageTone, compact_count, effective_status,
    format_pct, identity_color_index, pinned_usage, project_initial, usage_reset_label,
};
use crate::sidebar_model::{UsageLayout, compact_period, effective_pins, usage_layout};
use crate::sidebar_project_menu as project_menu;
use crate::state::update_settings;
use crate::state::{
    ConnectionStatus, Page, ShellMenu, State, Workspace, WorkspaceKind, open_settings,
    set_open_menu, toggle_sidebar,
};
use crate::theme::{Theme, metrics, type_scale};
use crate::{icons, sidebar_archive as archive, sidebar_labels, sidebar_rows};

/// Upstream's avatar initial: 9 pt on a 16 pt square.
const AVATAR_TEXT: TextStyle = TextStyle::new(9.0, 600.0).lh(12.0);

pub(super) fn sidebar(
    state: &State,
    t: &Theme,
    kit: &Kit,
    chrome: Chrome,
    layer: &mut Vec<El>,
) -> El {
    project_menu::dialog(state, t, kit, layer);
    let width = state.visible_sidebar_width();
    col()
        .key("navigation-pane")
        .role("navigation")
        .label("Workspace navigation")
        .w(width)
        .h_full()
        .fill(t.surface_sidebar)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(chrome_row(state, t, chrome))
        .child(nav_rows(state, t))
        .child(separator(t))
        .child(archive::stage(
            state,
            t,
            workspace_list(state, t, kit, layer),
        ))
        .child(footer(state, t, kit, layer))
        .child(resize_handle(width, t, state.settings.lang()))
}

fn resize_handle(width: f32, t: &Theme, lang: Lang) -> El {
    let window = State::sidebar_window_width();
    el().key("sidebar-resize")
        .role("separator")
        .label(tr(lang, "サイドバーの幅を変更"))
        .help(tr(lang, "ドラッグで幅を変更、ダブルクリックでリセット"))
        .pin(None, Some(0.0), Some(0.0), Some(0.0))
        .w(5.0)
        .hit()
        .cursor(rune::Cursor::ResizeEw)
        .hover_fill(t.interaction_highlight)
        .claims_drag_axis(true)
        .on_drag(move |state: &mut State, drag, _| match drag.phase {
            rune::Phase::Down => drag.data = width,
            rune::Phase::Move => state.sidebar_drag_width = Some(drag.data + drag.dx),
            rune::Phase::Up => {
                state.sidebar_drag_width = None;
                let next = crate::sidebar_layout::visible_width(drag.data + drag.dx, window);
                if !drag.cancelled() && next > 0.0 && next != drag.data {
                    state.set_sidebar_width(next);
                }
            }
        })
        .on_double_press(|state: &mut State| state.set_sidebar_width(metrics::SIDEBAR_WIDTH))
}

fn separator(t: &Theme) -> El {
    el().w_full().h(1.0).fill(t.border)
}

/// The sidebar toggle next to the traffic lights (upstream `WindowSidebarMenuToggle`).
pub(super) fn sidebar_toggle(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let label = if state.sidebar_open {
        tr(lang, "サイドバーを閉じる")
    } else {
        tr(lang, "サイドバーを開く")
    };
    icon_button(
        "sidebar-toggle",
        &icons::PANEL_LEFT,
        label,
        metrics::HEADER_BUTTON,
        metrics::ICON_MD,
        t.foreground_extra_muted,
        t,
    )
    .help(tr(lang, "サイドバーを切り替え"))
    .help_keys(crate::shortcuts::caps(crate::shortcuts::SIDEBAR, state))
    .expanded(state.sidebar_open)
    .on_press(toggle_sidebar)
}

/// The band under the traffic lights: a window drag surface holding the sidebar toggle.
fn chrome_row(state: &State, t: &Theme, chrome: Chrome) -> El {
    row()
        .key("sidebar-chrome")
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .center_y()
        .pl(chrome.content_start())
        .window_drag()
        .child(sidebar_toggle(state, t))
}

/// Upstream's compact `SidebarHeaderRow`: a 28 pt row (4 pt vertical padding) with a 14 pt icon,
/// `surfaceSidebarHover` while hovered or while its route is shown (`rowHighlighted`) and
/// `surfaceSidebarSelected` while pressed (`rowPressed`).
fn nav_row(key: &str, glyph: &'static Icon, label: &str, active: bool, t: &Theme) -> El {
    nav_row_with_icon(key, label, active, t, |ink| {
        Some(icon(glyph, metrics::ICON_SM).color(ink))
    })
}

pub(crate) fn nav_row_with_icon(
    key: &str,
    label: &str,
    active: bool,
    t: &Theme,
    glyph: impl FnOnce(Color) -> Option<El>,
) -> El {
    let ink = if active {
        t.foreground
    } else {
        t.foreground_muted
    };
    row()
        .key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .hover_group()
        .w_full()
        .min_h(28.0)
        .px(8.0)
        .py(4.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .fill(if active {
            t.surface_sidebar_hover
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(t.surface_sidebar_hover)
        .press_fill(t.surface_sidebar_selected)
        .children(glyph(ink).map(|image| image.group_color(t.foreground)))
        .child(
            text(label.to_owned())
                .font(type_scale::base())
                .color(ink)
                .group_color(t.foreground)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
}

fn nav_rows(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let creating = state.creating_workspace.is_some();
    // Worktrees already open the picker on the main action.
    let checkout = state
        .selected_workspace()
        .filter(|ws| ws.kind != WorkspaceKind::Worktree && ws.supports_worktrees())
        .map(|_| {
            icon_button(
                "sidebar-new-workspace-checkout",
                &icons::GIT_BRANCH,
                tr(lang, "分離方法"),
                20.0,
                metrics::ICON_SM,
                t.foreground_muted,
                t,
            )
            .help("Choose the isolation level")
            .disabled(creating)
            .group_opacity(0.0, 1.0)
            .on_press(crate::composer::open_workspace_form)
        });
    let new_workspace = nav_row(
        "sidebar-new-workspace",
        &icons::PLUS,
        if creating {
            tr(lang, "作成中...")
        } else {
            tr(lang, "新しいワークスペース")
        },
        false,
        t,
    )
    .disabled(creating)
    .help(tr(lang, "新しいワークスペース"))
    .help_keys(crate::shortcuts::caps(
        crate::shortcuts::NEW_WORKSPACE,
        state,
    ))
    .children(checkout)
    .children(
        crate::shortcuts::binding(crate::shortcuts::NEW_WORKSPACE)
            .labels(&state.prefs)
            .map(|keys| shortcut_chord(keys, t).group_opacity(0.0, 1.0)),
    )
    .on_press(sidebar_actions::new_workspace);
    let history = nav_row(
        "sidebar-history",
        &icons::ROTATE_CCW_CLOCK,
        tr(lang, "履歴"),
        state.page == Page::History,
        t,
    )
    .expanded(state.page == Page::History)
    .on_press(open_history);
    let search = nav_row("sidebar-search", &icons::SEARCH, tr(lang, "検索"), false, t)
        .help(tr(lang, "検索"))
        .help_keys(crate::shortcuts::caps(
            crate::shortcuts::COMMAND_CENTER,
            state,
        ))
        .expanded(state.command_center.is_some())
        .children(
            crate::shortcuts::binding(crate::shortcuts::COMMAND_CENTER)
                .labels(&state.prefs)
                .map(|keys| shortcut_chord(keys, t).group_opacity(0.0, 1.0)),
        )
        .on_press(toggle_command_center);
    let schedules = nav_row(
        "sidebar-schedules",
        &icons::CALENDAR_CLOCK,
        tr(lang, "スケジュール"),
        state.page == Page::Schedules,
        t,
    )
    .expanded(state.page == Page::Schedules)
    .on_press(State::open_schedules);
    // Follow installation order, retaining registration order within each plugin.
    let mut items: Vec<_> = state
        .plugin_surfaces
        .iter()
        .filter(|panel| panel.location == "sidebar")
        .collect();
    items.sort_by_key(|panel| state.plugins.iter().position(|p| p.id == panel.plugin_id));
    col()
        .key("sidebar-nav")
        .w_full()
        .px(8.0)
        .pb(6.0)
        .gap(2.0)
        .child(new_workspace)
        .child(history)
        .child(search)
        .child(schedules)
        .children(
            items
                .into_iter()
                .filter_map(|panel| crate::plugin_view::sidebar_item(state, panel, t)),
        )
}

/// A nav row's shortcut, shown while the row is hovered (upstream `SidebarHeaderRow`
/// `shortcutKeys`) as upstream's `Shortcut` badge: `surface3` at half opacity, radius 6, 4/2 pt
/// padding, small muted text.
pub(super) fn shortcut_chord(mut labels: Vec<String>, t: &Theme) -> El {
    if labels.len() == 1 {
        return shortcut_badge(labels.remove(0), t);
    }
    row()
        .gap(4.)
        .children(labels.into_iter().map(|label| shortcut_badge(label, t)))
}

fn shortcut_badge(chord: String, t: &Theme) -> El {
    el().px(4.0)
        .py(2.0)
        .radius(6.0)
        .fill(t.surface3.alpha(0.5))
        .child(text(chord).font(type_scale::sm()).color(t.foreground_muted))
}

fn display_menu(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let layout = &state.sidebar_layout;
    let open = state.open_menu == Some(ShellMenu::SidebarDisplay);
    let trigger = el()
        .key("sidebar-display")
        .role("button")
        .label(tr(lang, "表示設定"))
        .help(tr(lang, "表示設定"))
        .expanded(open)
        .focusable(true)
        .size(24., 24.)
        .center()
        .radius(6.)
        .hover_fill(t.interaction_highlight)
        .child(icon(&icons::SETTINGS_2, 15.).color(t.foreground_muted))
        .on_press(move |s: &mut State| {
            s.labels.set_page_open(false);
            set_open_menu(s, (!open).then_some(ShellMenu::SidebarDisplay))
        });
    let mut menu = Menu::new("sidebar-display-menu")
        .label(tr(lang, "表示設定"))
        .trigger(trigger)
        .open(open)
        .min_width(236.)
        .group_label(tr(lang, "グループ化"));
    for &(value, slug, label) in super::settings::SIDEBAR_GROUPINGS {
        menu = menu.item(
            MenuItem::new(tr(lang, label))
                .key(format!("sidebar-grouping-{slug}"))
                .checked(layout.grouping == value)
                .on_select(move |s: &mut State| {
                    s.set_sidebar_grouping(value);
                    set_open_menu(s, None);
                }),
        );
    }
    let sorts = super::settings::sidebar_sorts(layout.grouping);
    if !sorts.is_empty() {
        menu = menu.separator().group_label(tr(lang, "並び順"));
        for &(value, slug, label) in sorts {
            menu = menu.item(
                MenuItem::new(tr(lang, label))
                    .key(format!("sidebar-sort-{slug}"))
                    .checked(layout.effective_sort() == value)
                    .on_select(move |s: &mut State| {
                        s.set_sidebar_sort(value);
                        set_open_menu(s, None);
                    }),
            );
        }
    }
    if crate::sidebar_layout::sidebar_host_entries(state).len() > 1 {
        menu = menu.separator().item(
            MenuItem::new(tr(lang, "ホスト"))
                .key("sidebar-display-host-filter")
                .submenu(host_filter_page(state), state.host_filter_page_open)
                .on_select(|s: &mut State| s.host_filter_page_open = true)
                .on_submenu(|s: &mut State, open| s.host_filter_page_open = open),
        );
    }
    if state.labels.has_catalog() {
        menu = menu.separator().item(
            MenuItem::new(tr(lang, "ラベル"))
                .key("sidebar-display-labels")
                .submenu(sidebar_labels::labels_page(state), state.labels.page_open())
                .on_select(|s: &mut State| s.labels.set_page_open(true))
                .on_submenu(|s: &mut State, open| s.labels.set_page_open(open)),
        );
    }
    menu.separator()
        .item(
            MenuItem::new(tr(lang, "バックグラウンドを表示"))
                .key("sidebar-show-background")
                .checked(layout.show_background)
                .on_select(|s: &mut State| {
                    s.set_sidebar_background(!s.sidebar_layout.show_background);
                    set_open_menu(s, None);
                }),
        )
        .on_close(|s: &mut State| set_open_menu(s, None))
        .build(kit, layer)
}

/// The display menu's Host page: "All hosts" plus each host, toggled as a multi-select.
fn host_filter_page(state: &State) -> Vec<MenuEntry> {
    let lang = state.settings.lang();
    let mut entries = vec![MenuEntry::item(
        MenuItem::new(tr(lang, "すべてのホスト"))
            .key("sidebar-host-filter-all")
            .checked(state.sidebar_layout.host_filters.is_empty())
            .on_select(|state: &mut State| state.clear_sidebar_host_filters()),
    )];
    for (server_id, label) in crate::sidebar_layout::sidebar_host_entries(state) {
        let selected = state.sidebar_layout.host_filters.contains(&server_id);
        let id = server_id.clone();
        entries.push(MenuEntry::item(
            MenuItem::new(label)
                .key(format!("sidebar-host-filter-{server_id}"))
                .checked(selected)
                .on_select(move |state: &mut State| state.toggle_sidebar_host_filter(&id)),
        ));
    }
    entries
}

fn chevron(collapsed: bool, t: &Theme) -> El {
    icon(
        if collapsed {
            &icons::CHEVRON_RIGHT
        } else {
            &icons::CHEVRON_DOWN
        },
        14.,
    )
    .color(t.foreground_muted)
}

fn section_header(
    state: &State,
    key: &str,
    title: &'static str,
    section: Section,
    t: &Theme,
) -> El {
    let collapsed = state.sidebar_layout.collapsed.contains(&section);
    row()
        .key(key)
        .role("button")
        .label(title)
        .expanded(!collapsed)
        .focusable(true)
        .min_h(36.)
        .pl(8.)
        .pr(4.)
        .gap(8.)
        .center_y()
        .radius(6.)
        .hover_fill(t.surface_sidebar_hover)
        .child(chevron(collapsed, t))
        .child(text(title).font(type_scale::sm()).color(t.foreground_muted))
        .on_press(move |s: &mut State| s.toggle_sidebar_section(&section))
}

fn workspace_list(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let mut list = col()
        .key("workspace-agent-list")
        .role("listbox")
        .label("Workspaces")
        .w_full();
    let shortcuts =
        if state.sidebar_numbers && state.command_center.is_none() && !archive::selecting(state) {
            crate::shortcuts::sidebar_workspace_order(state)
        } else {
            Vec::new()
        };
    let cx = ListCx {
        state,
        t,
        kit,
        shortcuts,
        show_hosts: crate::state::multiple_hosts_visible(state),
    };
    let displayed_host = crate::state::displayed_host(state).unwrap_or("");
    for block in display_blocks(state) {
        match block.header {
            Header::Pinned => {
                list.push_child(
                    section_header(
                        state,
                        "sidebar-pinned-header",
                        tr(lang, "固定済み"),
                        Section::Pinned,
                        t,
                    )
                    .mb(4.),
                );
                push_group_rows(
                    &mut list,
                    &cx,
                    &block.rows,
                    RowGroup::Pins(displayed_host),
                    layer,
                );
            }
            Header::Workspaces => {
                list.push_child(
                    row()
                        .w_full()
                        .center_y()
                        .child(
                            section_header(
                                state,
                                "workspaces-section-header",
                                "Workspaces",
                                Section::Workspaces,
                                t,
                            )
                            .grow(1.),
                        )
                        .child(display_menu(state, t, kit, layer)),
                );
            }
            Header::Project(group) => {
                list.push_child(project_block(&cx, &group, &block.rows, layer));
            }
            Header::Status(_) | Header::Unowned => {
                let (key, title) = match block.header {
                    Header::Status(bucket) => bucket.header(lang),
                    _ => ("no-project", tr(lang, "プロジェクトなし")),
                };
                list.push_child(section_header(
                    state,
                    &format!("sidebar-status-{key}"),
                    title,
                    Section::Status(key),
                    t,
                ));
                push_group_rows(
                    &mut list,
                    &cx,
                    &block.rows,
                    RowGroup::Other {
                        key,
                        server_id: displayed_host,
                    },
                    layer,
                );
            }
            Header::Flat => push_group_rows(
                &mut list,
                &cx,
                &block.rows,
                RowGroup::Other {
                    key: "flat",
                    server_id: displayed_host,
                },
                layer,
            ),
        }
    }

    let menu_target = state
        .row_menu
        .as_ref()
        .and_then(|menu| menu.point.map(|point| (menu.workspace_id.clone(), point)));
    let list = row_context_menu(state, list, menu_target, t, kit, layer);

    col()
        .key("navigation-scroll")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .px(8.0)
        .pt(2.0)
        .pb(16.0)
        .scroll(ScrollSpec::default())
        .child(list)
        .children(recently_archived(state, t))
        .with_scroll_bar(t)
}

// Keep the preview outside the active listbox and its menu and drag targets.
fn recently_archived(state: &State, t: &Theme) -> Option<El> {
    if state.sidebar_archived.is_empty() {
        return None;
    }
    let lang = state.settings.lang();
    let section = Section::Status("recently-archived");
    let collapsed = state.sidebar_layout.collapsed.contains(&section);
    let mut group = col().key("sidebar-archived").w_full().child(section_header(
        state,
        "sidebar-archived-header",
        tr(lang, "最近アーカイブ"),
        section,
        t,
    ));
    if collapsed {
        return Some(group);
    }

    let pending = &state.history_controls.recovery.restoring;
    for ws in &state.sidebar_archived {
        let id = ws.workspace_id.clone();
        let label = if pending.as_ref().is_some_and(|(target, _)| target == &id) {
            tr(lang, "アーカイブを解除中")
        } else {
            tr(lang, "アーカイブを解除")
        };
        let restore = move |state: &mut State| sidebar_actions::recover_workspace(state, &id);
        let button = icon_button(
            format!("sidebar-unarchive-{}", ws.workspace_id),
            &icons::ROTATE_CCW_CLOCK,
            label,
            22.,
            metrics::ICON_SM,
            t.foreground_muted,
            t,
        )
        .disabled(pending.is_some())
        .group_opacity(0., 1.)
        .on_press(restore.clone());
        let titles = col()
            .grow(1.)
            .shrink()
            .min_w(0.)
            .child(
                text(ws.name.clone())
                    .font(type_scale::base())
                    .color(t.foreground)
                    .truncate(),
            )
            .child(
                text(ws.project_name.clone())
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .truncate(),
            );
        group.push_child(
            row()
                .key(format!("sidebar-archived-{}", ws.workspace_id))
                .role("button")
                .label(format!("{}, {}", ws.name, ws.project_name))
                .help(label)
                .focusable(true)
                .disabled(pending.is_some())
                .w_full()
                .px(8.)
                .py(4.)
                .gap(8.)
                .center_y()
                .radius(8.)
                .hover_group()
                .hover_fill(t.surface_sidebar_hover)
                .press_fill(t.surface_sidebar_selected)
                .child(icon(&icons::ARCHIVE, metrics::ICON_SM).color(t.foreground_muted))
                .child(titles)
                .child(button)
                .on_press(restore),
        );
    }
    Some(
        group.child(
            nav_row(
                "sidebar-show-all-archived",
                &icons::CHEVRON_RIGHT,
                tr(lang, "アーカイブ済みをすべて表示"),
                false,
                t,
            )
            .on_press(|state: &mut State| {
                state.history_controls.query = rune::TextEdit::new("");
                open_history(state);
            }),
        ),
    )
}

/// What every row of the list draws with.
struct ListCx<'a> {
    state: &'a State,
    t: &'a Theme,
    kit: &'a Kit,
    shortcuts: Vec<String>,
    show_hosts: bool,
}

#[derive(Clone, Copy)]
enum RowGroup<'a> {
    Pins(&'a str),
    Project(&'a ProjectGroup<'a>),
    Other { key: &'a str, server_id: &'a str },
}

/// Project drags start on the header but target the whole section. Rune falls
/// through child targets that reject the payload to their enclosing section.
fn drop_target(mut item: El, target: SidebarDrag, cx: &ListCx<'_>) -> El {
    if let Some((hovered, after)) = &cx.state.sidebar_drop
        && hovered == &target
    {
        item.push_child(
            el().pin(
                Some(0.),
                (!after).then_some(0.),
                Some(0.),
                after.then_some(0.),
            )
            .h(2.)
            .fill(cx.t.accent_bright),
        );
    }
    let accept = target.clone();
    let hover = target.clone();
    item.accepts_payload(move |_: &State, payload| {
        payload
            .downcast_ref::<SidebarDrag>()
            .is_some_and(|source| accept.accepts(source))
    })
    .on_payload_hover(move |s: &mut State, event, _| {
        s.sidebar_drop = event.point().map(|p| (hover.clone(), p.y >= p.h / 2.));
    })
    .on_payload_drop_as(move |s: &mut State, source: &SidebarDrag, p, _| {
        reorder(s, source, &target, p.y >= p.h / 2.);
    })
}

fn push_group_rows(
    list: &mut El,
    cx: &ListCx<'_>,
    visibility: &GroupVisibility<'_>,
    group: RowGroup<'_>,
    layer: &mut Vec<El>,
) {
    let (state, t) = (cx.state, cx.t);
    let lang = state.settings.lang();
    if let Some(workspace) = visibility.leading {
        list.push_child(workspace_row(cx, workspace, group, false, layer));
    }
    for workspace in &visibility.visible {
        list.push_child(workspace_row(cx, workspace, group, true, layer));
    }
    if visibility.can_toggle {
        let group_key = match group {
            RowGroup::Pins(_) => PINNED_GROUP,
            RowGroup::Project(project) => &project.key,
            RowGroup::Other { key, .. } => key,
        };
        let expanded = state.expanded_groups.contains(group_key);
        let key = group_key.to_owned();
        let label = if expanded {
            tr(lang, "表示を減らす")
        } else {
            tr(lang, "さらに表示")
        };
        // Upstream `SidebarGroupToggleRow`: a workspace row's geometry, with the chevron in the
        // status slot so the label sits on the titles' rail.
        list.push_child(
            row()
                .key(format!("group-toggle-{group_key}"))
                .role("button")
                .label(label)
                .expanded(expanded)
                .focusable(true)
                .w_full()
                .min_h(36.0)
                .mb(2.0)
                .py(8.0)
                .pl(8.0)
                .pr(12.0)
                .gap(8.0)
                .center_y()
                .radius(8.0)
                .hover_group()
                .hover_fill(t.surface_sidebar_hover)
                .child(
                    el().size(16.0, 16.0).center().child(
                        icon(
                            if expanded {
                                &icons::CHEVRON_UP
                            } else {
                                &icons::CHEVRON_DOWN
                            },
                            metrics::ICON_SM,
                        )
                        .color(t.foreground_muted)
                        .group_color(t.foreground),
                    ),
                )
                .child(
                    text(label)
                        .font(type_scale::base())
                        .color(t.foreground_muted)
                        .group_color(t.foreground)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                )
                .on_press(move |state: &mut State| toggle_group_expanded(state, &key)),
        );
    }
}

/// The row context menu, opened at a secondary press on a row.
fn row_context_menu(
    state: &State,
    list: El,
    target: Option<(String, PointerPress)>,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let point = target.as_ref().map(|(_, point)| *point);
    let menu = context_menu("workspace-context-menu", list, point)
        .label(tr(lang, "ワークスペースアクション"));
    let menu = match target.and_then(|(id, _)| state.workspaces.iter().find(|w| w.id == id)) {
        Some(workspace) => sidebar_rows::menu(state, menu, workspace, t, kit),
        None => menu,
    };
    menu.on_close(sidebar_actions::close_row_menu)
        .build(kit, layer)
        .w_full()
}

fn identity_color(key: &str) -> Color {
    let value = IDENTITY_COLORS[identity_color_index(key)];
    hex(&format!("#{value:06x}")).unwrap_or(Color::BLACK)
}

/// Upstream's 16 pt letter avatar: a 4 pt-radius square in the project's identity colour.
fn project_avatar(key: &str, name: &str) -> El {
    el().size(16.0, 16.0)
        .radius(4.0)
        .center()
        .fill(identity_color(key))
        .child(
            text(project_initial(name))
                .font(AVATAR_TEXT)
                .color(Color::WHITE),
        )
}

fn project_block(
    cx: &ListCx<'_>,
    group: &ProjectGroup<'_>,
    visibility: &GroupVisibility<'_>,
    layer: &mut Vec<El>,
) -> El {
    let (state, t, kit) = (cx.state, cx.t, cx.kit);
    let lang = state.settings.lang();
    let section = Section::Project(group.avatar_key.clone());
    let collapsed = state.sidebar_layout.collapsed.contains(&section);
    let current_group =
        group.server_id.is_empty() || group.server_id == crate::state::displayed_host_id(state);
    let editor = current_group
        .then(|| project_menu::editor(state, &group.key, kit))
        .flatten();
    let drag = (current_group && editor.is_none() && !archive::selecting(state))
        .then(|| SidebarDrag::Project(group.avatar_key.clone()));
    let mut header = row()
        .key(format!("project-{}", group.key))
        .role("group")
        .label(group.name.clone())
        .hover_group()
        .w_full()
        .min_h(36.0)
        .padding(8.0)
        .mb(4.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .child(
            el().key(format!("project-collapse-{}", group.key))
                .role("button")
                .label(trf(lang, "{0}を開閉", &[&group.name]))
                .expanded(!collapsed)
                .focusable(true)
                .size(16., 20.)
                .center()
                .radius(4.)
                .hover_fill(t.interaction_highlight)
                .child(chevron(collapsed, t))
                .on_press(move |s: &mut State| s.toggle_sidebar_section(&section)),
        )
        .child(
            el().size(16.0, 20.0).center().child(
                current_group
                    .then(|| {
                        state
                            .row_actions
                            .project
                            .icons
                            .image(&group.key)
                            .map(|image| el().size(16., 16.).radius(4.).pixels(image.pixels()))
                    })
                    .flatten()
                    .unwrap_or_else(|| project_avatar(&group.avatar_key, &group.name)),
            ),
        )
        .child(editor.unwrap_or_else(|| {
            text(group.name.clone())
                .font(type_scale::base())
                .color(t.foreground_muted)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate()
        }));
    if current_group {
        let project_id = group.key.clone();
        let root_path = group.root_path.clone();
        let add = el()
            .key(format!("project-{}-new-workspace", group.key))
            .role("button")
            .label(trf(lang, "{0}の新しいワークスペースを作成", &[&group.name]))
            .help(tr(lang, "新しいワークスペース"))
            .focusable(true)
            .size(24.0, 24.0)
            .center()
            .radius(6.0)
            .hover_fill(t.interaction_highlight)
            .group_opacity(0.0, 1.0)
            .child(icon(&icons::PLUS, 15.0).color(t.foreground_muted))
            .on_press(move |state: &mut State| {
                create_workspace_in_project(state, &project_id, &root_path)
            });
        let secondary_id = group.key.clone();
        header = header
            .child(
                row()
                    .mr(-6.0)
                    .child(project_menu::button(state, group, t, kit, layer))
                    .child(add),
            )
            .on_secondary_press(move |s: &mut State, point: PointerPress, _: &mut Tx| {
                project_menu::open(s, &secondary_id, Some(point))
            });
    }
    let mut block = col()
        .key(format!("project-block-{}", group.key))
        .w_full()
        .pb(12.0);
    if let Some(target) = drag {
        block.push_child(header.drag_payload(target.clone()));
        block = drop_target(block, target, cx);
    } else {
        block.push_child(header);
    }
    if !collapsed {
        if group.workspaces.is_empty() {
            if current_group {
                block.push_child(ghost_row(group, t, lang));
            }
        } else {
            push_group_rows(&mut block, cx, visibility, RowGroup::Project(group), layer);
        }
    }
    block
}

/// Upstream's `NewWorkspaceGhostRow`, shown for a project without workspaces.
fn ghost_row(group: &ProjectGroup<'_>, t: &Theme, lang: Lang) -> El {
    let project_id = group.key.clone();
    let root_path = group.root_path.clone();
    row()
        .key(format!("project-{}-ghost-new-workspace", group.key))
        .role("button")
        .label(trf(lang, "{0}の新しいワークスペースを作成", &[&group.name]))
        .focusable(true)
        .hover_group()
        .w_full()
        .min_h(36.0)
        .pl(16.0)
        .pr(12.0)
        .py(8.0)
        .mb(2.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .hover_fill(t.surface_sidebar_hover)
        .child(
            icon(&icons::PLUS, metrics::ICON_SM)
                .color(t.foreground_muted)
                .group_color(t.foreground),
        )
        .child(
            text(tr(lang, "新しいワークスペース"))
                .font(type_scale::base())
                .color(t.foreground_muted)
                .group_color(t.foreground),
        )
        .on_press(move |state: &mut State| {
            create_workspace_in_project(state, &project_id, &root_path)
        })
}

fn kind_icon(kind: WorkspaceKind) -> &'static Icon {
    match kind {
        WorkspaceKind::LocalCheckout => &icons::MONITOR,
        WorkspaceKind::Worktree => &icons::FOLDER_GIT_2,
        WorkspaceKind::Directory => &icons::FOLDER,
    }
}

/// Upstream `WorkspaceStatusIndicator` in the 16×20 status slot. An idle row keeps a muted dot
/// (upstream `idleStatusDot`) so the rail has an edge to read against.
fn status_glyph(key: &str, bucket: StatusBucket, kind: WorkspaceKind, t: &Theme) -> El {
    match bucket {
        StatusBucket::Done => el()
            .size(6.0, 6.0)
            .radius(3.0)
            .fill(t.foreground_extra_muted)
            .opacity(0.3),
        StatusBucket::Running => super::workspace::running_ring(key, 12.0, t),
        StatusBucket::NeedsInput => el()
            .size(12.0, 12.0)
            .center()
            .radius(6.0)
            .fill(t.status_dot_warning)
            .child(icon(&icons::CIRCLE_ALERT, 12.0).color(t.surface0)),
        StatusBucket::Attention => el().size(6.0, 6.0).radius(3.0).fill(t.status_dot_success),
        StatusBucket::Failed => el()
            .size(14.0, 14.0)
            .child(icon(kind_icon(kind), metrics::ICON_SM).color(t.foreground_muted))
            .child(
                el().pin(None, None, Some(-1.0), Some(-1.0))
                    .size(8.0, 8.0)
                    .radius(4.0)
                    .fill(t.status_dot_danger)
                    .border(1.0, t.surface0),
            ),
    }
}

/// A pinned row's status, as a 12 pt badge on the project avatar's bottom-right corner.
fn avatar_badge(key: &str, bucket: StatusBucket, backdrop: Color, t: &Theme) -> Option<El> {
    let inner = match bucket {
        StatusBucket::Done => return None,
        StatusBucket::Running => super::workspace::running_ring(key, 10.0, t),
        StatusBucket::NeedsInput => icon(&icons::CIRCLE_ALERT, 10.0).color(t.status_dot_warning),
        StatusBucket::Attention => el().size(6.0, 6.0).radius(3.0).fill(t.status_dot_success),
        StatusBucket::Failed => el().size(6.0, 6.0).radius(3.0).fill(t.status_dot_danger),
    };
    Some(
        el().pin(None, None, Some(-4.0), Some(-4.0))
            .size(12.0, 12.0)
            .center()
            .radius(6.0)
            .fill(backdrop)
            .child(inner),
    )
}

fn meta_text(value: String, color: Color) -> El {
    text(value).font(type_scale::sm()).color(color)
}

fn meta_separator(t: &Theme) -> El {
    text("·")
        .font(type_scale::sm())
        .color(t.foreground_extra_muted)
}

/// The meta line: branch, pull request and checks, separated by dots (upstream
/// `WorkspaceMetaRow`). `None` when it has nothing to show.
fn meta_row(
    state: &State,
    workspace: &Workspace,
    row_key: &str,
    host_label: Option<&str>,
    t: &Theme,
) -> Option<El> {
    let lang = state.settings.lang();
    let mut items: Vec<El> = Vec::new();
    let prefs = state.settings.sidebar_row_items;
    if let Some(branch) = workspace.branch.as_ref().filter(|_| prefs.branch) {
        items.push(
            row()
                .key(format!("{row_key}-branch"))
                .gap(3.0)
                .center_y()
                .shrink()
                .min_w(0.0)
                .child(icon(&icons::GIT_BRANCH, metrics::ICON_XS).color(t.foreground_muted))
                .child(
                    meta_text(branch.clone(), t.foreground_muted)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    if prefs.project && !workspace.project_name.is_empty() {
        items.push(
            meta_text(workspace.project_name.clone(), t.foreground_muted)
                .key(format!("{row_key}-project"))
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    if prefs.host
        && let Some(host_label) = host_label.filter(|label| !label.is_empty())
    {
        items.push(
            meta_text(host_label.to_owned(), t.foreground_muted)
                .key(format!("{row_key}-host"))
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    if let Some(pull_request) = &workspace.pull_request {
        if prefs.change_request {
            let (glyph, color) = match pull_request.state {
                PrState::Open => (&icons::GIT_PULL_REQUEST, t.status_success),
                PrState::Merged => (&icons::GIT_MERGE, t.status_merged),
                PrState::Closed => (&icons::GIT_PULL_REQUEST_CLOSED, t.status_danger),
            };
            let number = pull_request
                .number
                .map(|number| number.to_string())
                .unwrap_or_default();
            let label = format!("{number}{}", pull_request.state.badge_suffix(lang));
            let url = pull_request.url.clone();
            items.push(
                row()
                    .key(format!("{row_key}-pr"))
                    .role("link")
                    .focusable(true)
                    .cursor(rune::Cursor::Pointer)
                    .radius(4.0)
                    .hover_fill(t.interaction_highlight)
                    .on_press(move |state: &mut State| {
                        sidebar_actions::open_pr_link(state, &url);
                    })
                    .label(trf(
                        lang,
                        "プルリクエスト {0} {1}",
                        &[&number, pull_request.state.label(pull_request.draft, lang)],
                    ))
                    .gap(3.0)
                    .center_y()
                    .child(icon(glyph, metrics::ICON_XS).color(color))
                    .child(meta_text(label, t.foreground_muted).group_color(t.foreground)),
            );
        }
        let display = state.settings.sidebar_checks_display;
        if let Some(checks) = pull_request.checks.filter(|_| display != Checks::None) {
            let (glyph, color) = match checks {
                CheckSummary::Passed => (&icons::CIRCLE_CHECK, t.status_success),
                CheckSummary::Failed => (&icons::CIRCLE_X, t.status_danger),
                CheckSummary::Running => (&icons::LOADER_CIRCLE, t.status_warning),
            };
            items.push(
                row()
                    .key(format!("{row_key}-checks"))
                    .role("text")
                    .label(checks.a11y_label(lang))
                    .gap(3.0)
                    .center_y()
                    .child(icon(glyph, metrics::ICON_XS).color(color))
                    .children(
                        (display == Checks::IconAndText)
                            .then(|| meta_text(checks.label(lang).to_owned(), color)),
                    ),
            );
        }
    }
    if prefs.services
        && let Some(scripts) = state.setup.scripts.get(&workspace.id)
    {
        use paseo_protocol::{
            WorkspaceScriptHealth, WorkspaceScriptLifecycle, WorkspaceScriptType,
        };
        let unhealthy = Some(WorkspaceScriptHealth::Unhealthy);
        if let Some(service) = scripts
            .iter()
            .filter(|s| {
                s.lifecycle == WorkspaceScriptLifecycle::Running
                    && s.kind == WorkspaceScriptType::Service
            })
            .min_by_key(|s| s.health.0 != unhealthy)
        {
            let (label, glyph, name) = if service.health.0 == unhealthy {
                ("サービス {0} 異常", t.status_danger, t.status_danger)
            } else {
                ("サービス {0} 実行中", t.status_success, t.foreground_muted)
            };
            items.push(
                row()
                    .key(format!("{row_key}-service"))
                    .role("text")
                    .label(trf(lang, label, &[&service.script_name]))
                    .gap(3.0)
                    .center_y()
                    .shrink()
                    .min_w(0.0)
                    .child(icon(&icons::GLOBE, metrics::ICON_XS).color(glyph))
                    .child(
                        meta_text(service.script_name.clone(), name)
                            .shrink()
                            .min_w(0.0)
                            .truncate(),
                    ),
            );
        }
    }
    let chips = if prefs.labels {
        sidebar_labels::chips(state, workspace, t)
    } else {
        Vec::new()
    };
    if !chips.is_empty() {
        items.push(
            row()
                .gap(8.0)
                .center_y()
                .ml(if items.is_empty() { -6.0 } else { 0.0 })
                .shrink()
                .min_w(0.0)
                .clip_rounded(0.0)
                .children(chips),
        );
    }
    if items.is_empty() {
        return None;
    }
    let mut line = row()
        .key(format!("{row_key}-meta"))
        .w_full()
        .min_w(0.0)
        .h(16.0_f32.max(type_scale::sm().line_height))
        .gap(6.0)
        .center_y();
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            line.push_child(meta_separator(t));
        }
        line.push_child(item);
    }
    Some(line)
}

/// A workspace row (upstream `SidebarWorkspaceRowContent`): status slot (or, pinned, the project
/// avatar with a status badge), title, trailing diff stat, then the meta line. The "…" menu
/// shows while hovered; a secondary press opens the same menu at the pointer.
fn workspace_row(
    cx: &ListCx<'_>,
    workspace: &Workspace,
    group: RowGroup<'_>,
    draggable: bool,
    layer: &mut Vec<El>,
) -> El {
    let (state, t, kit) = (cx.state, cx.t, cx.kit);
    let lang = state.settings.lang();
    let pinned = matches!(group, RowGroup::Pins(_));
    let fallback_host = match group {
        RowGroup::Pins(host) => host,
        RowGroup::Project(project) => project.server_id.as_str(),
        RowGroup::Other { server_id, .. } => server_id,
    };
    let host = crate::sidebar_model::workspace_host(workspace, fallback_host);
    let displayed_host = crate::state::displayed_host_id(state);
    let row_key = crate::sidebar_layout::workspace_row_key(workspace, host, &displayed_host);
    let current = host.is_empty() || host == displayed_host;
    let selecting = current && archive::selecting(state);
    let selected = current
        && if selecting {
            archive::selected(state, &workspace.id)
        } else {
            workspace.id == state.selected_workspace
        };
    let busy = current && archive::row_busy(state, workspace);
    let bucket = effective_status(workspace);
    let backdrop = if selected {
        t.surface_sidebar_selected
    } else {
        t.surface_sidebar
    };
    let hovered = if selected {
        t.surface_sidebar_selected
    } else {
        t.surface_sidebar_hover
    };
    let title = match state.settings.workspace_title_source {
        WorkspaceTitleSource::Title => workspace.display_title(),
        WorkspaceTitleSource::Branch => workspace
            .branch
            .as_deref()
            .unwrap_or(workspace.display_title()),
    }
    .to_owned();
    let mut a11y = format!("{title}, {}", workspace.project_name);
    if bucket != StatusBucket::Done {
        a11y.push_str(&format!(", {}", bucket.label(lang)));
    }

    let status_key = format!("{row_key}-status");
    let mut slot = el().size(16.0, 20.0).center();
    if selecting {
        let border = if selected {
            "#20744a"
        } else if t.dark {
            "#2F3534"
        } else {
            "#ececf1"
        };
        let border = hex(border).unwrap_or(t.border);
        let mut check = el()
            .size(15.0, 15.0)
            .radius(2.0)
            .border(1.5, border)
            .center()
            .key(format!("{row_key}-checkbox"))
            .role("checkbox")
            .checked(selected)
            .label(title.clone());
        if selected {
            check = check
                .fill(border)
                .child(icon(&icons::SELECTION_CHECK, 11.0).color(Color::WHITE));
        }
        slot.push_child(check);
    } else if pinned {
        let key = crate::sidebar_model::project_avatar_key(
            &crate::sidebar_model::project_key(workspace),
            &state.projects,
        );
        let mut avatar = project_avatar(&key, &workspace.project_name);
        if let Some(badge) = avatar_badge(&status_key, bucket, backdrop, t) {
            avatar.push_child(badge);
        }
        slot.push_child(avatar);
    } else {
        slot.push_child(status_glyph(&status_key, bucket, workspace.kind, t));
    }
    let slot = slot.key(status_key);

    let title_ink = if selected {
        t.foreground
    } else {
        t.foreground.alpha(0.76)
    };
    let rename = current
        .then(|| sidebar_rows::rename_field(state, workspace, t, kit))
        .flatten();
    let actions = current && !selecting && !busy && rename.is_none();
    let menu_open = current
        && state
            .row_menu
            .as_ref()
            .is_some_and(|m| m.workspace_id == workspace.id);
    let mut title_row = row().w_full().gap(8.0).child(rename.unwrap_or_else(|| {
        text(title)
            .key(format!("{row_key}-title"))
            .font(type_scale::base())
            .color(title_ink)
            .group_color(t.foreground)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .truncate()
    }));
    let shortcut = current
        .then(|| {
            cx.shortcuts
                .iter()
                .take(9)
                .position(|id| id == &workspace.id)
        })
        .flatten();
    if let Some(index) = shortcut {
        title_row.push_child(
            el().key(format!("{row_key}-shortcut"))
                .size(18., 18.)
                .center()
                .radius(4.)
                .border(1., t.surface2)
                .fill(t.surface0)
                .child(
                    text((index + 1).to_string())
                        .font(type_scale::sm_medium())
                        .color(t.foreground_muted),
                ),
        );
    } else if state.settings.sidebar_workspace_trailing == Trailing::Timestamp {
        if let Some(age) = workspace
            .status_entered_at
            .as_deref()
            .and_then(|at| crate::sidebar_model::compact_age(at, state.sidebar_now_ms))
        {
            title_row.push_child(
                text(age)
                    .key(format!("{row_key}-timestamp"))
                    .font(type_scale::sm())
                    .h(20.0)
                    .color(if selected {
                        t.foreground
                    } else {
                        t.foreground_extra_muted
                    })
                    .group_color(t.foreground)
                    .opacity(if busy { 0.0 } else { 1.0 }),
            );
        }
    } else if let Some(diff) = workspace
        .diff_stat
        .filter(|_| state.settings.sidebar_workspace_trailing == Trailing::Diff)
    {
        title_row.push_child(
            row()
                .key(format!("{row_key}-diff"))
                .role("text")
                .label(trf(
                    lang,
                    "追加 {0} 行、削除 {1} 行",
                    &[&diff.additions.to_string(), &diff.deletions.to_string()],
                ))
                .h(20.0_f32.max(type_scale::sm().line_height))
                .gap(4.0)
                .center_y()
                .child(
                    text(format!("+{}", compact_count(diff.additions)))
                        .font(type_scale::sm())
                        .color(t.status_success),
                )
                .child(
                    text(format!("-{}", compact_count(diff.deletions)))
                        .font(type_scale::sm())
                        .color(t.status_danger),
                )
                .opacity(if busy { 0.0 } else { 1.0 }),
        );
    }
    // Upstream's content column: the title row with the meta line directly under it.
    let mut content = col().grow(1.0).shrink().min_w(0.0).child(title_row);
    if current && let Some(error) = sidebar_rows::rename_error(state, &workspace.id) {
        content.push_child(
            text(error.to_owned())
                .key(format!("{row_key}-rename-error"))
                .role("alert")
                .font(type_scale::sm())
                .color(t.status_danger)
                .w_full()
                .wrap(),
        );
    }
    let host_label = cx
        .show_hosts
        .then(|| crate::state::host_label_for(state, host));
    if let Some(meta) = meta_row(state, workspace, &row_key, host_label.as_deref(), t) {
        content.push_child(meta);
    }

    let workspace_id = workspace.id.clone();
    let secondary_id = workspace.id.clone();
    let host_id = host.to_owned();
    let mut entry = row()
        .key(row_key.clone())
        .role("option")
        .label(a11y)
        .checked(selected)
        .focusable(true)
        .hover_group()
        .w_full()
        .min_h(36.0)
        .mb(2.0)
        .py(8.0)
        .pl(8.0)
        .pr(12.0)
        .gap(8.0)
        .radius(8.0)
        .fill(if selected || menu_open {
            hovered
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(hovered)
        .child(if busy { slot.opacity(0.5) } else { slot })
        .child(if busy { content.opacity(0.5) } else { content });
    if busy {
        return entry.child(
            el().key(format!("{row_key}-archiving"))
                .label(tr(lang, "アーカイブ中..."))
                .pin(None, Some(8.0), Some(8.0), None)
                .size(22.0, 20.0)
                .center()
                .fill(backdrop)
                .child(rune_kit::Loader::new().size(14.0).build(kit)),
        );
    }
    if actions {
        if shortcut.is_none() {
            entry.push_child(row_menu_button(state, workspace, hovered, t, kit, layer));
        }
        let drag = match group {
            RowGroup::Pins(_) => Some(SidebarDrag::Pin(workspace.id.clone())),
            RowGroup::Project(project)
                if !workspace.project_id.is_empty()
                    && state.sidebar_layout.effective_sort()
                        == crate::sidebar_layout::Sort::Manual =>
            {
                Some(SidebarDrag::Child(
                    project.avatar_key.clone(),
                    workspace.id.clone(),
                ))
            }
            _ => None,
        };
        if draggable && let Some(target) = drag {
            entry = drop_target(entry.drag_payload(target.clone()), target, cx);
        }
    }
    let entry = entry.on_press_tx(move |state: &mut State, tx| {
        let mods = tx.mods();
        let shift =
            mods.shift && (archive::selecting(state) || !(mods.ctrl || mods.cmd || mods.logo));
        if current {
            if !archive::press(state, &workspace_id, shift) {
                open_workspace(state, &workspace_id);
            }
        } else {
            open_host_workspace(state, &host_id, &workspace_id);
        }
    });
    if current {
        entry.on_secondary_press(
            move |state: &mut State, point: PointerPress, _tx: &mut Tx| {
                open_row_menu(state, &secondary_id, Some(point));
            },
        )
    } else {
        entry
    }
}

/// The row's "…" (upstream kebab): over the trailing slot while the row is hovered.
fn row_menu_button(
    state: &State,
    workspace: &Workspace,
    backdrop: Color,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let open = state
        .row_menu
        .as_ref()
        .is_some_and(|menu| menu.workspace_id == workspace.id && menu.point.is_none());
    let workspace_id = workspace.id.clone();
    let archive_id = workspace.id.clone();
    let button = icon_button(
        format!("workspace-{}-archive", workspace.id),
        &icons::ARCHIVE,
        tr(lang, "ワークスペースをアーカイブ"),
        18.0,
        metrics::ICON_SM,
        t.foreground_muted,
        t,
    )
    .on_press(move |state: &mut State| archive::archive(state, &archive_id));
    let trigger = el()
        .key(format!("workspace-{}-menu-button", workspace.id))
        .role("button")
        .label(tr(lang, "ワークスペースアクション"))
        .focusable(true)
        .size(18.0, 18.0)
        .center()
        .radius(4.0)
        .hover_fill(t.interaction_highlight)
        .expanded(open)
        .child(icon(&icons::ELLIPSIS_VERTICAL, metrics::ICON_SM).color(t.foreground_muted))
        .on_press(move |state: &mut State| {
            if state
                .row_menu
                .as_ref()
                .is_some_and(|menu| menu.workspace_id == workspace_id && menu.point.is_none())
            {
                sidebar_actions::close_row_menu(state);
            } else {
                open_row_menu(state, &workspace_id, None);
            }
        });
    let menu = Menu::new(format!("workspace-{}-menu", workspace.id))
        .label(tr(lang, "ワークスペースアクション"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::BottomEnd);
    let menu = if open {
        sidebar_rows::menu(state, menu, workspace, t, kit)
    } else {
        menu
    };
    let kebab = menu
        .on_close(sidebar_actions::close_row_menu)
        .build(kit, layer);
    let visible = state
        .row_menu
        .as_ref()
        .is_some_and(|m| m.workspace_id == workspace.id);
    // Upstream's 48 pt trailing scrim plus the archive button and its gap. Only
    // the first 55% of the original width fades, keeping both controls opaque.
    let fade = 48.0 * 0.55 / 74.0;
    row()
        .pin(None, Some(8.0), Some(6.0), None)
        .h(20.0)
        .center_y()
        .gap(8.0)
        .pl(30.0)
        .linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [
                (0.0, backdrop.alpha(0.0)),
                (fade, backdrop),
                (1.0, backdrop),
            ],
        )
        .child(button)
        .child(kebab)
        .group_opacity(if visible { 1.0 } else { 0.0 }, 1.0)
}

/// Upstream `UsageMeter`'s tone fill: success until the window warns.
fn tone_color(tone: UsageTone, t: &Theme) -> Color {
    match tone {
        UsageTone::Default => t.status_success,
        UsageTone::Warning => t.status_warning,
        UsageTone::Danger => t.status_danger,
    }
}

fn usage_glyph(glyph: UsageGlyph) -> &'static Icon {
    match glyph {
        UsageGlyph::Claude => &icons::ASTERISK,
        UsageGlyph::Generic => &icons::GAUGE,
    }
}

/// A 6 pt usage meter (upstream `UsageMeter`): `surface3` track with a `fill` bar.
fn meter(percent: f64, fill: Color, t: &Theme) -> El {
    let fraction = (percent / 100.0).clamp(0.0, 1.0) as f32;
    let mut track = row().h(6.0).radius(3.0).fill(t.surface3).clip_rounded(3.0);
    if fraction > 0.0 {
        track.push_child(el().h_full().w_frac(fraction).radius(3.0).fill(fill));
    }
    track
}

/// Upstream `MIN_METER_WIDTH` and `METER_GAP` (`usage/pinned.ts`).
const MIN_METER_WIDTH: f32 = 16.0;
const METER_GAP: f32 = 4.0;

fn usage_width(value: &str) -> f32 {
    rune::text::measure(value, &[], type_scale::sm(), None).0
}

fn footer_layout(sources: &[PinnedUsageSource], available: f32) -> UsageLayout {
    let (mut values, mut labels, mut compact, mut meters) = (0., 0., 0., 0);
    for (i, source) in sources.iter().enumerate() {
        values += metrics::ICON_SM + if i == 0 { 0. } else { 12. };
        if source.has_error {
            values += 4. + metrics::ICON_XS
        }
        for (j, v) in source.values.iter().enumerate() {
            values += usage_width(&v.value_text) + if j == 0 { 6. } else { 8. };
            let extra = |label: &str| {
                if label.is_empty() {
                    0.
                } else {
                    usage_width(&format!(" {label}"))
                }
            };
            labels += extra(&v.short_label);
            compact += extra(&compact_period(&v.short_label));
            meters += usize::from(v.percent.is_some());
        }
    }
    usage_layout(available, values + labels, values + compact, values, meters)
}

fn push_usage_source(
    line: &mut El,
    first: bool,
    source: &PinnedUsageSource,
    layout: UsageLayout,
    t: &Theme,
) {
    let mut lead = row()
        .key(format!("usage-source-{}", source.key))
        .gap(4.0)
        .center_y()
        .child(icon(usage_glyph(source.glyph), metrics::ICON_SM).color(t.foreground_muted));
    if !first {
        lead = lead.ml(12.0);
    }
    if source.has_error {
        lead.push_child(icon(&icons::TRIANGLE_ALERT, metrics::ICON_XS).color(t.status_danger));
    }
    line.push_child(lead);
    for (index, value) in source.values.iter().enumerate() {
        // Quiet meters: a row of coloured bars would be noise (upstream `quiet`).
        let gap = if index == 0 { 6. } else { 8. };
        let meter_percent = value.percent.filter(|_| layout == UsageLayout::Meters);
        if let Some(percent) = meter_percent {
            line.push_child(
                meter(percent, t.surface4, t)
                    .key(format!("usage-value-{}", value.key))
                    .grow(1.0)
                    .min_w(MIN_METER_WIDTH)
                    .ml(gap)
                    .mr(METER_GAP),
            );
        }
        let mut label = row().gap(0.0).center_y().child(
            text(value.value_text.clone())
                .font(type_scale::sm())
                .color(t.foreground),
        );
        if meter_percent.is_none() {
            label = label.ml(gap).key(format!("usage-value-{}", value.key));
        }
        let suffix = match layout {
            UsageLayout::Meters | UsageLayout::Labels => value.short_label.clone(),
            UsageLayout::Compact => compact_period(&value.short_label),
            _ => String::new(),
        };
        if !suffix.is_empty() {
            label.push_child(
                text(format!(" {suffix}"))
                    .font(type_scale::sm())
                    .color(t.foreground_muted),
            );
        }
        line.push_child(label);
    }
}

/// The footer's usage row (upstream `UsageSidebarItem`). Hidden when no report has a window.
fn usage_row(state: &State, t: &Theme) -> Option<El> {
    let lang = state.settings.lang();
    if !state.settings.usage_in_sidebar() {
        return None;
    }
    let sources = pinned_usage(&state.usage_reports, &state.settings.usage, lang);
    if sources.is_empty() {
        return None;
    }
    let summary = sources
        .iter()
        .flat_map(|source| {
            source
                .values
                .iter()
                .map(|value| format!("{} {}", value.value_text, value.short_label))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut line = row()
        .key("sidebar-usage-row")
        .role("button")
        .label(trf(lang, "使用状況: {0}", &[&summary]))
        .focusable(true)
        .w_full()
        .min_h(28.0)
        .px(8.0)
        .py(4.0)
        .center_y()
        .radius(8.0)
        .clip_rounded(8.0)
        .hover_fill(t.surface_sidebar_hover)
        .on_press(toggle_usage_popover);
    // The footer and row each have 8 pt horizontal padding.
    let available = rune::memo::layout_with("sidebar-footer", |r| r[2])
        .unwrap_or_else(|| state.visible_sidebar_width())
        - 32.0;
    let layout = footer_layout(&sources, available);
    if layout == UsageLayout::Wrapped {
        let mut groups = row()
            .w_full()
            .min_w(0.)
            .flex_wrap()
            .gaps(4., 12.)
            .max_h(36.)
            .clip_rounded(0.);
        for source in &sources {
            let mut group = row().h(16.).center_y();
            push_usage_source(&mut group, true, source, layout, t);
            groups.push_child(group);
        }
        return Some(line.child(groups));
    }
    for (index, source) in sources.iter().enumerate() {
        push_usage_source(&mut line, index == 0, source, layout, t);
    }
    Some(line)
}

fn usage_pin_button(lang: Lang, key: String, pin: UsagePin, pins: &[UsagePin], t: &Theme) -> El {
    let pinned = pins.contains(&pin);
    icon_button(
        key,
        if pinned { &icons::PIN_OFF } else { &icons::PIN },
        if pinned {
            tr(lang, "ピン留めを解除")
        } else {
            tr(lang, "ピン留め")
        },
        22.,
        metrics::ICON_XS,
        if pinned { t.accent } else { t.foreground_muted },
        t,
    )
    .on_press(move |state: &mut State| {
        let mut current = effective_pins(&state.usage_reports, &state.settings.usage);
        if current.contains(&pin) {
            current.retain(|p| p != &pin)
        } else {
            current.push(pin.clone())
        }
        update_settings(state, |s| s.usage.pins = Some(current));
    })
}

fn usage_pair(label: String, value: String, color: Color, t: &Theme) -> El {
    row()
        .w_full()
        .center_y()
        .gap(4.)
        .child(
            text(label)
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .grow(1.)
                .shrink()
                .min_w(0.)
                .truncate(),
        )
        .child(
            text(value)
                .font(type_scale::sm())
                .color(color)
                .shrink()
                .min_w(0.)
                .truncate(),
        )
}

fn usage_metric(
    lang: Lang,
    header: El,
    percent: Option<f64>,
    tone: UsageTone,
    reset: Option<&str>,
    now: i64,
    t: &Theme,
) -> El {
    let mut item = col().w_full().gap(4.).child(header);
    if let Some(pct) = percent {
        item.push_child(meter(pct, tone_color(tone, t), t).w_full());
    }
    if let Some(label) = reset.and_then(|r| usage_reset_label(r, now, lang)) {
        item.push_child(
            text(label)
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        );
    }
    item
}

fn usage_report_detail(
    lang: Lang,
    report: &UsageReportView,
    display: UsageDisplay,
    pins: &[UsagePin],
    now_ms: i64,
    t: &Theme,
) -> El {
    let mut title = row()
        .gap(6.0)
        .center_y()
        .child(icon(usage_glyph(report.glyph), metrics::ICON_SM).color(t.foreground_muted))
        .child(
            text(report.source_label.clone())
                .font(type_scale::base_medium())
                .color(t.foreground),
        );
    if let Some(plan) = &report.plan_label {
        title.push_child(
            text(plan.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    if let Some(account) = &report.account_label {
        title.push_child(
            text(account.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    let mut detail = col()
        .key(format!("usage-report-{}", report.id))
        .w_full()
        .gap(8.0)
        .child(title);
    if let Some(problem) = &report.problem {
        detail.push_child(
            row()
                .gap(6.0)
                .center_y()
                .child(icon(&icons::TRIANGLE_ALERT, metrics::ICON_XS).color(t.status_danger))
                .child(
                    text(problem.clone())
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .shrink()
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }
    for window in &report.windows {
        let pct = window.display_percent(display);
        let value = pct
            .map(|p| match display {
                UsageDisplay::Used => trf(lang, "{0} 使用済み", &[&format_pct(p)]),
                UsageDisplay::Remaining => trf(lang, "残り {0}", &[&format_pct(p)]),
            })
            .unwrap_or_else(|| "—".into());
        let header =
            usage_pair(window.display_label(lang), value, t.foreground, t).child(usage_pin_button(
                lang,
                format!("usage-pin-{}-{}", report.id, window.id),
                report.window_pin(&window.id),
                pins,
                t,
            ));
        detail.push_child(usage_metric(
            lang,
            header,
            pct,
            window.effective_tone(),
            window.resets_at.as_deref(),
            now_ms,
            t,
        ));
    }
    for balance in &report.balances {
        let header = usage_pair(
            balance.display_label(lang),
            balance.amount(false, lang).unwrap_or_else(|| "—".into()),
            t.foreground,
            t,
        )
        .child(usage_pin_button(
            lang,
            format!("usage-balance-pin-{}-{}", report.id, balance.id),
            report.balance_pin(&balance.id),
            pins,
            t,
        ));
        detail.push_child(usage_metric(
            lang,
            header,
            balance.used_pct(),
            balance.tone.unwrap_or_default(),
            balance.resets_at.as_deref(),
            now_ms,
            t,
        ));
    }
    for item in &report.details {
        let color = match item.tone {
            Some(UsageTone::Warning | UsageTone::Danger) => {
                tone_color(item.tone.unwrap_or_default(), t)
            }
            _ => t.foreground,
        };
        detail.push_child(
            usage_pair(item.label.clone(), item.value.clone(), color, t)
                .key(format!("usage-detail-{}-{}", report.id, item.id)),
        );
    }
    detail
}

fn usage_options(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut options = row().w_full().center_y().gap(6.).child(
        text(tr(lang, "割合"))
            .font(type_scale::sm())
            .color(t.foreground)
            .grow(1.),
    );
    for (key, label, mode) in [
        ("usage-used", tr(lang, "使用済み"), UsageDisplay::Used),
        ("usage-remaining", tr(lang, "残り"), UsageDisplay::Remaining),
    ] {
        let selected = state.settings.usage.display_as == mode;
        options.push_child(
            row()
                .key(key)
                .role("radio")
                .label(label)
                .checked(selected)
                .focusable(true)
                .px(8.)
                .py(4.)
                .radius(6.)
                .hover_fill(t.surface_sidebar_hover)
                .child(
                    text(label)
                        .font(type_scale::sm_medium())
                        .color(if selected {
                            t.accent
                        } else {
                            t.foreground_muted
                        }),
                )
                .on_press(move |state: &mut State| {
                    update_settings(state, |s| s.usage.display_as = mode)
                }),
        );
    }
    let visible = state.settings.usage_in_sidebar();
    let label = tr(lang, "サイドバーに概要を表示");
    col().w_full().gap(6.).child(options).child(
        row()
            .key("usage-show-sidebar")
            .role("switch")
            .label(label)
            .checked(visible)
            .focusable(true)
            .w_full()
            .center_y()
            .child(
                text(label)
                    .font(type_scale::sm())
                    .color(t.foreground)
                    .grow(1.),
            )
            .child(
                row()
                    .w(36.)
                    .h(20.)
                    .padding(2.)
                    .radius(10.)
                    .fill(if visible { t.accent } else { t.surface3 })
                    .child(
                        el().size(16., 16.)
                            .radius(8.)
                            .fill(Color::WHITE)
                            .ml(if visible { 16. } else { 0. }),
                    ),
            )
            .on_press(|state: &mut State| {
                update_settings(state, |s| s.set_usage_in_sidebar(!s.usage_in_sidebar()))
            }),
    )
}

fn usage_details(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    // Leave room above the trigger for the surface padding, gutter and screen edge.
    let available = rune::memo::layout_with("sidebar-footer-icons", |r| r[1]).unwrap_or(520.);
    let mut body = col()
        .max_h((available - 48.).max(0.))
        .key("usage-details")
        .w_full()
        .gap(14.0)
        .child(
            row()
                .w_full()
                .center_y()
                .child(
                    text(tr(lang, "使用状況"))
                        .font(type_scale::base_medium())
                        .color(t.foreground)
                        .grow(1.0),
                )
                .child(
                    icon_button(
                        "usage-refresh",
                        &icons::ROTATE_CW,
                        tr(lang, "更新"),
                        24.0,
                        metrics::ICON_SM,
                        t.foreground_muted,
                        t,
                    )
                    .on_press(sidebar_actions::refresh_usage),
                ),
        );
    body.push_child(usage_options(state, t));
    if let Some(error) = &state.usage_error {
        body.push_child(
            text(trf(lang, "使用状況を更新できません: {0}", &[error]))
                .key("usage-error")
                .font(type_scale::sm())
                .color(t.status_danger)
                .w_full()
                .wrap(),
        );
    }
    let mut reports = state
        .usage_reports
        .iter()
        .filter(|report| report.is_visible(&state.settings.usage))
        .peekable();
    if reports.peek().is_none() {
        body.push_child(
            text(if state.usage_reports.is_empty() {
                tr(lang, "使用状況データがありません")
            } else {
                tr(lang, "表示中の使用量ソースはありません")
            })
            .font(type_scale::sm())
            .color(t.foreground_muted),
        );
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    let pins = effective_pins(&state.usage_reports, &state.settings.usage);
    let mut list = col().w_full().gap(14.);
    for report in reports {
        list.push_child(usage_report_detail(
            lang,
            report,
            state.settings.usage.display_as,
            &pins,
            now_ms,
            t,
        ));
    }
    body.child(
        col()
            .key("usage-report-scroll")
            .w_full()
            .shrink()
            .min_h(0.)
            .scroll(ScrollSpec::default())
            .child(list)
            .with_scroll_bar(t),
    )
}

/// The newest published release from the GitHub Pages update feed (upstream's sidebar
/// update callout, reduced to an indicator). Selecting it opens the release page in the
/// system browser.
fn update_row(state: &State, t: &Theme) -> Option<El> {
    let update = state.available_update.as_ref()?;
    let lang = state.settings.lang();
    let version = format!("v{}", update.version);
    let label = trf(lang, "バージョン {0} が利用可能です", &[&version]);
    let url = update.url.clone();
    Some(
        row()
            .key("sidebar-update")
            .role("button")
            .label(label.clone())
            .help(label)
            .focusable(true)
            .w_full()
            .min_h(28.0)
            .px(8.0)
            .py(4.0)
            .gap(8.0)
            .center_y()
            .radius(8.0)
            .clip_rounded(8.0)
            .hover_fill(t.surface_sidebar_hover)
            .on_press(move |state: &mut State| {
                sidebar_actions::open_help_link(state, &url);
            })
            .child(icon(&icons::DOWNLOAD, metrics::ICON_SM).color(t.accent))
            .child(text(version).font(type_scale::sm()).color(t.foreground)),
    )
}

/// A 28 pt footer icon button with upstream's round hover highlight.
fn footer_button(key: &str, glyph: &'static Icon, label: &str, size: f32, t: &Theme) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .help(label.to_owned())
        .focusable(true)
        .size(metrics::TOOLBAR_BUTTON, metrics::TOOLBAR_BUTTON)
        .center()
        .radius(metrics::TOOLBAR_BUTTON / 2.0)
        .hover_group()
        .hover_fill(t.interaction_highlight)
        .child(
            icon(glyph, size)
                .color(t.foreground_muted)
                .group_color(t.foreground),
        )
}

/// The footer: the usage row over a separator, then upstream's icon line (add project, usage
/// and hosts on the left; help and settings on the right).
fn footer(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let usage_open = state.open_menu == Some(ShellMenu::Usage);
    let add_project = footer_button(
        "sidebar-add-project",
        &icons::FOLDER_PLUS,
        tr(lang, "プロジェクトを追加"),
        metrics::ICON_MD,
        t,
    )
    .on_press(sidebar_actions::add_project);
    let usage_button = footer_button(
        "sidebar-usage",
        &icons::CIRCLE_GAUGE,
        tr(lang, "使用状況"),
        metrics::ICON_MD,
        t,
    )
    .expanded(usage_open)
    .on_press(toggle_usage_popover);
    let usage = Popover::new("usage-popover")
        .label(tr(lang, "使用状況"))
        .trigger(usage_button)
        .open(usage_open)
        .placement(Placement::TopStart)
        .width(320.0);
    let usage = if usage_open {
        usage.child(usage_details(state, t))
    } else {
        usage
    };
    let usage = usage
        .on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer);
    let help = help_menu(state, t, kit, layer);
    let icons_line = row()
        .key("sidebar-footer-icons")
        .w_full()
        .min_h(40.0)
        .px(8.0)
        .py(6.0)
        .gap(2.0)
        .center_y()
        .child(add_project)
        .child(usage)
        .child(host_picker(state, t, kit, layer))
        .child(spacer())
        .child(help)
        .child(
            footer_button(
                "sidebar-settings",
                &icons::SETTINGS,
                tr(lang, "設定"),
                metrics::ICON_MD,
                t,
            )
            .on_press(open_settings),
        );
    let mut footer = col()
        .key("sidebar-footer")
        .w_full()
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border);
    if let Some(usage_row) = usage_row(state, t) {
        footer.push_child(
            col()
                .key("sidebar-footer-rows")
                .w_full()
                .px(8.0)
                .py(6.0)
                .gap(2.0)
                .child(usage_row),
        );
        footer.push_child(separator(t));
    }
    if let Some(update_row) = update_row(state, t) {
        footer.push_child(
            col()
                .key("sidebar-footer-update")
                .w_full()
                .px(8.0)
                .py(6.0)
                .child(update_row),
        );
        footer.push_child(separator(t));
    }
    footer.child(icons_line)
}

/// Upstream `SidebarHelpMenu`: the 問題を報告 links (Discord, GitHub issue) and the app's name
/// and version. Upstream's ヘルプ section (keyboard shortcuts, 新着情報, 診断を実行) and the hosts'
/// daemon versions are not offered (see issues #172–#178).
fn help_menu(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let open = state.open_menu == Some(ShellMenu::Help);
    let trigger = footer_button(
        "sidebar-help",
        &icons::CIRCLE_HELP,
        tr(lang, "ヘルプとサポート"),
        metrics::ICON_MD,
        t,
    )
    .expanded(open)
    .on_press(toggle_help_menu);
    let version = row()
        .key("sidebar-help-version")
        .w_full()
        .px(8.0)
        .py(4.0)
        .gap(8.0)
        .center_y()
        .child(
            text("Paseo")
                .font(type_scale::sm())
                .color(t.foreground_muted),
        )
        .child(spacer())
        .child(
            text(format!("v{}", env!("CARGO_PKG_VERSION")))
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    let mut menu = Menu::new("sidebar-help-menu")
        .label(tr(lang, "ヘルプとサポート"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::TopEnd)
        .min_width(280.0)
        .group_label(tr(lang, "ヘルプ"))
        .item(
            MenuItem::new(tr(lang, "キーボードショートカット"))
                .key("sidebar-help-shortcuts")
                .icon(&icons::KEYBOARD)
                .on_select(|state: &mut State| {
                    set_open_menu(state, None);
                    crate::diagnostics::open_shortcuts(state);
                }),
        )
        .item(
            MenuItem::new(tr(lang, "新着情報"))
                .key("sidebar-help-changelog")
                .icon(&icons::GIFT)
                .on_select(|state: &mut State| {
                    sidebar_actions::open_help_link(state, sidebar_actions::CHANGELOG_URL);
                }),
        )
        .item(
            MenuItem::new(tr(lang, "診断を実行"))
                .key("sidebar-help-diagnostics")
                .icon(&icons::ACTIVITY)
                .on_select(|state: &mut State| {
                    set_open_menu(state, None);
                    crate::diagnostics::collect(state);
                }),
        )
        .separator()
        .group_label(tr(lang, "問題を報告"))
        .item(
            MenuItem::new("Discord")
                .key("sidebar-help-discord")
                .icon(&icons::DISCORD)
                .on_select(|state: &mut State| {
                    sidebar_actions::open_help_link(state, sidebar_actions::DISCORD_URL);
                }),
        )
        .item(
            MenuItem::new(tr(lang, "GitHub Issueを作成"))
                .key("sidebar-help-github")
                .icon(&icons::GITHUB)
                .on_select(|state: &mut State| {
                    sidebar_actions::open_help_link(state, sidebar_actions::GITHUB_ISSUE_URL);
                }),
        )
        .separator()
        .custom(version);
    for (index, hint) in crate::diagnostics::host_versions(state)
        .into_iter()
        .enumerate()
    {
        menu = menu.custom(
            row()
                .key(format!("sidebar-help-host-version-{index}"))
                .w_full()
                .px(8.0)
                .py(4.0)
                .child(
                    text(hint)
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .truncate(),
                ),
        );
    }
    menu.on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer)
}

fn host_picker(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    use super::settings::host;
    use paseo_protocol::HostStatus;

    let lang = state.settings.lang();
    let open = state.open_menu == Some(ShellMenu::Hosts);
    let mut picker = Popover::new("sidebar-host-picker")
        .label(tr(lang, "ホスト"))
        .trigger(host_button(state, t).expanded(open).on_press(open_hosts))
        .open(open)
        .placement(Placement::TopStart)
        .width(328.)
        .padding(6.);
    if open {
        let placeholder = tr(lang, "ホストを検索...");
        let search = rune_kit::TextInput::new(&state.sidebar_host_search)
            .label(placeholder)
            .placeholder(placeholder)
            .on_edit(|s: &mut State| &mut s.sidebar_host_search)
            .build(kit)
            .key("sidebar-host-search")
            .w_full();
        let status = match state.connection {
            ConnectionStatus::Connected { .. } => HostStatus::Online,
            ConnectionStatus::Connecting { .. } => HostStatus::Connecting,
            ConnectionStatus::Disconnected { .. } => HostStatus::Offline,
        };
        let query = state.sidebar_host_search.text.trim().to_lowercase();
        let options = std::iter::once(None)
            .chain(
                state
                    .connected_hosts
                    .iter()
                    .filter(|h| !h.server_id.is_null())
                    .map(Some),
            )
            .filter_map(|h| {
                host::option(
                    state,
                    h,
                    status,
                    t,
                    &query,
                    sidebar_actions::open_host_settings,
                )
            });
        picker = picker.child(search).child(
            col()
                .w_full()
                .max_h(288.)
                .scroll(ScrollSpec::default())
                .children(options)
                .with_scroll_bar(t),
        );
        for (key, label, action) in [
            state.manager_supports("connectedHosts").then_some((
                "sidebar-host-add",
                "ホストを追加",
                sidebar_actions::add_host as fn(&mut State),
            )),
            Some((
                "sidebar-host-manage",
                "ホストを管理",
                sidebar_actions::manage_hosts,
            )),
        ]
        .into_iter()
        .flatten()
        {
            let label = tr(lang, label);
            picker = picker.child(
                host::picker_row(t)
                    .key(key)
                    .label(label)
                    .child(text(label).font(type_scale::base()).color(t.foreground))
                    .on_press(action),
            );
        }
    }
    picker
        .on_close(|s: &mut State| set_open_menu(s, None))
        .build(kit, layer)
}

pub(super) fn connection_status(state: &State, t: &Theme) -> El {
    host_button(state, t).on_press(sidebar_actions::manage_hosts)
}

fn host_button(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let label = state.connection.label(lang);
    let dot = match state.connection {
        ConnectionStatus::Connected { .. } => t.status_dot_success,
        ConnectionStatus::Connecting { .. } => t.status_dot_warning,
        ConnectionStatus::Disconnected { .. } => t.status_dot_danger,
    };
    el().key("sidebar-hosts")
        .role("button")
        .label(tr(lang, "ホスト"))
        .help(crate::state::displayed_host_label(state))
        .focusable(true)
        .size(metrics::TOOLBAR_BUTTON, metrics::TOOLBAR_BUTTON)
        .center()
        .radius(metrics::TOOLBAR_BUTTON / 2.0)
        .hover_group()
        .hover_fill(t.interaction_highlight)
        .child(
            el().key("connection-status")
                .role("status")
                .label(label)
                .size(metrics::TOOLBAR_BUTTON, metrics::TOOLBAR_BUTTON)
                .center()
                .child(
                    icon(&icons::SERVER, 15.0)
                        .color(t.foreground_muted)
                        .group_color(t.foreground),
                )
                .child(
                    el().key("connection-status-dot")
                        .absolute(18.0, 17.0)
                        .size(7.0, 7.0)
                        .radius(3.5)
                        .fill(dot)
                        .border(1.5, t.surface_sidebar),
                ),
        )
}

#[test]
fn usage_footer_layout_uses_rendered_text_width() {
    let state = State::default();
    let lang = state.settings.lang();
    let mut sources = pinned_usage(&state.usage_reports, &state.settings.usage, lang);
    sources.truncate(1);
    sources[0].values.truncate(1);
    let value = &mut sources[0].values[0];
    value.short_label = "iiiiiiiiiiii".into();
    let width = metrics::ICON_SM
        + 6.
        + rune::text::measure(&value.value_text, &[], type_scale::sm(), None).0
        + rune::text::measure(" iiiiiiiiiiii", &[], type_scale::sm(), None).0
        + 20.;
    assert_eq!(footer_layout(&sources, width + 0.1), UsageLayout::Meters);
    assert_eq!(footer_layout(&sources, width - 0.1), UsageLayout::Labels);
}

#[cfg(test)]
mod host_picker_tests {
    use super::*;

    #[test]
    fn connected_hosts_unsupported_hides_add_host() {
        let mut state = State::default();
        state.server_info = Some(crate::state::ServerInfoView::default());
        let spec = crate::spec();
        let mut rt = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 1.0));
        rt.frame(0.);
        rt.click("sidebar-hosts");
        assert!(rt.find("sidebar-host-manage").is_some());
        assert!(rt.find("sidebar-host-add").is_none());
    }
}
