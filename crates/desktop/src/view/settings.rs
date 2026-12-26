//! The Settings page (upstream `screens/settings-screen.tsx`). As upstream's settings route does,
//! it replaces the workspace shell: its own 320 pt sidebar starts with "← 戻る" and lists the
//! sections in two groups, このデバイス and ホスト. A narrow window shows the list and the
//! section one at a time. Plugin
//! management lives only here, under ホスト → プラグイン.

mod about;
mod access;
mod add_host;
pub(crate) mod agent_profiles;
mod appearance;
mod chat;
mod connected_hosts;
mod daemon;
mod devices;
mod gallery;
mod general;
pub(super) mod host;
mod host_appearance;
pub(super) mod mcp_server;
mod notifications;
mod projects;
mod providers;
pub(crate) mod shortcuts;
pub(crate) mod terminals;
mod tools;
mod usage;
mod workspaces;

use rune::{Color, El, Icon, ScrollSpec, col, el, icon, row, text};

use super::{Chrome, ScrollBarExt, action_button, error_banner};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::plugin_view::contribution_lines;
use crate::sidebar_layout::{Grouping, Sort};
use crate::state::{
    ConnectionStatus, MOCK_COUNTER_PANEL_TITLE, MOCK_COUNTER_PLUGIN_ID, PluginActionKind,
    PluginActionState, PluginActionStatus, PluginFundingLink, PluginHealthDetail,
    PluginHealthSignalDetail, PluginInstallation, PluginLogRequestState, PluginLogStream,
    PluginPageTab, PluginRegistryDetail, PluginRegistryEntry, PluginReviewDetail,
    PluginReviewItemDetail, PluginRevisionDetail, PluginStatus, SettingsSection, State,
    close_plugin_page, close_settings, open_plugin_listing, reload_plugin, select_plugin,
    select_settings_section, show_settings_list, toggle_plugin,
};
use crate::theme::{Theme, metrics, type_scale};

/// Upstream `PageLayout`'s maximum width for a settings detail page.
const PAGE_MAX_WIDTH: f32 = 720.0;
const PLUGIN_PAGE_WIDE_MAX_WIDTH: f32 = 1080.0;
const PLUGIN_PAGE_SIDEBAR_WIDTH: f32 = 284.0;

pub(super) fn settings_page(
    state: &State,
    t: &Theme,
    chrome: Chrome,
    kit: &rune_kit::Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let compact = super::is_compact(chrome.window_width);
    let mut settings = row()
        .key("settings-page")
        .role("region")
        .label(tr(lang, "設定"))
        .w_full()
        .h_full();
    if compact && state.settings_list {
        connected_hosts::dialogs(state, t, kit, layer);
        return settings.child(settings_sidebar(state, t, chrome, kit, layer));
    }
    let content = match state.settings_section {
        SettingsSection::General => general::general_page(state, t, kit, layer),
        SettingsSection::Sidebar => sidebar_page(state, t),
        SettingsSection::Chat => chat::chat_page(state, t, kit, layer),
        SettingsSection::Notifications => notifications::notifications_page(state, t),
        SettingsSection::Shortcuts => shortcuts::shortcuts_page(state, t),
        SettingsSection::About => about::about_page(state, t),
        SettingsSection::Appearance => appearance::appearance_page(state, t, compact, kit, layer),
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
        SettingsSection::McpServer => mcp_server::mcp_server_page(state, t, kit, layer),
        SettingsSection::Plugins => plugins_page(state, t, kit, layer),
    };
    connected_hosts::dialogs(state, t, kit, layer);
    let mut detail = col()
        .key("settings-detail")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(t.surface0);
    if compact {
        detail.push_child(chrome_strip(chrome));
        detail.push_child(back_strip(
            "settings-back-to-list",
            tr(lang, "設定"),
            t,
            show_settings_list,
        ));
    } else {
        detail.push_child(
            el().key("settings-detail-drag")
                .w_full()
                .h(metrics::HEADER_HEIGHT)
                .window_drag(),
        );
    }
    if let Some(banner) = error_banner(state, t) {
        detail.push_child(banner);
    }
    let scroll_key = if state.settings_section == SettingsSection::Plugins && state.plugin_page {
        "plugin-page-scroll"
    } else {
        "settings-scroll"
    };
    detail.push_child(
        col()
            .key(scroll_key)
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .items_center()
            .scroll(ScrollSpec::default())
            .child(content)
            .with_scroll_bar(t),
    );

    if !compact {
        settings = settings.child(settings_sidebar(state, t, chrome, kit, layer));
    }
    settings.child(detail)
}

/// The room for the window controls above a strip.
fn chrome_strip(chrome: Chrome) -> El {
    el().key("settings-chrome")
        .w_full()
        .h(metrics::TRAFFIC_LIGHT_HEIGHT)
        .pl(chrome.content_start())
        .window_drag()
}

/// Upstream's header-variant `SidebarHeaderRow`: a 36 pt strip with its own rule.
fn back_strip(key: &str, label: &'static str, t: &Theme, back: fn(&mut State)) -> El {
    col()
        .key(format!("{key}-strip"))
        .w_full()
        .h(metrics::HEADER_HEIGHT)
        .px(8.0)
        .justify_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .window_drag()
        .child(
            row()
                .key(key)
                .role("button")
                .label(label)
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
                    text(label)
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                )
                .on_press(back),
        )
}

fn settings_sidebar(
    state: &State,
    t: &Theme,
    chrome: Chrome,
    kit: &rune_kit::Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let mut host_items = vec![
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
    ];
    if state.settings_supports("mcpServer") {
        let item = (
            SettingsSection::McpServer,
            tr(lang, "MCP サーバー"),
            icons::named("cable"),
        );
        host_items.insert(host_items.len() - 1, item);
    }
    let sidebar = col()
        .key("settings-sidebar")
        .role("navigation")
        .label(tr(lang, "設定項目"))
        .h_full()
        .fill(t.surface_sidebar);
    // A list that fills the window has no section open beside it.
    let (sidebar, current) = if super::is_compact(chrome.window_width) {
        (sidebar.w_full(), None)
    } else {
        let sidebar = sidebar
            .w(metrics::SIDEBAR_WIDTH)
            .border_sides([0.0, 1.0, 0.0, 0.0], t.border);
        (sidebar, Some(state.settings_section))
    };
    sidebar
        .child(chrome_strip(chrome))
        .child(back_strip(
            "settings-back",
            tr(lang, "戻る"),
            t,
            close_settings,
        ))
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
                    current,
                    t,
                ))
                .child(nav_group(
                    "settings-group-host",
                    tr(lang, "ホスト"),
                    Some(host::header(state, t, kit, layer)),
                    &host_items,
                    current,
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
    current: Option<SettingsSection>,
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
        let selected = Some(section) == current;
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

use crate::preferences::{
    SidebarChecksDisplay as Checks, SidebarRowItems, SidebarWorkspaceTrailing as Trailing,
    WorkspaceTitleSource,
};

pub(crate) const SIDEBAR_TITLE_SOURCES: &[(WorkspaceTitleSource, &str, &str)] = &[
    (WorkspaceTitleSource::Title, "title", "タイトル"),
    (WorkspaceTitleSource::Branch, "branch", "ブランチ名"),
];

/// A label whose English differs from the shared table's ("Projects", "Pull requests").
type Label = (&'static str, &'static str);
type RowItem = fn(&mut SidebarRowItems) -> &mut bool;

/// Each row item's key, label, icon and preference, in upstream's `SIDEBAR_ROW_ITEMS` order.
pub(crate) const SIDEBAR_ROW_ITEMS: &[(&str, Label, &str, RowItem)] = &[
    ("branch", ("ブランチ", "Branch"), "git-branch", |i| {
        &mut i.branch
    }),
    (
        "project",
        ("プロジェクト", "Project"),
        "folder",
        |i| &mut i.project,
    ),
    ("host", ("ホスト", "Host"), "server", |i| &mut i.host),
    (
        "changeRequest",
        ("プルリクエスト", "Pull request"),
        "git-pull-request",
        |i| &mut i.change_request,
    ),
    ("services", ("サービス", "Services"), "globe", |i| {
        &mut i.services
    }),
    ("labels", ("ラベル", "Labels"), "tag", |i| &mut i.labels),
    (
        "waitingCount",
        ("待機数", "Waiting count"),
        "hourglass",
        |i| &mut i.waiting_count,
    ),
    (
        "heartbeats",
        ("ハートビート", "Heartbeats"),
        "heart-pulse",
        |i| &mut i.heartbeats,
    ),
];

pub(crate) const SIDEBAR_CHECKS: &[(Checks, &str, Label)] = &[
    (
        Checks::IconAndText,
        "iconAndText",
        ("アイコンとテキスト", "Icon and text"),
    ),
    (Checks::Icon, "icon", ("アイコンのみ", "Icon only")),
    (Checks::None, "none", ("非表示", "Hidden")),
];

pub(crate) const SIDEBAR_TRAILING: &[(Trailing, &str, &str)] = &[
    (Trailing::Diff, "diff", "差分統計"),
    (Trailing::Timestamp, "timestamp", "最終アクティビティ"),
];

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
            choice(
                format!("{key}-{slug}"),
                label,
                tr(lang, title),
                current == value,
                t,
            )
            .on_press(move |state: &mut State| select(state, value))
        }));
    setting_row(label, None, Some(control), t)
}

/// One segment of a radio group named `label`.
fn choice(key: String, label: &str, title: &str, selected: bool, t: &Theme) -> El {
    el().key(key)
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
            text(title.to_owned())
                .font(type_scale::sm_medium())
                .color(if selected {
                    t.foreground
                } else {
                    t.foreground_muted
                }),
        )
}

