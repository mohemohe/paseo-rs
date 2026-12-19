//! The Settings page (upstream `screens/settings-screen.tsx`). As upstream's settings route does,
//! it replaces the workspace shell: its own 320 pt sidebar starts with "← 戻る" and lists the
//! sections in two groups, このデバイス and ホスト. Plugin
//! management lives only here, under ホスト → プラグイン.

mod about;
pub(crate) mod agent_profiles;
mod appearance;
mod chat;
mod connected_hosts;
mod daemon;
mod devices;
mod gallery;
mod general;
pub(super) mod host;
mod notifications;
mod projects;
mod providers;
pub(crate) mod shortcuts;
pub(crate) mod terminals;
mod tools;
mod usage;
mod workspaces;

use rune::{Color, El, Icon, ScrollSpec, col, el, icon, row, text};

use super::{Chrome, ScrollBarExt, error_banner};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::plugin_view::contribution_lines;
use crate::sidebar_layout::{Grouping, Sort};
use crate::state::{
    ConnectionStatus, MOCK_COUNTER_PANEL_TITLE, MOCK_COUNTER_PLUGIN_ID, PluginActionKind,
    PluginActionState, PluginActionStatus, PluginInstallation, PluginLogRequestState,
    PluginLogStream, PluginStatus, SettingsSection, State, close_settings, reload_plugin,
    select_plugin, select_settings_section, toggle_plugin,
};
use crate::theme::{Theme, metrics, type_scale};

/// Upstream `PageLayout`'s maximum width for a settings detail page.
const PAGE_MAX_WIDTH: f32 = 720.0;

pub(super) fn settings_page(
    state: &State,
    t: &Theme,
    chrome: Chrome,
    system_dark: bool,
    kit: &rune_kit::Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let content = match state.settings_section {
        SettingsSection::General => general::general_page(state, t),
        SettingsSection::Sidebar => sidebar_page(state, t),
        SettingsSection::Chat => chat::chat_page(state, t),
        SettingsSection::Notifications => notifications::notifications_page(state, t),
        SettingsSection::Shortcuts => shortcuts::shortcuts_page(state, t),
        SettingsSection::About => about::about_page(state, t),
        SettingsSection::Appearance => {
            appearance::appearance_page(state, t, system_dark, kit, layer)
        }
        SettingsSection::Daemon => daemon::daemon_page(state, t, kit, layer),
        _ if state.managed_host.is_some() && !state.settings_online() => page(
            "settings-host-offline",
            &host::selected_label(state),
            None,
            t,
        )
        .child(remote_placeholder(
            tr(lang, "このホストはオフラインです"),
            t,
        )),
        SettingsSection::AgentProfiles => config_page(
            state,
            t,
            "settings-agent-profiles",
            tr(lang, "エージェントプロファイル"),
            || agent_profiles::agent_profiles_page(state, t, kit, layer),
        ),
        SettingsSection::Tools => config_page(
            state,
            t,
            "settings-tools",
            tr(lang, "ツールとプロンプト"),
            || tools::tools_page(state, t, kit),
        ),
        SettingsSection::Workspaces => config_page(
            state,
            t,
            "settings-workspaces",
            tr(lang, "ワークスペース"),
            || workspaces::workspaces_page(state, t),
        ),
        SettingsSection::Terminals => config_page(
            state,
            t,
            "settings-terminals",
            tr(lang, "ターミナル"),
            || terminals::terminals_page(state, t, kit),
        ),
        SettingsSection::Providers => providers::providers_page(state, t, kit, layer),
        SettingsSection::Projects => projects::projects_page(state, t),
        SettingsSection::Usage => usage::usage_page(state, t),
        SettingsSection::Devices => devices::devices_page(state, t, kit, layer),
        SettingsSection::Plugins => plugins_page(state, t, kit, layer),
    };
    connected_hosts::dialogs(state, t, kit, layer);
    let mut detail = col()
        .key("settings-detail")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(t.surface0)
        .child(
            el().key("settings-detail-drag")
                .w_full()
                .h(metrics::HEADER_HEIGHT)
                .window_drag(),
        );
    if let Some(error) = &state.visible_error {
        detail.push_child(error_banner(error, t));
    }
    detail.push_child(
        col()
            .key("settings-scroll")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .items_center()
            .scroll(ScrollSpec::default())
            .child(content)
            .with_scroll_bar(t),
    );

    row()
        .key("settings-page")
        .role("region")
        .label(tr(lang, "設定"))
        .w_full()
        .h_full()
        .child(settings_sidebar(state, t, chrome, kit, layer))
        .child(detail)
}

