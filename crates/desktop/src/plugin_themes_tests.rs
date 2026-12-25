use serde_json::json;

use super::*;
use crate::state::{ThemePreference, set_theme_preference};

fn mocha() -> PluginThemeContribution {
    crate::scenes::sample_themes()[0].clone()
}

fn latte() -> PluginThemeContribution {
    crate::scenes::sample_themes()[1].clone()
}

/// The expected colors come from running upstream `styles/derive-colors.ts`.
#[test]
fn a_palette_derives_the_steps_like_upstream() {
    let derived = |theme: &PluginThemeContribution| {
        let t = palette(theme);
        [
            t.surface3,
            t.surface4,
            t.surface_sidebar,
            t.surface_sidebar_hover,
            t.surface_sidebar_selected,
            t.surface_hover,
            t.surface_selected,
            t.foreground_extra_muted,
            t.border_focus,
            t.terminal_black,
            t.foreground_sidebar_hover,
            t.foreground_sidebar_selected,
        ]
        .map(|color| color.hex()[..7].to_owned())
    };
    assert_eq!(
        derived(&mocha()),
        [
            "#454857", "#595d6e", "#1e1e2e", "#262736", "#2e2f3e", "#262736", "#2e2f3e", "#767b92",
            "#55586b", "#45475a", "#767b92", "#767b92",
        ]
    );
    assert_eq!(
        derived(&latte()),
        [
            "#d5d7dd", "#c6c8cf", "#dce0e8", "#ced2da", "#bec2cb", "#e3e5ea", "#dadce2", "#9597a5",
            "#b3b7c2", "#4c4f69", "#7e8191", "#727586",
        ]
    );
    let mut glass = mocha();
    glass.colors.border = "#ffffff20".into();
    let focus = palette(&glass).border_focus;
    assert_eq!(&focus.hex()[..7], "#cdd6f4");
    assert!((focus.a - 0.262).abs() < 0.0005, "{}", focus.a);
    assert_eq!(palette(&mocha()), palette(&mocha()));
}

fn running(state: &mut State, themes: Option<Vec<PluginThemeContribution>>) {
    let mut snapshot = state.plugin_runtime_snapshots[0].clone();
    snapshot.themes = themes;
    state.replace_plugin_runtime_snapshots(vec![snapshot]);
}

#[test]
fn a_selected_theme_follows_its_plugin_and_outlives_a_restart() {
    let (mut state, _received) = crate::tests::plugin_approval_live_state();
    crate::scenes::live_plugin_panel_scene(&mut state);
    state.set_plugin_approval_bypass(true);
    let plugins = state.plugins.clone();
    let plugin_id = plugins[0].id.clone();
    state.plugin_runtime_snapshots[0].plugin_id = plugin_id.clone();
    let id = format!("{plugin_id}/theme/mocha");
    running(&mut state, Some(vec![mocha(), latte()]));
    assert_eq!(options(&state).len(), 2);
    select(&mut state, "nobody/theme/mocha");
    assert_eq!(state.theme_preference, ThemePreference::System);
    select(&mut state, &id);
    assert_eq!(
        state.theme_preference,
        ThemePreference::Plugin { dark: true }
    );
    assert_eq!(selected(&state), Some(id.as_str()));

    // The stored colors stay until the plugin runs again, and then its new ones are used.
    running(&mut state, None);
    assert_eq!(selected(&state), Some(id.as_str()));
    let mut brighter = mocha();
    brighter.colors.accent = Some("#f5c2e7".into());
    running(&mut state, Some(vec![brighter.clone()]));
    assert_eq!(state.settings.palette, Some(palette(&brighter)));

    // Without the theme the system decides, until the plugin has it again.
    running(&mut state, Some(vec![latte()]));
    assert_eq!(state.theme_preference, ThemePreference::System);
    running(&mut state, Some(vec![mocha()]));
    assert_eq!(
        state.theme_preference,
        ThemePreference::Plugin { dark: true }
    );

    state.plugin_runtime_snapshots[0].themes = None;
    state.replace_live_plugins(plugins.clone());
    assert_eq!(selected(&state), Some(id.as_str()));
    // Turning the plugin off gives its theme up, also while its client still runs.
    running(&mut state, Some(vec![mocha()]));
    let mut off = plugins.clone();
    off[0].enabled = false;
    let mut all_off = plugins.clone();
    all_off[0].status = crate::state::PluginStatus::Disabled;
    // So does one that cannot start, but not one that is still starting.
    let mut failed = plugins;
    failed[0].status = crate::state::PluginStatus::Failed;
    failed[0].error = None;
    state.replace_live_plugins(failed.clone());
    assert_eq!(selected(&state), Some(id.as_str()));
    failed[0].error = Some("cannot start".into());
    for list in [off, all_off, failed] {
        running(&mut state, Some(vec![mocha()]));
        assert_eq!(selected(&state), Some(id.as_str()));
        state.replace_live_plugins(list);
        assert_eq!(state.theme_preference, ThemePreference::System);
        running(&mut state, None);
        assert_eq!(state.theme_preference, ThemePreference::System);
    }

    running(&mut state, Some(vec![mocha()]));
    set_theme_preference(&mut state, ThemePreference::Light);
    assert_eq!(selected(&state), None);
}