/// Upstream `SidebarViewPicker`: the workspace list, or a plugin's view in its place.
fn sidebar_view_row(state: &State, t: &Theme) -> El {
    use crate::plugin_sidebar_view as view;
    let lang = state.settings.lang();
    let label = tr(lang, "ビュー");
    let views: Vec<_> = view::options(state).collect();
    let current = state.settings.sidebar_view.as_ref();
    let shown = current.filter(|current| views.iter().any(|(id, _)| id == *current));
    let missing = current.is_some() && shown.is_none();
    let key = "settings-sidebar-view";
    let default = choice(
        format!("{key}-default"),
        label,
        tr(lang, "デフォルトのビュー"),
        shown.is_none(),
        t,
    )
    .on_press(|state: &mut State| view::select(state, None));
    let others = views.iter().map(|(id, title)| {
        let selection = id.clone();
        choice(format!("{key}-{id}"), label, title, shown == Some(id), t)
            .on_press(move |state: &mut State| view::select(state, Some(selection.clone())))
    });
    let control = row()
        .key(key)
        .role("radiogroup")
        .label(label)
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2)
        .shrink()
        .flex_wrap()
        .child(default)
        .children(others);
    let hint = missing.then(|| {
        tr(
            lang,
            "選択したビューは利用できないか無効です。デフォルトのビューを表示しています。",
        )
        .to_owned()
    });
    setting_row(label, hint, Some(control), t)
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

    use crate::i18n::tr_en;
    use crate::state::update_settings;
    let settings = &state.settings;
    rows.push(sidebar_choices(
        lang,
        "settings-sidebar-title",
        tr(lang, "タイトル"),
        settings.workspace_title_source,
        SIDEBAR_TITLE_SOURCES,
        |state, value| update_settings(state, |s| s.workspace_title_source = value),
        t,
    ));
    let mut current = settings.sidebar_row_items;
    for &(key, (ja, en), _, item) in SIDEBAR_ROW_ITEMS {
        let label = tr_en(lang, ja, en);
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
    let checks: Vec<_> = SIDEBAR_CHECKS
        .iter()
        .map(|&(value, slug, (ja, en))| (value, slug, tr_en(lang, ja, en)))
        .collect();
    rows.push(sidebar_choices(
        lang,
        "settings-sidebar-checks",
        tr(lang, "チェック"),
        settings.sidebar_checks_display,
        &checks,
        |state, value| update_settings(state, |s| s.sidebar_checks_display = value),
        t,
    ));
    for &(choice, key, label) in SIDEBAR_TRAILING {
        let label = tr(lang, label);
        let control = switch(
            format!("settings-sidebar-{key}"),
            label,
            settings.sidebar_workspace_trailing == choice,
            false,
            t,
            move |state| update_settings(state, |s| s.toggle_sidebar_trailing(choice)),
        );
        rows.push(setting_row(label, None, Some(control), t));
    }

    let header = sidebar_item_rows(
        lang,
        &super::sidebar::nav_items(state),
        crate::preferences::AppSettings::set_sidebar_nav_items,
        t,
    );
    let header = (!header.is_empty()).then(|| {
        section("settings-sidebar-header", tr(lang, "ヘッダー"), t).child(card(
            "settings-sidebar-header-card",
            header,
            t,
        ))
    });
    page("settings-sidebar-page", tr(lang, "サイドバー"), None, t)
        .child(
            section("settings-sidebar-display", tr(lang, "表示"), t).child(card(
                "settings-sidebar-display-card",
                rows,
                t,
            )),
        )
        .child(
            section("settings-sidebar-views", tr(lang, "サイドバーのビュー"), t).child(card(
                "settings-sidebar-views-card",
                vec![sidebar_view_row(state, t)],
                t,
            )),
        )
        .children(header)
        .child(
            section("settings-sidebar-footer", tr(lang, "フッター"), t).child(card(
                "settings-sidebar-footer-card",
                sidebar_item_rows(
                    lang,
                    &super::sidebar::footer_items(state),
                    crate::preferences::AppSettings::set_sidebar_footer_items,
                    t,
                ),
                t,
            )),
        )
}

/// Sidebar items, each with its place and visibility. Footer icons move among themselves: a step
/// past a row would not change what the footer shows.
fn sidebar_item_rows(
    lang: Lang,
    items: &[super::sidebar::NavItem<'_>],
    set: fn(&mut crate::preferences::AppSettings, Vec<crate::preferences::SidebarFooterItem>),
    t: &Theme,
) -> Vec<El> {
    use crate::preferences::SidebarFooterItem;
    let stored: Vec<_> = items
        .iter()
        .map(|item| SidebarFooterItem {
            key: item.key.clone(),
            visible: item.visible,
        })
        .collect();
    let store = |items: Vec<SidebarFooterItem>| {
        move |state: &mut State| {
            crate::state::update_settings(state, |settings| set(settings, items.clone()));
        }
    };
    let (icons, rows): (Vec<_>, Vec<_>) = (0..items.len()).partition(|&at| items[at].is_icon());
    let mut result = Vec::new();
    for held in [rows, icons] {
        for (place, &index) in held.iter().enumerate() {
            let item = &items[index];
            let mut controls = row().center_y().gap(8.0);
            if held.len() > 1 {
                for (up, other) in [
                    (true, place.checked_sub(1)),
                    (false, (place + 1 < held.len()).then_some(place + 1)),
                ] {
                    let moved = other.map(|other| {
                        let mut moved = stored.clone();
                        moved.swap(index, held[other]);
                        store(moved)
                    });
                    controls.push_child(sidebar_move_button(
                        lang, &item.key, item.title, up, moved, t,
                    ));
                }
            }
            let mut toggled = stored.clone();
            toggled[index].visible = !item.visible;
            controls.push_child(switch(
                format!("sidebar-nav-toggle-{}", item.key),
                item.title,
                item.visible,
                false,
                t,
                store(toggled),
            ));
            result.push(
                setting_row(item.title, None, Some(controls), t)
                    .key(format!("sidebar-nav-item-{}", item.key)),
            );
        }
    }
    result
}

/// Moves a sidebar row one place; disabled without somewhere to go.
fn sidebar_move_button(
    lang: Lang,
    key: &str,
    label: &str,
    up: bool,
    on_press: Option<impl Fn(&mut State) + 'static>,
    t: &Theme,
) -> El {
    let (direction, title, glyph) = if up {
        ("up", tr(lang, "上に移動"), &icons::CHEVRON_UP)
    } else {
        ("down", tr(lang, "下に移動"), &icons::CHEVRON_DOWN)
    };
    let button = el()
        .key(format!("sidebar-nav-move-{direction}-{key}"))
        .role("button")
        .label(trf(lang, "{0}を{1}", &[label, title]))
        .help(title)
        .disabled(on_press.is_none())
        .focusable(on_press.is_some())
        .size(metrics::HEADER_BUTTON, metrics::HEADER_BUTTON)
        .center()
        .radius(6.0)
        .opacity(if on_press.is_some() { 1.0 } else { 0.5 })
        .child(icon(glyph, metrics::ICON_MD).color(t.foreground_muted));
    match on_press {
        Some(on_press) => button
            .hover_fill(t.interaction_highlight)
            .on_press(on_press),
        None => button,
    }
}

fn remote_placeholder(message: &str, t: &Theme) -> El {
    value_text("settings-remote-unavailable", message, t).role("status")
}

fn plugins_page(state: &State, t: &Theme, kit: &rune_kit::Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    if let Some(host) = &state.managed_host {
        let name = state.plugin_name_on(host, &state.selected_plugin);
        if let Some(name) = name.filter(|_| state.plugin_page) {
            return remote_plugin_page(state, name, t);
        }
        let mut page = page(
            "plugin-panel",
            tr(lang, "プラグイン"),
            Some(tr(lang, "プラグインはホストとアプリ内で分離されずに実行されます。信頼できるコードのみインストールしてください。")),
            t,
        )
        .label(tr(lang, "プラグイン設定"));
        page = page.child(gallery::remote_controls(state, t));
        return page.child(gallery::remote_installed(state, t));
    }

    if let Some(listing) = state.open_listing() {
        let entries = state.plugin_registry.as_deref().unwrap_or_default();
        if let Some(entry) = entries.iter().find(|entry| entry.id == listing) {
            let plugin = listing_installation(entry, lang);
            return plugin_detail_page(state, &plugin, t, kit, layer);
        }
    } else if state.plugin_page
        && let Some(plugin) = state
            .plugins
            .iter()
            .find(|plugin| plugin.id == state.selected_plugin)
    {
        return plugin_detail_page(state, plugin, t, kit, layer);
    }

    let mut page = page(
        "plugin-panel",
        tr(lang, "プラグイン"),
        Some(tr(lang, "プラグインはホストとアプリ内で分離されずに実行されます。信頼できるコードのみインストールしてください。")),
        t,
    )
    .label(tr(lang, "プラグイン設定"));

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
        return page.child(gallery::discover(state, t, kit, layer));
    }

    let matching: Vec<&PluginInstallation> = state
        .plugins
        .iter()
        .filter(|plugin| matches_installed_query(state, plugin))
        .collect();
    let updates: Vec<(&PluginInstallation, &paseo_protocol::PluginUpdatePreview)> = matching
        .iter()
        .filter_map(|plugin| {
            let preview = local_plugin_update(state, plugin)?;
            Some((*plugin, preview))
        })
        .collect();
    if !updates.is_empty() {
        page.push_child(plugin_updates_section(state, &updates, t));
    }
    if let Some(error) = &state.plugin_update_preview_error {
        page.push_child(message_row(
            "plugin-update-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    page.push_child(plugin_installed_section(state, &matching, t));
    page
}

fn local_plugin_update<'a>(
    state: &'a State,
    plugin: &PluginInstallation,
) -> Option<&'a paseo_protocol::PluginUpdatePreview> {
    state
        .plugin_updates
        .get(&plugin.id)
        .filter(|preview| preview.outcome == paseo_protocol::PluginUpdatePreviewOutcome::Update)
}

fn can_manage_plugins(state: &State) -> bool {
    state.live_mode
        && state.is_connected()
        && !state.plugin_busy
        && !state.plugin_update_pending
        && !state
            .plugin_actions
            .values()
            .any(PluginActionState::in_flight)
}

fn short_plugin_revision(revision: &str) -> String {
    if revision.len() >= 40 && revision.chars().all(|ch| ch.is_ascii_hexdigit()) {
        revision[..7].to_owned()
    } else {
        revision.to_owned()
    }
}

fn update_target_label(target: Option<&serde_json::Value>) -> Option<String> {
    let target = target?;
    target
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            target
                .get("commit")
                .and_then(serde_json::Value::as_str)
                .map(short_plugin_revision)
        })
}

fn plugin_updates_section(
    state: &State,
    updates: &[(&PluginInstallation, &paseo_protocol::PluginUpdatePreview)],
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let proposals: Vec<serde_json::Value> = updates
        .iter()
        .filter_map(|(_, preview)| preview.proposal.clone())
        .collect();
    let can_update = can_manage_plugins(state) && !proposals.is_empty();
    let all_proposals = proposals.clone();
    let header = row()
        .w_full()
        .center_y()
        .gap(12.0)
        .mb(12.0)
        .child(
            text(tr(lang, "アップデート"))
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .grow(1.0),
        )
        .child(action_button(
            "plugin-updates-all",
            tr(lang, "すべてアップデート"),
            "Update all",
            can_update,
            t.surface3,
            t.foreground,
            move |s, _| s.apply_plugin_updates(all_proposals.clone()),
        ));
    let rows: Vec<El> = updates
        .iter()
        .map(|(plugin, preview)| plugin_update_row(state, plugin, preview, t))
        .collect();
    col()
        .key("plugin-updates")
        .w_full()
        .mb(24.0)
        .child(header)
        .child(card("plugin-update-list", rows, t).role("list"))
}

fn plugin_update_row(
    state: &State,
    plugin: &PluginInstallation,
    preview: &paseo_protocol::PluginUpdatePreview,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let select_id = plugin.id.clone();
    let current = preview
        .current
        .as_ref()
        .and_then(|value| value.get("currentRevision"))
        .and_then(serde_json::Value::as_str)
        .map(short_plugin_revision);
    let target = update_target_label(preview.target.as_ref());
    let meta = match (current, target) {
        (Some(current), Some(target)) => format!("{current} → {target}"),
        (None, Some(target)) => target,
        (Some(current), None) => current,
        (None, None) => plugin.source.clone(),
    };
    let description = plugin_description(state, plugin);
    let mut text_column = col().grow(1.0).shrink().min_w(0.0).gap(2.0).child(
        text(plugin.title.clone())
            .font(type_scale::base())
            .color(t.foreground)
            .w_full()
            .truncate(),
    );
    if let Some(description) = description {
        text_column.push_child(
            text(description)
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .truncate(),
        );
    }
    text_column.push_child(
        text(meta)
            .font(type_scale::sm())
            .color(t.foreground_extra_muted)
            .w_full()
            .truncate(),
    );
    let proposal = preview.proposal.clone();
    let button = action_button(
        format!("plugin-update-{}", plugin.id),
        tr(lang, "アップデート"),
        "Update",
        can_manage_plugins(state) && proposal.is_some(),
        t.surface3,
        t.foreground,
        move |s, _| {
            if let Some(proposal) = proposal.clone() {
                s.apply_plugin_updates(vec![proposal]);
            }
        },
    );
    row()
        .key(format!("plugin-update-row-{}", plugin.id))
        .role("group")
        .label(trf(lang, "プラグイン {0}", &[&plugin.title]))
        .w_full()
        .pr(12.0)
        .gap(12.0)
        .center_y()
        .child(
            row()
                .key(format!("plugin-update-open-{}", plugin.id))
                .role("button")
                .label(plugin.title.clone())
                .focusable(true)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .py(16.0)
                .pl(16.0)
                .gap(12.0)
                .center_y()
                .child(
                    plugin_tile(state, plugin, 32.0, t)
                        .key(format!("plugin-update-icon-{}", plugin.id)),
                )
                .child(text_column)
                .on_press(move |state: &mut State| select_plugin(state, &select_id)),
        )
        .child(button)
        .child(icon(&icons::CHEVRON_RIGHT, metrics::ICON_MD).color(t.foreground_extra_muted))
}