fn settings_sidebar(
    state: &State,
    t: &Theme,
    chrome: Chrome,
    kit: &rune_kit::Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    col()
        .key("settings-sidebar")
        .role("navigation")
        .label(tr(lang, "設定項目"))
        .w(metrics::SIDEBAR_WIDTH)
        .h_full()
        .fill(t.surface_sidebar)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(
            el().key("settings-chrome")
                .w_full()
                .h(metrics::TRAFFIC_LIGHT_HEIGHT)
                .pl(chrome.content_start())
                .window_drag(),
        )
        .child(
            // Upstream's header-variant `SidebarHeaderRow`: a 36 pt strip with its own rule.
            col()
                .key("settings-back-strip")
                .w_full()
                .h(metrics::HEADER_HEIGHT)
                .px(8.0)
                .justify_center()
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .window_drag()
                .child(
                    row()
                        .key("settings-back")
                        .role("button")
                        .label(tr(lang, "戻る"))
                        .focusable(true)
                        .w_full()
                        .h(28.0_f32.max(type_scale::base().line_height))
                        .px(8.0)
                        .gap(8.0)
                        .center_y()
                        .radius(8.0)
                        .hover_fill(t.surface_sidebar_hover)
                        .child(icon(&icons::ARROW_LEFT, metrics::ICON_MD).color(t.foreground_muted))
                        .child(
                            text(tr(lang, "戻る"))
                                .font(type_scale::base())
                                .color(t.foreground_muted),
                        )
                        .on_press(close_settings),
                ),
        )
        .child(
            col()
                .key("settings-sections")
                .role("listbox")
                .label(tr(lang, "設定項目"))
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(nav_group(
                    "settings-group-app",
                    tr(lang, "このデバイス"),
                    None,
                    &[
                        (SettingsSection::General, tr(lang, "一般"), &icons::SETTINGS),
                        (
                            SettingsSection::Appearance,
                            tr(lang, "外観"),
                            &icons::PALETTE,
                        ),
                        (
                            SettingsSection::Sidebar,
                            tr(lang, "サイドバー"),
                            &icons::PANEL_LEFT,
                        ),
                        (
                            SettingsSection::Chat,
                            tr(lang, "チャットとペイン"),
                            &icons::MESSAGE_CIRCLE,
                        ),
                        (
                            SettingsSection::Shortcuts,
                            tr(lang, "ショートカット"),
                            &icons::SQUARE_TERMINAL,
                        ),
                        (
                            SettingsSection::Notifications,
                            tr(lang, "通知"),
                            &icons::CIRCLE_ALERT,
                        ),
                        (SettingsSection::About, tr(lang, "アプリ情報"), &icons::INFO),
                    ],
                    state.settings_section,
                    t,
                ))
                .child(nav_group(
                    "settings-group-host",
                    tr(lang, "ホスト"),
                    Some(host::header(state, t, kit, layer)),
                    &[
                        (
                            SettingsSection::Providers,
                            tr(lang, "プロバイダー"),
                            &icons::BOT,
                        ),
                        (
                            SettingsSection::AgentProfiles,
                            tr(lang, "エージェントプロファイル"),
                            &icons::COPY,
                        ),
                        (
                            SettingsSection::Tools,
                            tr(lang, "ツールとプロンプト"),
                            &icons::SPARKLES,
                        ),
                        (
                            SettingsSection::Projects,
                            tr(lang, "プロジェクト"),
                            &icons::FOLDER_OPEN,
                        ),
                        (
                            SettingsSection::Workspaces,
                            tr(lang, "ワークスペース"),
                            &icons::FOLDER_GIT_2,
                        ),
                        (
                            SettingsSection::Usage,
                            tr(lang, "使用状況"),
                            &icons::CIRCLE_GAUGE,
                        ),
                        (
                            SettingsSection::Terminals,
                            tr(lang, "ターミナル"),
                            &icons::SQUARE_TERMINAL,
                        ),
                        (
                            SettingsSection::Plugins,
                            tr(lang, "プラグイン"),
                            &icons::BLOCKS,
                        ),
                        (
                            SettingsSection::Devices,
                            tr(lang, "デバイス"),
                            &icons::MONITOR,
                        ),
                        (
                            SettingsSection::Daemon,
                            tr(lang, "デーモン"),
                            &icons::SERVER,
                        ),
                    ],
                    state.settings_section,
                    t,
                ))
                .with_scroll_bar(t),
        )
}

type NavItem = (SettingsSection, &'static str, &'static Icon);

/// One settings sidebar group: a muted label, then a row per section (upstream: group margin 8,
/// padding 8, gap 2; rows 28 pt with a 16 pt icon, radius 8).
fn nav_group(
    key: &str,
    label: &str,
    header: Option<El>,
    items: &[NavItem],
    current: SettingsSection,
    t: &Theme,
) -> El {
    let mut group = col()
        .key(key)
        .w_full()
        .my(8.0)
        .px(8.0)
        .gap(2.0)
        .child(
            text(label.to_owned())
                .key(format!("{key}-label"))
                .font(type_scale::base())
                .color(t.foreground_extra_muted)
                .px(8.0)
                .py(4.0),
        )
        .children(header);
    for &(section, title, glyph) in items {
        let slug = section.slug();
        let selected = section == current;
        let ink = if selected {
            t.foreground
        } else {
            t.foreground_muted
        };
        group.push_child(
            row()
                .key(format!("settings-nav-{slug}"))
                .role("option")
                .label(title)
                .checked(selected)
                .focusable(true)
                .w_full()
                .min_h(28.0)
                .px(8.0)
                .py(4.0)
                .gap(8.0)
                .center_y()
                .radius(8.0)
                .fill(if selected {
                    t.surface_sidebar_selected
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if selected {
                    t.surface_sidebar_selected
                } else {
                    t.surface_sidebar_hover
                })
                .child(icon(glyph, metrics::ICON_MD).color(ink))
                .child(text(title).font(type_scale::base()).color(ink))
                .on_press(move |state: &mut State| {
                    if section == SettingsSection::Providers && state.settings_section != section {
                        crate::state::request_host_providers(state);
                    }
                    select_settings_section(state, section);
                }),
        );
    }
    group
}

/// Upstream `PageLayout`: a centred column up to 720 pt with the 26 pt page title.
fn page(key: &str, title: &str, description: Option<&str>, t: &Theme) -> El {
    col()
        .key(key)
        .role("region")
        .label(title.to_owned())
        .w_full()
        .max_w(PAGE_MAX_WIDTH)
        .px(16.0)
        .pt(24.0)
        .pb(16.0)
        .child(
            col()
                .w_full()
                .gap(4.0)
                .mb(24.0)
                .child(
                    text(title.to_owned())
                        .key("settings-title")
                        .font(type_scale::page_title())
                        .color(t.foreground),
                )
                .children(description.map(|description| {
                    text(description.to_owned())
                        .key("settings-description")
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .w_full()
                        .wrap()
                })),
        )
}

/// Upstream `SettingsSection`: a 12 pt muted title over its content, 24 pt below.
pub(crate) fn section(key: impl Into<String>, title: impl Into<String>, t: &Theme) -> El {
    col().key(key).w_full().mb(24.0).child(
        text(title.into())
            .font(type_scale::sm())
            .color(t.foreground_muted)
            .mb(12.0),
    )
}

/// Upstream `SettingsCard`: rows on `surface1` with a 1 pt border and rules between rows.
fn card(key: impl Into<String>, rows: Vec<El>, t: &Theme) -> El {
    col()
        .key(key)
        .w_full()
        .radius(8.0)
        .fill(t.surface1)
        .border(1.0, t.border)
        .clip_rounded(8.0)
        .children(rows.into_iter().enumerate().map(|(index, row)| {
            if index == 0 {
                row
            } else {
                row.border_sides([1.0, 0.0, 0.0, 0.0], t.border)
            }
        }))
}

/// One settings row: a title and an optional hint on the left, the control on the right.
pub(crate) fn setting_row(title: &str, hint: Option<String>, control: Option<El>, t: &Theme) -> El {
    row()
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(4.0)
                .child(
                    text(title.to_owned())
                        .font(type_scale::base())
                        .color(t.foreground)
                        .w_full()
                        .wrap(),
                )
                .children(hint.map(|hint| {
                    text(hint)
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .w_full()
                        .wrap()
                })),
        )
        .children(control)
}

/// A read-only value shown as a row's control.
fn value_text(key: impl Into<String>, value: impl Into<String>, t: &Theme) -> El {
    text(value.into())
        .key(key)
        .font(type_scale::base())
        .color(t.foreground_muted)
        .shrink()
        .wrap()
}

