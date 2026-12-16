use super::*;
use crate::preferences::NotificationEvents;
use crate::state::update_settings;

pub(super) fn notifications_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let prefs = &state.settings.notifications;
    let label = tr(lang, "通知を有効にする");
    let master = switch(
        "settings-notifications-enabled",
        label,
        prefs.enabled,
        false,
        t,
        |state| {
            update_settings(state, |s| {
                s.notifications.enabled = !s.notifications.enabled
            })
        },
    );
    let event = |slug: &str,
                 label: &str,
                 hint: &str,
                 field: fn(&mut NotificationEvents) -> &mut bool,
                 enabled: bool| {
        let control = switch(
            format!("settings-notifications-{slug}"),
            label,
            enabled,
            !prefs.enabled,
            t,
            move |state| {
                update_settings(state, |s| {
                    let value = field(&mut s.notifications.events);
                    *value = !*value;
                })
            },
        );
        setting_row(label, Some(hint.into()), Some(control), t)
    };
    let events = &prefs.events;
    let plugins_label = tr(lang, "プラグイン通知");
    let plugins = switch(
        "settings-notifications-plugins-enabled",
        plugins_label,
        prefs.plugins.enabled,
        !prefs.enabled,
        t,
        |state| {
            update_settings(state, |s| {
                s.notifications.plugins.enabled = !s.notifications.plugins.enabled
            })
        },
    );
    page("settings-notifications", tr(lang, "通知"), None, t)
        .child(card(
            "settings-notifications-card",
            vec![setting_row(label, None, Some(master), t)],
            t,
        ))
        .child(
            section("settings-notification-events", tr(lang, "イベント"), t).child(card(
                "settings-notification-events-card",
                vec![
                    event(
                        "agent-permission",
                        tr(lang, "エージェントが権限を要求"),
                        tr(lang, "承認、プラン、質問"),
                        |e| &mut e.agent_permission,
                        events.agent_permission,
                    ),
                    event(
                        "agent-error",
                        tr(lang, "エージェントのエラー"),
                        tr(lang, "エージェントがエラーで停止したとき"),
                        |e| &mut e.agent_error,
                        events.agent_error,
                    ),
                    event(
                        "agent-finished",
                        tr(lang, "エージェントが完了"),
                        tr(lang, "エージェントがターンを完了したとき"),
                        |e| &mut e.agent_finished,
                        events.agent_finished,
                    ),
                    event(
                        "terminal-needs-input",
                        tr(lang, "ターミナルが入力を待機"),
                        tr(lang, "ターミナルコマンドが入力を待っているとき"),
                        |e| &mut e.terminal_needs_input,
                        events.terminal_needs_input,
                    ),
                    event(
                        "terminal-finished",
                        tr(lang, "ターミナルが完了"),
                        tr(lang, "ターミナルコマンドが完了したとき"),
                        |e| &mut e.terminal_finished,
                        events.terminal_finished,
                    ),
                ],
                t,
            )),
        )
        .child(
            section("settings-notification-plugins", tr(lang, "プラグイン"), t).child(card(
                "settings-notification-plugins-card",
                vec![setting_row(
                    plugins_label,
                    Some(
                        tr(
                            lang,
                            "インストール済みプラグインによる通知の送信を許可します",
                        )
                        .into(),
                    ),
                    Some(plugins),
                    t,
                )],
                t,
            )),
        )
}
#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    #[test]
    fn terminal_and_plugin_toggles_persist() {
        let mut state = State::default();
        state.settings.notifications.enabled = true;
        let before = state.settings.notifications.clone();
        let mut rt = Runtime::new(state, crate::view, (1280., 1100.), Env::new(true, 1.));
        rt.frame(0.);
        rt.click("sidebar-settings");
        rt.click("settings-nav-notifications");
        for slug in [
            "terminal-needs-input",
            "terminal-finished",
            "plugins-enabled",
        ] {
            rt.click(&format!("settings-notifications-{slug}"));
        }
        let saved = rt.state.prefs.app_settings().notifications;
        assert_ne!(
            saved.events.terminal_needs_input,
            before.events.terminal_needs_input
        );
        assert_ne!(
            saved.events.terminal_finished,
            before.events.terminal_finished
        );
        assert_ne!(saved.plugins.enabled, before.plugins.enabled);
        assert_eq!(saved.plugins.muted, before.plugins.muted);
    }

    #[test]
    fn settings_master_disables_events_without_resetting() {
        let mut state = State::default();
        state.settings.notifications.enabled = true;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        rt.click("sidebar-settings");
        rt.click("settings-nav-notifications");
        rt.click("settings-notifications-agent-error");
        let before = rt.state.settings.notifications.events.clone();
        rt.click("settings-notifications-enabled");
        assert!(!rt.state.settings.notifications.enabled);
        let tree = rt.accessibility_tree();
        for event in ["permission", "error", "finished"] {
            let key = format!("settings-notifications-agent-{event}");
            assert!(
                tree.nodes
                    .iter()
                    .find(|(_, node)| node.author_id() == Some(key.as_str()))
                    .unwrap()
                    .1
                    .is_disabled()
            );
        }
        rt.click("settings-notifications-enabled");
        assert_eq!(before, rt.state.settings.notifications.events);
        rt.click("settings-notifications-agent-error");
        assert_ne!(
            before.agent_error,
            rt.state.settings.notifications.events.agent_error
        );
    }
}