fn plugin_installed_section(state: &State, plugins: &[&PluginInstallation], t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut section_col = col()
        .key("plugin-list-section")
        .role("tabpanel")
        .label(tr(lang, "インストール済み"))
        .w_full()
        .mb(24.0)
        .child(
            text(tr(lang, "インストール済み"))
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .mb(12.0),
        );
    if plugins.is_empty() {
        section_col.push_child(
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
        let rows: Vec<_> = plugins
            .iter()
            .map(|plugin| plugin_row(state, plugin, false, t))
            .collect();
        section_col.push_child(
            card("plugin-list", rows, t)
                .role("list")
                .label(tr(lang, "インストール済みプラグイン")),
        );
    }
    section_col
}

fn status_label(lang: Lang, status: PluginStatus) -> &'static str {
    match status {
        PluginStatus::Running => tr(lang, "実行中"),
        PluginStatus::Disabled => tr(lang, "無効"),
        PluginStatus::Failed => tr(lang, "失敗"),
    }
}

/// A 32 pt (or 48 pt on the detail header) plugin tile. Shows the registry listing icon when one
/// exists, then the plugin manifest's icon, and falls back to the initial on a neutral tile.
fn plugin_tile(state: &State, plugin: &PluginInstallation, size: f32, t: &Theme) -> El {
    let icon = plugin_registry_entry(state, plugin)
        .and_then(|entry| entry.icon.as_deref())
        .map(str::trim)
        .filter(|icon| !icon.is_empty())
        .or_else(|| {
            plugin
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|icon| !icon.is_empty())
        });
    plugin_icon_tile(state, &plugin.title, icon, Some(&plugin.directory), size, t)
}

fn plugin_host_id(state: &State) -> Option<&str> {
    state
        .managed_host
        .as_deref()
        .or_else(|| crate::state::host_id(state))
}

fn plugin_icon_tile(
    state: &State,
    name: &str,
    icon: Option<&str>,
    directory: Option<&str>,
    size: f32,
    t: &Theme,
) -> El {
    let radius = if size > 40.0 { 12.0 } else { 8.0 };
    if let Some(icon) = icon.map(str::trim).filter(|icon| !icon.is_empty()) {
        let web = icon.starts_with("https://")
            || icon.starts_with("http://")
            || icon.starts_with("data:image/");
        let image = if web {
            state
                .compose
                .plugin_media_images
                .resolver(9_100_000, None, "", state)(icon)
        } else if let Some(directory) = directory {
            let relative = std::path::Path::new(icon);
            let safe_relative = !relative.is_absolute()
                && relative.components().all(|component| {
                    matches!(
                        component,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                });
            let local = (safe_relative && state.managed_host.is_none())
                .then(|| std::path::Path::new(directory).join(relative))
                .filter(|path| path.is_file())
                .map(|path| path.to_string_lossy().into_owned());
            if let Some(path) = local {
                state
                    .compose
                    .plugin_media_images
                    .local_resolver(9_100_000, state)(&path)
            } else {
                plugin_host_id(state).and_then(|server_id| {
                    state.compose.plugin_media_images.resolver(
                        9_100_000,
                        Some(server_id),
                        directory,
                        state,
                    )(icon)
                })
            }
        } else {
            None
        };
        if let Some(image) = image {
            return el()
                .size(size, size)
                .radius(radius)
                .clip_rounded(radius)
                .pixels(image.pixels());
        }
    }
    let initial = name
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().collect::<String>())
        .unwrap_or_default();
    el().size(size, size)
        .center()
        .radius(radius)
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

fn plugin_registry_entry<'a>(
    state: &'a State,
    plugin: &PluginInstallation,
) -> Option<&'a PluginRegistryEntry> {
    let registry_id = plugin.registry_id.as_deref()?;
    state
        .plugin_registry
        .as_ref()?
        .iter()
        .find(|entry| entry.id == registry_id)
}

/// Upstream `installedPluginDescription`: the listing's localized description first, then the
/// plugin's own.
pub(crate) fn plugin_description(state: &State, plugin: &PluginInstallation) -> Option<String> {
    let locale = crate::state::registry_locale(state.settings.lang());
    plugin_registry_entry(state, plugin)
        .map(|entry| entry.localized_description(locale).to_owned())
        .filter(|description| !description.trim().is_empty())
        .or_else(|| {
            plugin
                .description
                .clone()
                .filter(|description| !description.trim().is_empty())
        })
        .or_else(|| {
            state
                .plugin_descriptions
                .get(&plugin.id)
                .cloned()
                .filter(|description| !description.trim().is_empty())
        })
}

/// Upstream `matchesInstalledQuery`: the plugin's id, name and description, plus the listing's
/// localized name and description.
pub(crate) fn matches_installed_query(state: &State, plugin: &PluginInstallation) -> bool {
    let own_description = plugin
        .description
        .as_deref()
        .or_else(|| {
            state
                .plugin_descriptions
                .get(&plugin.id)
                .map(String::as_str)
        })
        .unwrap_or_default();
    if state.matches_plugin_search(&[&plugin.id, &plugin.title, own_description]) {
        return true;
    }
    let locale = crate::state::registry_locale(state.settings.lang());
    plugin_registry_entry(state, plugin).is_some_and(|entry| {
        state.matches_plugin_search(&[
            entry.localized_title(locale),
            entry.localized_description(locale),
        ])
    })
}

pub(crate) fn plugin_meta(state: &State, plugin: &PluginInstallation) -> String {
    if let Some(entry) = plugin_registry_entry(state, plugin) {
        // Upstream `installedMeta`: the installed revision, never the registry's pin.
        let author = entry.author.as_deref();
        let version = (!plugin.version.is_empty()).then_some(plugin.version.as_str());
        return match (author, version) {
            (Some(author), Some(version)) => format!("{author} · {version}"),
            (Some(author), None) => author.to_owned(),
            (None, Some(version)) => version.to_owned(),
            (None, None) => plugin.source.clone(),
        };
    }
    plugin.source.clone()
}

/// Upstream `PluginRow`: tile, name with a 失敗 badge, the description, the source (or the
/// error) and the operation status, then the reload button, the enable switch and the chevron
/// that opens the plugin's own page.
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

    let name_text = if state.managed_host.is_some() {
        display_title.clone()
    } else {
        plugin.title.clone()
    };
    let mut name_line = row().w_full().gap(8.0).center_y().child(
        text(name_text)
            .font(type_scale::base())
            .color(t.foreground)
            .shrink()
            .truncate(),
    );
    if plugin.required {
        name_line.push_child(
            text(tr(lang, "必須"))
                .key(format!("plugin-required-badge-{}", plugin.id))
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .px(7.0)
                .py(2.0)
                .radius(999.0)
                .fill(t.surface3),
        );
    }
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
    } else if state.managed_host.is_none()
        && plugin.enabled
        && state.plugin_approval(&plugin.id) == Some(false)
    {
        // Decisions belong to the connected host, not to a remotely managed one.
        name_line.push_child(
            text(crate::i18n::tr_en(lang, "ブロック中", "blocked"))
                .key(format!("plugin-blocked-{}", plugin.id))
                .font(type_scale::sm())
                .color(t.status_warning)
                .px(7.0)
                .py(2.0)
                .radius(999.0)
                .fill(t.status_warning_tint),
        );
    }
    let mut text_column = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(name_line);
    if state.managed_host.is_some() {
        return gallery::remote_row(state, lang, plugin, text_column, t);
    }
    if let Some(description) = plugin_description(state, plugin) {
        text_column.push_child(
            text(description)
                .key(format!("plugin-description-{}", plugin.id))
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .truncate(),
        );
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
            text(plugin_meta(state, plugin))
                .key(format!("plugin-meta-{}", plugin.id))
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
        .pr(12.0)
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
                .child(
                    plugin_tile(state, plugin, 32.0, t)
                        .key(format!("plugin-installed-icon-{}", plugin.id)),
                )
                .child(text_column)
                .on_press(move |state: &mut State| select_plugin(state, &select_id)),
        )
        .child(reload_button(lang, plugin, live_mode, controls_disabled, t))
        .child(plugin_switch(lang, plugin, controls_disabled, t))
        .child(
            icon(&icons::CHEVRON_RIGHT, metrics::ICON_MD)
                .key(format!("plugin-chevron-{}", plugin.id))
                .color(t.foreground_extra_muted),
        )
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
                PluginActionKind::Require | PluginActionKind::Unrequire => tr(lang, "保存中…"),
            }
            .to_owned(),
            t.status_warning,
        ),
        PluginActionStatus::Succeeded => (
            match operation.action {
                PluginActionKind::Enable => trf(lang, "{0} を有効にしました", &[name]),
                PluginActionKind::Disable => trf(lang, "{0} を無効にしました", &[name]),
                PluginActionKind::Reload => trf(lang, "{0} を再読み込みしました", &[name]),
                PluginActionKind::Require => trf(lang, "{0} を必須に設定しました", &[name]),
                PluginActionKind::Unrequire => trf(lang, "{0} の必須設定を解除しました", &[name]),
            },
            t.status_success,
        ),
        PluginActionStatus::Failed { code, message } => {
            let action = match operation.action {
                PluginActionKind::Enable => tr(lang, "有効化"),
                PluginActionKind::Disable => tr(lang, "無効化"),
                PluginActionKind::Reload => tr(lang, "再読み込み"),
                PluginActionKind::Require | PluginActionKind::Unrequire => tr(lang, "保存"),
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
        .w(34.0)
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
                .ml(if enabled { 14.0 } else { 0.0 }),
        );
    if disabled {
        toggle
    } else {
        toggle.on_press(press)
    }
}

/// What the plugin page draws for a listing that is not installed.
fn listing_installation(entry: &PluginRegistryEntry, lang: Lang) -> PluginInstallation {
    PluginInstallation {
        id: entry.id.clone(),
        registry_id: Some(entry.id.clone()),
        title: entry
            .localized_title(crate::state::registry_locale(lang))
            .to_owned(),
        version: String::new(),
        source: entry.source.clone(),
        enabled: false,
        required: false,
        status: PluginStatus::Disabled,
        directory: String::new(),
        error: None,
        description: None,
        icon: None,
        media: Vec::new(),
    }
}

/// The settings screens of a plugin of the managed host.
fn remote_plugin_page(state: &State, name: &str, t: &Theme) -> El {
    let screens = plugin_settings_content(state, t);
    page("plugin-panel", name, None, t)
        .label(name.to_owned())
        .child(plugin_page_back(state, t))
        .child(screens.unwrap_or_else(|| {
            remote_placeholder(tr(state.settings.lang(), "設定画面はありません"), t)
        }))
}