// Shared with the display menu so the options and their labels stay in sync.
pub(crate) const SIDEBAR_GROUPINGS: &[(Grouping, &str, &str)] = &[
    (Grouping::Project, "project", "プロジェクト"),
    (Grouping::Status, "status", "ステータス"),
    (Grouping::None, "none", "なし"),
];

pub(crate) fn sidebar_sorts(grouping: Grouping) -> &'static [(Sort, &'static str, &'static str)] {
    const SORTS: &[(Sort, &str, &str)] = &[
        (Sort::Manual, "manual", "手動"),
        (Sort::Created, "created", "作成日時"),
        (Sort::LastPrompt, "last-prompt", "最後のプロンプト"),
        (Sort::Status, "status", "ステータス"),
        (Sort::StatusChange, "status-change", "ステータス変更"),
    ];
    match grouping {
        Grouping::Project => &SORTS[..3],
        Grouping::None => &SORTS[1..],
        Grouping::Status => &[],
    }
}

fn sidebar_choices<T: Copy + Eq + 'static>(
    lang: Lang,
    key: &str,
    label: &str,
    current: T,
    options: &[(T, &'static str, &'static str)],
    select: fn(&mut State, T),
    t: &Theme,
) -> El {
    let control = row()
        .key(key)
        .role("radiogroup")
        .label(label.to_owned())
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2)
        .children(options.iter().map(|&(value, slug, title)| {
            let title = tr(lang, title);
            let selected = current == value;
            el().key(format!("{key}-{slug}"))
                .role("radio")
                .label(format!("{label}: {title}"))
                .checked(selected)
                .focusable(true)
                .min_h(28.0)
                .px(8.0)
                .center()
                .radius(6.0)
                .fill(if selected {
                    t.surface3
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if selected {
                    t.surface3
                } else {
                    t.surface_hover
                })
                .child(
                    text(title)
                        .font(type_scale::sm_medium())
                        .color(if selected {
                            t.foreground
                        } else {
                            t.foreground_muted
                        }),
                )
                .on_press(move |state: &mut State| select(state, value))
        }));
    setting_row(label, None, Some(control), t)
}

fn sidebar_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let layout = &state.sidebar_layout;
    let mut rows = vec![sidebar_choices(
        lang,
        "settings-sidebar-grouping",
        tr(lang, "グループ化"),
        layout.grouping,
        SIDEBAR_GROUPINGS,
        State::set_sidebar_grouping,
        t,
    )];
    let sorts = sidebar_sorts(layout.grouping);
    if !sorts.is_empty() {
        rows.push(sidebar_choices(
            lang,
            "settings-sidebar-sort",
            tr(lang, "並び順"),
            layout.effective_sort(),
            sorts,
            State::set_sidebar_sort,
            t,
        ));
    }
    let label = tr(lang, "バックグラウンドを表示");
    let background = switch(
        "settings-sidebar-background",
        label,
        layout.show_background,
        false,
        t,
        |state| state.set_sidebar_background(!state.sidebar_layout.show_background),
    );
    rows.push(setting_row(label, None, Some(background), t));
    let reset = el()
        .key("settings-sidebar-reset-width")
        .role("button")
        .label(tr(lang, "サイドバーの幅をリセット"))
        .focusable(true)
        .min_h(28.0)
        .px(12.0)
        .center()
        .radius(6.0)
        .fill(t.surface2)
        .hover_fill(t.surface_hover)
        .child(
            text(tr(lang, "リセット"))
                .font(type_scale::sm_medium())
                .color(t.foreground),
        )
        .on_press(|state: &mut State| state.set_sidebar_width(metrics::SIDEBAR_WIDTH));
    rows.push(setting_row(
        tr(lang, "サイドバーの幅"),
        Some(format!("{} pt", layout.width.round())),
        Some(reset),
        t,
    ));

    use crate::preferences::{
        SidebarChecksDisplay as Checks, SidebarWorkspaceTrailing as Trailing,
        WorkspaceTitleSource as Title,
    };
    use crate::state::update_settings;
    let settings = &state.settings;
    rows.push(sidebar_choices(
        lang,
        "settings-sidebar-title",
        "Title",
        settings.workspace_title_source,
        &[
            (Title::Title, "title", "Title"),
            (Title::Branch, "branch", "Branch name"),
        ],
        |state, value| update_settings(state, |s| s.workspace_title_source = value),
        t,
    ));
    type Item = fn(&mut crate::preferences::SidebarRowItems) -> &mut bool;
    let items: [(&str, &str, Item); 6] = [
        ("branch", "Branch", |i| &mut i.branch),
        ("project", "Project", |i| &mut i.project),
        ("host", "Host", |i| &mut i.host),
        ("changeRequest", "Pull request", |i| &mut i.change_request),
        ("services", "Services", |i| &mut i.services),
        ("labels", "Labels", |i| &mut i.labels),
    ];
    let mut current = settings.sidebar_row_items;
    for (key, label, item) in items {
        let enabled = *item(&mut current);
        let control = switch(
            format!("settings-sidebar-{key}"),
            label,
            enabled,
            false,
            t,
            move |state| {
                update_settings(state, |s| *item(&mut s.sidebar_row_items) = !enabled);
            },
        );
        rows.push(setting_row(label, None, Some(control), t));
    }
    rows.push(sidebar_choices(
        lang,
        "settings-sidebar-checks",
        "Checks",
        settings.sidebar_checks_display,
        &[
            (Checks::IconAndText, "iconAndText", "Icon and text"),
            (Checks::Icon, "icon", "Icon only"),
            (Checks::None, "none", "Hidden"),
        ],
        |state, value| update_settings(state, |s| s.sidebar_checks_display = value),
        t,
    ));
    for (choice, key, label) in [
        (Trailing::Timestamp, "timestamp", "Last activity"),
        (Trailing::Diff, "diff", "Diff stats"),
    ] {
        let enabled = settings.sidebar_workspace_trailing == choice;
        let control = switch(
            format!("settings-sidebar-{key}"),
            label,
            enabled,
            false,
            t,
            move |state| {
                update_settings(state, |s| {
                    s.sidebar_workspace_trailing = if enabled { Trailing::None } else { choice };
                });
            },
        );
        rows.push(setting_row(label, None, Some(control), t));
    }

    page("settings-sidebar-page", tr(lang, "サイドバー"), None, t)
        .child(
            section("settings-sidebar-display", tr(lang, "表示"), t).child(card(
                "settings-sidebar-display-card",
                rows,
                t,
            )),
        )
        .child(
            section("settings-sidebar-footer", tr(lang, "フッター"), t).child(card(
                "settings-sidebar-footer-card",
                sidebar_footer_rows(state, t),
                t,
            )),
        )
}

