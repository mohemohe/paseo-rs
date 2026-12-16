use super::*;
use serde_json::json;

pub(super) fn workspaces_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let enabled = state.host_config_bool("/autoArchiveAfterMerge") == Some(true);
    let label = tr(lang, "マージ済みPRのワークスペースをアーカイブ");
    let archive = setting_row(
        label,
        Some(
            tr(
                lang,
                "PRのマージ後、未コミットの変更がないPaseoワークスペースを自動でアーカイブします",
            )
            .into(),
        ),
        Some(switch(
            "settings-auto-archive-after-merge",
            label,
            enabled,
            config_disabled(state),
            t,
            move |s| {
                s.set_host_daemon_config(json!({"autoArchiveAfterMerge": !enabled}));
            },
        )),
        t,
    );
    section("settings-workspaces-section", tr(lang, "ワークスペース"), t).child(card(
        "settings-workspaces-card",
        vec![archive],
        t,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;

    #[test]
    fn archive_switch_sends_only_auto_archive_after_merge() {
        let (mut rt, rx) = config_runtime(
            SettingsSection::Workspaces,
            json!({"autoArchiveAfterMerge":true}),
        );
        rt.click("settings-auto-archive-after-merge");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"autoArchiveAfterMerge":false}),
            }
        );
    }
}