fn plugin_page_back(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    row()
        .key("plugin-page-back")
        .role("button")
        .label(tr(lang, "プラグインに戻る"))
        .focusable(true)
        .center_y()
        .gap(6.0)
        .mb(16.0)
        .child(icon(&icons::ARROW_LEFT, metrics::ICON_MD).color(t.foreground_muted))
        .child(
            text(tr(lang, "プラグインに戻る"))
                .font(type_scale::base())
                .color(t.foreground_muted),
        )
        .on_press(|state: &mut State| close_plugin_page(state))
}

fn plugin_detail_page(
    state: &State,
    plugin: &PluginInstallation,
    t: &Theme,
    kit: &rune_kit::Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    gallery::dialogs(state, t, kit, layer);
    let registry = plugin_registry_entry(state, plugin).cloned();
    let max_width = if registry.is_some() {
        PLUGIN_PAGE_WIDE_MAX_WIDTH
    } else {
        PAGE_MAX_WIDTH
    };
    let mut page = col()
        .key("plugin-panel")
        .role("region")
        .label(tr(lang, "プラグイン"))
        .w_full()
        .max_w(max_width)
        .px(16.0)
        .pt(24.0)
        .pb(16.0)
        .child(plugin_page_back(state, t));
    if state.live_mode && !state.is_connected() {
        page.push_child(plugin_host_offline_alert(state, t));
    }
    match registry {
        Some(entry) => page.child(listed_plugin_page(state, plugin, &entry, t, kit, layer)),
        None => page.child(plugin_detail(state, plugin, t)),
    }
}

fn plugin_host_offline_alert(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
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
        )
}

fn plugin_tile_url(state: &State, name: &str, icon_url: Option<&str>, size: f32, t: &Theme) -> El {
    plugin_icon_tile(state, name, icon_url, None, size, t)
}

fn listed_plugin_page(
    state: &State,
    plugin: &PluginInstallation,
    entry: &PluginRegistryEntry,
    t: &Theme,
    kit: &rune_kit::Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let detail_result = state.plugin_registry_details.get(&entry.id);
    let detail = detail_result.and_then(|result| result.as_ref().ok());
    let detail_error = detail_result.and_then(|result| result.as_ref().err());
    let detail_loading = state.plugin_registry_detail_pending.contains(&entry.id)
        || (detail_result.is_none() && state.live_mode && state.is_connected());
    let screens = state.plugin_settings_screens();
    let has_settings = !screens.is_empty();
    let active_tab = if state.plugin_page_tab == PluginPageTab::Settings && !has_settings {
        PluginPageTab::Overview
    } else {
        state.plugin_page_tab
    };
    let history_count = detail.map(|detail| detail.history.len()).unwrap_or(0);
    let appearance = crate::theme::appearance_revision();
    let mut root = col()
        .key(format!("plugin-detail-{}", plugin.id))
        .role("group")
        .label(trf(lang, "{0} の詳細", &[&plugin.title]))
        .w_full()
        .gap(24.0);

    let runtime_error = state
        .plugin_runtime_snapshots
        .iter()
        .find(|runtime| runtime.plugin_id == plugin.id)
        .and_then(|runtime| runtime.error.clone());
    let operation = state
        .plugin_actions
        .get(&plugin.id)
        .map(|operation| format!("{:?}", operation));
    let update = state
        .plugin_updates
        .get(&plugin.id)
        .map(|preview| format!("{:?}", preview));
    let hero_version = (
        (
            lang,
            t.dark,
            appearance,
            plugin.id.clone(),
            plugin.title.clone(),
            plugin.version.clone(),
            plugin.source.clone(),
            plugin.enabled,
            format!("{:?}", plugin.status),
            plugin.error.clone(),
            plugin.description.clone(),
            plugin.icon.clone(),
        ),
        (
            plugin.media.clone(),
            entry.clone(),
            runtime_error,
            operation,
            update,
            state.plugins_enabled,
            state.plugin_busy,
            state.plugin_update_pending,
            state.is_connected(),
            state.live_mode,
            state.plugin_approval(&plugin.id),
            state.compose.plugin_media_images.version(9_100_000),
        ),
        (
            state.open_listing().and(state.plugin_error.clone()),
            plugin.required,
            state.manager_supports("pluginRequired"),
        ),
    );
    let hero = rune::memo(format!("plugin-hero-{}", plugin.id), hero_version, || {
        col()
            .w_full()
            .child(listed_plugin_hero(state, plugin, entry, t))
    });
    root.push_child(
        row()
            .w_full()
            .gap(8.0)
            .items_start()
            .child(hero.grow(1.0).w(0.0).min_w(0.0))
            .children(
                gallery::listing_menu(state, entry, t, kit, layer)
                    // Beside the header, which is as tall as its icon.
                    .map(|menu| row().h(48.0).center_y().child(menu)),
            ),
    );

    // Upstream `listingImages`: localized image media only; videos are not shown.
    let images = entry.images(crate::state::registry_locale(lang));
    if !images.is_empty() {
        let media_versions: Vec<u64> = (0..images.len())
            .map(|index| {
                state
                    .compose
                    .plugin_media_images
                    .version(9_200_000 + index as u64)
            })
            .collect();
        let media_version = (
            entry.id.clone(),
            images.clone(),
            media_versions,
            t.dark,
            appearance,
        );
        root.push_child(rune::memo(
            format!("plugin-media-{}", entry.id),
            media_version,
            || col().w_full().child(plugin_media_strip(state, &images, t)),
        ));
    }

    let tabs_version = (
        lang,
        active_tab,
        has_settings,
        history_count,
        t.dark,
        appearance,
    );
    let tabs = rune::memo(
        format!("plugin-page-tabs-{}", plugin.id),
        tabs_version,
        || {
            col().w_full().child(plugin_page_tabs(
                lang,
                active_tab,
                has_settings,
                history_count,
                t,
            ))
        },
    );

    let content = match active_tab {
        PluginPageTab::Settings => plugin_settings_tab_content(state, plugin, t),
        PluginPageTab::Overview => {
            let version = (
                lang,
                t.dark,
                appearance,
                plugin.id.clone(),
                entry.clone(),
                detail.cloned(),
                detail_loading,
                detail_error.cloned(),
                plugin.description.clone(),
                state.compose.plugin_media_images.version(9_300_000),
            );
            rune::memo(
                format!("plugin-overview-content-{}", plugin.id),
                version,
                || {
                    col().w_full().child(plugin_overview_panel(
                        state,
                        plugin,
                        entry,
                        detail,
                        detail_loading,
                        detail_error,
                        t,
                    ))
                },
            )
        }
        PluginPageTab::Scorecard => {
            let version = (
                lang,
                t.dark,
                appearance,
                plugin.id.clone(),
                entry.clone(),
                detail.cloned(),
                detail_loading,
                detail_error.cloned(),
            );
            rune::memo(
                format!("plugin-scorecard-content-{}", plugin.id),
                version,
                || {
                    col().w_full().child(plugin_scorecard_panel(
                        state,
                        plugin,
                        entry,
                        detail,
                        detail_loading,
                        detail_error,
                        t,
                    ))
                },
            )
        }
        PluginPageTab::Updates => {
            let version = (
                lang,
                t.dark,
                appearance,
                plugin.id.clone(),
                entry.clone(),
                detail.cloned(),
                detail_loading,
            );
            rune::memo(
                format!("plugin-updates-content-{}", plugin.id),
                version,
                || {
                    col().w_full().child(plugin_updates_panel(
                        state,
                        plugin,
                        entry,
                        detail,
                        detail_loading,
                        t,
                    ))
                },
            )
        }
    };
    let main = col()
        .key("plugin-page-main")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(tabs)
        .child(content);

    let sidebar_version = (
        (
            lang,
            t.dark,
            appearance,
            active_tab,
            plugin.id.clone(),
            plugin.title.clone(),
            plugin.version.clone(),
            plugin.enabled,
            format!("{:?}", plugin.status),
            plugin.error.clone(),
            plugin.directory.clone(),
            entry.clone(),
        ),
        (detail.cloned(), state.plugin_approval(&plugin.id)),
    );
    let sidebar = rune::memo(
        format!("plugin-page-sidebar-{}", plugin.id),
        sidebar_version,
        || {
            let mut sidebar = col()
                .key(format!("plugin-page-sidebar-{}", plugin.id))
                .w(PLUGIN_PAGE_SIDEBAR_WIDTH)
                .shrink()
                .gap(16.0);
            if let Some(glance) = scorecard_glance_card(state, entry, detail, active_tab, t) {
                sidebar.push_child(glance);
            }
            sidebar.push_child(listed_details_card(state, plugin, entry, detail, t));
            if let Some(author) = author_card(state, entry, t) {
                sidebar.push_child(author);
            }
            sidebar
        },
    );
    root.push_child(
        row()
            .key("plugin-page-columns")
            .w_full()
            .gap(24.0)
            .items_start()
            .child(main)
            .child(sidebar),
    );

    let installed_plugins: Vec<(String, Option<String>)> = state
        .plugins
        .iter()
        .map(|plugin| (plugin.id.clone(), plugin.registry_id.clone()))
        .collect();
    let related_version = (
        lang,
        t.dark,
        appearance,
        entry.clone(),
        state.plugin_registry.clone(),
        installed_plugins,
        state.compose.plugin_media_images.version(9_100_000),
    );
    root.push_child(rune::memo(
        format!("plugin-related-{}", entry.id),
        related_version,
        || {
            col()
                .key(format!("plugin-related-{}", entry.id))
                .w_full()
                .children(related_plugins_section(state, entry, t))
        },
    ));
    root
}

fn plugin_detail_controls(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let connected = state.is_connected() && !state.plugin_busy;
    let operation = state.plugin_actions.get(&plugin.id);
    let in_flight = operation.is_some_and(PluginActionState::in_flight);
    let controls_disabled =
        state.live_mode && (!connected || in_flight || state.plugin_update_pending);
    let mut controls = row().gap(8.0).center_y();
    if let Some(preview) = local_plugin_update(state, plugin) {
        let proposal = preview.proposal.clone();
        controls.push_child(action_button(
            format!("plugin-update-{}", plugin.id),
            tr(lang, "アップデート"),
            "Update",
            can_manage_plugins(state) && proposal.is_some(),
            t.surface3,
            t.foreground,
            move |s, _| {
                if let Some(proposal) = proposal.clone() {
                    s.apply_plugin_updates(vec![proposal]);
                }
            },
        ));
    }
    controls.push_child(reload_button(
        lang,
        plugin,
        state.live_mode,
        controls_disabled,
        t,
    ));
    controls.push_child(plugin_switch(lang, plugin, controls_disabled, t));
    if state.live_mode {
        controls.push_child(gallery::remove_button(state, plugin, t));
    }
    controls
}

