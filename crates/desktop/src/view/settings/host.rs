use super::*;
use crate::state::{custom_host_label, host_display_label, open_add_host};
use paseo_protocol::{ConnectedHost, HostStatus};
use rune_kit::{Kit, Placement, Popover};

pub(super) fn display_label(host: &ConnectedHost) -> &str {
    host.label
        .0
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&host.target_description)
}

fn remote_label<'a>(state: &'a State, host: &'a ConnectedHost) -> &'a str {
    host.server_id
        .as_option()
        .and_then(|id| custom_host_label(state, id))
        .unwrap_or_else(|| display_label(host))
}

pub(super) fn selected_label(state: &State) -> String {
    state.selected_remote().map_or_else(
        || host_display_label(state),
        |host| remote_label(state, host).to_owned(),
    )
}

pub(super) fn status_label(lang: Lang, status: HostStatus) -> &'static str {
    match status {
        HostStatus::Online => tr(lang, "オンライン"),
        HostStatus::Offline => tr(lang, "オフライン"),
        HostStatus::Error => tr(lang, "エラー"),
        HostStatus::Connecting => tr(lang, "接続中"),
        HostStatus::Disabled => tr(lang, "無効"),
    }
}

/// The host's icon with its status dot.
fn dot(state: &State, server_id: Option<&str>, status: HostStatus, t: &Theme) -> El {
    let color = match status {
        HostStatus::Online => t.status_dot_success,
        HostStatus::Connecting => t.status_dot_warning,
        HostStatus::Error | HostStatus::Offline => t.status_dot_danger,
        HostStatus::Disabled => t.foreground_muted,
    };
    crate::host_appearance::status_icon(state, server_id.unwrap_or_default(), color, t)
        .role("status")
        .label(status_label(state.settings.lang(), status))
}

pub(in crate::view) fn picker_row(t: &Theme) -> El {
    row()
        .w_full()
        .px(8.)
        .py(8.)
        .center_y()
        .gap(8.)
        .radius(6.)
        .role("button")
        .focusable(true)
        .hover_fill(t.interaction_highlight)
}