#[test]
fn the_theme_of_a_host_that_was_removed_is_given_up() {
    let mut state = State::default();
    state.server_info.get_or_insert_default().server_id = "manager".into();
    let hosts = |ids: &[Option<&str>]| -> Vec<paseo_protocol::ConnectedHost> {
        let hosts = ids.iter().map(|id| {
            serde_json::from_value(serde_json::json!({
                "registrationId": "r", "serverId": id, "label": "Far",
                "source": {"id": "test", "key": "test"}, "metadata": {}, "enabled": true,
                "status": "offline", "targetDescription": "far", "lastOnlineAt": null,
                "nextRetryAt": null, "error": null
            }))
            .unwrap()
        });
        hosts.collect()
    };
    for (server, connected, kept) in [
        ("far", vec![Some("far")], true),
        ("far", vec![None], true),
        ("manager", vec![], true),
        ("far", vec![Some("other")], false),
    ] {
        crate::state::update_settings(&mut state, |settings| {
            settings.theme = ThemeSetting::Plugin;
            settings.plugin_theme_id = Some("catppuccin/theme/mocha".into());
            settings.plugin_theme_snapshot = Some(PluginThemeSnapshot {
                id: "catppuccin/theme/mocha".into(),
                server_id: server.into(),
                contribution: mocha(),
            });
        });
        state.connected_hosts = hosts(&connected);
        forget_removed_host(&mut state);
        assert_eq!(selected(&state).is_some(), kept, "{server} {connected:?}");
    }
    assert_eq!(state.theme_preference, ThemePreference::System);
}

#[test]
fn settings_keep_the_theme_in_the_shape_upstream_reads() {
    let mut snapshot = PluginThemeSnapshot {
        id: "catppuccin/theme/mocha".into(),
        server_id: "host".into(),
        contribution: mocha(),
    };
    let stored = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(
        stored,
        json!({
            "id": "catppuccin/theme/mocha",
            "serverId": "host",
            "contribution": {
                "id": "mocha",
                "name": "Mocha",
                "appearance": "dark",
                "colors": {
                    "background": "#1e1e2e",
                    "foreground": "#cdd6f4",
                    "raised": "#313244",
                    "control": "#45475a",
                    "border": "#45475a",
                    "accent": "#cba6f7",
                    "mutedForeground": "#a6adc8",
                    "ring": "#6c7086",
                },
            },
        })
    );
    assert_eq!(PluginThemeSnapshot::deserialize(&stored).unwrap(), snapshot);

    // Another theme replaces it whole.
    let mut settings = crate::preferences::AppSettings::default();
    let mut prefs = crate::preferences::PreferenceStore::default();
    settings.theme = ThemeSetting::Plugin;
    settings.plugin_theme_snapshot = Some(snapshot.clone());
    prefs.set_app_settings(&settings);
    snapshot.contribution.colors.accent = None;
    settings.plugin_theme_snapshot = Some(snapshot.clone());
    prefs.set_app_settings(&settings);
    assert_eq!(prefs.app_settings().plugin_theme_snapshot, Some(snapshot));
}

#[test]
fn a_tile_picks_a_theme_and_the_app_is_drawn_with_it() {
    let mut state = State::default();
    crate::scenes::plugin_theme_scene(&mut state);
    let mut rt = crate::tests::runtime(state);
    rt.frame(0.0);
    assert!(crate::theme::theme(true).surface0 == palette(&mocha()).surface0);
    rt.click("settings-theme-catppuccin/theme/latte");
    rt.frame(0.0);
    assert_eq!(
        rt.state.theme_preference,
        ThemePreference::Plugin { dark: false }
    );
    assert!(crate::theme::theme(false).surface0 == palette(&latte()).surface0);
    rt.click("settings-theme-dark");
    rt.frame(0.0);
    assert_eq!(selected(&rt.state), None);
    let t = crate::theme::theme(true);
    assert!(std::ptr::eq(t, built_in(true)));
}
