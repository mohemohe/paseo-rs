//! Shared gallery toolbar, registry listings and plugin management actions.
use super::*;
use crate::bridge::BridgeCommand;
use crate::state::{
    LISTING_PAGE, PluginBrowse, PluginBrowseMenu, PluginSort, PluginTab, send_host_command,
};
use crate::view::action_button;
use rune_kit::{Dialog, Kit, Menu, MenuItem, Placement, SegmentedControl, TextInput};

fn can_manage(state: &State) -> bool {
    state.live_mode && state.is_connected() && !state.plugin_busy
}

pub(super) fn dialogs(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    if let Some(id) = &state.pending_plugin_removal
        && let Some(plugin) = state.plugins.iter().find(|plugin| plugin.id == *id)
    {
        removal_dialog(state, plugin, t, kit, layer);
    }
}

pub(super) fn controls(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    dialogs(state, t, kit, layer);

    let (index, placeholder) = match state.plugin_tab {
        PluginTab::Installed => (0, tr(lang, "インストール済みを検索")),
        PluginTab::Discover => (1, tr(lang, "プラグインを検索")),
    };
    let tabs = SegmentedControl::new(
        &[
            trf(
                lang,
                "インストール済み · {0}",
                &[&state.plugins.len().to_string()],
            ),
            tr(lang, "見つける").into(),
        ],
        Some(index),
    )
    .as_tabs()
    .label("Plugin gallery")
    .description(0, "Installed")
    .description(1, "Discover")
    .fit()
    .on_pick(|s: &mut State, index, _| {
        s.set_plugin_tab(if index == 0 {
            PluginTab::Installed
        } else {
            PluginTab::Discover
        });
    })
    .build(kit)
    .key("plugin-tabs");
    let search = TextInput::new(&state.plugin_search)
        .label(placeholder)
        .placeholder(placeholder)
        .width(Some(220.0))
        .text_style(type_scale::base())
        .on_edit(|s: &mut State| &mut s.plugin_search)
        .on_change(|s: &mut State, _| {
            s.plugin_browse.limit = LISTING_PAGE;
            s.sync_settings_screen();
        })
        .build(kit)
        .key("plugin-search")
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    let mut controls = col().w_full().gap(16.0).mb(24.0).child(
        row()
            .w_full()
            .center_y()
            .flex_wrap()
            .gap(12.0)
            .child(tabs)
            .child(search),
    );
    if state.plugins_enabled == Some(false) {
        controls.push_child(plugins_off_alert(state, t));
    }
    if let Some(error) = &state.plugin_error {
        controls.push_child(message_row(
            "plugin-management-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    controls
}

pub(super) fn plugins_off_alert(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let enabled = state.managed_host.is_none() || remote_idle(state);
    let button = action_button(
        "plugin-plugins-enable",
        tr(lang, "プラグインを有効化"),
        "Enable plugins",
        enabled,
        t.surface3,
        t.foreground,
        |s, _| s.set_plugins_enabled(true),
    );
    card(
        "plugin-plugins-off",
        vec![setting_row(
            tr(lang, "プラグインが無効になっています"),
            Some(tr(
                lang,
                "プラグインはサンドボックス化されていません。信頼できるコードのみインストールしてください。",
            ).into()),
            Some(button),
            t,
        )],
        t,
    )
}

fn remote_idle(state: &State) -> bool {
    state.settings_online() && !state.remote_settings.busy && !state.remote_settings.plugin_pending
}

fn remote_ready(state: &State) -> bool {
    remote_idle(state) && state.remote_settings.plugins_enabled.is_some()
}

fn send_remote(state: &mut State, command: impl FnOnce(String) -> BridgeCommand) {
    let Some(server_id) = state.managed_host.clone().filter(|_| remote_ready(state)) else {
        return;
    };
    let sent = send_host_command(state, command(server_id));
    state.remote_settings.plugin_pending = sent;
    state.remote_settings.plugin_confirm_remove = None;
    state.remote_settings.plugin_error =
        (!sent).then(|| tr(state.settings.lang(), "ホストが利用できません").into());
}

fn install_source(state: &mut State) {
    let source = state.remote_settings.plugin_source.text.trim().to_owned();
    if !source.is_empty() && remote_ready(state) {
        if let Err(error) = crate::bridge::host_plugins::install_source(
            state.settings.lang(),
            &source,
            state.settings_supports("pluginSourceInstallation"),
        ) {
            state.remote_settings.plugin_error = Some(error);
            return;
        }
        send_remote(state, |server_id| BridgeCommand::HostPluginInstallSource {
            server_id,
            source,
        });
    }
}

fn source_card(state: &State, t: &Theme) -> El {
    let settings = &state.remote_settings;
    let lang = state.settings.lang();
    let ready = remote_ready(state);
    let label = tr(lang, "ソースからインストール");
    let input = TextInput::new(&settings.plugin_source)
        .label(label)
        .placeholder(if state.settings_supports("pluginSourceInstallation") {
            tr(
                lang,
                "オーナー/スラッグ、ディレクトリ、Git URL、または npm パッケージ",
            )
        } else {
            tr(lang, "ホスト上のディレクトリパス")
        })
        .on_edit(|s: &mut State| &mut s.remote_settings.plugin_source)
        .build(&crate::theme::kit(t.dark))
        .key("plugin-source")
        .disabled(!ready)
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    let install = tr(lang, "インストール");
    let button = action_button(
        "plugin-source-install",
        install,
        install,
        ready && !settings.plugin_source.text.trim().is_empty(),
        t.surface3,
        t.foreground,
        |s, _| install_source(s),
    );
    let mut body = col().w_full().padding(16.0).gap(8.0)
        .child(text(label).font(type_scale::base()).color(t.foreground))
        .child(row().w_full().center_y().gap(8.0).child(input).child(button))
        .child(text(tr(lang, "プラグインはサンドボックス化されていません。信頼できるコードのみインストールしてください。")).key("plugin-remote-note").w_full().wrap().font(type_scale::sm()).color(t.foreground_muted));
    if settings.plugins_enabled == Some(false) {
        body.push_child(text(tr(lang, "プラグインはサンドボックス化されていません。インストールするとプラグインもオンになります。")).w_full().wrap().font(type_scale::sm()).color(t.foreground_muted));
    }
    if let Some(error) = &settings.plugin_error {
        body.push_child(message_row(
            "plugin-operation-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    if let Some(error) = &settings.plugin_preview_error {
        body.push_child(message_row(
            "plugin-preview-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    card("plugin-install-source", vec![body], t)
}

pub(super) fn remote_controls(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let mut controls = col().w_full().gap(16.0).mb(24.0);
    if settings.busy && settings.plugins_enabled.is_none() {
        controls.push_child(value_text(
            "plugin-global-loading",
            tr(lang, "読み込み中…"),
            t,
        ));
    }
    if settings.plugins_enabled == Some(false) {
        controls.push_child(plugins_off_alert(state, t));
    }
    if let Some(error) = &settings.error {
        controls.push_child(message_row(
            "plugin-management-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    controls.child(source_card(state, t))
}

fn available_update<'a>(
    state: &'a State,
    id: &str,
) -> Option<&'a paseo_protocol::PluginUpdatePreview> {
    state
        .remote_settings
        .plugin_updates
        .get(id)
        .filter(|preview| preview.outcome == paseo_protocol::PluginUpdatePreviewOutcome::Update)
}

fn update_button(
    state: &State,
    key: String,
    label: &str,
    proposals: Vec<serde_json::Value>,
    t: &Theme,
) -> El {
    let host = state.managed_host.clone();
    action_button(
        key,
        label,
        label,
        remote_ready(state)
            && !state.remote_settings.plugin_preview_pending
            && !proposals.is_empty(),
        t.surface3,
        t.foreground,
        move |s, _| {
            if s.managed_host == host && !s.remote_settings.plugin_preview_pending {
                send_remote(s, |server_id| BridgeCommand::HostPluginUpdateApply {
                    server_id,
                    proposals: proposals.clone(),
                });
            }
        },
    )
}

pub(super) fn remote_installed(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut content = col().w_full();
    let list = match &state.remote_settings.data.plugins {
        None => value_text(
            "plugin-list-loading",
            tr(lang, "プラグインを読み込み中…"),
            t,
        )
        .role("status"),
        Some(Err(error)) => message_row(
            "plugin-list-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ),
        Some(Ok(plugins)) if plugins.is_empty() => value_text(
            "plugin-list-empty",
            tr(lang, "設定済みプラグインはありません"),
            t,
        ),
        Some(Ok(plugins)) => {
            let mut updates = Vec::new();
            let mut proposals = Vec::new();
            let mut rows = Vec::new();
            for p in plugins {
                let row = col()
                    .w_full()
                    .child(plugin_row(state, p, false, t))
                    .child(remote_actions(state, p, t));
                if let Some(preview) = available_update(state, &p.id) {
                    updates.push(row);
                    proposals.extend(preview.proposal.clone());
                } else {
                    rows.push(row);
                }
            }
            if !updates.is_empty() {
                content.push_child(
                    section("plugin-updates", tr(lang, "アップデート"), t)
                        .child(update_button(
                            state,
                            "plugin-updates-all".into(),
                            tr(lang, "すべてアップデート"),
                            proposals,
                            t,
                        ))
                        .child(card("plugin-update-list", updates, t).role("list")),
                );
            }
            if rows.is_empty() {
                return content.key("plugin-remote-list");
            }
            card("plugin-list", rows, t)
                .role("list")
                .label(tr(lang, "インストール済みプラグイン"))
        }
    };
    content.child(section("plugin-remote-list", tr(lang, "インストール済み"), t).child(list))
}

fn remote_actions(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let ready = remote_ready(state);
    let mut actions = row()
        .w_full()
        .center_y()
        .flex_wrap()
        .gap(8.0)
        .px(16.0)
        .mb(12.0);
    let id = plugin.id.clone();
    let confirming = state.remote_settings.plugin_confirm_remove.as_ref() == Some(&id);
    if confirming {
        actions.push_child(
            text(trf(
                lang,
                "{0} をアンインストールしますか？",
                &[&plugin.title],
            ))
            .font(type_scale::base())
            .color(t.foreground),
        );
    } else if let Some(preview) = available_update(state, &id) {
        if let Some(target) = &preview.target {
            let label = target["version"]
                .as_str()
                .or_else(|| target["commit"].as_str().and_then(|commit| commit.get(..7)));
            if let Some(label) = label {
                actions.push_child(
                    text(format!("→ {label}"))
                        .font(type_scale::sm())
                        .color(t.foreground_muted),
                );
            }
        }
        actions.push_child(update_button(
            state,
            format!("plugin-update-{id}"),
            tr(lang, "アップデート"),
            preview.proposal.iter().cloned().collect(),
            t,
        ));
    }
    let host = state.managed_host.as_deref().unwrap_or_default();
    let own = state.plugin_id_on(host, &id);
    let mut runtimes = state.plugin_runtime_snapshots.iter();
    let runtime = runtimes.find(|runtime| runtime.plugin_id == own);
    if !confirming
        && runtime
            .is_some_and(|runtime| runtime.panels.iter().any(|own| own.location == "settings"))
    {
        let selected = id.clone();
        actions.push_child(action_button(
            format!("plugin-open-settings-{id}"),
            tr(lang, "設定"),
            format!("{} · {}", plugin.title, tr(lang, "設定")),
            true,
            t.surface3,
            t.foreground,
            move |s, _| crate::state::select_remote_plugin(s, &selected),
        ));
    }
    let label = tr(lang, "アンインストール");
    let key = if confirming {
        "plugin-confirm-remove"
    } else {
        "plugin-remove"
    };
    actions.push_child(action_button(
        format!("{key}-{id}"),
        label,
        label,
        ready,
        t.status_danger_tint,
        t.status_danger,
        move |s, _| {
            if confirming {
                send_remote(s, |server_id| BridgeCommand::HostPluginRemove {
                    server_id,
                    plugin_id: id.clone(),
                });
            } else {
                s.remote_settings.plugin_confirm_remove = Some(id.clone());
            }
        },
    ));
    if confirming {
        let cancel = tr(lang, "キャンセル");
        actions.push_child(action_button(
            format!("plugin-cancel-remove-{}", plugin.id),
            cancel,
            cancel,
            ready,
            t.surface3,
            t.foreground,
            |s, _| s.remote_settings.plugin_confirm_remove = None,
        ));
    }
    actions
}

pub(super) fn remote_row(
    state: &State,
    lang: Lang,
    plugin: &PluginInstallation,
    title: El,
    t: &Theme,
) -> El {
    let enabled = if plugin.enabled {
        tr(lang, "有効")
    } else {
        tr(lang, "無効")
    };
    row()
        .key(format!("plugin-card-{}", plugin.id))
        .role("group")
        .label(trf(lang, "プラグイン {0}", &[&plugin.title]))
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .center_y()
        .child(
            plugin_tile(state, plugin, 32.0, t).key(format!("plugin-installed-icon-{}", plugin.id)),
        )
        .child(
            title.child(
                text(plugin.id.clone())
                    .font(type_scale::sm())
                    .color(t.foreground_extra_muted)
                    .w_full()
                    .truncate(),
            ),
        )
        .child(value_text(
            format!("plugin-enabled-{}", plugin.id),
            enabled,
            t,
        ))
}

pub(super) fn install_button(state: &State, entry: &PluginRegistryEntry, t: &Theme) -> El {
    let lang = state.settings.lang();
    let title = entry.localized_title(crate::state::registry_locale(lang));
    let installed = state.listing_plugin(&entry.id).is_some();
    let source = entry.source.clone();
    let label = if installed {
        tr(lang, "インストール済み")
    } else {
        tr(lang, "インストール")
    };
    action_button(
        format!("plugin-install-{}", entry.id),
        label,
        format!("{title} · {label}"),
        can_manage(state) && !installed,
        t.surface3,
        t.foreground,
        move |s, _| s.install_plugin(source.clone()),
    )
}

/// Featured listings in the maintainer's order, two to a row.
fn featured(state: &State, entries: &[PluginRegistryEntry], t: &Theme) -> Option<El> {
    let mut featured: Vec<_> = entries
        .iter()
        .filter_map(|entry| Some((entry.featured_rank?, entry)))
        .collect();
    if featured.is_empty()
        || !state.plugin_search.text.trim().is_empty()
        || state.plugin_browse.category.is_some()
    {
        return None;
    }
    featured.sort_by_key(|(rank, _)| *rank);
    let rows = featured.chunks(2).map(|pair| {
        let mut row = row().w_full().gap(12.0);
        for (_, entry) in pair {
            row.push_child(featured_card(state, entry, t));
        }
        if pair.len() == 1 {
            row.push_child(el().grow(1.0).shrink().min_w(0.0));
        }
        row
    });
    let title = tr(state.settings.lang(), "おすすめ");
    Some(section("plugin-featured", title, t).child(col().w_full().gap(12.0).children(rows)))
}

fn featured_card(state: &State, entry: &PluginRegistryEntry, t: &Theme) -> El {
    let locale = crate::state::registry_locale(state.settings.lang());
    let title = entry.localized_title(locale);
    let listing = entry.id.clone();
    let media = el().w_full().h(140.0).fill(t.surface2);
    let image = entry.images(locale).into_iter().next().and_then(|url| {
        state
            .compose
            .plugin_media_images
            .resolver(9_400_000, None, "", state)(&url)
    });
    let media = match image {
        Some(image) => media.pixels_fit(image.pixels(), rune::SurfaceFit::Fill),
        None => media,
    };
    col()
        .key(format!("plugin-featured-{}", entry.id))
        .role("button")
        .label(title.to_owned())
        .focusable(true)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .radius(8.0)
        .clip_rounded(8.0)
        .fill(t.surface1)
        .border(1.0, t.border)
        .hover_fill(t.surface2)
        .child(media)
        .child(
            col()
                .w_full()
                .padding(12.0)
                .gap(8.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(plugin_tile_url(
                            state,
                            title,
                            entry.icon.as_deref(),
                            32.0,
                            t,
                        ))
                        .child(
                            text(title.to_owned())
                                .font(type_scale::base_medium())
                                .color(t.foreground)
                                .shrink()
                                .min_w(0.0)
                                .truncate(),
                        ),
                )
                .child(
                    text(entry.localized_description(locale).to_owned())
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .w_full()
                        .max_lines(2),
                ),
        )
        .on_press(move |state: &mut State| crate::state::open_plugin_listing(state, &listing))
}

/// Upstream `FilterMenu`: the choices of one filter of the directory.
fn filter_menu(
    state: &State,
    menu: PluginBrowseMenu,
    title: &'static str,
    choices: Vec<(String, PluginBrowse)>,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let slug = match menu {
        PluginBrowseMenu::Category => "plugin-category-filter",
        _ => "plugin-sort",
    };
    let shown = &state.plugin_browse;
    let open = shown.menu == Some(menu);
    let selected = |browse: &PluginBrowse| match menu {
        PluginBrowseMenu::Category => browse.category == shown.category,
        _ => browse.sort == shown.sort,
    };
    let current = choices.iter().find(|(_, browse)| selected(browse));
    let current = current.map_or_else(
        || shown.category.clone().unwrap_or_default(),
        |(label, _)| label.clone(),
    );
    let trigger = row()
        .key(slug)
        .role("button")
        .focusable(true)
        .expanded(open)
        .label(format!("{title}: {current}"))
        .center_y()
        .gap(8.0)
        .px(12.0)
        .py(6.0)
        .radius(6.0)
        .fill(t.surface2)
        .hover_fill(t.surface_hover)
        .child(text(current).font(type_scale::base()).color(t.foreground))
        .child(icon(&icons::CHEVRON_DOWN, 16.0).color(t.foreground_muted))
        .on_press(move |s: &mut State| s.plugin_browse.menu = (!open).then_some(menu));
    let mut list = Menu::new(format!("{slug}-menu"))
        .label(title)
        .trigger(trigger)
        .open(open)
        .placement(Placement::BottomStart)
        .min_width(220.0);
    for (index, (label, browse)) in choices.into_iter().enumerate() {
        list = list.item(
            MenuItem::new(label)
                .key(format!("{slug}-{index}"))
                .checked(selected(&browse))
                .on_select(move |s: &mut State| s.plugin_browse = browse.clone()),
        );
    }
    list.on_close(|s: &mut State| s.plugin_browse.menu = None)
        .build(kit, layer)
}

/// A new issue on the listing's repository, if that is on GitHub (upstream `pluginReportBugUrl`).
fn report_bug_url(repository: &str) -> Option<String> {
    let remote = paseo_core::git_remote::parse_git_remote_location(repository)?;
    let mut path = remote.path.split('/').filter(|part| !part.is_empty());
    let (owner, name) = (path.next()?, path.next()?);
    let name = name.strip_suffix(".git").unwrap_or(name);
    matches!(remote.host.as_str(), "github.com" | "www.github.com")
        .then(|| format!("https://github.com/{owner}/{name}/issues/new"))
}

/// The links of a listing's page (upstream `ListingMenuItems`).
pub(super) fn listing_menu(
    state: &State,
    entry: &PluginRegistryEntry,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    let repository = entry.repository_url.as_deref();
    let repository = repository.filter(|url| url.starts_with("https://"));
    let link = |icon, label: &str, url: String| (icon, label.to_owned(), url);
    let own = [
        repository.map(|url| link("ArrowUpRight", tr(lang, "リポジトリ"), url.to_owned())),
        repository
            .and_then(report_bug_url)
            .map(|url| link("Bug", tr(lang, "バグを報告"), url)),
        entry.npm_package.as_ref().map(|package| {
            let url = format!("https://www.npmjs.com/package/{package}");
            link("Package", tr(lang, "npm で表示"), url)
        }),
    ];
    let own: Vec<_> = own.into_iter().flatten().collect();
    let authored = entry.links.iter().map(|entry| {
        let icon = match entry.icon.as_deref() {
            Some("globe") => "Globe",
            Some("book") => "BookOpen",
            Some("bug") => "Bug",
            Some("message") => "MessageSquare",
            Some("code") => "CodeXml",
            Some("heart") => "Heart",
            Some("changelog") => "RotateCcwClock",
            _ => "ArrowUpRight",
        };
        link(icon, &entry.label, entry.url.clone())
    });
    let separated = own.len();
    let links: Vec<_> = own.into_iter().chain(authored).collect();
    if links.is_empty() {
        return None;
    }
    let menu = PluginBrowseMenu::Links;
    let open = state.plugin_browse.menu == Some(menu);
    let label = trf(
        lang,
        "{0} のアクション",
        &[entry.localized_title(crate::state::registry_locale(lang))],
    );
    let trigger = row()
        .key("plugin-page-links")
        .role("button")
        .label(label.clone())
        .focusable(true)
        .expanded(open)
        .size(28.0, 28.0)
        .center()
        .radius(6.0)
        .hover_fill(t.surface_hover)
        .child(icon(&icons::ELLIPSIS, 16.0).color(t.foreground_muted))
        .on_press(move |s: &mut State| s.plugin_browse.menu = (!open).then_some(menu));
    let mut list = Menu::new("plugin-page-links-menu")
        .label(label)
        .trigger(trigger)
        .open(open)
        .placement(Placement::BottomEnd)
        .min_width(230.0);
    for (index, (glyph, label, url)) in links.into_iter().enumerate() {
        if index == separated && index > 0 {
            list = list.separator();
        }
        list = list.item(
            MenuItem::new(label)
                .key(format!("plugin-link-{index}"))
                .icon(icons::named(glyph))
                .on_select_tx(move |s: &mut State, tx| {
                    s.plugin_browse.menu = None;
                    crate::sidebar_actions::open_plugin_link(s, tx, &url);
                }),
        );
    }
    Some(
        list.on_close(|s: &mut State| s.plugin_browse.menu = None)
            .build(kit, layer),
    )
}

fn filters(
    state: &State,
    entries: &[PluginRegistryEntry],
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let shown = &state.plugin_browse;
    let known = &state.plugin_categories;
    // A listing may name a category that the registry does not list.
    let others: std::collections::BTreeSet<_> = entries
        .iter()
        .flat_map(|entry| &entry.categories)
        .filter(|category| !known.contains(category))
        .collect();
    let category = |label: &str, category: Option<String>| {
        let browse = PluginBrowse {
            category,
            sort: shown.sort,
            ..Default::default()
        };
        (label.to_owned(), browse)
    };
    let categories = std::iter::once(category(tr(lang, "すべてのカテゴリ"), None))
        .chain(
            known
                .iter()
                .chain(others)
                .map(|label| category(label, Some(label.clone()))),
        )
        .collect();
    let sorts = [
        ("インストール数順", PluginSort::Popular),
        ("最近の更新順", PluginSort::Recent),
        ("名前順", PluginSort::Name),
    ];
    let sorts = sorts.map(|(label, sort)| {
        let browse = PluginBrowse {
            category: shown.category.clone(),
            sort,
            ..Default::default()
        };
        (tr(lang, label).to_owned(), browse)
    });
    let title = tr(lang, "カテゴリ");
    let menu = PluginBrowseMenu::Category;
    let category = filter_menu(state, menu, title, categories, t, kit, layer);
    let title = tr(lang, "並び順");
    let menu = PluginBrowseMenu::Sort;
    let sort = filter_menu(state, menu, title, sorts.into(), t, kit, layer);
    row()
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .child(category)
        .child(sort)
}

/// Upstream `filterDirectory`.
fn listed<'a>(state: &State, entries: &'a [PluginRegistryEntry]) -> Vec<&'a PluginRegistryEntry> {
    let locale = crate::state::registry_locale(state.settings.lang());
    let browse = &state.plugin_browse;
    let category = browse.category.as_ref();
    let mut listed: Vec<_> = entries
        .iter()
        .filter(|entry| category.is_none_or(|category| entry.categories.contains(category)))
        .filter(|entry| {
            state.matches_plugin_search(&[
                &entry.id,
                entry.localized_title(locale),
                entry.localized_description(locale),
                entry.author.as_deref().unwrap_or_default(),
            ])
        })
        .collect();
    match browse.sort {
        PluginSort::Popular => {
            listed.sort_by_key(|entry| std::cmp::Reverse(entry.installs.unwrap_or_default()));
        }
        PluginSort::Recent => listed.sort_by(|a, b| b.updated_at.cmp(&a.updated_at)),
        PluginSort::Name => listed.sort_by_cached_key(|entry| entry.title.to_lowercase()),
    }
    listed
}

pub(super) fn discover(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let locale = crate::state::registry_locale(lang);
    let mut content = col()
        .key("plugin-discover")
        .role("tabpanel")
        .label("Discover")
        .w_full()
        .gap(16.0);
    let list = if let Some(entries) = &state.plugin_registry {
        let listed = listed(state, entries);
        let limit = state.plugin_browse.limit;
        let more = (listed.len() > limit).then(|| {
            let label = tr(lang, "さらに表示");
            let button = action_button(
                "plugin-directory-more",
                label,
                label,
                true,
                t.surface3,
                t.foreground,
                |s, _| s.plugin_browse.limit += LISTING_PAGE,
            );
            row().w_full().justify_center().child(button)
        });
        let rows: Vec<_> = listed
            .into_iter()
            .take(limit)
            .map(|entry| {
                let title = entry.localized_title(locale);
                let listing = entry.id.clone();
                row()
                    .key(format!("plugin-registry-row-{}", entry.id))
                    .w_full()
                    .padding(16.0)
                    .gap(12.0)
                    .center_y()
                    .child(
                        plugin_tile_url(state, title, entry.icon.as_deref(), 32.0, t)
                            .key(format!("plugin-registry-icon-{}", entry.id)),
                    )
                    .child(
                        col()
                            .key(format!("plugin-listing-{}", entry.id))
                            .role("button")
                            .label(title.to_owned())
                            .focusable(true)
                            .on_press(move |state: &mut State| {
                                crate::state::open_plugin_listing(state, &listing)
                            })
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
                            .child(
                                text(entry.localized_description(locale).to_owned())
                                    .font(type_scale::sm())
                                    .color(t.foreground_muted)
                                    .w_full()
                                    .wrap(),
                            ),
                    )
                    .child(install_button(state, entry, t))
            })
            .collect();
        if rows.is_empty() {
            message_row(
                "plugin-registry-empty".into(),
                tr(lang, "一致するプラグインはありません").into(),
                t.foreground_muted,
                false,
            )
        } else {
            let category = state.plugin_browse.category.as_deref();
            let list = card("plugin-registry", rows, t).role("list").label(
                category
                    .unwrap_or(tr(lang, "すべてのプラグイン"))
                    .to_owned(),
            );
            col().w_full().gap(12.0).child(list).children(more)
        }
    } else if state
        .server_info
        .as_ref()
        .is_some_and(|info| info.features.contains("pluginRegistry"))
    {
        let status = if state.plugin_error.is_some() {
            tr(lang, "プラグインディレクトリを読み込めません")
        } else {
            tr(lang, "プラグインを読み込み中…")
        };
        message_row(
            "plugin-registry-status".into(),
            status.into(),
            t.foreground_muted,
            false,
        )
    } else {
        message_row(
            "plugin-registry-unavailable".into(),
            tr(lang, "このホストではプラグインレジストリを利用できません。フォルダからインストールできます。").into(),
            t.foreground_muted,
            false,
        )
    };
    content.push_child(action_button(
        "plugin-install-folder",
        tr(lang, "フォルダからインストール…"),
        "Install from folder…",
        can_manage(state),
        t.surface3,
        t.foreground,
        |s, _| s.install_plugin_from_folder(),
    ));
    let entries = state.plugin_registry.as_deref().unwrap_or_default();
    if !entries.is_empty() {
        content.push_child(filters(state, entries, t, kit, layer));
    }
    content.children(featured(state, entries, t)).child(list)
}

/// Changes a recorded decision. Unreviewed plugins ask through the approval prompt instead.
pub(super) fn approval_row(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let allowed = state.plugin_approval(&plugin.id) == Some(true);
    let id = plugin.id.clone();
    let (title, key, label, name) = if allowed {
        (
            "このデバイスで許可されています",
            "plugin-deny",
            "このデバイスでブロック",
            "Deny",
        )
    } else {
        (
            "このデバイスでブロックされています",
            "plugin-allow",
            "このデバイスで許可",
            "Allow on this device",
        )
    };
    let button = action_button(
        format!("{key}-{id}"),
        tr(lang, label),
        name,
        state.is_connected(),
        t.surface3,
        t.foreground,
        move |s, _| s.set_plugin_approval(&id, !allowed),
    );
    setting_row(tr(lang, title), None, Some(button), t)
}

/// Upstream's `Required` menu item: the daemon stops when this plugin fails.
pub(super) fn required_row(state: &State, plugin: &PluginInstallation, t: &Theme) -> Option<El> {
    if !state.live_mode || !state.manager_supports("pluginRequired") {
        return None;
    }
    let lang = state.settings.lang();
    let busy = state
        .plugin_actions
        .get(&plugin.id)
        .is_some_and(PluginActionState::in_flight);
    let disabled =
        !can_manage(state) || busy || (!plugin.required && plugin.status != PluginStatus::Running);
    let id = plugin.id.clone();
    let toggle = super::switch(
        format!("plugin-required-{id}"),
        tr(lang, "必須"),
        plugin.required,
        disabled,
        t,
        move |s| crate::state::toggle_plugin_required(s, &id),
    );
    Some(setting_row(
        tr(lang, "必須"),
        Some(tr(lang, "このプラグインが失敗するとデーモンを停止").to_owned()),
        Some(toggle),
        t,
    ))
}

pub(super) fn remove_button(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let id = plugin.id.clone();
    action_button(
        format!("plugin-remove-{id}"),
        tr(lang, "アンインストール"),
        format!("Remove {}", plugin.title),
        can_manage(state)
            && !state
                .plugin_actions
                .get(&id)
                .is_some_and(PluginActionState::in_flight),
        t.status_danger_tint,
        t.status_danger,
        move |s, _| s.pending_plugin_removal = Some(id.clone()),
    )
}

fn removal_dialog(
    state: &State,
    plugin: &PluginInstallation,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) {
    let lang = state.settings.lang();
    let title = trf(lang, "{0} をアンインストールしますか？", &[&plugin.title]);
    let message = if plugin.source.starts_with("directory · ") || plugin.source == plugin.directory
    {
        tr(lang, "設定が削除されます。フォルダはディスクに残ります。")
    } else {
        tr(lang, "このホスト上のダウンロードと設定が削除されます。")
    };
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "plugin-remove-cancel",
            tr(lang, "キャンセル"),
            tr(lang, "キャンセル"),
            true,
            t.surface3,
            t.foreground,
            |s, _| s.pending_plugin_removal = None,
        ))
        .child(action_button(
            "plugin-remove-confirm",
            tr(lang, "アンインストール"),
            "Remove",
            can_manage(state),
            t.destructive,
            Color::WHITE,
            |s, _| s.confirm_plugin_removal(),
        ));
    Dialog::new("plugin-remove-dialog", title.clone())
        .open(true)
        .width(460.0)
        .fit()
        .header(false)
        .child(
            col()
                .w_full()
                .padding(20.0)
                .gap(12.0)
                .child(
                    text(title)
                        .w_full()
                        .wrap()
                        .font(type_scale::xl())
                        .color(t.foreground),
                )
                .child(
                    text(message)
                        .w_full()
                        .wrap()
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                ),
        )
        .footer(actions)
        .on_close(|s: &mut State| s.pending_plugin_removal = None)
        .build(kit, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Page;

    #[test]
    fn remote_installed_plugins_target_selected_host_and_ignore_local_gallery_state() {
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Plugins;
        state.connected_hosts = crate::state::sample_connected_hosts();
        state.managed_host = state.connected_hosts[0].server_id.0.clone();
        state.plugin_tab = PluginTab::Discover;
        state.remote_settings.plugins_enabled = Some(true);
        let local = state.plugins.clone();
        let target = state.managed_host.clone().unwrap();
        let (commands, requests) = std::sync::mpsc::channel();
        let next_command = || {
            requests.try_iter().find(|command| {
                !matches!(
                    command,
                    BridgeCommand::Heartbeat(_)
                        | BridgeCommand::Terminal(_)
                        | BridgeCommand::WatchMcpServers(_)
                        | BridgeCommand::RunHostPlugins(_)
                )
            })
        };
        let (events, incoming) = std::sync::mpsc::channel();
        state.bridge_commands = Some(commands);
        state.bridge_events = Some(incoming);
        state.live_mode = true;
        let mut rt =
            rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("plugin-list-loading").is_some());
        rt.update(|s, _| {
            s.remote_settings.data.plugins = Some(Ok(vec![PluginInstallation {
                id: "remote".into(),
                title: "Remote example".into(),
                source: "git · example · .".into(),
                version: "2.1.0".into(),
                enabled: false,
                status: PluginStatus::Disabled,
                ..local[0].clone()
            }]));
        });
        rt.frame(0.);
        assert!(rt.find("plugin-global-toggle").is_none());
        assert!(rt.find("plugin-plugins-off").is_none());
        assert!(rt.find("plugin-card-remote").is_some());
        for value in ["Remote example · 2.1.0", "remote", "無効"] {
            assert!(
                rt.elements()
                    .iter()
                    .any(|el| el.text.as_deref() == Some(value))
            );
        }
        for key in [
            "plugin-card-local-example",
            "plugin-select-remote",
            "plugin-toggle-remote",
            "plugin-reload-remote",
            "plugin-tabs",
            "plugin-discover",
            "plugin-install-folder",
        ] {
            assert!(rt.find(key).is_none(), "{key}");
        }
        assert!(rt.find("plugin-update-remote").is_none());
        let proposal = serde_json::json!({"id":"remote","future":{"unchanged":true}});
        let preview = |id: &str, outcome: &str, proposal: &serde_json::Value| {
            serde_json::from_value::<paseo_protocol::PluginUpdatePreview>(serde_json::json!({
                "id":id,"outcome":outcome,"proposal":proposal,"links":[],
                "target":{"kind":"npm","version":"3.0.0"}
            }))
            .unwrap()
        };
        events
            .send(crate::bridge::BridgeEvent::HostPluginUpdatePreview {
                server_id: target.clone(),
                result: Err("preview failed".into()),
            })
            .unwrap();
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        rt.frame(0.);
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("preview failed"))
        );
        let receive = |server_id: String, plugins| {
            events
                .send(crate::bridge::BridgeEvent::HostPluginUpdatePreview {
                    server_id,
                    result: Ok(plugins),
                })
                .unwrap();
        };
        receive(
            target.clone(),
            vec![preview("remote", "current", &proposal)],
        );
        receive("other".into(), vec![preview("remote", "update", &proposal)]);
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        rt.frame(0.);
        assert!(rt.state.remote_settings.plugin_preview_error.is_none());
        assert!(rt.find("plugin-update-remote").is_none());
        receive(target.clone(), vec![preview("remote", "update", &proposal)]);
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        rt.frame(0.);
        assert!(rt.find("plugin-update-remote").is_some());
        assert!(rt.find("plugin-updates").is_some());
        assert!(rt.find("plugin-remove-remote").is_some());
        rt.update(|s, _| s.remote_settings.plugin_source = rune::TextEdit::new("  "));
        rt.frame(0.);
        rt.click("plugin-source-install");
        assert!(next_command().is_none());
        rt.update(|s, _| s.remote_settings.plugin_source = rune::TextEdit::new("  owner/slug  "));
        rt.update(|s, _| s.remote_settings.plugins_enabled = None);
        rt.frame(0.);
        rt.click("plugin-source-install");
        assert!(next_command().is_none());
        rt.update(|s, _| {
            s.remote_settings.plugins_enabled = Some(false);
            s.remote_settings.plugin_preview_pending = true;
        });
        rt.frame(0.);
        rt.click("plugin-update-remote");
        rt.click("plugin-source-install");
        assert!(next_command().is_none());
        assert!(rt.state.remote_settings.plugin_error.is_some());
        assert!(!rt.state.remote_settings.plugin_pending);
        rt.update(|s, _| {
            s.remote_settings.plugins_enabled = Some(true);
            s.remote_settings
                .info
                .get_or_insert_default()
                .features
                .insert("pluginSourceInstallation".into());
        });
        rt.frame(0.);
        rt.click("plugin-source-install");
        assert!(
            matches!(next_command(), Some(BridgeCommand::HostPluginInstallSource {server_id, source}) if server_id == target && source == "owner/slug")
        );
        rt.frame(0.);
        assert!(rt.state.remote_settings.plugin_pending);
        for key in [
            "plugin-update-remote",
            "plugin-remove-remote",
            "plugin-source-install",
        ] {
            rt.click(key);
        }
        assert!(next_command().is_none());
        assert!(rt.state.remote_settings.plugin_confirm_remove.is_none());
        let finish = |server_id: String, result| {
            events
                .send(crate::bridge::BridgeEvent::HostPluginOperation { server_id, result })
                .unwrap()
        };
        finish("other".into(), Ok(()));
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        assert!(rt.state.remote_settings.plugin_pending);
        finish(target.clone(), Err("install failed".into()));
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        rt.frame(0.);
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("install failed"))
        );
        rt.update(|s, _| s.remote_settings.plugin_preview_pending = false);
        rt.frame(0.);
        rt.click("plugin-update-remote");
        assert!(
            matches!(next_command(), Some(BridgeCommand::HostPluginUpdateApply {server_id, proposals}) if server_id == target && proposals == vec![proposal.clone()])
        );
        let snapshot = rt.state.remote_settings.data.clone();
        events
            .send(crate::bridge::BridgeEvent::HostPluginUpdateApplied {
                server_id: target.clone(),
                result: Ok(vec![
                    serde_json::from_value(serde_json::json!({
                        "id":"remote","outcome":"error","error":"update failed"
                    }))
                    .unwrap(),
                ]),
            })
            .unwrap();
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        assert!(
            matches!(next_command(), Some(BridgeCommand::FetchHostRemoteData {server_id}) if server_id == target)
        );
        events
            .send(crate::bridge::BridgeEvent::HostRemoteData {
                server_id: target.clone(),
                data: Box::new(snapshot),
            })
            .unwrap();
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        assert!(
            matches!(next_command(), Some(BridgeCommand::HostPluginUpdatePreview {server_id}) if server_id == target)
        );
        rt.frame(0.);
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("update failed"))
        );
        let second = serde_json::json!({"id":"second","extra":[1,2]});
        receive(
            target.clone(),
            vec![
                preview("remote", "update", &proposal),
                preview("second", "update", &second),
            ],
        );
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
            let plugins = s
                .remote_settings
                .data
                .plugins
                .as_mut()
                .unwrap()
                .as_mut()
                .unwrap();
            plugins.push(PluginInstallation {
                id: "second".into(),
                ..plugins[0].clone()
            });
        });
        rt.frame(0.);
        rt.click("plugin-updates-all");
        assert!(
            matches!(next_command(), Some(BridgeCommand::HostPluginUpdateApply {server_id, proposals}) if server_id == target && proposals == vec![proposal,second])
        );
        events
            .send(crate::bridge::BridgeEvent::HostPluginUpdateApplied {
                server_id: target.clone(),
                result: Ok(Vec::new()),
            })
            .unwrap();
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        assert!(
            matches!(next_command(), Some(BridgeCommand::FetchHostRemoteData {server_id}) if server_id == target)
        );
        rt.update(|s, _| {
            s.remote_settings.data.plugins = Some(Ok(vec![PluginInstallation {
                id: "remote".into(),
                ..local[0].clone()
            }]))
        });
        rt.update(|s, _| s.remote_settings.plugin_preview_pending = true);
        rt.frame(0.);
        rt.click("plugin-remove-remote");
        rt.frame(0.);
        assert!(next_command().is_none());
        rt.click("plugin-cancel-remove-remote");
        rt.frame(0.);
        assert!(rt.find("plugin-confirm-remove-remote").is_none());
        rt.click("plugin-remove-remote");
        rt.frame(0.);
        rt.click("plugin-confirm-remove-remote");
        assert!(
            matches!(next_command(), Some(BridgeCommand::HostPluginRemove {server_id,plugin_id}) if server_id == target && plugin_id == "remote")
        );
        finish(target.clone(), Ok(()));
        rt.update(|s, tx| {
            crate::live::poll(s, 0., tx);
        });
        assert!(
            matches!(next_command(), Some(BridgeCommand::FetchHostRemoteData{server_id}) if server_id==target)
        );
        rt.update(|s, _| s.remote_settings.data.plugins = Some(Err("list failed".into())));
        rt.frame(0.);
        assert!(rt.find("plugin-list-error").is_some());
        assert!(rt.find("plugin-global-toggle").is_none());
        rt.update(|s, _| s.remote_settings.data.plugins = Some(Ok(vec![])));
        rt.frame(0.);
        assert!(rt.find("plugin-list-empty").is_some());
        assert_eq!(rt.state.plugins, local);
    }
}
