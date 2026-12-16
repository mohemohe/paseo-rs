use super::*;
use crate::state::{
    DaemonAction, host_display_label, rename_host, request_daemon_restart, request_daemon_update,
    supports_daemon_update,
};
use crate::view::action_button;
use rune_kit::{Dialog, Kit, TextInput};

pub(super) fn daemon_page(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    if state.confirm_restart {
        restart_dialog(state, t, kit, layer);
    }
    let (status, endpoint_title, endpoint, dot) = match &state.connection {
        ConnectionStatus::Connected { endpoint } => {
            ("接続済み", "エンドポイント", endpoint, t.status_success)
        }
        ConnectionStatus::Connecting { endpoint } => {
            ("接続中", "エンドポイント", endpoint, t.status_warning)
        }
        ConnectionStatus::Disconnected { reason } => ("切断", "理由", reason, t.status_danger),
    };
    let source = if state.live_mode {
        "デーモン"
    } else {
        "モックデータ"
    };
    let agents: usize = state
        .visible_workspaces()
        .flat_map(|workspace| &workspace.agents)
        .filter(|a| state.sidebar_layout.show_background || !a.background)
        .count();
    page("settings-daemon", "デーモン", None, t)
        .child(
            section("settings-connection-section", "接続", t).child(card(
                "settings-connection-card",
                vec![
                    setting_row(
                        "ステータス",
                        None,
                        Some(
                            row()
                                .key("settings-connection-status")
                                .role("status")
                                .label(state.connection.label())
                                .gap(6.0)
                                .center_y()
                                .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
                                .child(
                                    text(status)
                                        .font(type_scale::base())
                                        .color(t.foreground_muted),
                                ),
                        ),
                        t,
                    ),
                    setting_row(
                        endpoint_title,
                        None,
                        Some(value_text("settings-connection-endpoint", endpoint, t)),
                        t,
                    ),
                    setting_row(
                        "データの取得元",
                        None,
                        Some(value_text("settings-data-source", source, t)),
                        t,
                    ),
                ],
                t,
            )),
        )
        .children(
            (state.host_supports("connectedHosts") && state.managed_host.is_none())
                .then(|| connected_hosts::host_card(state, t)),
        )
        .child(host_controls(state, t, kit))
        .child(
            section("settings-host-content-section", "このホスト", t).child(card(
                "settings-host-content-card",
                vec![
                    setting_row(
                        "ワークスペース",
                        None,
                        Some(value_text(
                            "settings-workspace-count",
                            state.visible_workspaces().count().to_string(),
                            t,
                        )),
                        t,
                    ),
                    setting_row(
                        "エージェント",
                        None,
                        Some(value_text("settings-agent-count", agents.to_string(), t)),
                        t,
                    ),
                    setting_row(
                        "プラグイン",
                        None,
                        Some(value_text(
                            "settings-plugin-count",
                            state.plugins.len().to_string(),
                            t,
                        )),
                        t,
                    ),
                ],
                t,
            )),
        )
}

