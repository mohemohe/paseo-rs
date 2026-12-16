//! Shared gallery toolbar, registry listings and plugin management actions.
use super::*;
use crate::state::PluginTab;
use crate::view::action_button;
use rune_kit::{Dialog, Kit, SegmentedControl, TextInput};

fn can_manage(state: &State) -> bool {
    state.live_mode && state.is_connected() && !state.plugin_busy
}

pub(super) fn controls(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    if let Some(id) = &state.pending_plugin_removal
        && let Some(plugin) = state.plugins.iter().find(|plugin| plugin.id == *id)
    {
        removal_dialog(state, plugin, t, kit, layer);
    }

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
        .on_change(|s: &mut State, _| s.sync_settings_screen())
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
    if let Some(enabled) = state.plugins_enabled {
        controls.push_child(global_toggle(state, enabled, !can_manage(state), t));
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

fn global_toggle(state: &State, enabled: bool, disabled: bool, t: &Theme) -> El {
    let lang = state.settings.lang();
    let toggle = switch(
        "plugin-global-toggle",
        "Plugins enabled",
        enabled,
        disabled,
        t,
        move |s| s.set_plugins_enabled(!enabled),
    );
    let hint = if !enabled
        && state.managed_host.is_none()
        && state.plugin_tab == PluginTab::Discover
    {
        tr(
            lang,
            "プラグインはサンドボックス化されていません。インストールするとプラグインもオンになります。",
        )
    } else {
        tr(lang, "設定済みプラグインすべての共通スイッチ")
    };
    card(
        "plugin-global",
        vec![setting_row(
            tr(lang, "プラグインを有効化"),
            Some(hint.into()),
            Some(toggle),
            t,
        )],
        t,
    )
}

pub(super) fn remote_controls(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let mut controls = col().w_full().gap(16.0).mb(24.0);
    if let Some(enabled) = settings.plugins_enabled {
        controls.push_child(global_toggle(
            state,
            enabled,
            settings.busy || !state.settings_online(),
            t,
        ));
    } else if settings.busy {
        controls.push_child(value_text(
            "plugin-global-loading",
            tr(lang, "読み込み中…"),
            t,
        ));
    }
    if let Some(error) = &settings.error {
        controls.push_child(message_row(
            "plugin-management-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    controls
}

pub(super) fn remote_installed(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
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
            let rows = plugins
                .iter()
                .map(|p| plugin_row(state, p, false, t))
                .collect();
            card("plugin-list", rows, t)
                .role("list")
                .label(tr(lang, "インストール済みプラグイン"))
        }
    };
    section("plugin-remote-list", tr(lang, "インストール済み"), t)
        .child(value_text(
            "plugin-remote-note",
            tr(
                lang,
                "ここではリモートホストの個別のプラグインを管理できません。",
            ),
            t,
        ))
        .child(list)
}

pub(super) fn remote_row(lang: Lang, plugin: &PluginInstallation, title: El, t: &Theme) -> El {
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
        .child(plugin_tile(plugin, 32.0, t))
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

pub(super) fn discover(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut content = col()
        .key("plugin-discover")
        .role("tabpanel")
        .label("Discover")
        .w_full()
        .gap(16.0);
    let list = if let Some(entries) = &state.plugin_registry {
        let rows: Vec<_> = entries
            .iter()
            .filter(|entry| {
                state.matches_plugin_search(&entry.id, &entry.title, &entry.description)
            })
            .map(|entry| {
                let installed = state
                    .plugins
                    .iter()
                    .any(|plugin| plugin.registry_id.as_deref() == Some(entry.id.as_str()));
                let source = entry.source.clone();
                let label = if installed {
                    tr(lang, "インストール済み")
                } else {
                    tr(lang, "インストール")
                };
                let install = action_button(
                    format!("plugin-install-{}", entry.id),
                    label,
                    format!("{} · {label}", entry.title),
                    can_manage(state) && !installed,
                    t.surface3,
                    t.foreground,
                    move |s, _| s.install_plugin(source.clone()),
                );
                setting_row(
                    &entry.title,
                    Some(entry.description.clone()),
                    Some(install),
                    t,
                )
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
            card("plugin-registry", rows, t)
                .role("list")
                .label(tr(lang, "すべてのプラグイン"))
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
    content.child(list)
}

pub(super) fn approval_row(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let lang = state.settings.lang();
    let approval = state.plugin_approval(&plugin.id);
    let mut buttons = row().gap(8.0);
    if approval != Some(true) {
        let id = plugin.id.clone();
        buttons.push_child(action_button(
            format!("plugin-allow-{id}"),
            tr(lang, "このデバイスで許可"),
            "Allow on this device",
            state.is_connected(),
            t.surface3,
            t.foreground,
            move |s, _| s.set_plugin_approval(&id, true),
        ));
    }
    if approval != Some(false) {
        let id = plugin.id.clone();
        buttons.push_child(action_button(
            format!("plugin-deny-{id}"),
            if approval.is_none() {
                tr(lang, "許可しない")
            } else {
                tr(lang, "このデバイスでブロック")
            },
            "Deny",
            state.is_connected(),
            t.surface3,
            t.foreground,
            move |s, _| s.set_plugin_approval(&id, false),
        ));
    }
    let title = match approval {
        Some(true) => tr(lang, "このデバイスで許可されています"),
        Some(false) => tr(lang, "このデバイスでブロックされています"),
        None => tr(lang, "このアプリでプラグインを許可しますか？"),
    };
    let hint = approval.is_none().then(|| {
        tr(lang, "このプラグインは Paseo 内で分離されずにコードを実行し、接続中のホストにアクセスできます。信頼できるプラグインのみ許可してください。").into()
    });
    setting_row(title, hint, Some(buttons), t)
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
    fn remote_installed_plugins_are_read_only_and_ignore_local_gallery_state() {
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Plugins;
        state.connected_hosts = crate::state::sample_connected_hosts();
        state.managed_host = state.connected_hosts[0].server_id.0.clone();
        state.plugin_tab = PluginTab::Discover;
        state.remote_settings.plugins_enabled = Some(true);
        let local = state.plugins.clone();
        let mut rt =
            rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("plugin-list-loading").is_some());
        rt.update(|s, _| {
            s.remote_settings.data.plugins = Some(Ok(vec![PluginInstallation {
                id: "remote".into(),
                title: "Remote example".into(),
                version: "2.1.0".into(),
                enabled: false,
                status: PluginStatus::Disabled,
                ..local[0].clone()
            }]));
        });
        rt.frame(0.);
        assert!(rt.find("plugin-global-toggle").is_some());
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
            "plugin-remove-remote",
            "plugin-tabs",
            "plugin-discover",
            "plugin-install-folder",
        ] {
            assert!(rt.find(key).is_none(), "{key}");
        }
        rt.update(|s, _| s.remote_settings.data.plugins = Some(Err("list failed".into())));
        rt.frame(0.);
        assert!(rt.find("plugin-list-error").is_some());
        assert!(rt.find("plugin-global-toggle").is_some());
        rt.update(|s, _| s.remote_settings.data.plugins = Some(Ok(vec![])));
        rt.frame(0.);
        assert!(rt.find("plugin-list-empty").is_some());
        assert_eq!(rt.state.plugins, local);
    }
}