fn listed_plugin_hero(
    state: &State,
    plugin: &PluginInstallation,
    entry: &PluginRegistryEntry,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let operation = state.plugin_actions.get(&plugin.id);
    let error = compatibility_error(state, plugin)
        .or(plugin.error.as_ref())
        .cloned()
        .or_else(|| {
            state
                .plugin_runtime_snapshots
                .iter()
                .find(|runtime| runtime.plugin_id == plugin.id)
                .and_then(|runtime| runtime.error.clone())
        });
    let install_error = state.open_listing().and(state.plugin_error.as_ref());
    let failed = plugin.status == PluginStatus::Failed || error.is_some();
    let mut name_row = row().w_full().gap(8.0).center_y().child(
        text(plugin.title.clone())
            .key(format!("plugin-detail-title-{}", plugin.id))
            .font(type_scale::xl())
            .color(t.foreground)
            .shrink()
            .truncate(),
    );
    if failed {
        name_row.push_child(
            text(tr(lang, "失敗"))
                .font(type_scale::sm_medium())
                .color(t.status_danger)
                .px(6.0)
                .radius(4.0)
                .fill(t.status_danger_tint),
        );
    }
    let mut meta = row().w_full().gap(6.0).center_y();
    if let Some(author) = &entry.author {
        let initial = author
            .chars()
            .next()
            .map(|ch| ch.to_uppercase().collect::<String>())
            .unwrap_or_default();
        meta.push_child(
            el().size(16.0, 16.0)
                .radius(8.0)
                .fill(t.surface2)
                .border(1.0, t.border)
                .center()
                .child(
                    text(initial)
                        .font(type_scale::sm())
                        .color(t.foreground_muted),
                ),
        );
        meta.push_child(
            text(author.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .truncate(),
        );
    }
    if let Some(installs) = entry.installs {
        meta.push_child(
            text("·")
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        );
        meta.push_child(icon(&icons::DOWNLOAD, 12.0).color(t.foreground_extra_muted));
        meta.push_child(
            text(installs.to_string())
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    let header = row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(plugin_tile(state, plugin, 48.0, t).key(format!("plugin-detail-icon-{}", plugin.id)))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(4.0)
                .child(name_row)
                .child(meta),
        )
        .child(match state.open_listing() {
            Some(_) => gallery::install_button(state, entry, t),
            None => plugin_detail_controls(state, plugin, t),
        });
    let mut hero = col()
        .key("plugin-page-hero")
        .w_full()
        .gap(16.0)
        .child(header);
    if let Some(description) = plugin_description(state, plugin) {
        hero.push_child(
            text(description)
                .key(format!("plugin-detail-description-{}", plugin.id))
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .wrap(),
        );
    }
    if state.plugins_enabled == Some(false) {
        hero.push_child(gallery::plugins_off_alert(state, t));
    }
    if let Some(operation) = operation {
        let (status_text, status_color) = operation_status(lang, plugin, operation, t);
        hero.push_child(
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
    if let Some(error) = install_error {
        hero.push_child(message_row(
            "plugin-management-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    if let Some(error) = error {
        hero.push_child(
            col()
                .key(format!("plugin-detail-error-card-{}", plugin.id))
                .w_full()
                .padding(12.0)
                .radius(8.0)
                .fill(t.status_danger_tint)
                .child(
                    text(trf(lang, "プラグインクライアントのエラー: {0}", &[&error]))
                        .key(format!("plugin-detail-error-{}", plugin.id))
                        .role("alert")
                        .label(trf(lang, "最後のエラー: {0}", &[&error]))
                        .font(type_scale::sm())
                        .color(t.status_danger)
                        .w_full()
                        .wrap(),
                ),
        );
    }
    if plugin.enabled && state.plugin_approval(&plugin.id) == Some(false) {
        hero.push_child(gallery::approval_row(state, plugin, t));
    }
    if state.open_listing().is_none()
        && let Some(required) = gallery::required_row(state, plugin, t)
    {
        hero.push_child(required);
    }
    hero
}

fn plugin_media_strip(state: &State, urls: &[String], t: &Theme) -> El {
    let mut strip = row().key("plugin-media-strip").gap(12.0).scroll_x();
    for (index, url) in urls.iter().enumerate() {
        let resolver =
            state
                .compose
                .plugin_media_images
                .resolver(9_200_000 + index as u64, None, "", state);
        let card = if let Some(image) = resolver(url) {
            el().w(300.0)
                .h(170.0)
                .radius(12.0)
                .clip_rounded(12.0)
                .pixels(image.pixels())
        } else {
            col()
                .w(300.0)
                .h(170.0)
                .radius(12.0)
                .fill(t.surface1)
                .border(1.0, t.border)
                .center()
                .child(icon(&icons::IMAGE, 24.0).color(t.foreground_extra_muted))
        };
        strip.push_child(card.key(format!("plugin-media-{index}")));
    }
    strip.with_scroll_bar_x(t)
}

fn segmented_tab_thumb(t: &Theme) -> (Color, Color) {
    if t.dark {
        (t.surface3, t.interaction_highlight)
    } else {
        (t.surface0, Color::TRANSPARENT)
    }
}

fn plugin_page_tabs(
    lang: Lang,
    active: PluginPageTab,
    has_settings: bool,
    history_count: usize,
    t: &Theme,
) -> El {
    let mut tabs: Vec<(PluginPageTab, String, &'static str)> = Vec::new();
    if has_settings {
        tabs.push((
            PluginPageTab::Settings,
            tr(lang, "設定").to_owned(),
            "settings",
        ));
    }
    tabs.push((
        PluginPageTab::Overview,
        tr(lang, "概要").to_owned(),
        "overview",
    ));
    tabs.push((
        PluginPageTab::Scorecard,
        tr(lang, "スコアカード").to_owned(),
        "scorecard",
    ));
    let updates = if history_count > 0 {
        trf(lang, "更新履歴 · {0}", &[&history_count.to_string()])
    } else {
        tr(lang, "更新履歴").to_owned()
    };
    tabs.push((PluginPageTab::Updates, updates, "updates"));
    let mut tabs_row = row()
        .key("plugin-page-tabs")
        .role("tablist")
        .self_start()
        .padding(2.0)
        .gap(2.0)
        .radius(16.0)
        .fill(t.surface2)
        .mb(16.0);
    for (tab, label, slug) in tabs {
        let selected = tab == active;
        let ink = if selected {
            t.foreground
        } else {
            t.foreground_muted
        };
        tabs_row.push_child(
            row()
                .key(format!("plugin-page-tab-{slug}"))
                .role("tab")
                .label(label.clone())
                .checked(selected)
                .focusable(true)
                .center_y()
                .justify_center()
                .h(28.0)
                .px(12.0)
                .radius(14.0)
                .border(
                    1.0,
                    if selected {
                        segmented_tab_thumb(t).1
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .fill(if selected {
                    segmented_tab_thumb(t).0
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if selected {
                    segmented_tab_thumb(t).0
                } else {
                    t.interaction_highlight
                })
                .child(text(label).font(type_scale::base()).color(ink))
                .on_press(move |state: &mut State| state.select_plugin_page_tab(tab)),
        );
    }
    tabs_row
}

fn localized_overview<'a>(state: &State, detail: &'a PluginRegistryDetail) -> &'a str {
    let locale = crate::state::registry_locale(state.settings.lang());
    if locale != "en"
        && let Some(translated) = detail
            .overview_translations
            .get(locale)
            .filter(|text| !text.trim().is_empty())
    {
        return translated.as_str();
    }
    detail.readme.as_str()
}

fn plugin_overview_panel(
    state: &State,
    plugin: &PluginInstallation,
    entry: &PluginRegistryEntry,
    detail: Option<&PluginRegistryDetail>,
    loading: bool,
    error: Option<&String>,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    if let Some(detail) = detail {
        let overview = localized_overview(state, detail).trim();
        if !overview.is_empty() {
            let resolver = state
                .compose
                .plugin_media_images
                .resolver(9_300_000, None, "", state);
            let markdown = rune_kit::Markdown::new(overview.to_owned())
                .images(resolver)
                .hard_breaks(true)
                .selectable(true)
                .on_link_tx(|state: &mut State, url: &str, tx: &mut rune::Tx| {
                    crate::sidebar_actions::open_plugin_link(state, tx, url);
                })
                .render(&crate::theme::markdown_style(t, &crate::theme::kit(t.dark)));
            return col()
                .key("plugin-overview-panel")
                .w_full()
                .radius(8.0)
                .fill(t.surface1)
                .border(1.0, t.border)
                .padding(16.0)
                .child(markdown);
        }
    }
    if loading {
        return col()
            .key("plugin-overview-panel")
            .w_full()
            .child(value_text(
                "plugin-overview-loading",
                tr(lang, "概要を読み込み中…"),
                t,
            ));
    }
    if let Some(error) = error {
        return col()
            .key("plugin-overview-panel")
            .w_full()
            .gap(12.0)
            .child(message_row(
                "plugin-overview-error".into(),
                error.clone(),
                t.status_danger,
                true,
            ))
            .child(
                text(
                    plugin_description(state, plugin)
                        .or_else(|| {
                            Some(
                                entry
                                    .localized_description(crate::state::registry_locale(lang))
                                    .to_owned(),
                            )
                        })
                        .unwrap_or_default(),
                )
                .font(type_scale::base())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
            );
    }
    col().key("plugin-overview-panel").w_full().child(
        text(plugin_description(state, plugin).unwrap_or_else(|| {
            entry
                .localized_description(crate::state::registry_locale(lang))
                .to_owned()
        }))
        .font(type_scale::base())
        .color(t.foreground)
        .w_full()
        .wrap(),
    )
}

fn plugin_health_grade_label(lang: Lang, grade: &str) -> String {
    match grade {
        "excellent" => tr(lang, "優秀").to_owned(),
        "good" => tr(lang, "良好").to_owned(),
        "fair" => tr(lang, "普通").to_owned(),
        "low" => tr(lang, "低").to_owned(),
        other => other.to_owned(),
    }
}

fn plugin_review_status_label(lang: Lang, status: &str) -> String {
    match status {
        "passed" => tr(lang, "通過").to_owned(),
        "passed_with_notes" => tr(lang, "注記付きで通過").to_owned(),
        "unreviewed" => tr(lang, "未レビュー").to_owned(),
        other => other.to_owned(),
    }
}

fn health_score(grade: &str) -> u8 {
    match grade {
        "excellent" => 4,
        "good" => 3,
        "fair" => 2,
        "low" => 1,
        _ => 2,
    }
}

fn health_tone(grade: &str, t: &Theme) -> Color {
    match grade {
        "excellent" | "good" => t.status_success,
        "low" => t.status_danger,
        _ => t.status_warning,
    }
}

fn review_tone(status: &str, t: &Theme) -> Color {
    match status {
        "passed" => t.status_success,
        "passed_with_notes" => t.status_warning,
        _ => t.status_danger,
    }
}

fn semaphore_bar(score: u8, tone: Color, t: &Theme) -> El {
    let score = score.min(4);
    let mut bar = row().gap(4.0).w_full();
    for index in 1..=4u8 {
        bar.push_child(el().grow(1.0).h(4.0).radius(2.0).fill(if index <= score {
            tone
        } else {
            t.surface3
        }));
    }
    bar
}

fn scorecard_glance_card(
    state: &State,
    entry: &PluginRegistryEntry,
    detail: Option<&PluginRegistryDetail>,
    active: PluginPageTab,
    t: &Theme,
) -> Option<El> {
    let lang = state.settings.lang();
    let health_grade = detail
        .and_then(|detail| detail.health.as_ref().map(|health| health.grade.clone()))
        .or_else(|| entry.scorecard_health_grade.clone());
    let review = detail
        .and_then(|detail| detail.review.as_ref())
        .map(|review| (review.status.clone(), review.score))
        .or_else(|| {
            entry
                .review_status
                .clone()
                .map(|status| (status, entry.review_score.unwrap_or(2)))
        });
    if health_grade.is_none() && review.is_none() {
        return None;
    }
    let mut card = col()
        .key("plugin-glance-card")
        .role("button")
        .label(tr(lang, "スコアカード"))
        .focusable(true)
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .radius(8.0)
        .fill(t.surface1)
        .border(
            1.0,
            if active == PluginPageTab::Scorecard {
                t.accent
            } else {
                t.border
            },
        )
        .hover_fill(t.surface2)
        .on_press(|state: &mut State| state.select_plugin_page_tab(PluginPageTab::Scorecard));
    if let Some(grade) = health_grade {
        let tone = health_tone(&grade, t);
        card.push_child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .child(
                            text(tr(lang, "健全性"))
                                .font(type_scale::sm())
                                .color(t.foreground_muted),
                        )
                        .child(
                            text(plugin_health_grade_label(lang, &grade))
                                .font(type_scale::sm_medium())
                                .color(tone),
                        ),
                )
                .child(semaphore_bar(health_score(&grade), tone, t)),
        );
    }
    if let Some((status, score)) = review {
        let tone = review_tone(&status, t);
        card.push_child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .child(
                            text(tr(lang, "レビュー"))
                                .font(type_scale::sm())
                                .color(t.foreground_muted),
                        )
                        .child(
                            text(plugin_review_status_label(lang, &status))
                                .font(type_scale::sm_medium())
                                .color(tone),
                        ),
                )
                .child(semaphore_bar(score, tone, t)),
        );
    }
    Some(card)
}

fn scorecard_item_row(item: &PluginReviewItemDetail, t: &Theme) -> El {
    let mut col = col().w_full().gap(2.0).child(
        text(match &item.label {
            Some(label) => format!("{label}: {}", item.summary),
            None => item.summary.clone(),
        })
        .font(type_scale::sm())
        .color(t.foreground)
        .w_full()
        .wrap(),
    );
    if let Some(details) = &item.details {
        col.push_child(
            text(details.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
        );
    }
    col
}

fn scorecard_group(
    key: String,
    title: String,
    items: &[PluginReviewItemDetail],
    t: &Theme,
) -> Option<El> {
    if items.is_empty() {
        return None;
    }
    let mut col = col()
        .key(key)
        .w_full()
        .padding(16.0)
        .gap(8.0)
        .child(text(title).font(type_scale::sm()).color(t.foreground_muted));
    for item in items {
        col.push_child(scorecard_item_row(item, t));
    }
    Some(col)
}

fn plugin_scorecard_panel(
    state: &State,
    _plugin: &PluginInstallation,
    entry: &PluginRegistryEntry,
    detail: Option<&PluginRegistryDetail>,
    loading: bool,
    error: Option<&String>,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let mut root = col().key("plugin-scorecard-panel").w_full().gap(24.0);
    if let Some(detail) = detail {
        if let Some(health) = &detail.health {
            root.push_child(health_card(lang, health, t));
        }
        if let Some(review) = &detail.review {
            let policy_url = review
                .policy_url
                .as_deref()
                .or(entry.review_policy_url.as_deref());
            root.push_child(review_card(lang, review, policy_url, t));
        }
        if detail.health.is_none() && detail.review.is_none() {
            root.push_child(message_row(
                "plugin-scorecard-empty".into(),
                tr(lang, "スコアカードはありません").to_owned(),
                t.foreground_muted,
                false,
            ));
        }
        return root;
    }
    if loading {
        root.push_child(value_text(
            "plugin-scorecard-loading",
            tr(lang, "スコアカードを読み込み中…"),
            t,
        ));
    } else if let Some(error) = error {
        root.push_child(message_row(
            "plugin-scorecard-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    } else if entry.scorecard_health_grade.is_none() && entry.review_status.is_none() {
        root.push_child(message_row(
            "plugin-scorecard-empty".into(),
            tr(lang, "スコアカードはありません").to_owned(),
            t.foreground_muted,
            false,
        ));
    }
    root
}

fn health_card(lang: Lang, health: &PluginHealthDetail, t: &Theme) -> El {
    let tone = health_tone(&health.grade, t);
    let mut rows = Vec::new();
    rows.push(
        col()
            .w_full()
            .padding(16.0)
            .gap(8.0)
            .child(
                row()
                    .w_full()
                    .justify_between()
                    .child(
                        text(tr(lang, "健全性"))
                            .font(type_scale::base())
                            .color(t.foreground),
                    )
                    .child(
                        text(plugin_health_grade_label(lang, &health.grade))
                            .font(type_scale::base_medium())
                            .color(tone),
                    ),
            )
            .child(semaphore_bar(health_score(&health.grade), tone, t))
            .child(
                text(health.summary.clone())
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .w_full()
                    .wrap(),
            ),
    );
    for signal in &health.signals {
        rows.push(scorecard_signal_row(lang, signal, t));
    }
    card("plugin-scorecard-health", rows, t)
}

fn scorecard_signal_row(lang: Lang, signal: &PluginHealthSignalDetail, t: &Theme) -> El {
    let label = match signal.id.as_str() {
        "hygiene" => tr(lang, "整備状況").to_owned(),
        "maintenance" => tr(lang, "メンテナンス").to_owned(),
        "responsiveness" => tr(lang, "対応速度").to_owned(),
        "adoption" => tr(lang, "採用状況").to_owned(),
        _ => signal.label.clone().unwrap_or_else(|| signal.id.clone()),
    };
    col()
        .w_full()
        .padding(16.0)
        .gap(2.0)
        .child(
            text(label)
                .font(type_scale::sm_medium())
                .color(t.foreground),
        )
        .child(
            text(signal.summary.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
        )
}

fn review_card(lang: Lang, review: &PluginReviewDetail, policy_url: Option<&str>, t: &Theme) -> El {
    let tone = review_tone(&review.status, t);
    let mut rows = Vec::new();
    let mut header = col()
        .w_full()
        .padding(16.0)
        .gap(8.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .child(
                    text(tr(lang, "レビュー"))
                        .font(type_scale::base())
                        .color(t.foreground),
                )
                .child(
                    text(plugin_review_status_label(lang, &review.status))
                        .font(type_scale::base_medium())
                        .color(tone),
                ),
        )
        .child(semaphore_bar(review.score, tone, t));
    if let Some(date) = &review.reviewed_at {
        header.push_child(
            text(format_plugin_date(lang, date))
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    rows.push(header);
    if let Some(group) = scorecard_group(
        "plugin-review-notes".into(),
        tr(lang, "レビュー注記").to_owned(),
        &review.notes,
        t,
    ) {
        rows.push(group);
    }
    if let Some(group) = scorecard_group(
        "plugin-review-passed".into(),
        tr(lang, "通過したチェック").to_owned(),
        &review.passed,
        t,
    ) {
        rows.push(group);
    }
    if let Some(group) = scorecard_group(
        "plugin-review-capabilities".into(),
        tr(lang, "機能とアクセス").to_owned(),
        &review.capabilities,
        t,
    ) {
        rows.push(group);
    }
    if let Some(url) = policy_url.filter(|url| url.starts_with("https://")) {
        let url = url.to_owned();
        rows.push(
            row()
                .key("plugin-review-policy")
                .role("button")
                .label(tr(lang, "レビューポリシー"))
                .focusable(true)
                .padding(16.0)
                .gap(4.0)
                .center_y()
                .child(
                    text(tr(lang, "レビューポリシー"))
                        .font(type_scale::sm())
                        .color(t.accent),
                )
                .child(icon(&icons::EXTERNAL_LINK, 12.0).color(t.accent))
                .on_press_tx(move |state: &mut State, tx: &mut rune::Tx| {
                    crate::sidebar_actions::open_plugin_link(state, tx, &url);
                }),
        );
    }
    card("plugin-scorecard-review", rows, t)
}

fn plugin_revision_destination(lang: Lang, revision: &PluginRevisionDetail) -> &'static str {
    if revision.kind == "npm" {
        tr(lang, "npm パッケージ")
    } else if revision.tag.is_some() {
        tr(lang, "GitHub リリース")
    } else if revision.commit.is_some() {
        tr(lang, "コミットスナップショット")
    } else {
        tr(lang, "リポジトリを見る")
    }
}

fn plugin_revision_badge(revision: &PluginRevisionDetail) -> String {
    if revision.kind == "git"
        && revision.tag.is_some()
        && let Some(commit) = &revision.commit
    {
        return format!("git · {}", short_plugin_revision(commit));
    }
    revision.kind.clone()
}

fn plugin_revisions(
    entry: &PluginRegistryEntry,
    detail: Option<&PluginRegistryDetail>,
) -> Vec<PluginRevisionDetail> {
    if let Some(detail) = detail
        && !detail.history.is_empty()
    {
        return detail.history.clone();
    }
    vec![PluginRevisionDetail {
        label: entry
            .version
            .clone()
            .or_else(|| entry.artifact_commit.as_deref().map(short_plugin_revision))
            .unwrap_or_else(|| entry.artifact_kind.clone()),
        kind: entry.artifact_kind.clone(),
        version: entry.version.clone(),
        commit: entry.artifact_commit.clone(),
        tag: None,
        published_at: entry.updated_at.clone().unwrap_or_default(),
        url: entry.repository_url.clone(),
        review_url: None,
    }]
}

fn plugin_updates_panel(
    state: &State,
    plugin: &PluginInstallation,
    entry: &PluginRegistryEntry,
    detail: Option<&PluginRegistryDetail>,
    loading: bool,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let _ = plugin;
    if detail.is_none() && loading {
        return col().key("plugin-updates-panel").w_full().child(value_text(
            "plugin-updates-loading",
            tr(lang, "更新履歴を読み込み中…"),
            t,
        ));
    }
    let revisions = plugin_revisions(entry, detail);
    let mut rows = Vec::new();
    for (index, revision) in revisions.iter().enumerate() {
        let mut top = row().gap(8.0).center_y().child(
            text(revision.label.clone())
                .font(type_scale::base_medium())
                .color(t.foreground),
        );
        let badge = plugin_revision_badge(revision);
        if !badge.is_empty() {
            top.push_child(
                text(badge)
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .px(6.0)
                    .py(1.0)
                    .radius(4.0)
                    .fill(t.surface2)
                    .border(1.0, t.border),
            );
        }
        if index == 0 {
            top.push_child(
                text(tr(lang, "現在のピン"))
                    .font(type_scale::sm_medium())
                    .color(t.status_success)
                    .px(8.0)
                    .py(1.0)
                    .radius(8.0)
                    .fill(t.surface2),
            );
        }
        let date = if revision.published_at.is_empty() {
            String::new()
        } else {
            format_plugin_date(lang, &revision.published_at)
        };
        let mut left = col().grow(1.0).shrink().min_w(0.0).gap(4.0).child(top);
        if !date.is_empty() {
            left.push_child(text(date).font(type_scale::sm()).color(t.foreground_muted));
        }
        let destination = row()
            .gap(4.0)
            .center_y()
            .child(
                text(plugin_revision_destination(lang, revision))
                    .font(type_scale::sm())
                    .color(t.foreground_extra_muted),
            )
            .child(icon(&icons::CHEVRON_RIGHT, 14.0).color(t.foreground_extra_muted));
        rows.push(
            row()
                .key(format!("plugin-revision-{index}"))
                .w_full()
                .padding(16.0)
                .gap(12.0)
                .center_y()
                .child(left)
                .child(destination),
        );
    }
    let list = card("plugin-revisions", rows, t);
    let mut root = col()
        .key("plugin-updates-panel")
        .w_full()
        .gap(16.0)
        .child(list);
    if let Some(url) = entry.repository_url.clone() {
        root.push_child(
            row()
                .key("plugin-repository-link")
                .role("button")
                .label(tr(lang, "リポジトリを見る"))
                .focusable(true)
                .gap(4.0)
                .center_y()
                .child(
                    text(tr(lang, "リポジトリを見る"))
                        .font(type_scale::sm())
                        .color(t.accent),
                )
                .on_press_tx(move |state: &mut State, tx: &mut rune::Tx| {
                    crate::sidebar_actions::open_plugin_link(state, tx, &url);
                }),
        );
    }
    root
}

fn format_plugin_date(lang: Lang, iso: &str) -> String {
    let date = iso.get(..10).unwrap_or(iso);
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() == 3
        && let (Ok(year), Ok(month), Ok(day)) = (
            parts[0].parse::<u32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        )
    {
        return match lang {
            Lang::Ja => format!("{year}年{month}月{day}日"),
            Lang::En => {
                const MONTHS: [&str; 12] = [
                    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov",
                    "Dec",
                ];
                let month = MONTHS
                    .get(month.saturating_sub(1) as usize)
                    .copied()
                    .unwrap_or("");
                format!("{month} {day}, {year}")
            }
        };
    }
    iso.to_owned()
}

fn listed_details_card(
    state: &State,
    plugin: &PluginInstallation,
    entry: &PluginRegistryEntry,
    detail: Option<&PluginRegistryDetail>,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let mut rows = Vec::new();
    let version = if !plugin.version.is_empty() {
        Some(plugin.version.clone())
    } else {
        entry.version.clone()
    };
    if let Some(version) = version {
        rows.push(detail_kv_row(
            lang,
            "plugin-version",
            tr(lang, "バージョン"),
            &version,
            t,
        ));
    }
    if let Some(requirement) = &entry.requirements_paseo {
        rows.push(detail_kv_row(
            lang,
            "plugin-compatibility",
            tr(lang, "互換性"),
            &format!("Paseo {requirement}"),
            t,
        ));
    }
    if let Some(requirement) = &entry.requirements_app {
        rows.push(detail_kv_row(
            lang,
            "plugin-app-compatibility",
            tr(lang, "アプリの互換性"),
            &format!("Paseo {requirement}"),
            t,
        ));
    }
    if let Some(license) = &entry.license {
        rows.push(detail_kv_row(
            lang,
            "plugin-license",
            tr(lang, "ライセンス"),
            license,
            t,
        ));
    }
    if let Some(published) = &entry.published_at {
        rows.push(detail_kv_row(
            lang,
            "plugin-published",
            tr(lang, "公開日"),
            &format_plugin_date(lang, published),
            t,
        ));
    }
    if let Some(updated) = &entry.updated_at {
        rows.push(detail_kv_row(
            lang,
            "plugin-updated",
            tr(lang, "更新日"),
            &format_plugin_date(lang, updated),
            t,
        ));
    }
    if let Some(platforms) = detail
        .and_then(|detail| detail.review.as_ref())
        .map(|review| review.platforms.clone())
        .filter(|platforms| !platforms.is_empty())
    {
        let labels: Vec<String> = platforms
            .iter()
            .map(|platform| match platform.to_ascii_lowercase().as_str() {
                "desktop" => tr(lang, "デスクトップ").to_owned(),
                "web" => "Web".to_owned(),
                "ios" => "iOS".to_owned(),
                "android" => "Android".to_owned(),
                _ => platform.clone(),
            })
            .collect();
        rows.push(detail_kv_row(
            lang,
            "plugin-platforms",
            tr(lang, "プラットフォーム"),
            &labels.join(" · "),
            t,
        ));
    }
    let mut card = col()
        .key(format!("plugin-details-{}", plugin.id))
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .radius(8.0)
        .fill(t.surface1)
        .border(1.0, t.border)
        .children(rows);
    if !entry.categories.is_empty() {
        let mut tags = row()
            .key(format!("plugin-tags-{}", plugin.id))
            .w_full()
            .flex_wrap()
            .gap(6.0);
        for category in &entry.categories {
            tags.push_child(
                text(category.clone())
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .px(8.0)
                    .py(2.0)
                    .radius(4.0)
                    .fill(t.surface2)
                    .border(1.0, t.border),
            );
        }
        card.push_child(tags);
    }
    card
}

fn detail_kv_row(_lang: Lang, key: &str, label: &str, value: &str, t: &Theme) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .gap(12.0)
        .items_start()
        .child(
            text(label.to_owned())
                .font(type_scale::sm())
                .color(t.foreground_extra_muted)
                .shrink(),
        )
        .child(
            text(value.to_owned())
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .font(type_scale::sm())
                .color(t.foreground)
                .truncate(),
        )
}

fn author_plugin_count(state: &State, entry: &PluginRegistryEntry) -> usize {
    let Some(entries) = &state.plugin_registry else {
        return 1;
    };
    let owner = entry.id.split('/').next().unwrap_or("");
    let count = entries
        .iter()
        .filter(|candidate| candidate.id.split('/').next() == Some(owner))
        .count();
    count.max(1)
}

fn author_card(state: &State, entry: &PluginRegistryEntry, t: &Theme) -> Option<El> {
    let lang = state.settings.lang();
    let author = entry.author.clone()?;
    let handle = entry
        .author_github
        .clone()
        .unwrap_or_else(|| entry.id.split('/').next().unwrap_or("").to_owned());
    let count = author_plugin_count(state, entry);
    let initial = author
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().collect::<String>())
        .unwrap_or_default();
    let mut card = col()
        .key(format!("plugin-author-card-{}", entry.id))
        .w_full()
        .padding(16.0)
        .gap(10.0)
        .radius(8.0)
        .fill(t.surface1)
        .border(1.0, t.border)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    el().size(32.0, 32.0)
                        .radius(16.0)
                        .fill(t.surface2)
                        .border(1.0, t.border)
                        .center()
                        .child(
                            text(initial)
                                .font(type_scale::base())
                                .color(t.foreground_muted),
                        ),
                )
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(author)
                                .font(type_scale::base_medium())
                                .color(t.foreground)
                                .truncate(),
                        )
                        .child(
                            text(if count > 1 {
                                format!(
                                    "@{handle} · {}",
                                    trf(lang, "{0} 件のプラグイン", &[&count.to_string()])
                                )
                            } else {
                                format!("@{handle}")
                            })
                            .font(type_scale::sm())
                            .color(t.foreground_extra_muted)
                            .truncate(),
                        ),
                ),
        );
    if let Some(bio) = &entry.author_bio {
        card.push_child(
            text(bio.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .wrap(),
        );
    }
    let mut links = row().w_full().gap(10.0).flex_wrap();
    let mut has_links = false;
    if let Some(github) = &entry.author_github {
        has_links = true;
        links.push_child(author_link(
            format!("plugin-author-github-{}", entry.id),
            "GitHub".to_owned(),
            format!("https://github.com/{github}"),
            t,
        ));
    }
    if let Some(npm) = &entry.author_npm {
        has_links = true;
        links.push_child(author_link(
            format!("plugin-author-npm-{}", entry.id),
            "npm".to_owned(),
            format!("https://www.npmjs.com/~{npm}"),
            t,
        ));
    }
    if let Some(website) = &entry.author_website
        && website.starts_with("https://")
    {
        has_links = true;
        links.push_child(author_link(
            format!("plugin-author-website-{}", entry.id),
            website
                .trim_start_matches("https://")
                .trim_start_matches("www.")
                .trim_end_matches('/')
                .to_owned(),
            website.clone(),
            t,
        ));
    }
    if has_links {
        card.push_child(links);
    }
    for (index, funding) in entry.funding.iter().enumerate() {
        card.push_child(funding_button(lang, index, funding, t));
    }
    Some(card)
}

/// Upstream `FundingButton`.
fn funding_button(lang: Lang, index: usize, funding: &PluginFundingLink, t: &Theme) -> El {
    let platform = crate::plugin_funding::platform(funding);
    let label = funding
        .label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| tr(lang, platform.map_or("スポンサー", |p| p.label)))
        .to_owned();
    let (mark, ink, fill, border) = platform.map_or(
        (icons::named("Heart"), t.status_danger, t.surface0, t.border),
        |p| {
            let palette = if t.dark { &p.dark } else { &p.light };
            let color = |hex: &str| rune::color::hex(hex).unwrap_or(t.foreground);
            (
                &p.mark,
                color(palette.icon),
                color(palette.fill.0).alpha(palette.fill.1),
                color(palette.border.0).alpha(palette.border.1),
            )
        },
    );
    let url = funding.url.clone();
    row()
        .key(format!("plugin-funding-{index}"))
        .role("button")
        .label(label.clone())
        .focusable(true)
        .w_full()
        .h(32.0)
        .gap(8.0)
        .center()
        .radius(8.0)
        .fill(fill)
        .border(1.0, border)
        .child(icon(mark, 14.0).color(ink))
        .child(
            text(label)
                .font(type_scale::sm_medium())
                .color(t.foreground)
                .truncate(),
        )
        .on_press_tx(move |state: &mut State, tx: &mut rune::Tx| {
            crate::sidebar_actions::open_plugin_link(state, tx, &url);
        })
}

fn author_link(key: String, label: String, url: String, t: &Theme) -> El {
    row()
        .key(key)
        .role("button")
        .label(label.clone())
        .focusable(true)
        .gap(3.0)
        .center_y()
        .child(text(label).font(type_scale::sm()).color(t.foreground_muted))
        .child(icon(&icons::EXTERNAL_LINK, 12.0).color(t.foreground_extra_muted))
        .on_press_tx(move |state: &mut State, tx: &mut rune::Tx| {
            crate::sidebar_actions::open_plugin_link(state, tx, &url);
        })
}

fn related_plugins_section(state: &State, entry: &PluginRegistryEntry, t: &Theme) -> Option<El> {
    let lang = state.settings.lang();
    let entries = state.plugin_registry.as_ref()?;
    let current_categories: std::collections::BTreeSet<&str> =
        entry.categories.iter().map(String::as_str).collect();
    let current_owner = entry.id.split('/').next().unwrap_or("");
    let mut scored: Vec<(usize, u64, usize, &PluginRegistryEntry)> = entries
        .iter()
        .filter(|candidate| candidate.id != entry.id)
        .enumerate()
        .map(|(index, candidate)| {
            let shared = candidate
                .categories
                .iter()
                .filter(|category| current_categories.contains(category.as_str()))
                .count();
            let same_owner = usize::from(candidate.id.split('/').next() == Some(current_owner));
            let relevance = shared * 4 + same_owner * 2;
            let installs = candidate.installs.unwrap_or(0);
            (relevance, installs, index, candidate)
        })
        .collect();
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    let related: Vec<&PluginRegistryEntry> =
        scored.into_iter().take(6).map(|item| item.3).collect();
    if related.is_empty() {
        return None;
    }
    let mut grid = col().w_full().gap(12.0);
    for pair in related.chunks(2) {
        let mut row = row()
            .key(format!("plugin-related-row-{}", pair[0].id))
            .w_full()
            .gap(12.0);
        for candidate in pair {
            row.push_child(related_plugin_card(state, candidate, t));
        }
        if pair.len() == 1 {
            row.push_child(el().grow(1.0).shrink().min_w(0.0));
        }
        grid.push_child(row);
    }
    Some(section("plugin-related", tr(lang, "関連プラグイン"), t).child(grid))
}

fn related_plugin_card(state: &State, entry: &PluginRegistryEntry, t: &Theme) -> El {
    let lang = state.settings.lang();
    let locale = crate::state::registry_locale(lang);
    let title = entry.localized_title(locale);
    let listing = entry.id.clone();
    let mut card = col()
        .key(format!("plugin-related-{}", entry.id))
        .role("button")
        .label(title.to_owned())
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .padding(14.0)
        .gap(8.0)
        .radius(8.0)
        .fill(t.surface1)
        .border(1.0, t.border)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    plugin_tile_url(state, title, entry.icon.as_deref(), 32.0, t)
                        .key(format!("plugin-related-icon-{}", entry.id)),
                )
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(title.to_owned())
                                .font(type_scale::base_medium())
                                .color(t.foreground)
                                .truncate(),
                        )
                        .child(
                            text(format!(
                                "@{}",
                                entry.author.clone().unwrap_or_else(|| {
                                    entry.id.split('/').next().unwrap_or("").to_owned()
                                })
                            ))
                            .font(type_scale::sm())
                            .color(t.foreground_extra_muted)
                            .truncate(),
                        ),
                ),
        )
        .child(
            text(entry.localized_description(locale).to_owned())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .max_lines(2),
        );
    let mut footer = row().w_full().justify_between().center_y();
    if let Some(status) = &entry.review_status {
        let tone = review_tone(status, t);
        footer.push_child(
            row()
                .gap(5.0)
                .center_y()
                .child(el().size(6.0, 6.0).radius(3.0).fill(tone))
                .child(
                    text(plugin_review_status_label(lang, status))
                        .font(type_scale::sm())
                        .color(t.foreground_extra_muted),
                ),
        );
    } else {
        footer.push_child(row());
    }
    if let Some(installs) = entry.installs {
        footer.push_child(
            text(trf(lang, "{0} 件のインストール", &[&installs.to_string()]))
                .font(type_scale::sm())
                .color(t.foreground_extra_muted),
        );
    }
    card.push_child(footer);
    card.focusable(true)
        .hover_fill(t.surface2)
        .on_press(move |state: &mut State| open_plugin_listing(state, &listing))
}
fn plugin_settings_tab_content(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let screens = state.plugin_settings_screens();
    if screens.is_empty() && plugin.enabled && state.plugins_enabled != Some(false) {
        return col();
    }
    // Plugin settings screens carry live form controls, including secure text fields. Rune's
    // memo reuse skips secure inputs, so wrapping this subtree in `rune::memo` would drop click
    // focus for API-key fields.
    let on = plugin.enabled && state.plugins_enabled != Some(false);
    let inner = on.then(|| plugin_settings_content(state, t)).flatten();
    let inner = inner.unwrap_or_else(|| {
        if on {
            return col();
        }
        card(
            format!("plugin-settings-empty-{}", plugin.id),
            vec![message_row(
                format!("plugin-settings-empty-row-{}", plugin.id),
                tr(lang, "設定画面はありません").to_owned(),
                t.foreground_muted,
                false,
            )],
            t,
        )
    });
    col()
        .key(format!("plugin-settings-content-{}", plugin.id))
        .w_full()
        .child(inner)
}