fn host_controls(state: &State, t: &Theme, kit: &Kit) -> El {
    let known = state
        .server_info
        .as_ref()
        .is_some_and(|info| !info.server_id.trim().is_empty());
    let input = TextInput::new(&state.host_name)
        .label("ホストの名前を変更")
        .placeholder("マイホスト")
        .width(Some(210.0))
        .text_style(type_scale::base())
        .read_only(!known)
        .on_edit(|s: &mut State| &mut s.host_name)
        .on_submit(|s: &mut State, tx| {
            rename_host(s);
            tx.blur();
        })
        .build(kit)
        .key("settings-host-name")
        .disabled(!known)
        .shrink()
        .min_w(0.0);
    let rename = row()
        .center_y()
        .gap(8.0)
        .shrink()
        .min_w(0.0)
        .child(input)
        .child(action_button(
            "settings-host-rename",
            "名前を変更",
            "名前を変更",
            known,
            t.surface3,
            t.foreground,
            |s, _| rename_host(s),
        ));
    let restart_label = if matches!(state.daemon_action, DaemonAction::Restarting(_)) {
        "再起動中..."
    } else {
        "再起動"
    };
    let enabled = known && state.is_connected() && !state.daemon_action.busy();
    let mut rows = vec![
        setting_row("ホストの名前を変更", None, Some(rename), t),
        setting_row(
            "デーモンを再起動",
            Some("デーモンプロセスを再起動します。アプリは自動的に再接続します".into()),
            Some(action_button(
                "settings-daemon-restart",
                restart_label,
                restart_label,
                enabled,
                t.surface3,
                t.foreground,
                |s, _| s.confirm_restart = true,
            )),
            t,
        ),
    ];
    if supports_daemon_update(state) {
        let update_label = if matches!(
            state.daemon_action,
            DaemonAction::Updating(_) | DaemonAction::AwaitingUpdateRestart(_)
        ) {
            "更新中..."
        } else {
            "更新"
        };
        use paseo_protocol::DaemonUpdatePhase;
        let description = match state.daemon_action {
            DaemonAction::Updating(DaemonUpdatePhase::Starting) => "更新を準備中...",
            DaemonAction::Updating(DaemonUpdatePhase::Downloading) => {
                "パッケージをダウンロード中..."
            }
            DaemonAction::Updating(DaemonUpdatePhase::Installing) => "インストール中...",
            DaemonAction::Updating(DaemonUpdatePhase::Complete) => {
                "更新が完了しました。再起動中..."
            }
            DaemonAction::AwaitingUpdateRestart(_) => "再起動を待っています…",
            _ => "デーモンを最新バージョンに更新して再起動します",
        };
        rows.push(setting_row(
            "デーモンを更新",
            Some(description.into()),
            Some(action_button(
                "settings-daemon-update",
                update_label,
                update_label,
                enabled,
                t.surface3,
                t.foreground,
                |s, _| request_daemon_update(s),
            )),
            t,
        ));
    }
    let result = match &state.daemon_action {
        DaemonAction::Restarted => Some(("デーモンを再起動しました".into(), false)),
        DaemonAction::Updated(version) if version.is_empty() => {
            Some(("デーモンを更新しました".into(), false))
        }
        DaemonAction::Updated(version) => {
            Some((format!("デーモンを {version} に更新しました"), false))
        }
        DaemonAction::Error(error) => Some((error.clone(), true)),
        _ => None,
    };
    if let Some((message, error)) = result {
        rows.push(message_row(
            "settings-daemon-result".into(),
            message,
            if error {
                t.status_danger
            } else {
                t.status_success
            },
            error,
        ));
    }
    section("settings-host-actions", "ホスト", t).child(card("settings-host-actions-card", rows, t))
}