pub(in crate::view) fn option(
    state: &State,
    host: Option<&ConnectedHost>,
    local_status: HostStatus,
    t: &Theme,
    query: &str,
    select: fn(&mut State, Option<String>),
) -> Option<El> {
    let lang = state.settings.lang();
    let id = host.and_then(|h| h.server_id.0.clone());
    let status = host.map_or(local_status, |h| h.status);
    let label = host.map_or_else(
        || host_display_label(state),
        |h| remote_label(state, h).to_owned(),
    );
    if !query.is_empty() && !label.to_lowercase().contains(query) {
        return None;
    }
    let key = host.map_or("self", |h| h.registration_id.as_str());
    let mut item = picker_row(t)
        .key(format!("settings-host-option-{key}"))
        .label(format!("{label} · {}", status_label(lang, status)))
        .child(dot(
            state,
            id.as_deref().or_else(|| crate::state::host_id(state)),
            status,
            t,
        ))
        .child(
            text(label)
                .font(type_scale::base_medium())
                .color(t.foreground)
                .grow(1.)
                .shrink()
                .min_w(0.)
                .truncate(),
        );
    if state.page == crate::state::Page::Settings && state.managed_host == id {
        item = item.fill(t.interaction_highlight);
    }
    if host.is_some() && status != HostStatus::Online {
        item = item.child(
            text(status_label(lang, status))
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    Some(item.on_press(move |s: &mut State| select(s, id.clone())))
}

pub(super) fn header(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let local_status = match state.connection {
        ConnectionStatus::Connected { .. } => HostStatus::Online,
        ConnectionStatus::Connecting { .. } => HostStatus::Connecting,
        ConnectionStatus::Disconnected { .. } => HostStatus::Offline,
    };
    let remote = state.selected_remote();
    let (label, status, version) = match remote {
        Some(h) => (
            remote_label(state, h).to_owned(),
            dot(
                state,
                h.server_id.0.as_deref(),
                if state.is_connected() {
                    h.status
                } else {
                    local_status
                },
                t,
            ),
            state
                .remote_settings
                .info
                .as_ref()
                .and_then(|info| info.version.as_ref())
                .or_else(|| h.version.as_value()),
        ),
        None => (
            host_display_label(state),
            dot(state, crate::state::host_id(state), local_status, t)
                .label(state.connection.label(lang)),
            state
                .server_info
                .as_ref()
                .and_then(|info| info.version.as_ref()),
        ),
    };
    let trigger = row()
        .key("settings-host-header")
        .w_full()
        .px(8.)
        .py(6.)
        .gap(8.)
        .center_y()
        .child(status)
        .child(
            text(label.clone())
                .key("settings-host-label")
                .font(type_scale::base_medium())
                .color(t.foreground)
                .grow(1.)
                .shrink()
                .min_w(0.)
                .truncate(),
        )
        .children(version.filter(|v| !v.is_empty()).map(|v| {
            text(v.clone())
                .key("settings-host-version")
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .shrink()
                .truncate()
        }));
    if !state.manager_supports("connectedHosts") {
        return trigger;
    }
    let open = state.host_management.picker_open;
    let trigger = trigger
        .role("button")
        .label(trf(lang, "ホストを切り替え · {0}", &[&label]))
        .expanded(open)
        .focusable(true)
        .radius(6.)
        .hover_fill(t.interaction_highlight)
        .child(icon(&icons::CHEVRON_DOWN, 14.).color(t.foreground_muted))
        .on_press(move |s: &mut State| s.host_management.picker_open = !open);
    let mut picker = Popover::new("settings-host-picker")
        .label(tr(lang, "ホストを切り替え"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::BottomStart)
        .width(328.)
        .padding(6.);
    if open {
        let hosts = col()
            .w_full()
            .max_h(288.)
            .scroll(ScrollSpec::default())
            .children(option(
                state,
                None,
                local_status,
                t,
                "",
                State::select_settings_host,
            ))
            .children(
                state
                    .connected_hosts
                    .iter()
                    .filter(|h| !h.server_id.is_null())
                    .filter_map(|h| {
                        option(
                            state,
                            Some(h),
                            local_status,
                            t,
                            "",
                            State::select_settings_host,
                        )
                    }),
            );
        picker = picker.child(hosts.with_scroll_bar(t)).child(
            picker_row(t)
                .key("settings-add-host")
                .label(tr(lang, "ホストを追加"))
                .disabled(state.host_management.pending)
                .child(icon(&icons::PLUS, 14.).color(t.foreground_muted))
                .child(
                    text(tr(lang, "ホストを追加"))
                        .font(type_scale::base())
                        .color(t.foreground),
                )
                .on_press(open_add_host),
        );
    }
    picker
        .on_close(|s: &mut State| s.host_management.picker_open = false)
        .build(kit, layer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeEvent;
    use crate::state::{ServerInfoView, open_settings, sample_connected_hosts};
    use paseo_protocol::{HostDirectory, HostDirectorySelf};
    use rune::{Env, Runtime};

    #[test]
    fn connected_hosts_picker_observes_directory_and_resets_selection() {
        let mut state = State::default();
        open_settings(&mut state);
        let (tx, rx) = std::sync::mpsc::channel();
        state.bridge_events = Some(rx);
        state.live_mode = true;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        let deliver = |rt: &mut Runtime<State>, event| {
            tx.send(event).unwrap();
            rt.update(|s, tx| {
                crate::live::poll(s, 0., tx);
            });
            rt.frame(0.);
        };
        let info = |id: &str| {
            BridgeEvent::ServerInfo(
                ServerInfoView {
                    server_id: id.into(),
                    features: ["connectedHosts".into()].into(),
                    ..Default::default()
                },
                crate::state::ServerInfoRole::Manager,
            )
        };
        let directory = |id: &str, hosts| BridgeEvent::ConnectedHosts {
            server_id: id.into(),
            result: Ok(HostDirectory {
                self_host: HostDirectorySelf {
                    server_id: id.into(),
                    label: "Manager".into(),
                },
                hosts,
            }),
        };
        deliver(&mut rt, info("manager"));
        let mut hosts = sample_connected_hosts();
        let online_id = hosts[0].server_id.0.clone().unwrap();
        hosts[1].label = paseo_protocol::RequiredNullable::null();
        assert_eq!(display_label(&hosts[1]), "studio.local:6767");
        hosts[1].error = paseo_protocol::RequiredNullable::value(paseo_protocol::HostErrorInfo {
            code: "offline".into(),
            message: "Connection refused".into(),
        });
        let mut unknown = hosts[1].clone();
        unknown.registration_id = "unknown".into();
        unknown.server_id = paseo_protocol::RequiredNullable::null();
        hosts.push(unknown);
        let offline_id = hosts[1].server_id.0.clone().unwrap();
        deliver(&mut rt, directory("manager", hosts));
        let (commands, rx) = std::sync::mpsc::channel();
        rt.state.bridge_commands = Some(commands);
        rt.click("settings-host-header");
        assert!(rt.find("settings-host-option-unknown").is_none());
        assert!(rt.find("settings-host-option-self").is_some());
        rt.click("settings-host-option-reg-offline");
        assert_eq!(rt.state.managed_host.as_ref(), Some(&offline_id));
        rt.click("settings-nav-daemon");
        assert!(rt.find("settings-connection-status").is_some());
        assert!(rt.find("host-connection-error").is_some());
        assert!(rt.find("settings-runtime-section").is_none());
        assert!(rt.find("settings-daemon-update").is_none());
        rt.update(|s, _| {
            s.remote_settings.info = Some(ServerInfoView {
                server_id: offline_id.clone(),
                features: ["daemonSelfUpdate".into()].into(),
                version: Some("1.2.3".into()),
                ..Default::default()
            });
        });
        rt.frame(0.);
        for key in [
            "settings-host-rename",
            "settings-daemon-restart",
            "settings-daemon-restart-close-terminals",
            "settings-daemon-update",
        ] {
            assert!(
                rt.accessibility_tree()
                    .nodes
                    .iter()
                    .any(|(_, node)| { node.author_id() == Some(key) && node.is_disabled() }),
                "{key}"
            );
        }
        for section in ["plugins", "usage", "projects", "providers"] {
            rt.click(&format!("settings-nav-{section}"));
            assert!(rt.find("settings-host-offline").is_some());
        }
        assert!(rx.try_recv().is_err());
        let mut restored = sample_connected_hosts();
        restored[1].status = HostStatus::Online;
        deliver(&mut rt, directory("manager", restored));
        assert!(rt.find("settings-host-offline").is_none());
        use crate::bridge::BridgeCommand;
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::FetchRemoteSettings {
                server_id: offline_id.clone()
            }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::FetchHostProviders {
                generation: 0,
                server_id: offline_id
            }
        );
        rt.click("settings-nav-daemon");
        assert!(rt.find("settings-runtime-section").is_some());
        assert!(rt.find("host-connection-error").is_none());
        rt.click("settings-host-header");
        rt.click("settings-host-option-reg-online");
        assert_eq!(rt.state.managed_host.as_deref(), Some(online_id.as_str()));
        assert_eq!(
            rt.state.settings_target_server_id(),
            Some(online_id.as_str())
        );
        deliver(&mut rt, directory("other", vec![]));
        assert_eq!(
            rt.state.settings_target_server_id(),
            Some(online_id.as_str())
        );
        deliver(&mut rt, directory("manager", vec![]));
        assert_eq!(rt.state.managed_host, None);
        deliver(&mut rt, directory("manager", sample_connected_hosts()));
        rt.click("settings-host-header");
        rt.click("settings-host-option-reg-online");
        for status in [
            HostStatus::Connecting,
            HostStatus::Error,
            HostStatus::Offline,
            HostStatus::Disabled,
        ] {
            let mut hosts = sample_connected_hosts();
            hosts[0].enabled = status != HostStatus::Disabled;
            hosts[0].status = status;
            deliver(&mut rt, directory("manager", hosts));
            assert_eq!(rt.state.managed_host.as_ref(), Some(&online_id));
            assert!(!rt.state.settings_online());
        }
        deliver(&mut rt, info("other"));
        assert_eq!(rt.state.managed_host, None);
        assert!(rt.state.connected_hosts.is_empty());
        rt.click("settings-host-header");
        rt.click("settings-add-host");
        assert!(rt.find("add-host-method-pair-link").is_some());
    }
}
