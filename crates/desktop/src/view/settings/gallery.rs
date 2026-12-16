//! Shared gallery toolbar, registry listings and plugin management actions.
use super::*;
use crate::state::PluginTab;
use crate::view::action_button;
use rune_kit::{Dialog, Kit, SegmentedControl, TextInput};

fn can_manage(state: &State) -> bool {
    state.live_mode && state.is_connected() && !state.plugin_busy
}

pub(super) fn controls(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    if let Some(id) = &state.pending_plugin_removal
        && let Some(plugin) = state.plugins.iter().find(|plugin| plugin.id == *id)
    {
        removal_dialog(state, plugin, t, kit, layer);
    }

    let (index, placeholder) = match state.plugin_tab {
        PluginTab::Installed => (0, "インストール済みを検索"),
        PluginTab::Discover => (1, "プラグインを検索"),
    };
    let tabs = SegmentedControl::new(
        &[
            format!("インストール済み · {}", state.plugins.len()),
            "見つける".into(),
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
        "プラグインはサンドボックス化されていません。インストールするとプラグインもオンになります。"
    } else {
        "設定済みプラグインすべての共通スイッチ"
    };
    card(
        "plugin-global",
        vec![setting_row(
            "プラグインを有効化",
            Some(hint.into()),
            Some(toggle),
            t,
        )],
        t,
    )
}

pub(super) fn remote_controls(state: &State, t: &Theme) -> El {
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
        controls.push_child(value_text("plugin-global-loading", "読み込み中...", t));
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

pub(super) fn discover(state: &State, t: &Theme) -> El {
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
                    "インストール済み"
                } else {
                    "インストール"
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
                "一致するプラグインはありません".into(),
                t.foreground_muted,
                false,
            )
        } else {
            card("plugin-registry", rows, t)
                .role("list")
                .label("すべてのプラグイン")
        }
    } else if state
        .server_info
        .as_ref()
        .is_some_and(|info| info.features.contains("pluginRegistry"))
    {
        let status = if state.plugin_error.is_some() {
            "プラグインディレクトリを読み込めません"
        } else {
            "プラグインを読み込み中…"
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
            "このホストではプラグインレジストリを利用できません。フォルダからインストールできます。".into(),
            t.foreground_muted,
            false,
        )
    };
    content.push_child(action_button(
        "plugin-install-folder",
        "フォルダからインストール…",
        "Install from folder…",
        can_manage(state),
        t.surface3,
        t.foreground,
        |s, _| s.install_plugin_from_folder(),
    ));
    content.child(list)
}

pub(super) fn approval_row(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let approval = state.plugin_approval(&plugin.id);
    let mut buttons = row().gap(8.0);
    if approval != Some(true) {
        let id = plugin.id.clone();
        buttons.push_child(action_button(
            format!("plugin-allow-{id}"),
            "このデバイスで許可",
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
                "許可しない"
            } else {
                "このデバイスでブロック"
            },
            "Deny",
            state.is_connected(),
            t.surface3,
            t.foreground,
            move |s, _| s.set_plugin_approval(&id, false),
        ));
    }
    let title = match approval {
        Some(true) => "このデバイスで許可されています",
        Some(false) => "このデバイスでブロックされています",
        None => "このアプリでプラグインを許可しますか？",
    };
    let hint = approval.is_none().then(|| {
        "このプラグインは Paseo 内で分離されずにコードを実行し、接続中のホストにアクセスできます。信頼できるプラグインのみ許可してください。".into()
    });
    setting_row(title, hint, Some(buttons), t)
}

pub(super) fn remove_button(state: &State, plugin: &PluginInstallation, t: &Theme) -> El {
    let id = plugin.id.clone();
    action_button(
        format!("plugin-remove-{id}"),
        "アンインストール",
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
    let title = format!("{} をアンインストールしますか？", plugin.title);
    let message = if plugin.source.starts_with("directory · ") || plugin.source == plugin.directory
    {
        "設定が削除されます。フォルダはディスクに残ります。"
    } else {
        "このホスト上のダウンロードと設定が削除されます。"
    };
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "plugin-remove-cancel",
            "キャンセル",
            "キャンセル",
            true,
            t.surface3,
            t.foreground,
            |s, _| s.pending_plugin_removal = None,
        ))
        .child(action_button(
            "plugin-remove-confirm",
            "アンインストール",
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