// Usage is the sole default footer row. Keep the fixed icon strip out of this
// list and leave stored plugin entries in their original slots when moving rows.
fn sidebar_footer_rows(state: &State, t: &Theme) -> Vec<El> {
    let lang = state.settings.lang();
    let mut items = state.settings.sidebar_footer_items.clone();
    if !items.iter().any(|item| item.key == "usage") {
        items.push(crate::preferences::SidebarFooterItem {
            key: "usage".into(),
            visible: true,
        });
    }
    let mut seen = std::collections::HashSet::new();
    let positions: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            !item.key.is_empty()
                && !item.key.starts_with("plugin:")
                && seen.insert(item.key.as_str())
        })
        .map(|(index, _)| index)
        .collect();
    let mut rows = Vec::new();
    for (index, &slot) in positions.iter().enumerate() {
        let item = &items[slot];
        let key = item.key.as_str();
        let usage = key == "usage";
        let (label, visible) = if usage {
            (tr(lang, "使用状況"), state.settings.usage_in_sidebar())
        } else {
            (key, item.visible)
        };
        let mut controls = row().center_y().gap(8.0);
        for (direction, title, glyph, target) in [
            (
                "up",
                tr(lang, "上に移動"),
                &icons::CHEVRON_UP,
                index.checked_sub(1),
            ),
            (
                "down",
                tr(lang, "下に移動"),
                &icons::CHEVRON_DOWN,
                Some(index + 1),
            ),
        ] {
            let destination = target.and_then(|i| positions.get(i)).copied();
            let button = el()
                .key(format!("sidebar-nav-move-{direction}-{key}"))
                .role("button")
                .label(trf(lang, "{0}を{1}", &[label, title]))
                .help(title)
                .disabled(destination.is_none())
                .focusable(destination.is_some())
                .size(metrics::HEADER_BUTTON, metrics::HEADER_BUTTON)
                .center()
                .radius(6.0)
                .opacity(if destination.is_some() { 1.0 } else { 0.5 })
                .child(icon(glyph, metrics::ICON_MD).color(t.foreground_muted));
            controls.push_child(if let Some(other) = destination {
                button
                    .hover_fill(t.interaction_highlight)
                    .on_press(move |state: &mut State| {
                        crate::state::update_settings(state, |settings| {
                            // Materialize the implicit usage row before swapping slots.
                            settings.set_usage_in_sidebar(settings.usage_in_sidebar());
                            if slot.max(other) < settings.sidebar_footer_items.len() {
                                settings.sidebar_footer_items.swap(slot, other);
                            }
                        });
                    })
            } else {
                button
            });
        }
        controls.push_child(switch(
            format!("sidebar-nav-toggle-{key}"),
            label,
            visible,
            false,
            t,
            move |state| {
                crate::state::update_settings(state, |settings| {
                    if usage {
                        settings.set_usage_in_sidebar(!settings.usage_in_sidebar());
                    } else if let Some(item) = settings.sidebar_footer_items.get_mut(slot) {
                        item.visible = !item.visible;
                    }
                });
            },
        ));
        rows.push(
            setting_row(label, None, Some(controls), t).key(format!("sidebar-nav-item-{key}")),
        );
    }
    rows
}

fn remote_placeholder(message: &str, t: &Theme) -> El {
    value_text("settings-remote-unavailable", message, t).role("status")
}

fn plugins_page(state: &State, t: &Theme, kit: &rune_kit::Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let mut page = page(
        "plugin-panel",
        tr(lang, "プラグイン"),
        Some(tr(lang, "プラグインはホストとアプリ内で分離されずに実行されます。信頼できるコードのみインストールしてください。")),
        t,
    )
    .label(tr(lang, "プラグイン設定"));

    if state.managed_host.is_some() {
        return page
            .child(gallery::remote_controls(state, t))
            .child(gallery::remote_installed(state, t));
    }

    if state.live_mode && !state.is_connected() {
        page.push_child(
            col()
                .key("plugin-host-offline")
                .role("alert")
                .label(tr(lang, "プラグインホストはオフラインです"))
                .w_full()
                .mb(24.0)
                .padding(16.0)
                .gap(4.0)
                .radius(8.0)
                .fill(t.status_warning_tint)
                .child(
                    text(tr(lang, "プラグインホストはオフラインです"))
                        .font(type_scale::base_medium())
                        .color(t.foreground),
                )
                .child(
                    text(tr(
                        lang,
                        "プラグインを管理するにはホストに再接続してください。",
                    ))
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .w_full()
                    .wrap(),
                ),
        );
    }

    page.push_child(gallery::controls(state, t, kit, layer));
    if state.plugin_tab == crate::state::PluginTab::Discover {
        return page.child(gallery::discover(state, t));
    }

    let mut selected = None;
    let rows: Vec<_> = state
        .plugins
        .iter()
        .filter(|plugin| {
            let description = state
                .plugin_descriptions
                .get(&plugin.id)
                .map_or("", String::as_str);
            state.matches_plugin_search(&plugin.id, &plugin.title, description)
        })
        .map(|plugin| {
            let is_selected = state.selected_plugin == plugin.id;
            if is_selected {
                selected = Some(plugin);
            }
            plugin_row(state, plugin, is_selected, t)
        })
        .collect();
    let mut installed = col()
        .key("plugin-list-section")
        .role("tabpanel")
        .label(tr(lang, "インストール済み"))
        .w_full()
        .mb(24.0);
    if rows.is_empty() {
        installed.push_child(
            text(if state.plugins.is_empty() {
                tr(lang, "設定済みプラグインはありません")
            } else {
                tr(lang, "一致するプラグインはありません")
            })
            .key("plugin-list-empty")
            .font(type_scale::base())
            .color(t.foreground_muted)
            .w_full()
            .wrap(),
        );
    } else {
        installed.push_child(
            card("plugin-list", rows, t)
                .role("list")
                .label(tr(lang, "インストール済みプラグイン")),
        );
    }
    page.push_child(installed);
    if let Some(plugin) = selected {
        page.push_child(plugin_detail(state, plugin, t));
    }
    page
}

fn status_label(lang: Lang, status: PluginStatus) -> &'static str {
    match status {
        PluginStatus::Running => tr(lang, "実行中"),
        PluginStatus::Disabled => tr(lang, "無効"),
        PluginStatus::Failed => tr(lang, "失敗"),
    }
}