/// The settings screens of the selected plugin, with tabs when it has several.
fn plugin_settings_content(state: &State, t: &Theme) -> Option<El> {
    use crate::plugin_view::{PluginPalette, render_panel_tree};
    let active = state.active_settings_screen()?;
    let plugin_id = &active.plugin_id;
    let screens = state.plugin_settings_screens();
    let lang = state.settings.lang();
    let mut content = col().key(format!("plugin-settings-{plugin_id}")).w_full();
    if screens.len() > 1 {
        let mut tabs = row()
            .key("plugin-settings-tabs")
            .role("tablist")
            .self_start()
            .padding(2.0)
            .gap(2.0)
            .radius(16.0)
            .fill(t.surface2)
            .mb(16.0);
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
                    .justify_center()
                    .h(28.0)
                    .px(12.0)
                    .gap(4.0)
                    .radius(14.0)
                    .border(
                        1.0,
                        if selected {
                            segmented_tab_thumb(t).1
                        } else {
                            Color::TRANSPARENT
                        },
                    )
                    .fill(if selected {
                        segmented_tab_thumb(t).0
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover_fill(if selected {
                        segmented_tab_thumb(t).0
                    } else {
                        t.interaction_highlight
                    })
                    .child(crate::plugin_icons::glyph(
                        state,
                        screen.icon.as_ref(),
                        metrics::ICON_SM,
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
            state,
            tree,
            plugin_id,
            &PluginPalette::new(t),
            &format!("settings-{plugin_id}-{}", active.panel_id),
        ));
    }
    Some(content)
}

fn plugin_detail(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let registry = plugin_registry_entry(state, plugin);
    let description = plugin_description(state, plugin);
    let connected = state.is_connected() && !state.plugin_busy;
    let operation = state.plugin_actions.get(&plugin.id);
    let in_flight = operation.is_some_and(PluginActionState::in_flight);
    let controls_disabled =
        state.live_mode && (!connected || in_flight || state.plugin_update_pending);
    let error = compatibility_error(state, plugin).or(plugin.error.as_ref());
    let failed = plugin.status == PluginStatus::Failed || error.is_some();

    let mut name_row = row().w_full().gap(8.0).center_y().child(
        text(plugin.title.clone())
            .key(format!("plugin-detail-title-{}", plugin.id))
            .font(type_scale::xl())
            .color(t.foreground)
            .shrink()
            .truncate(),
    );
    if failed {
        name_row.push_child(
            text(if compatibility_error(state, plugin).is_some() {
                PluginStatus::Failed.label(lang)
            } else {
                tr(lang, "失敗")
            })
            .font(type_scale::sm_medium())
            .color(t.status_danger)
            .px(6.0)
            .radius(4.0)
            .fill(t.status_danger_tint),
        );
    }
    let mut header = row()
        .w_full()
        .gap(12.0)
        .mb(16.0)
        .center_y()
        .child(plugin_tile(state, plugin, 48.0, t).key(format!("plugin-detail-icon-{}", plugin.id)))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(name_row)
                .child(
                    text(plugin_meta(state, plugin))
                        .key(format!("plugin-detail-meta-{}", plugin.id))
                        .font(type_scale::sm())
                        .color(t.foreground_extra_muted)
                        .w_full()
                        .truncate(),
                ),
        );
    let mut controls = row().gap(8.0).center_y();
    if let Some(preview) = local_plugin_update(state, plugin) {
        let proposal = preview.proposal.clone();
        controls.push_child(action_button(
            format!("plugin-update-{}", plugin.id),
            tr(lang, "アップデート"),
            "Update",
            can_manage_plugins(state) && proposal.is_some(),
            t.surface3,
            t.foreground,
            move |s, _| {
                if let Some(proposal) = proposal.clone() {
                    s.apply_plugin_updates(vec![proposal]);
                }
            },
        ));
    }
    controls.push_child(reload_button(
        lang,
        plugin,
        state.live_mode,
        controls_disabled,
        t,
    ));
    controls.push_child(plugin_switch(lang, plugin, controls_disabled, t));
    if state.live_mode {
        controls.push_child(gallery::remove_button(state, plugin, t));
    }
    header.push_child(controls);

    let mut root = col()
        .key(format!("plugin-detail-{}", plugin.id))
        .role("group")
        .label(trf(lang, "{0} の詳細", &[&plugin.title]))
        .w_full()
        .child(header);
    if let Some(description) = description {
        root.push_child(
            text(description)
                .key(format!("plugin-detail-description-{}", plugin.id))
                .font(type_scale::base())
                .color(t.foreground)
                .w_full()
                .wrap()
                .mb(16.0),
        );
    }
    if state.plugins_enabled == Some(false) {
        root.push_child(gallery::plugins_off_alert(state, t));
    }
    if let Some(operation) = operation {
        let (status_text, status_color) = operation_status(lang, plugin, operation, t);
        root.push_child(
            text(status_text.clone())
                .key(format!("plugin-operation-{}", plugin.id))
                .role("status")
                .label(trf(lang, "プラグインの操作状況: {0}", &[&status_text]))
                .font(type_scale::sm())
                .color(status_color)
                .w_full()
                .wrap()
                .mb(12.0),
        );
    }
    let settings = plugin_settings_tab_content(state, plugin, t);
    if !plugin.enabled {
        root.push_child(
            section(
                format!("plugin-settings-{}", plugin.id),
                tr(lang, "設定"),
                t,
            )
            .child(settings),
        );
    } else if !state.plugin_settings_screens().is_empty() {
        root.push_child(settings);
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
    if state.plugin_approval(&plugin.id).is_some() {
        details.push(gallery::approval_row(state, plugin, t));
    }
    details.extend(gallery::required_row(state, plugin, t));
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
    if let Some(entry) = registry {
        if let Some(author) = &entry.author {
            details.push(setting_row(
                tr(lang, "作者"),
                None,
                Some(value_text(
                    format!("plugin-author-{}", plugin.id),
                    author,
                    t,
                )),
                t,
            ));
        }
        if let Some(requirement) = &entry.requirements_paseo {
            details.push(setting_row(
                tr(lang, "互換性"),
                None,
                Some(value_text(
                    format!("plugin-compatibility-{}", plugin.id),
                    format!("Paseo {requirement}"),
                    t,
                )),
                t,
            ));
        }
        if let Some(requirement) = &entry.requirements_app {
            details.push(setting_row(
                tr(lang, "アプリの互換性"),
                None,
                Some(value_text(
                    format!("plugin-app-compatibility-{}", plugin.id),
                    format!("Paseo {requirement}"),
                    t,
                )),
                t,
            ));
        }
        if let Some(license) = &entry.license {
            details.push(setting_row(
                tr(lang, "ライセンス"),
                None,
                Some(value_text(
                    format!("plugin-license-{}", plugin.id),
                    license,
                    t,
                )),
                t,
            ));
        }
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
    if let Some(error) = error {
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

    root.child(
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
        current_account: None,
        machine_kind: None,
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
    fn a_narrow_window_shows_the_list_or_a_section() {
        let (mut rt, _rx) = config_runtime(SettingsSection::General, serde_json::json!({}));
        let shown = |rt: &rune::Runtime<State>| {
            ["settings-sidebar", "settings-detail"].map(|key| rt.find(key).is_some())
        };
        rt.update(|state, _| crate::state::open_settings(state));
        rt.frame(0.016);
        assert_eq!(shown(&rt), [true, true]);
        rt.set_viewport((599., 1200.), 1.);
        rt.frame(0.016);
        rt.frame(0.016);
        assert_eq!(shown(&rt), [true, false]);
        rt.click("settings-nav-about");
        rt.frame(0.016);
        assert_eq!(shown(&rt), [false, true]);
        assert_eq!(rt.state.settings_section, SettingsSection::About);
        rt.click("settings-back-to-list");
        rt.frame(0.016);
        assert_eq!(shown(&rt), [true, false]);
        rt.click("settings-back");
        assert_eq!(rt.state.page, crate::state::Page::Workspace);
        // A plugin's settings screen does not stay mounted behind the list.
        rt.update(|state, _| {
            state.plugin_page = true;
            show_settings_list(state);
        });
        assert!(!rt.state.plugin_page);
        // Something that leads to one section shows it at once.
        rt.update(|state, _| {
            crate::state::open_settings(state);
            select_settings_section(state, SettingsSection::Terminals);
        });
        rt.frame(0.016);
        assert_eq!(shown(&rt), [false, true]);
    }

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
