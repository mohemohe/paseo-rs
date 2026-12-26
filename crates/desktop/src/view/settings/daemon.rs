use super::*;
use crate::state::{
    DaemonAction, rename_host, request_daemon_restart, request_daemon_update,
    supports_daemon_update,
};
use crate::view::action_button;
use rune_kit::{Dialog, Kit, TextInput};
use serde_json::json;

const CLOSE_TERMINALS: &str = "再起動してターミナルを閉じる";

pub(super) fn daemon_page(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let online = state.settings_online();
    if online && (state.confirm_restart || state.remote_settings.confirm_update) {
        restart_dialog(state, t, kit, layer);
    }
    let remote = state.selected_remote();
    let (status, endpoint_title, endpoint, dot) = if let Some(host) = remote {
        use paseo_protocol::HostStatus;
        let status = if state.is_connected() {
            host.status
        } else {
            HostStatus::Offline
        };
        let dot = match status {
            HostStatus::Online => t.status_success,
            HostStatus::Connecting => t.status_warning,
            _ => t.status_danger,
        };
        (
            host::status_label(lang, status),
            tr(lang, "エンドポイント"),
            &host.target_description,
            dot,
        )
    } else {
        match &state.connection {
            ConnectionStatus::Connected { endpoint } => (
                tr(lang, "接続済み"),
                tr(lang, "エンドポイント"),
                endpoint,
                t.status_success,
            ),
            ConnectionStatus::Connecting { endpoint } => (
                tr(lang, "接続中"),
                tr(lang, "エンドポイント"),
                endpoint,
                t.status_warning,
            ),
            ConnectionStatus::Disconnected { reason } => {
                (tr(lang, "切断"), tr(lang, "理由"), reason, t.status_danger)
            }
        }
    };
    let source = if state.live_mode {
        tr(lang, "デーモン")
    } else {
        tr(lang, "モックデータ")
    };
    let page = page("settings-daemon", tr(lang, "デーモン"), None, t)
        .child(
            section("settings-connection-section", tr(lang, "接続"), t).child(card(
                "settings-connection-card",
                vec![
                    setting_row(
                        tr(lang, "ステータス"),
                        None,
                        Some(
                            row()
                                .key("settings-connection-status")
                                .role("status")
                                .label(if remote.is_some() {
                                    status.to_owned()
                                } else {
                                    state.connection.label(lang)
                                })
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
                        tr(lang, "データの取得元"),
                        None,
                        Some(value_text("settings-data-source", source, t)),
                        t,
                    ),
                ],
                t,
            )),
        )
        .children(
            remote
                .and_then(|host| host.error.as_option())
                .map(|error| error.message.trim())
                .filter(|message| !message.is_empty())
                .map(|message| {
                    message_row(
                        "host-connection-error".into(),
                        message.into(),
                        t.status_danger,
                        true,
                    )
                }),
        )
        .children(
            (state.manager_supports("connectedHosts") && state.managed_host.is_none())
                .then(|| connected_hosts::host_card(state, t)),
        )
        .child(host_controls(state, t, kit))
        .children(host_appearance::host_appearance_section(
            state, t, kit, layer,
        ));
    if remote.is_some() && !online {
        return page;
    }
    let page = page.child(agent_runtime(state, t, kit));
    let (summary, workspaces, agents, plugins) = if remote.is_some() {
        let data = &state.remote_settings.data;
        (
            tr(lang, "ワークスペース・エージェント・プラグインの件数"),
            data.workspaces.as_ref().map(|r| r.as_ref().copied()),
            data.agents.as_ref().map(|r| r.as_ref().copied()),
            data.plugins.as_ref().map(|r| r.as_ref().map(Vec::len)),
        )
    } else {
        let agents = state
            .visible_workspaces()
            .flat_map(|workspace| &workspace.agents)
            .filter(|a| state.sidebar_layout.show_background || !a.background)
            .count();
        (
            tr(lang, "このホスト"),
            Some(Ok(state.visible_workspaces().count())),
            Some(Ok(agents)),
            Some(Ok(state.plugins.len())),
        )
    };
    let rows = [
        (
            "settings-workspace-count",
            tr(lang, "ワークスペース"),
            workspaces,
        ),
        ("settings-agent-count", tr(lang, "エージェント"), agents),
        ("settings-plugin-count", tr(lang, "プラグイン"), plugins),
    ]
    .into_iter()
    .map(|(key, title, count)| {
        let value = match count {
            None => value_text(key, tr(lang, "読み込み中…"), t).role("status"),
            Some(Ok(n)) => value_text(key, n.to_string(), t),
            Some(Err(error)) => value_text(key, error.clone(), t)
                .color(t.status_danger)
                .role("alert")
                .label(error.clone()),
        };
        setting_row(title, None, Some(value), t)
    })
    .collect();
    page.child(
        section("settings-host-content-section", summary, t).child(card(
            "settings-host-content-card",
            rows,
            t,
        )),
    )
}

fn agent_runtime(state: &State, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let disabled =
        !state.settings_online() || settings.busy || settings.daemon_config_saving || settings.busy;
    let resume = state.host_config_bool("/resumeOnStartup");
    let cleanup = state.host_config_bool("/idleRuntimeCleanup");
    let resume_label = tr(lang, "再起動後にエージェントを再開");
    let cleanup_label = tr(lang, "アイドル状態のエージェントを解放");
    let mut rows = vec![setting_row(
        resume_label,
        Some(tr(lang, "中断された作業を自動的に続行します。").into()),
        Some(switch(
            "settings-resume-on-startup",
            resume_label,
            resume == Some(true),
            disabled || resume.is_none(),
            t,
            move |s| s.set_host_daemon_config(json!({"resumeOnStartup": resume != Some(true)})),
        )),
        t,
    )];
    if resume == Some(true) {
        let input = TextInput::new(&settings.resume_prompt)
            .label(tr(lang, "再開メッセージ"))
            .width(Some(280.0))
            .text_style(type_scale::base())
            .read_only(disabled)
            .on_edit(|s: &mut State| &mut s.remote_settings.resume_prompt)
            .on_submit(|s: &mut State, tx| {
                save_resume_prompt(s);
                tx.blur();
            })
            .build(kit)
            .key("settings-resume-prompt")
            .disabled(disabled)
            .shrink()
            .min_w(0.0);
        let controls = row()
            .center_y()
            .gap(8.0)
            .shrink()
            .min_w(0.0)
            .child(input)
            .child(action_button(
                "settings-resume-prompt-save",
                tr(lang, "保存"),
                tr(lang, "保存"),
                !disabled
                    && state.host_config_str("/resumePrompt") != Some(&settings.resume_prompt.text),
                t.surface3,
                t.foreground,
                |s, _| save_resume_prompt(s),
            ));
        rows.push(setting_row(
            tr(lang, "再開メッセージ"),
            None,
            Some(controls),
            t,
        ));
    }
    rows.push(setting_row(
        cleanup_label,
        Some(tr(lang, "1 時間のアイドル状態の後にメモリを解放します。").into()),
        Some(switch(
            "settings-idle-runtime-cleanup",
            cleanup_label,
            cleanup == Some(true),
            disabled || cleanup.is_none(),
            t,
            move |s| s.set_host_daemon_config(json!({"idleRuntimeCleanup": cleanup != Some(true)})),
        )),
        t,
    ));
    if let Some(error) = &settings.daemon_config_error {
        rows.push(message_row(
            "settings-runtime-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    } else if !state.settings_online() || settings.daemon_config.is_none() {
        let message = if !state.settings_online() {
            tr(
                lang,
                "エージェントを管理するにはこのホストに接続してください",
            )
        } else if settings.busy {
            tr(lang, "読み込み中...")
        } else {
            tr(lang, "このホストではまだ利用できません")
        };
        rows.push(message_row(
            "settings-runtime-unavailable".into(),
            message.into(),
            t.foreground_muted,
            false,
        ));
    }
    section(
        "settings-runtime-section",
        tr(lang, "エージェントランタイム"),
        t,
    )
    .child(card("settings-runtime-card", rows, t))
}

fn save_resume_prompt(state: &mut State) {
    state.set_host_daemon_config(json!({"resumePrompt": state.remote_settings.resume_prompt.text}));
}

fn host_controls(state: &State, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let known = state.settings_target_server_id().is_some();
    let can_rename = known && (state.managed_host.is_none() || state.settings_online());
    let input = TextInput::new(&state.host_name)
        .label(tr(lang, "ホストの名前を変更"))
        .placeholder(tr(lang, "マイホスト"))
        .width(Some(210.0))
        .text_style(type_scale::base())
        .read_only(!can_rename)
        .on_edit(|s: &mut State| &mut s.host_name)
        .on_submit(|s: &mut State, tx| {
            rename_host(s);
            tx.blur();
        })
        .build(kit)
        .key("settings-host-name")
        .disabled(!can_rename)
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
            tr(lang, "名前を変更"),
            tr(lang, "名前を変更"),
            can_rename,
            t.surface3,
            t.foreground,
            |s, _| rename_host(s),
        ));
    let restart_label = if matches!(state.daemon_action, DaemonAction::Restarting(_)) {
        tr(lang, "再起動中...")
    } else {
        tr(lang, "再起動")
    };
    let enabled = known && state.settings_online() && !state.daemon_action.busy();
    let mut rows = vec![
        setting_row(tr(lang, "ホストの名前を変更"), None, Some(rename), t),
        setting_row(
            tr(lang, "デーモンを再起動"),
            Some(
                tr(
                    lang,
                    "デーモンプロセスを再起動します。アプリは自動的に再接続します",
                )
                .into(),
            ),
            Some(
                row()
                    .gap(8.0)
                    .child(action_button(
                        "settings-daemon-restart",
                        restart_label,
                        restart_label,
                        enabled,
                        t.surface3,
                        t.foreground,
                        |s, _| {
                            s.remote_settings.kill_terminals = false;
                            s.confirm_restart = true;
                        },
                    ))
                    .child(action_button(
                        "settings-daemon-restart-close-terminals",
                        tr(lang, CLOSE_TERMINALS),
                        tr(lang, CLOSE_TERMINALS),
                        enabled,
                        t.surface3,
                        t.destructive,
                        |s, _| {
                            s.remote_settings.kill_terminals = true;
                            s.confirm_restart = true;
                        },
                    )),
            ),
            t,
        ),
    ];
    let managed_update = state
        .remote_settings
        .info
        .as_ref()
        .is_some_and(|info| info.desktop_managed && info.version_mismatch());
    if supports_daemon_update(state) || managed_update {
        let update_label = if matches!(
            state.daemon_action,
            DaemonAction::Updating(_) | DaemonAction::AwaitingUpdateRestart(_)
        ) {
            tr(lang, "更新中...")
        } else {
            match lang {
                Lang::En => "Update",
                Lang::Ja => "更新",
            }
        };
        use paseo_protocol::DaemonUpdatePhase;
        let description = match state.daemon_action {
            DaemonAction::Updating(DaemonUpdatePhase::Starting) => tr(lang, "更新を準備中..."),
            DaemonAction::Updating(DaemonUpdatePhase::Downloading) => {
                tr(lang, "パッケージをダウンロード中...")
            }
            DaemonAction::Updating(DaemonUpdatePhase::Installing) => tr(lang, "インストール中..."),
            DaemonAction::Updating(DaemonUpdatePhase::Complete) => {
                tr(lang, "更新が完了しました。再起動中...")
            }
            DaemonAction::AwaitingUpdateRestart(_) => tr(lang, "再起動を待っています…"),
            _ if managed_update => tr(
                lang,
                "このデーモンは接続先のデスクトップアプリから更新してください",
            ),
            _ => tr(lang, "デーモンを最新バージョンに更新して再起動します"),
        };
        rows.push(setting_row(
            tr(lang, "デーモンを更新"),
            Some(description.into()),
            Some(action_button(
                "settings-daemon-update",
                update_label,
                update_label,
                enabled && !managed_update,
                t.surface3,
                t.foreground,
                |s, _| {
                    if s.managed_host.is_some() {
                        s.remote_settings.confirm_update = true;
                    } else {
                        request_daemon_update(s);
                    }
                },
            )),
            t,
        ));
    }
    let result = match &state.daemon_action {
        DaemonAction::Restarted => Some((tr(lang, "デーモンを再起動しました").into(), false)),
        DaemonAction::Updated(version) if version.is_empty() => {
            Some((tr(lang, "デーモンを更新しました").into(), false))
        }
        DaemonAction::Updated(version) => Some((
            trf(lang, "デーモンを {0} に更新しました", &[version]),
            false,
        )),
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
    section("settings-host-actions", tr(lang, "ホスト"), t).child(card(
        "settings-host-actions-card",
        rows,
        t,
    ))
}

fn restart_dialog(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let update = state.remote_settings.confirm_update;
    let kill_terminals = !update && state.remote_settings.kill_terminals;
    let action = if update {
        tr(lang, "更新して再起動")
    } else if kill_terminals {
        tr(lang, CLOSE_TERMINALS)
    } else {
        tr(lang, "再起動")
    };
    let title = trf(lang, "{0}を{1}", &[&host::selected_label(state), action]);
    let cancel = |s: &mut State| {
        s.confirm_restart = false;
        s.remote_settings.kill_terminals = false;
        s.remote_settings.confirm_update = false;
    };
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "settings-daemon-restart-cancel",
            tr(lang, "キャンセル"),
            tr(lang, "キャンセル"),
            true,
            t.surface3,
            t.foreground,
            move |s, _| cancel(s),
        ))
        .child(action_button(
            if update {
                "settings-daemon-update-confirm"
            } else {
                "settings-daemon-restart-confirm"
            },
            action,
            action,
            state.settings_online(),
            t.destructive,
            Color::WHITE,
            move |s, _| {
                cancel(s);
                if update {
                    request_daemon_update(s);
                } else {
                    request_daemon_restart(s, kill_terminals);
                }
            },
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
                .child(text(if kill_terminals {
                    tr(lang, "デーモンを再起動し、すべてのターミナルを閉じます。ターミナルで実行中のプログラムは終了します。アプリは自動的に再接続します。")
                } else {
                    tr(lang, "これによりデーモンが再起動されます。実行中のエージェントのターンは停止します。アプリは自動的に再接続します。")
                }).w_full().wrap().font(type_scale::base()).color(t.foreground_muted)),
        )
        .footer(actions)
        .on_close(cancel)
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
            current_account: None,
            machine_kind: None,
            server_id: "test-host".into(),
            hostname: Some("desktop".into()),
            desktop_managed: false,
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
    fn connected_hosts_offline_transition_keeps_update_disabled() {
        use paseo_protocol::{HostDirectory, HostDirectorySelf, HostStatus};

        let (mut rt, _rx) = connected_hosts_settings();
        let mut hosts = crate::state::sample_connected_hosts();
        let id = hosts[0].server_id.0.clone().unwrap();
        rt.update(|s, _| {
            s.select_settings_host(Some(id.clone()));
            assert!(s.settings_online());
            s.remote_settings.info = Some(ServerInfoView {
                server_id: id,
                features: ["daemonSelfUpdate".into()].into(),
                version: Some("1.2.3".into()),
                ..Default::default()
            });
        });
        rt.frame(0.);
        let update_disabled = |rt: &rune::Runtime<State>| {
            rt.accessibility_tree().nodes.iter().find_map(|(_, node)| {
                (node.author_id() == Some("settings-daemon-update")).then(|| node.is_disabled())
            })
        };
        assert_eq!(update_disabled(&rt), Some(false));

        hosts[0].status = HostStatus::Offline;
        rt.update(|s, _| {
            crate::state::apply_connected_hosts(
                s,
                "test-host".into(),
                Ok(HostDirectory {
                    self_host: HostDirectorySelf {
                        server_id: "test-host".into(),
                        label: "Manager".into(),
                    },
                    hosts,
                }),
            );
        });
        rt.frame(0.);
        assert!(!rt.state.settings_online());
        assert_eq!(update_disabled(&rt), Some(true));
    }

    #[test]
    fn connected_hosts_picker_routes_commands_and_ignores_previous_host_results() {
        use crate::bridge::BridgeEvent;
        let (mut rt, rx) = connected_hosts_settings();
        let (events, incoming) = mpsc::channel();
        rt.update(|s, _| s.bridge_events = Some(incoming));
        let deliver = |rt: &mut rune::Runtime<State>, event| {
            events.send(event).unwrap();
            rt.update(|s, tx| {
                crate::live::poll(s, 0., tx);
            });
            rt.frame(0.);
        };
        let next = || {
            rx.try_iter().find(|command| {
                !matches!(
                    command,
                    BridgeCommand::Heartbeat(_)
                        | BridgeCommand::Terminal(_)
                        | BridgeCommand::WatchMcpServers(_)
                        | BridgeCommand::RunHostPlugins(_)
                )
            })
        };
        let id = rt.state.connected_hosts[0].server_id.0.clone().unwrap();
        rt.click("settings-nav-providers");
        assert_eq!(
            next().unwrap(),
            BridgeCommand::FetchHostProviders {
                generation: 0,
                server_id: "test-host".into()
            }
        );
        rt.click("settings-host-header");
        rt.click("settings-host-option-reg-online");
        assert_eq!(
            next().unwrap(),
            BridgeCommand::FetchRemoteSettings {
                server_id: id.clone()
            }
        );
        assert_eq!(
            next().unwrap(),
            BridgeCommand::FetchHostProviders {
                generation: 0,
                server_id: id.clone()
            }
        );

        let mut mock = State::default();
        crate::state::request_host_providers(&mut mock);
        let response = |server_id: String, generation| BridgeEvent::HostProviders {
            generation,
            server_id,
            entries: mock.host_providers.clone().unwrap(),
            config: Ok(serde_json::json!({"claude": {}})),
        };
        deliver(&mut rt, response("test-host".into(), 0));
        assert!(rt.state.host_providers.is_none());
        deliver(&mut rt, response(id.clone(), 0));
        rt.click("settings-provider-claude");
        rt.click("provider-enabled");
        assert!(
            matches!(next(), Some(BridgeCommand::PatchHostProviders { server_id, .. }) if server_id == id)
        );
        deliver(
            &mut rt,
            BridgeEvent::HostProviderChange {
                server_id: "test-host".into(),
                result: Ok(None),
                removed: true,
            },
        );
        assert!(rt.state.provider_settings.busy);
        assert!(next().is_none());
        deliver(&mut rt, response(id.clone(), 0));
        assert!(rt.state.provider_settings.busy);
        deliver(
            &mut rt,
            BridgeEvent::HostProviderChange {
                server_id: id.clone(),
                result: Ok(Some(serde_json::json!({"claude": {"enabled": false}}))),
                removed: false,
            },
        );
        assert!(rt.state.provider_settings.busy);
        assert_eq!(
            next().unwrap(),
            BridgeCommand::FetchHostProviders {
                generation: 1,
                server_id: id.clone()
            }
        );
        deliver(&mut rt, response(id.clone(), 1));
        assert!(!rt.state.provider_settings.busy);
        rt.click("provider-refresh");
        assert_eq!(
            next().unwrap(),
            BridgeCommand::RefreshHostProvider {
                server_id: id.clone(),
                provider: "claude".into()
            }
        );

        rt.click("settings-nav-plugins");
        let fetch_data = BridgeCommand::FetchHostRemoteData {
            server_id: id.clone(),
        };
        assert_eq!(next().unwrap(), fetch_data);
        deliver(
            &mut rt,
            BridgeEvent::RemoteSettings {
                server_id: id.clone(),
                info: Some(ServerInfoView {
                    server_id: id.clone(),
                    version: Some("0.20.3".into()),
                    features: ["daemonSelfUpdate".into()].into(),
                    ..Default::default()
                }),
                config: Ok(serde_json::json!({"pluginsEnabled": false})),
            },
        );
        rt.click("plugin-plugins-enable");
        assert_eq!(
            next().unwrap(),
            BridgeCommand::SetRemotePluginsEnabled {
                server_id: id.clone(),
                enabled: true
            }
        );
        for key in [
            "settings-nav-projects",
            "settings-nav-usage",
            "settings-nav-daemon",
        ] {
            rt.click(key);
            assert_eq!(next().unwrap(), fetch_data);
            assert!(rt.find("settings-remote-unavailable").is_none());
        }
        assert!(rt.find("settings-workspace-count").is_some());
        rt.update(|s, _| {
            s.host_name = rune::TextEdit::new("Remote label");
            rename_host(s);
            crate::state::toggle_connected_host(s, "reg-offline".into(), false);
        });
        assert_eq!(host::selected_label(&rt.state), "Remote label");
        assert_eq!(crate::state::host_display_label(&rt.state), "desktop");
        assert!(
            matches!(next(), Some(BridgeCommand::UpdateConnectedHost { server_id, .. }) if server_id == "test-host")
        );

        rt.click("settings-daemon-update");
        assert!(next().is_none());
        rt.click("settings-daemon-update-confirm");
        assert_eq!(
            next().unwrap(),
            BridgeCommand::UpdateDaemon {
                server_id: id.clone()
            }
        );
        deliver(
            &mut rt,
            BridgeEvent::DaemonUpdate {
                server_id: id.clone(),
                result: Err("test".into()),
            },
        );
        rt.click("settings-daemon-restart");
        rt.click("settings-daemon-restart-confirm");
        assert_eq!(
            next().unwrap(),
            BridgeCommand::RestartDaemon {
                server_id: id.clone(),
                kill_terminals: false,
            }
        );
        deliver(
            &mut rt,
            BridgeEvent::DaemonRestart {
                server_id: "test-host".into(),
                result: Ok(()),
            },
        );
        assert_eq!(rt.state.daemon_action, DaemonAction::Restarting(id.clone()));
        assert!(rt.state.restart_deadline.is_none());

        rt.click("settings-host-header");
        rt.click("settings-host-option-self");
        assert_eq!(rt.state.managed_host, None);
        assert!(rt.state.host_name.text.is_empty());
        assert!(rt.find("settings-daemon-update").is_none());
        deliver(&mut rt, response(id.clone(), 0));
        deliver(
            &mut rt,
            BridgeEvent::HostDaemonConfig {
                server_id: id.clone(),
                result: Ok(serde_json::json!({"resumeOnStartup": true})),
            },
        );
        assert!(rt.state.remote_settings.daemon_config.is_none());
        deliver(
            &mut rt,
            BridgeEvent::RemoteSettings {
                server_id: id.clone(),
                info: None,
                config: Ok(serde_json::json!({"pluginsEnabled": true})),
            },
        );
        deliver(
            &mut rt,
            BridgeEvent::DaemonRestart {
                server_id: id,
                result: Ok(()),
            },
        );
        assert_eq!(rt.state.daemon_action, DaemonAction::Idle);
        assert!(rt.state.host_providers.is_none());
        assert!(rt.state.remote_settings.plugins_enabled.is_none());
    }

    #[test]
    fn tls_endpoints_reach_host_registration_unchanged() {
        for address in [
            "wss://host",
            "wss://host:8443/custom?x=1",
            "tcp://host:6767?ssl=true",
            "host:443",
        ] {
            let (mut rt, rx) = connected_hosts_settings();
            rt.click("connected-host-add");
            rt.click("add-host-method-direct");
            rt.update(|s, _| crate::state::edit_add_host(s).set_uri_mode(true));
            rt.frame(0.0);
            rt.click("connected-host-uri");
            rt.paste(address);
            rt.click("connected-host-add-confirm");
            assert!(matches!(
                rx.try_recv(),
                Ok(BridgeCommand::AddConnectedHost { connection, .. }) if connection == address
            ));
        }
    }

    #[test]
    fn remote_counts_are_independent_and_reset_on_host_switch() {
        use crate::bridge::BridgeEvent;
        use crate::state::host_remote_data::HostRemoteData;

        let (mut rt, rx) = connected_hosts_settings();
        let (events, incoming) = mpsc::channel();
        rt.update(|s, _| s.bridge_events = Some(incoming));
        let id = rt.state.connected_hosts[0].server_id.0.clone().unwrap();
        let manager_plugins = rt.state.plugins.clone();
        let manager_count = rt.state.visible_workspaces().count();
        rt.click("settings-host-header");
        rt.click("settings-host-option-reg-online");
        assert!(rx.try_iter().any(|cmd| cmd
            == BridgeCommand::FetchHostRemoteData {
                server_id: id.clone()
            }));
        let deliver = |rt: &mut rune::Runtime<State>| {
            events
                .send(BridgeEvent::HostRemoteData {
                    server_id: id.clone(),
                    data: Box::new(HostRemoteData {
                        workspaces: Some(Ok(324)),
                        agents: Some(Err("agent snapshot failed".into())),
                        plugins: Some(Ok(vec![])),
                        ..Default::default()
                    }),
                })
                .unwrap();
            rt.update(|s, tx| {
                crate::live::poll(s, 0., tx);
            });
            rt.frame(0.);
        };
        deliver(&mut rt);
        for value in ["324", "agent snapshot failed", "0"] {
            assert!(
                rt.elements()
                    .iter()
                    .any(|el| el.text.as_deref() == Some(value))
            );
        }
        assert_eq!(rt.state.plugins, manager_plugins);
        assert_eq!(rt.state.visible_workspaces().count(), manager_count);
        rt.click("settings-host-header");
        rt.click("settings-host-option-self");
        assert_eq!(rt.state.remote_settings.data, HostRemoteData::default());
        deliver(&mut rt);
        assert_eq!(rt.state.remote_settings.data, HostRemoteData::default());
        assert_eq!(rt.state.plugins, manager_plugins);
    }

    #[test]
    fn connected_hosts_add_trims_and_keeps_dialog_on_error() {
        let (mut rt, rx) = connected_hosts_settings();
        rt.click("connected-host-add");
        rt.click("add-host-method-direct");
        rt.click("connected-host-add-confirm");
        assert!(rx.try_recv().is_err());
        assert_eq!(
            rt.state.host_management.error.as_deref(),
            Some("ホストは必須です")
        );
        rt.click("connected-host-connection");
        rt.paste(" build.local:6767 ");
        assert!(rt.state.host_management.error.is_none());
        rt.click("connected-host-label");
        rt.paste(" Build ");
        rt.click("connected-host-add-confirm");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::AddConnectedHost {
                server_id: "test-host".into(),
                connection: "tcp://build.local:6767".into(),
                label: Some("Build".into())
            }
        );
        rt.update(|s, _| crate::state::apply_connected_host_change(s, "other".into(), Ok(())));
        assert!(rt.state.host_management.pending && rt.state.host_management.adding.is_some());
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
        rt.update(|s, _| crate::state::edit_add_host(s).label = rune::TextEdit::new("  "));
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
    fn connected_hosts_add_pairs_with_a_link_over_the_relay() {
        let (mut rt, rx) = connected_hosts_settings();
        rt.click("connected-host-add");
        assert!(rt.find("connected-host-add-confirm").is_none());
        rt.click("add-host-method-pair-link");
        // The field has the focus, so the link can be pasted at once.
        rt.paste("https://app.paseo.sh/");
        rt.click("connected-host-add-confirm");
        assert!(rt.state.host_management.error.is_some());
        assert!(rx.try_recv().is_err());
        rt.click("connected-host-cancel");
        rt.click("add-host-method-pair-link");
        let link = "relay://relay.example:443/srv?key=k&ssl=true";
        rt.paste(link);
        rt.click("connected-host-password");
        rt.paste("secret");
        rt.click("connected-host-add-confirm");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::AddConnectedHost {
                server_id: "test-host".into(),
                connection: format!("{link}&password=secret"),
                label: None
            }
        );
    }

    #[test]
    fn connected_hosts_add_connects_over_ssh() {
        let (mut rt, rx) = connected_hosts_settings();
        rt.click("connected-host-add");
        rt.click("add-host-method-remote-ssh");
        rt.paste("ssh://me@build");
        rt.click("connected-host-add-confirm");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::AddConnectedHost { connection, .. }) if connection == "ssh://me@build"
        ));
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
    fn runtime_switches_send_only_the_changed_key() {
        for (key, patch) in [
            (
                "settings-resume-on-startup",
                json!({"resumeOnStartup": true}),
            ),
            (
                "settings-idle-runtime-cleanup",
                json!({"idleRuntimeCleanup": false}),
            ),
        ] {
            let (mut rt, rx) = daemon_settings(false);
            rt.set_viewport((1280., 1200.), 1.);
            rt.update(|s, _| {
                s.remote_settings.apply_config(json!({
                    "resumeOnStartup": false, "idleRuntimeCleanup": true,
                }))
            });
            rt.frame(0.);
            assert!(rt.find("settings-resume-prompt").is_none());
            rt.click(key);
            assert_eq!(
                rx.try_recv().unwrap(),
                BridgeCommand::SetHostDaemonConfig {
                    server_id: "test-host".into(),
                    patch,
                }
            );
            assert!(rt.state.remote_settings.daemon_config_saving);
        }
    }

    #[test]
    fn resume_prompt_saves_an_independent_patch() {
        let (mut rt, rx) = daemon_settings(false);
        rt.set_viewport((1280., 1200.), 1.);
        rt.update(|s, _| {
            s.remote_settings.apply_config(json!({
                "resumeOnStartup": true, "resumePrompt": "",
            }))
        });
        rt.frame(0.);
        rt.click("settings-resume-prompt");
        rt.paste("続けてください");
        rt.click("settings-resume-prompt-save");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "test-host".into(),
                patch: json!({"resumePrompt": "続けてください"}),
            }
        );
    }

    #[test]
    fn restart_and_close_terminals_requires_confirmation() {
        let (mut rt, rx) = daemon_settings(false);
        rt.click("settings-daemon-restart-close-terminals");
        assert!(rx.try_recv().is_err());
        rt.click("settings-daemon-restart-confirm");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::RestartDaemon {
                server_id: "test-host".into(),
                kill_terminals: true,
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
            matches!(rx.try_recv(), Ok(BridgeCommand::RestartDaemon { server_id, kill_terminals: false }) if server_id == "test-host")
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