/// A 32 pt (or 48 pt on the detail header) tile with the plugin's initial, as upstream draws a
/// plugin without a listing icon.
fn plugin_tile(plugin: &PluginInstallation, size: f32, t: &Theme) -> El {
    let initial = plugin
        .title
        .chars()
        .next()
        .or_else(|| plugin.id.chars().next())
        .map(|ch| ch.to_uppercase().collect::<String>())
        .unwrap_or_default();
    el().size(size, size)
        .center()
        .radius(if size > 40.0 { 12.0 } else { 8.0 })
        .fill(t.surface2)
        .border(1.0, t.border)
        .child(
            text(initial)
                .font(if size > 40.0 {
                    type_scale::xl()
                } else {
                    type_scale::base()
                })
                .color(t.foreground_muted),
        )
}

fn compatibility_error<'a>(state: &'a State, plugin: &PluginInstallation) -> Option<&'a String> {
    state
        .plugin_runtime_snapshots
        .iter()
        .find(|runtime| runtime.plugin_id == plugin.id)?
        .error
        .as_ref()
        .filter(|message| crate::plugin_panel::is_app_requirement_error(message))
}

/// Upstream `PluginRow`: tile, name with a 失敗 badge, the source (or the error) and the
/// operation status, then the reload button and the enable switch.
fn plugin_row(state: &State, plugin: &PluginInstallation, selected: bool, t: &Theme) -> El {
    let lang = state.settings.lang();
    let (compatibility_error, operation) = if state.managed_host.is_some() {
        (None, None)
    } else {
        (
            compatibility_error(state, plugin),
            state.plugin_actions.get(&plugin.id),
        )
    };
    let connected = state.is_connected() && !state.plugin_busy;
    let live_mode = state.live_mode;
    let select_id = plugin.id.clone();
    let display_title = if plugin.version.is_empty() {
        plugin.title.clone()
    } else {
        format!("{} · {}", plugin.title, plugin.version)
    };
    let in_flight = operation.is_some_and(PluginActionState::in_flight);
    let controls_disabled = live_mode && (!connected || in_flight);
    let error = compatibility_error.or(plugin.error.as_ref());
    let failed = plugin.status == PluginStatus::Failed || error.is_some();

    let mut name_line = row().w_full().gap(8.0).center_y().child(
        text(display_title.clone())
            .font(type_scale::base())
            .color(t.foreground)
            .shrink()
            .truncate(),
    );
    if failed {
        name_line.push_child(
            text(if compatibility_error.is_some() {
                PluginStatus::Failed.label(lang)
            } else {
                tr(lang, "失敗")
            })
            .key(format!("plugin-failed-{}", plugin.id))
            .font(type_scale::sm_medium())
            .color(t.status_danger)
            .px(6.0)
            .radius(4.0)
            .fill(t.status_danger_tint),
        );
    }
    let mut text_column = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(name_line);
    if state.managed_host.is_some() {
        return gallery::remote_row(lang, plugin, text_column, t);
    }
    match error {
        Some(error) => text_column.push_child(
            text(error.clone())
                .key(format!("plugin-error-{}", plugin.id))
                .role("alert")
                .label(trf(lang, "最後のエラー: {0}", &[error]))
                .font(type_scale::sm())
                .color(t.status_danger)
                .w_full()
                .max_lines(2),
        ),
        None => text_column.push_child(
            text(plugin.source.clone())
                .font(type_scale::sm())
                .color(t.foreground_extra_muted)
                .w_full()
                .truncate(),
        ),
    };
    if let Some(operation) = operation {
        let (status_text, status_color) = operation_status(lang, plugin, operation, t);
        text_column.push_child(
            text(status_text.clone())
                .key(format!("plugin-operation-{}", plugin.id))
                .role("status")
                .label(trf(lang, "プラグインの操作状況: {0}", &[&status_text]))
                .font(type_scale::sm())
                .color(status_color)
                .w_full()
                .wrap(),
        );
    }

    row()
        .key(format!("plugin-card-{}", plugin.id))
        .role("group")
        .label(trf(lang, "プラグイン {0}", &[&plugin.title]))
        .w_full()
        .pr(16.0)
        .gap(12.0)
        .center_y()
        .fill(if selected {
            t.surface2
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(t.surface2)
        .child(
            row()
                .key(format!("plugin-select-{}", plugin.id))
                .role("option")
                .label(format!("{display_title}, {}", plugin.source))
                .checked(selected)
                .focusable(true)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .py(16.0)
                .pl(16.0)
                .gap(12.0)
                .center_y()
                .child(plugin_tile(plugin, 32.0, t))
                .child(text_column)
                .on_press(move |state: &mut State| select_plugin(state, &select_id)),
        )
        .child(reload_button(lang, plugin, live_mode, controls_disabled, t))
        .child(plugin_switch(lang, plugin, controls_disabled, t))
}

fn operation_status(
    lang: Lang,
    plugin: &PluginInstallation,
    operation: &PluginActionState,
    t: &Theme,
) -> (String, Color) {
    let name = &plugin.title;
    match &operation.status {
        PluginActionStatus::InFlight => (
            match operation.action {
                PluginActionKind::Enable => tr(lang, "有効化中…"),
                PluginActionKind::Disable => tr(lang, "無効化中…"),
                PluginActionKind::Reload => tr(lang, "再読み込み中…"),
            }
            .to_owned(),
            t.status_warning,
        ),
        PluginActionStatus::Succeeded => (
            match operation.action {
                PluginActionKind::Enable => trf(lang, "{0} を有効にしました", &[name]),
                PluginActionKind::Disable => trf(lang, "{0} を無効にしました", &[name]),
                PluginActionKind::Reload => trf(lang, "{0} を再読み込みしました", &[name]),
            },
            t.status_success,
        ),
        PluginActionStatus::Failed { code, message } => {
            let action = match operation.action {
                PluginActionKind::Enable => tr(lang, "有効化"),
                PluginActionKind::Disable => tr(lang, "無効化"),
                PluginActionKind::Reload => tr(lang, "再読み込み"),
            };
            (
                match code {
                    Some(code) => trf(
                        lang,
                        "{0}に失敗しました: {1}: {2}",
                        &[action, code, message],
                    ),
                    None => trf(lang, "{0}に失敗しました: {1}", &[action, message]),
                },
                t.status_danger,
            )
        }
    }
}

/// The row's reload control (upstream puts 再読み込み in the plugin's action menu).
fn reload_button(
    lang: Lang,
    plugin: &PluginInstallation,
    live_mode: bool,
    disabled: bool,
    t: &Theme,
) -> El {
    let reload_id = plugin.id.clone();
    let label = if live_mode {
        trf(lang, "{0} を再読み込み", &[&plugin.title])
    } else {
        format!("Reload {} (mock)", plugin.title)
    };
    let button = el()
        .key(format!("plugin-reload-{}", plugin.id))
        .role("button")
        .label(label)
        .help(tr(lang, "再読み込み"))
        .disabled(disabled)
        .focusable(!disabled)
        .size(metrics::HEADER_BUTTON, metrics::HEADER_BUTTON)
        .center()
        .radius(6.0)
        .opacity(if disabled { 0.5 } else { 1.0 })
        .child(icon(&icons::ROTATE_CW, metrics::ICON_MD).color(t.foreground_muted));
    if disabled {
        button
    } else {
        button
            .hover_fill(t.interaction_highlight)
            .on_press(move |state: &mut State| reload_plugin(state, &reload_id))
    }
}

/// The enable switch (upstream's `Switch`), which toggles without opening the plugin.
fn plugin_switch(lang: Lang, plugin: &PluginInstallation, disabled: bool, t: &Theme) -> El {
    let toggle_id = plugin.id.clone();
    switch(
        format!("plugin-toggle-{}", plugin.id),
        if plugin.enabled {
            trf(lang, "{0} を無効化", &[&plugin.title])
        } else {
            trf(lang, "{0} を有効化", &[&plugin.title])
        },
        plugin.enabled,
        disabled,
        t,
        move |state| toggle_plugin(state, &toggle_id),
    )
}

pub(crate) fn switch(
    key: impl Into<String>,
    label: impl Into<String>,
    enabled: bool,
    disabled: bool,
    t: &Theme,
    press: impl Fn(&mut State) + 'static,
) -> El {
    let toggle = row()
        .key(key.into())
        .role("switch")
        .label(label.into())
        .checked(enabled)
        .disabled(disabled)
        .focusable(!disabled)
        .w(36.0)
        .h(20.0)
        .padding(2.0)
        .radius(10.0)
        .fill(if enabled { t.accent } else { t.surface3 })
        .opacity(if disabled { 0.5 } else { 1.0 })
        .justify_start()
        .child(
            el().size(16.0, 16.0)
                .radius(8.0)
                .fill(Color::WHITE)
                .ml(if enabled { 16.0 } else { 0.0 }),
        );
    if disabled {
        toggle
    } else {
        toggle.on_press(press)
    }
}

/// The selected plugin: its identity, installation details, client runtime and log tail.
fn plugin_settings_content(state: &State, plugin: &PluginInstallation, t: &Theme) -> Option<El> {
    use crate::plugin_view::{PluginPalette, render_panel_tree};
    if !plugin.enabled || state.plugins_enabled == Some(false) {
        return None;
    }
    let active = state.active_settings_screen()?;
    let screens = state.plugin_settings_screens();
    let lang = state.settings.lang();
    let mut content = section(
        format!("plugin-settings-{}", plugin.id),
        tr(lang, "設定"),
        t,
    );
    if screens.len() > 1 {
        let mut tabs = row()
            .key("plugin-settings-tabs")
            .role("tablist")
            .w_full()
            .flex_wrap()
            .gap(6.0)
            .mb(12.0);
        for screen in screens {
            let id = screen.panel_id.clone();
            let selected = id == active.panel_id;
            let ink = if selected {
                t.foreground
            } else {
                t.foreground_muted
            };
            tabs.push_child(
                row()
                    .key(format!("plugin-settings-tab-{id}"))
                    .role("tab")
                    .label(screen.title.clone())
                    .checked(selected)
                    .focusable(true)
                    .center_y()
                    .gap(6.0)
                    .px(10.0)
                    .py(6.0)
                    .radius(8.0)
                    .fill(if selected {
                        t.surface_sidebar_selected
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover_fill(t.surface_sidebar_hover)
                    .child(crate::plugin_icons::glyph(
                        state,
                        screen.icon.as_ref(),
                        16.0,
                        ink,
                    ))
                    .child(
                        text(screen.title.clone())
                            .font(type_scale::base())
                            .color(ink),
                    )
                    .on_press(move |s: &mut State| s.select_settings_screen(id.clone())),
            );
        }
        content.push_child(tabs);
    }
    if let Some(error) = &active.error {
        content.push_child(
            text(crate::plugin_view::panel_error(lang, error))
                .color(t.status_danger)
                .w_full()
                .wrap(),
        );
    } else if let Some(tree) = &active.tree {
        content.push_child(render_panel_tree(
            tree,
            &plugin.id,
            &PluginPalette::new(t),
            &format!("settings-{}-{}", plugin.id, active.panel_id),
        ));
    }
    Some(content)
}

fn plugin_detail(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut header = row()
        .w_full()
        .gap(12.0)
        .mb(24.0)
        .center_y()
        .child(plugin_tile(plugin, 48.0, t))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(plugin.title.clone())
                        .key(format!("plugin-detail-title-{}", plugin.id))
                        .font(type_scale::xl())
                        .color(t.foreground)
                        .w_full()
                        .truncate(),
                )
                .child(
                    text(plugin.id.clone())
                        .font(type_scale::sm())
                        .color(t.foreground_extra_muted)
                        .w_full()
                        .truncate(),
                ),
        );

    if state.live_mode {
        header.push_child(gallery::remove_button(state, plugin, t));
    }
    let mut details = vec![
        setting_row(
            tr(lang, "ステータス"),
            None,
            Some(value_text(
                format!("plugin-status-{}", plugin.id),
                format!(
                    "{} · {}",
                    status_label(lang, plugin.status),
                    if plugin.enabled {
                        tr(lang, "有効")
                    } else {
                        tr(lang, "無効")
                    }
                ),
                t,
            )),
            t,
        ),
        setting_row(
            "ID",
            None,
            Some(value_text(
                format!("plugin-id-{}", plugin.id),
                &plugin.id,
                t,
            )),
            t,
        ),
    ];
    if state.client_plugins.contains(&plugin.id) || state.plugin_approval(&plugin.id).is_some() {
        details.push(gallery::approval_row(state, plugin, t));
    }
    if !plugin.version.is_empty() {
        details.push(setting_row(
            tr(lang, "バージョン"),
            None,
            Some(value_text(
                format!("plugin-version-{}", plugin.id),
                &plugin.version,
                t,
            )),
            t,
        ));
    }
    details.push(setting_row(
        tr(lang, "ソース"),
        None,
        Some(value_text(
            format!("plugin-source-{}", plugin.id),
            &plugin.source,
            t,
        )),
        t,
    ));
    if let Some(error) = compatibility_error(state, plugin).or(plugin.error.as_ref()) {
        // The row above shows two lines of it; the whole error is here.
        details.push(
            col()
                .w_full()
                .padding(16.0)
                .gap(4.0)
                .child(
                    text(tr(lang, "エラー"))
                        .font(type_scale::base())
                        .color(t.foreground),
                )
                .child(
                    text(error.clone())
                        .key(format!("plugin-detail-error-{}", plugin.id))
                        .role("alert")
                        .label(trf(lang, "最後のエラー: {0}", &[error]))
                        .font(type_scale::code())
                        .color(t.status_danger)
                        .w_full()
                        .wrap(),
                ),
        );
    }
    details.push(
        col()
            .w_full()
            .padding(16.0)
            .gap(4.0)
            .child(
                text(tr(lang, "インストール先"))
                    .font(type_scale::base())
                    .color(t.foreground),
            )
            .child(
                text(plugin.directory.clone())
                    .key(format!("plugin-directory-{}", plugin.id))
                    .font(type_scale::code())
                    .color(t.foreground_muted)
                    .w_full()
                    .wrap(),
            ),
    );

    col()
        .key(format!("plugin-detail-{}", plugin.id))
        .role("group")
        .label(trf(lang, "{0} の詳細", &[&plugin.title]))
        .w_full()
        .child(header)
        .children(plugin_settings_content(state, plugin, t))
        .child(
            section(
                format!("plugin-details-section-{}", plugin.id),
                tr(lang, "詳細"),
                t,
            )
            .child(card(format!("plugin-details-{}", plugin.id), details, t)),
        )
        .child(
            section(
                format!("plugin-runtime-section-{}", plugin.id),
                tr(lang, "クライアントランタイム"),
                t,
            )
            .child(card(
                format!("plugin-runtime-{}", plugin.id),
                runtime_rows(state, plugin, t),
                t,
            )),
        )
        .children(client_console(state, plugin, t))
        .child(
            section("plugin-logs-section", tr(lang, "最近のログ"), t)
                .child(plugin_logs_panel(state, plugin, t)),
        )
}

/// The plugin's live client runtime: its workspace panels (opened as tabs from the tab bar's "+"
/// menu), its client error and diagnostics, and its other contributions.
fn runtime_rows(state: &State, plugin: &PluginInstallation, t: &Theme) -> Vec<El> {
    let lang = state.settings.lang();
    let key = |name: &str| format!("plugin-runtime-{name}-{}", plugin.id);
    if !state.live_mode {
        let panels = if plugin.id == MOCK_COUNTER_PLUGIN_ID {
            trf(lang, "{0}（モック）", &[MOCK_COUNTER_PANEL_TITLE])
        } else {
            tr(lang, "なし").to_owned()
        };
        return vec![setting_row(
            tr(lang, "ワークスペースパネル"),
            Some(tr(lang, "タブバーの「+」から開きます").to_owned()),
            Some(value_text(key("panels"), panels, t)),
            t,
        )];
    }
    let Some(runtime) = state
        .plugin_runtime_snapshots
        .iter()
        .find(|runtime| runtime.plugin_id == plugin.id)
    else {
        return vec![setting_row(
            tr(lang, "クライアントランタイムは起動していません"),
            Some(
                tr(
                    lang,
                    "このデバイスで許可され、ホストと個別の設定がともに有効なときに起動します",
                )
                .to_owned(),
            ),
            None,
            t,
        )];
    };

    let mut panel_titles: Vec<&str> = Vec::new();
    for panel in runtime
        .panels
        .iter()
        .filter(|panel| panel.location != "settings")
    {
        if !panel_titles.contains(&panel.title.as_str()) {
            panel_titles.push(&panel.title);
        }
    }
    let panels = if panel_titles.is_empty() {
        tr(lang, "なし").to_owned()
    } else {
        panel_titles.join(tr(lang, "、"))
    };
    let mut rows = vec![setting_row(
        tr(lang, "ワークスペースパネル"),
        Some(tr(lang, "タブバーの「+」から開きます").to_owned()),
        Some(value_text(key("panels"), panels, t)),
        t,
    )];
    if runtime.last_shutdown_cleanup_invoked {
        let error = state
            .plugin_runtime_details
            .get(&plugin.id)
            .and_then(|details| details.cleanup_error.as_deref());
        let message = match error {
            Some(error) => trf(
                lang,
                "前回のランタイムのクリーンアップに失敗しました: {0}",
                &[error],
            ),
            None => tr(lang, "前回のランタイムのクリーンアップが完了しました").to_owned(),
        };
        rows.push(message_row(
            format!("plugin-cleanup-status-{}", plugin.id),
            message,
            if error.is_some() {
                t.status_danger
            } else {
                t.foreground_muted
            },
            error.is_some(),
        ));
    }
    if let Some(error) = &runtime.error {
        rows.push(message_row(
            key("error"),
            trf(lang, "プラグインクライアントのエラー: {0}", &[error]),
            t.status_danger,
            true,
        ));
    }
    for (index, diagnostic) in runtime.diagnostics.iter().take(3).enumerate() {
        rows.push(message_row(
            format!("plugin-runtime-diagnostic-{}-{index}", plugin.id),
            trf(
                lang,
                "プラグインの診断（{0}）: {1}",
                &[&diagnostic.phase, &diagnostic.message],
            ),
            t.status_danger,
            true,
        ));
    }
    if runtime.diagnostics.len() > 3 {
        rows.push(message_row(
            key("more-diagnostics"),
            trf(
                lang,
                "ほかに {0} 件の診断があります",
                &[&(runtime.diagnostics.len() - 3).to_string()],
            ),
            t.status_warning,
            false,
        ));
    }
    for (index, line) in contribution_lines(lang, runtime).into_iter().enumerate() {
        rows.push(message_row(
            format!("plugin-runtime-contribution-{}-{index}", plugin.id),
            line,
            t.foreground_muted,
            false,
        ));
    }
    rows
}

/// A full-width message row; `alert` marks errors for assistive technology.
fn message_row(key: String, message: String, color: Color, alert: bool) -> El {
    let line = text(message.clone())
        .key(key)
        .font(type_scale::sm())
        .color(color)
        .w_full()
        .wrap();
    let line = if alert {
        line.role("alert").label(message)
    } else {
        line
    };
    col().w_full().px(16.0).py(12.0).child(line)
}

fn client_console(state: &State, plugin: &PluginInstallation, t: &Theme) -> Option<El> {
    let entries = &state.plugin_runtime_details.get(&plugin.id)?.console;
    if entries.is_empty() {
        return None;
    }
    let mut panel = col()
        .w_full()
        .padding(16.0)
        .gap(8.0)
        .radius(8.0)
        .fill(t.surface1)
        .border(1.0, t.border);
    for entry in entries {
        let (stream, color) = match entry.stream {
            paseo_plugin_ui::ConsoleStream::Stdout => ("stdout", t.foreground_muted),
            paseo_plugin_ui::ConsoleStream::Stderr => ("stderr", t.status_danger),
        };
        panel.push_child(
            text(format!("{stream} {}", entry.message))
                .role("log")
                .font(type_scale::code())
                .color(color)
                .w_full()
                .wrap(),
        );
    }
    Some(
        section(
            format!("plugin-client-console-{}", plugin.id),
            "Client console",
            t,
        )
        .child(panel),
    )
}

fn plugin_logs_panel(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut panel = col()
        .key("plugin-logs-panel")
        .role("group")
        .label(trf(lang, "プラグインログ · {0}", &[&plugin.title]))
        .w_full()
        .padding(16.0)
        .gap(8.0)
        .radius(8.0)
        .fill(t.surface1)
        .border(1.0, t.border);

    let mut loading = false;
    let mut failed = false;
    if let Some(log_state) = state.plugin_log_states.get(&plugin.id) {
        match log_state {
            PluginLogRequestState::Loading => {
                loading = true;
                panel.push_child(
                    text(tr(lang, "ログを読み込み中…"))
                        .key(format!("plugin-logs-loading-{}", plugin.id))
                        .role("status")
                        .font(type_scale::sm())
                        .color(t.status_warning)
                        .w_full()
                        .wrap(),
                );
            }
            PluginLogRequestState::Failed { code, message } => {
                failed = true;
                let message = match code {
                    Some(code) => trf(
                        lang,
                        "ログを読み込めませんでした: {0}: {1}",
                        &[code, message],
                    ),
                    None => trf(lang, "ログを読み込めませんでした: {0}", &[message]),
                };
                panel.push_child(
                    text(message)
                        .key(format!("plugin-logs-error-{}", plugin.id))
                        .role("alert")
                        .font(type_scale::sm())
                        .color(t.status_danger)
                        .w_full()
                        .wrap(),
                );
            }
        }
    }

    if let Some(entries) = state.plugin_logs.get(&plugin.id) {
        if entries.is_empty() && !loading && !failed {
            panel.push_child(
                text(tr(lang, "最近のログはありません"))
                    .key(format!("plugin-logs-empty-{}", plugin.id))
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .w_full()
                    .wrap(),
            );
        }
        for entry in entries {
            let stream_color = match entry.stream {
                PluginLogStream::Stdout => t.foreground_muted,
                PluginLogStream::Stderr => t.status_danger,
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
                .font(type_scale::code())
                .color(stream_color)
                .w_full()
                .wrap(),
            );
        }
    } else if !loading && !failed {
        let (key, message) = if state.live_mode {
            (
                format!("plugin-logs-unrequested-{}", plugin.id),
                tr(
                    lang,
                    "ログはまだ読み込まれていません。一覧でプラグインを選択すると読み込みます",
                ),
            )
        } else {
            (
                format!("plugin-logs-unavailable-{}", plugin.id),
                tr(
                    lang,
                    "モックデータでは、プラグインのログはデーモンに接続したときにだけ読み込まれます",
                ),
            )
        };
        panel.push_child(
            text(message)
                .key(key)
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
        );
    }

    panel
}

fn config_disabled(state: &State) -> bool {
    !state.settings_online()
        || state.remote_settings.busy
        || state.remote_settings.daemon_config_saving
}

fn config_page(
    state: &State,
    t: &Theme,
    key: &str,
    title: &str,
    content: impl FnOnce() -> El,
) -> El {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let mut page = page(key, title, None, t);
    if let Some(error) = &settings.daemon_config_error {
        page.push_child(message_row(
            "settings-config-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    if !state.settings_online() || settings.daemon_config.is_none() {
        if settings.daemon_config_error.is_none() {
            let message = if !state.settings_online() {
                tr(
                    lang,
                    "エージェントを管理するにはこのホストに接続してください",
                )
            } else if settings.busy {
                tr(lang, "読み込み中…")
            } else {
                tr(lang, "このホストではまだ利用できません")
            };
            page.push_child(remote_placeholder(message, t));
        }
        return page;
    }
    page.child(content())
}

fn profile_id(prefix: &str) -> String {
    use std::hash::{BuildHasher, RandomState};

    fn base36(mut value: u64) -> String {
        let mut digits = Vec::new();
        loop {
            digits.push(char::from_digit((value % 36) as u32, 36).unwrap());
            value /= 36;
            if value == 0 {
                return digits.into_iter().rev().collect();
            }
        }
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let suffix = RandomState::new().hash_one(now);
    format!(
        "{prefix}_{}_{}",
        base36(now.as_millis() as u64),
        base36(suffix)
    )
}

#[cfg(test)]
fn config_runtime(
    section: SettingsSection,
    config: serde_json::Value,
) -> (
    rune::Runtime<State>,
    std::sync::mpsc::Receiver<crate::bridge::BridgeCommand>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut state = State::default();
    state.page = crate::state::Page::Settings;
    state.settings_section = section;
    state.live_mode = true;
    state.bridge_commands = Some(tx);
    state.server_info = Some(crate::state::ServerInfoView {
        server_id: "test-host".into(),
        hostname: Some("desktop".into()),
        desktop_managed: false,
        version: Some("1.2.3".into()),
        features: Default::default(),
    });
    state.remote_settings.apply_config(config);
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 1200.), rune::Env::new(true, 1.));
    rt.frame(0.);
    (rt, rx)
}

#[cfg(test)]
mod host_navigation_tests {
    use super::*;

    #[test]
    fn localized_host_sections_fetch_config_on_entry() {
        for language in ["ja", "en"] {
            let (mut rt, rx) = config_runtime(SettingsSection::General, serde_json::json!({}));
            rt.update(|s, _| s.settings.language = language.into());
            rt.frame(0.);
            for (slug, ja, en) in [
                (
                    "agent-profiles",
                    "エージェントプロファイル",
                    "Agent profiles",
                ),
                ("tools", "ツールとプロンプト", "Tools & prompts"),
                ("workspaces", "ワークスペース", "Workspaces"),
                ("terminals", "ターミナル", "Terminals"),
            ] {
                let key = format!("settings-nav-{slug}");
                let elements = rt.elements();
                let item = elements
                    .iter()
                    .find(|item| item.key.as_deref() == Some(&key))
                    .unwrap();
                assert_eq!(
                    item.label.as_deref(),
                    Some(if language == "ja" { ja } else { en })
                );
                rt.click(&key);
                assert!(rt.find(&format!("settings-{slug}")).is_some());
                assert!(rx.try_iter().any(|cmd| matches!(
                    cmd,
                    crate::bridge::BridgeCommand::FetchRemoteSettings { .. }
                )));
                rt.update(|s, _| s.remote_settings.busy = false);
                rt.frame(0.);
            }
        }
    }
}