fn restart_dialog(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let title = format!("{}を再起動", host_display_label(state));
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "settings-daemon-restart-cancel",
            "キャンセル",
            "キャンセル",
            true,
            t.surface3,
            t.foreground,
            |s, _| s.confirm_restart = false,
        ))
        .child(action_button(
            "settings-daemon-restart-confirm",
            "再起動",
            "再起動",
            state.is_connected(),
            t.destructive,
            Color::WHITE,
            |s, _| request_daemon_restart(s),
        ));
    Dialog::new("settings-daemon-restart-dialog", title.clone())
        .open(true)
        .width(460.0)
        .fit()
        .header(false)
        .child(
            col()
                .w_full()
                .padding(20.0)
                .gap(12.0)
                .child(text(title).w_full().wrap().font(type_scale::xl()).color(t.foreground))
                .child(text("これによりデーモンが再起動されます。実行中のエージェントのターンは停止します。アプリは自動的に再接続します。").w_full().wrap().font(type_scale::base()).color(t.foreground_muted)),
        )
        .footer(actions)
        .on_close(|s: &mut State| s.confirm_restart = false)
        .build(kit, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;
    use crate::state::{Page, ServerInfoView};
    use std::sync::mpsc;

    fn daemon_settings(update: bool) -> (rune::Runtime<State>, mpsc::Receiver<BridgeCommand>) {
        let (tx, rx) = mpsc::channel();
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Daemon;
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        state.server_info = Some(ServerInfoView {
            server_id: "test-host".into(),
            hostname: Some("desktop".into()),
            version: Some("1.2.3".into()),
            features: update
                .then(|| "daemonSelfUpdate".to_owned())
                .into_iter()
                .collect(),
        });
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        (rt, rx)
    }

    fn connected_hosts_settings() -> (rune::Runtime<State>, mpsc::Receiver<BridgeCommand>) {
        let (mut rt, rx) = daemon_settings(false);
        assert!(rt.find("settings-connected-hosts-card").is_none());
        rt.update(|s, _| {
            s.server_info
                .as_mut()
                .unwrap()
                .features
                .insert("connectedHosts".into());
            s.connected_hosts = crate::state::sample_connected_hosts();
        });
        rt.frame(0.0);
        (rt, rx)
    }

    #[test]
    fn connected_hosts_add_trims_and_keeps_dialog_on_error() {
        let (mut rt, rx) = connected_hosts_settings();
        rt.click("connected-host-add");
        rt.click("connected-host-add-confirm");
        assert!(rx.try_recv().is_err());
        rt.click("connected-host-connection");
        rt.paste(" build.local:6767 ");
        rt.click("connected-host-label");
        rt.paste(" Build ");
        rt.click("connected-host-add-confirm");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::AddConnectedHost {
                server_id: "test-host".into(),
                connection: "build.local:6767".into(),
                label: Some("Build".into())
            }
        );
        rt.update(|s, _| crate::state::apply_connected_host_change(s, "other".into(), Ok(())));
        assert!(rt.state.host_management.pending && rt.state.host_management.adding);
        let error = "duplicate_host: Already registered";
        rt.update(|s, _| {
            crate::state::apply_connected_host_change(s, "test-host".into(), Err(error.into()))
        });
        rt.frame(0.0);
        assert!(
            rt.accessibility_tree()
                .nodes
                .iter()
                .any(
                    |(_, node)| node.author_id() == Some("connected-host-dialog-error")
                        && node.label() == Some(error)
                )
        );
        rt.update(|s, _| s.host_management.label = rune::TextEdit::new("  "));
        rt.frame(0.0);
        rt.click("connected-host-add-confirm");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::AddConnectedHost { label: None, .. })
        ));
        rt.update(|s, _| crate::state::apply_connected_host_change(s, "test-host".into(), Ok(())));
        rt.frame(0.0);
        assert!(rt.find("connected-host-connection").is_none());
    }

    #[test]
    fn connected_hosts_toggle_sends_patch_to_manager() {
        let (mut rt, rx) = connected_hosts_settings();
        rt.click("connected-host-enabled-reg-online");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::UpdateConnectedHost {
                server_id: "test-host".into(),
                registration_id: "reg-online".into(),
                enabled: Some(false),
                label: None
            }
        );
    }

    #[test]
    fn connected_hosts_remove_requires_confirmation() {
        let (mut rt, rx) = connected_hosts_settings();
        rt.click("connected-host-remove-reg-online");
        rt.click("connected-host-cancel");
        rt.click("connected-host-remove-reg-online");
        assert!(rx.try_recv().is_err());
        rt.click("connected-host-remove-confirm");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::RemoveConnectedHost {
                server_id: "test-host".into(),
                registration_id: "reg-online".into()
            }
        );
    }

    #[test]
    fn settings_host_daemon_restart_requires_confirmation() {
        let (mut rt, rx) = daemon_settings(false);
        assert!(rt.find("settings-daemon-update").is_none());
        rt.click("settings-daemon-restart");
        assert!(rx.try_recv().is_err());
        rt.click("settings-daemon-restart-confirm");
        assert!(
            matches!(rx.try_recv(), Ok(BridgeCommand::RestartDaemon { server_id }) if server_id == "test-host")
        );
        assert!(matches!(
            rt.state.daemon_action,
            DaemonAction::Restarting(_)
        ));
        assert!(!rt.state.confirm_restart);
    }

    #[test]
    fn settings_host_daemon_self_update_queues_only_once() {
        let (mut rt, rx) = daemon_settings(true);
        rt.click("settings-daemon-update");
        assert!(
            matches!(rx.try_recv(), Ok(BridgeCommand::UpdateDaemon { server_id }) if server_id == "test-host")
        );
        assert!(matches!(
            rt.state.daemon_action,
            DaemonAction::Updating(paseo_protocol::DaemonUpdatePhase::Starting)
        ));
        assert!(rt.accessibility_tree().nodes.iter().any(|(_, node)| {
            node.author_id() == Some("settings-daemon-update") && node.is_disabled()
        }));
        assert!(rx.try_recv().is_err());
    }
}
