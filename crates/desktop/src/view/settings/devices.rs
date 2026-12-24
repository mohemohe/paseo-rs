use super::*;
use crate::state::{PasswordEditor, send_host_command};
use crate::view::action_button;
use paseo_protocol::{
    ClientType, DaemonSessionSummary, DaemonSessionTransport, TailscaleLockedBy, TailscaleState,
    TailscaleStatus,
};
use rune::TextEdit;
use rune_kit::{Dialog, Kit, TextInput};
use serde_json::json;

pub(super) fn devices_page(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let devices = &state.remote_settings.devices;
    if let Some(enabled) = devices.confirm {
        confirm_dialog(state, enabled, t, kit, layer);
    }
    if state.settings_online() && state.settings_supports("daemonAccounts") {
        return super::access::accounts_page(state, t, kit, layer);
    }
    let title = tr(lang, "デバイス");
    let sessions = if let Some(error) = &devices.clients_error {
        vec![message_row(
            "devices-clients-error".into(),
            error.clone(),
            t.status_danger,
            true,
        )]
    } else if devices.clients.is_empty() {
        vec![message_row(
            "devices-clients-empty".into(),
            tr(lang, "接続中のデバイスはありません").into(),
            t.foreground_muted,
            false,
        )]
    } else {
        devices
            .clients
            .iter()
            .map(|session| client_row(session, lang, state.sidebar_now_ms, t))
            .collect()
    };
    page("settings-devices", title, None, t)
        .children(state.remote_settings.password_configured.map(|configured| {
            let rows = password_rows(state, configured, false, t, kit);
            section("devices-access", tr(lang, "アクセス"), t).child(card(
                "devices-access-card",
                rows,
                t,
            ))
        }))
        .child(section("devices-ways", tr(lang, "接続方法"), t).child(ways_to_connect(state, t)))
        .child(
            section("devices-pair", tr(lang, "デバイスをペアリング"), t).child(card(
                "devices-pair-card",
                vec![pairing(state, t)],
                t,
            )),
        )
        .child(section("devices-clients", title, t).child(card(
            "devices-clients-card",
            sessions,
            t,
        )))
}

pub(super) fn local_credential(state: &State) -> bool {
    state
        .remote_settings
        .devices
        .clients
        .iter()
        .find(|session| session.is_current_session)
        .and_then(|session| session.auth_method.as_value())
        .is_some_and(|method| method == "local_credential")
}

/// `protected` hosts keep asking for invitations without the password.
pub(super) fn password_rows(
    state: &State,
    configured: bool,
    protected: bool,
    t: &Theme,
    kit: &Kit,
) -> Vec<El> {
    let lang = state.settings.lang();
    let managed = state.remote_settings.password_managed_by_env;
    let edit = &state.remote_settings.password_editor;
    let enabled = state.settings_online() && !managed && !edit.saving;
    let label = tr(
        lang,
        if managed {
            "環境変数で設定"
        } else if configured {
            "変更する"
        } else {
            "設定する"
        },
    );
    let summary = tr(
        lang,
        if configured {
            "設定済み"
        } else {
            "未設定"
        },
    );
    let mut rows = vec![
        setting_row(
            tr(lang, "パスワード"),
            Some(summary.into()),
            Some(action_button(
                "devices-password-edit",
                label,
                label,
                enabled && !edit.open,
                t.surface3,
                t.foreground,
                |s, _| {
                    s.remote_settings.password_editor = PasswordEditor {
                        open: true,
                        current: TextEdit::default().secure(),
                        new_password: TextEdit::default().secure(),
                        confirm: TextEdit::default().secure(),
                        ..Default::default()
                    }
                },
            )),
            t,
        )
        .key("devices-password"),
    ];
    if edit.open && !managed {
        let input = |key: &'static str,
                     label: &'static str,
                     field: &TextEdit,
                     access: fn(&mut PasswordEditor) -> &mut TextEdit| {
            let label = tr(lang, label);
            let control = TextInput::new(field)
                .secure()
                .label(label)
                .width(Some(320.))
                .text_style(type_scale::base())
                .read_only(!enabled)
                .on_edit(move |s: &mut State| access(&mut s.remote_settings.password_editor))
                .build(kit)
                .key(key)
                .disabled(!enabled)
                .shrink()
                .min_w(0.);
            setting_row(label, None, Some(control), t)
        };
        let local = local_credential(state);
        let confirming = configured && local && edit.confirm_remove;
        if configured && !local {
            rows.push(input(
                "devices-password-current",
                "現在のパスワード",
                &edit.current,
                |e| &mut e.current,
            ));
        }
        if confirming {
            rows.push(message_row(
                "devices-password-remove-warning".into(),
                tr(lang, if protected {
                    "アクセス制御はオンのままです。新しいデバイスには招待が必要です。"
                } else {
                    "ペアリングリンクまたはネットワークアクセスを持つ誰でもパスワードなしで接続できるようになります。"
                }).into(),
                t.status_danger,
                true,
            ));
        } else {
            rows.push(input(
                "devices-password-new",
                "新しいパスワード",
                &edit.new_password,
                |e| &mut e.new_password,
            ));
            rows.push(input(
                "devices-password-confirm",
                if configured {
                    "新しいパスワードの確認"
                } else {
                    "パスワードの確認"
                },
                &edit.confirm,
                |e| &mut e.confirm,
            ));
        }
        if let Some(error) = &edit.error {
            rows.push(message_row(
                "devices-password-error".into(),
                error.clone(),
                t.status_danger,
                true,
            ));
        }
        let save = tr(
            lang,
            if configured {
                "パスワードを保存"
            } else {
                "パスワードを設定"
            },
        );
        let cancel = tr(lang, "キャンセル");
        let mut buttons = row().padding(16.).gap(8.);
        if !confirming {
            buttons = buttons.child(action_button(
                "devices-password-save",
                save,
                save,
                enabled,
                t.surface3,
                t.foreground,
                |s, _| submit_password(s, false),
            ));
        }
        if configured {
            let remove = tr(lang, "パスワードを削除");
            buttons = buttons.child(action_button(
                if confirming {
                    "devices-password-confirm-remove"
                } else {
                    "devices-password-remove"
                },
                remove,
                remove,
                enabled,
                t.destructive,
                Color::WHITE,
                |s, _| submit_password(s, true),
            ));
        }
        rows.push(buttons.child(action_button(
            "devices-password-cancel",
            cancel,
            cancel,
            !edit.saving,
            t.surface3,
            t.foreground,
            move |s, _| {
                let edit = &mut s.remote_settings.password_editor;
                if confirming {
                    edit.confirm_remove = false;
                    edit.error = None;
                } else {
                    *edit = Default::default();
                }
            },
        )));
    }
    rows
}

fn submit_password(state: &mut State, remove: bool) {
    let Some(configured) = state.remote_settings.password_configured else {
        return;
    };
    let edit = &state.remote_settings.password_editor;
    if edit.saving || state.remote_settings.password_managed_by_env || (remove && !configured) {
        return;
    }
    let needs_current = configured && !local_credential(state);
    if remove && !needs_current && !edit.confirm_remove {
        let edit = &mut state.remote_settings.password_editor;
        edit.confirm_remove = true;
        edit.error = None;
        return;
    }
    let password = &edit.new_password.text;
    let error = if needs_current && edit.current.text.is_empty() {
        Some("現在のパスワードを入力してください。")
    } else if !remove && password.chars().count() < 8 {
        Some("8文字以上で入力してください。")
    } else if !remove && password.len() > 72 {
        Some("パスワードは72バイト以内で入力してください。")
    } else if !remove && *password != edit.confirm.text {
        Some("パスワードが一致しません。")
    } else {
        None
    };
    let lang = state.settings.lang();
    if let Some(error) = error {
        state.remote_settings.password_editor.error = Some(tr(lang, error).into());
        return;
    }
    let sent = state.settings_online()
        && state.settings_target_server_id().is_some_and(|id| {
            send_host_command(
                state,
                crate::bridge::BridgeCommand::SetHostDaemonPassword {
                    server_id: id.to_owned(),
                    password: (!remove).then(|| password.clone()),
                    current_password: needs_current.then(|| edit.current.text.clone()),
                },
            )
        });
    let edit = &mut state.remote_settings.password_editor;
    edit.saving = sent;
    edit.error = (!sent).then(|| tr(lang, "ホストが利用できません").into());
}

fn tailscale_hint(status: &TailscaleStatus, lang: Lang) -> String {
    match status.state {
        TailscaleState::Unavailable => tr(lang, "このホストで Tailscale が動作していません").into(),
        TailscaleState::Waiting => {
            tr(lang, "このホストで Tailscale が起動するのを待っています").into()
        }
        _ if status.main_is_socket == Some(true) => {
            tr(lang, "オフ。このホストはローカルソケットで待ち受けています").into()
        }
        _ if status.locked_by == Some(TailscaleLockedBy::Launch) => {
            tr(lang, "このホストを起動するコマンドで制御されています").into()
        }
        _ if status.locked_by == Some(TailscaleLockedBy::Main) => tr(
            lang,
            "常にオン。このホストはすでに Tailscale からの接続を受け付けています",
        )
        .into(),
        state => {
            let label = if state == TailscaleState::On {
                tr(lang, "オン")
            } else {
                tr(lang, "オフ")
            };
            format!(
                "{label} · {}",
                tr(lang, "tailnet 経由で直接接続、アドレスを入力")
            )
        }
    }
}

pub(super) fn ways_to_connect(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let devices = &settings.devices;
    let status = devices.tailscale.as_ref();
    let enabled =
        status.is_some_and(|s| matches!(s.state, TailscaleState::On | TailscaleState::Waiting));
    let disabled = !state.settings_online()
        || devices.saving
        || status.is_none_or(|s| s.state == TailscaleState::Unavailable || s.locked_by.is_some());
    let refresh = tr(lang, "更新");
    let controls = row()
        .center_y()
        .gap(12.0)
        .child(action_button(
            "devices-refresh",
            refresh,
            refresh,
            state.settings_online() && !devices.saving,
            t.surface3,
            t.foreground,
            |s, _| s.fetch_host_devices(),
        ))
        .child(switch(
            "devices-tailscale",
            tr(lang, "Tailscale"),
            enabled,
            disabled,
            t,
            move |s| s.set_host_tailscale(!enabled, None),
        ));
    let mut rows = vec![
        setting_row(
            tr(lang, "Tailscale"),
            status.map(|s| tailscale_hint(s, lang)),
            Some(controls),
            t,
        )
        .key("devices-tailscale-row"),
    ];
    if let Some(address) = status
        .filter(|s| s.state == TailscaleState::On)
        .and_then(|s| s.address.as_option())
    {
        rows.push(copy_row("devices-tailscale-address", address, lang, t));
    }
    for (key, error) in [
        ("devices-status-error", &devices.status_error),
        ("devices-change-error", &devices.change_error),
    ] {
        if let Some(error) = error {
            rows.push(message_row(
                key.into(),
                error.clone(),
                t.status_danger,
                true,
            ));
        }
    }
    let relay = state.host_config_bool("/relay/enabled");
    let label = tr(lang, "リレー");
    rows.push(
        setting_row(
            label,
            None,
            Some(switch(
                "devices-relay",
                label,
                relay == Some(true),
                !state.settings_online()
                    || settings.busy
                    || settings.daemon_config_saving
                    || relay.is_none(),
                t,
                move |s| {
                    s.set_host_daemon_config(json!({"relay":{"enabled": relay != Some(true)}}))
                },
            )),
            t,
        )
        .key("devices-relay-row"),
    );
    if let Some(error) = &settings.daemon_config_error {
        rows.push(message_row(
            "devices-relay-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ));
    }
    card("devices-ways-card", rows, t)
}

pub(super) fn copy_row(key: &'static str, value: &str, lang: Lang, t: &Theme) -> El {
    let copy = tr(lang, "コピー");
    let value = value.to_owned();
    row()
        .key(format!("{key}-row"))
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .center_y()
        .child(
            text(value.clone())
                .key(key)
                .font(type_scale::code())
                .color(t.foreground)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap()
                .selectable(true),
        )
        .child(action_button(
            format!("{key}-copy"),
            copy,
            copy,
            true,
            t.surface3,
            t.foreground,
            move |_, tx| tx.copy(value.clone()),
        ))
}

pub(super) fn qr_tile(state: &State, url: Option<&str>, t: &Theme) -> El {
    if let Some((side, pixels)) = state.remote_settings.pairing_qr.image(url) {
        el().key("devices-pair-qr")
            .size(224., 224.)
            .padding(12.)
            .radius(8.)
            .border(1., t.border)
            .fill(Color::WHITE)
            .center()
            .child(el().size(side, side).pixels(&pixels))
    } else {
        text(tr(state.settings.lang(), "QRコードを表示できません。"))
            .font(type_scale::sm())
            .color(t.foreground_muted)
    }
}

fn pairing(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let devices = &state.remote_settings.devices;
    let url = devices
        .pairing
        .as_ref()
        .filter(|offer| {
            offer.relay_enabled
                && !offer.url.trim().is_empty()
                && !devices.unsupported
                && devices.pairing_error.is_none()
        })
        .map(|offer| offer.url.as_str());
    let hint = if devices.unsupported {
        tr(lang, "このホストはデバイスのペアリングに対応していません。")
    } else if let Some(error) = &devices.pairing_error {
        return message_row(
            "devices-pair-error".into(),
            error.clone(),
            t.status_danger,
            true,
        );
    } else if let Some(url) = url {
        let qr = qr_tile(state, Some(url), t);
        let intro = tr(
            lang,
            "スマートフォンのPaseoでこのQRコードをスキャンするか、下のリンクをコピーしてください。",
        );
        let security = tr(
            lang,
            "ペアリングリンクはパスワードと同様に扱ってください。リンクを知っている人は誰でもこのデーモンにアクセスできます。",
        );
        return col()
            .w_full()
            .child(message_row(
                "devices-pair-intro".into(),
                intro.into(),
                t.foreground_muted,
                false,
            ))
            .child(row().w_full().center().child(qr))
            .child(copy_row("devices-pair-url", url, lang, t))
            .child(message_row(
                "devices-pair-security".into(),
                security.into(),
                t.foreground_muted,
                false,
            ));
    } else if devices.pairing.is_some() {
        tr(
            lang,
            "リレーが有効になっていません。デバイスをペアリングするにはリレーを有効にしてください。",
        )
    } else {
        tr(lang, "読み込み中…")
    };
    message_row(
        "devices-pair-hint".into(),
        hint.into(),
        t.foreground_muted,
        false,
    )
}

pub(super) fn client_row(session: &DaemonSessionSummary, lang: Lang, now: i64, t: &Theme) -> El {
    let transport = match session.transport {
        DaemonSessionTransport::LocalIpc | DaemonSessionTransport::Local => tr(lang, "ローカル"),
        DaemonSessionTransport::Direct => tr(lang, "ダイレクト"),
        DaemonSessionTransport::Tailscale => tr(lang, "Tailscale"),
        DaemonSessionTransport::Relay => tr(lang, "リレー"),
        DaemonSessionTransport::Hub => tr(lang, "Hub"),
        DaemonSessionTransport::Via => tr(lang, "ホスト経由"),
    };
    let client = match session.client_type {
        ClientType::Mobile => tr(lang, "モバイル"),
        ClientType::Browser => tr(lang, "Web"),
        ClientType::Cli => tr(lang, "CLI"),
        ClientType::Mcp => tr(lang, "MCP"),
        ClientType::Hub => tr(lang, "Hub"),
    };
    let fallback = match session.app_kind.as_value().map(String::as_str) {
        Some("desktop") => tr(lang, "デスクトップ"),
        Some("mobile") => tr(lang, "モバイル"),
        Some("web") => tr(lang, "Web"),
        Some("hub") => tr(lang, "Hub"),
        Some("cli") => tr(lang, "CLI"),
        Some("mcp") => tr(lang, "MCP"),
        Some("plugin") => tr(lang, "プラグイン"),
        Some("daemon") => tr(lang, "ホスト"),
        _ => match session.platform.0.as_deref() {
            Some("macos" | "linux" | "windows") => tr(lang, "デスクトップ"),
            Some("android" | "ios") => tr(lang, "モバイル"),
            Some("web") => tr(lang, "Web"),
            _ => client,
        },
    };
    let name = session
        .name
        .0
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback);
    let connected = crate::sidebar_model::iso_millis(&session.connected_at)
        .map(|at| crate::locale_time::format_prompt_timestamp(at, now))
        .unwrap_or_else(|| session.connected_at.clone());
    let time = format!("{} {connected}", tr(lang, "接続時間"));
    let details = [
        (session.socket_count == 0).then(|| tr(lang, "再接続中")),
        Some(transport),
        Some(client),
        session.app_version.0.as_deref(),
        session.remote_ip.as_value().map(String::as_str),
        Some(&time),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let badge = session.is_current_session.then(|| {
        text(tr(lang, "このデバイス"))
            .key("devices-current")
            .font(type_scale::sm())
            .color(t.foreground)
            .px(8.0)
            .py(4.0)
            .radius(8.0)
            .fill(t.surface3)
    });
    setting_row(name, Some(details), badge, t).key(format!("devices-client-{}", session.session_id))
}

fn confirm_dialog(state: &State, enabled: bool, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let title = tr(lang, "Tailscale をオフにしますか？");
    let cancel = tr(lang, "キャンセル");
    let confirm = tr(lang, "オフにする");
    let dismiss = |s: &mut State| s.remote_settings.devices.confirm = None;
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "devices-cancel",
            cancel,
            cancel,
            true,
            t.surface3,
            t.foreground,
            move |s, _| dismiss(s),
        ))
        .child(action_button(
            "devices-confirm",
            confirm,
            confirm,
            state.settings_online(),
            t.destructive,
            Color::WHITE,
            move |s, _| {
                dismiss(s);
                s.set_host_tailscale(enabled, Some(true));
            },
        ));
    let message = tr(
        lang,
        "このデバイスは Tailscale 経由で接続しているため、ホストとの接続が切れます。",
    );
    Dialog::new("devices-confirm-dialog", title)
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
        .on_close(dismiss)
        .build(kit, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;
    use crate::state::{DevicePart, Page, ServerInfoView};
    use std::sync::mpsc;

    fn status(value: &str) -> TailscaleStatus {
        serde_json::from_value(json!({"state":value,"address":"100.90.0.2:6767","ip":"100.90.0.2"}))
            .unwrap()
    }

    fn devices() -> (rune::Runtime<State>, mpsc::Receiver<BridgeCommand>) {
        let (tx, rx) = mpsc::channel();
        let mut s = State::default();
        s.page = Page::Settings;
        s.settings_section = SettingsSection::Devices;
        s.live_mode = true;
        s.bridge_commands = Some(tx);
        s.server_info = Some(ServerInfoView {
            current_account: None,
            machine_kind: None,
            server_id: "host".into(),
            hostname: None,
            desktop_managed: false,
            version: None,
            features: Default::default(),
        });
        s.remote_settings
            .apply_config(json!({"relay":{"enabled":true}}));
        s.remote_settings.devices.tailscale = Some(status("on"));
        let mut rt =
            rune::Runtime::new(s, crate::view, (1280.0, 1200.0), rune::Env::new(true, 1.0));
        rt.frame(0.);
        (rt, rx)
    }

    fn shows(rt: &rune::Runtime<State>, needle: &str) -> bool {
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|v| v.contains(needle)))
    }

    #[test]
    fn tailscale_states_and_locks() {
        let (mut rt, _) = devices();
        for (state, lock, socket, hint, disabled) in [
            (
                "unavailable",
                None,
                None,
                "このホストで Tailscale が動作していません",
                true,
            ),
            (
                "waiting",
                None,
                None,
                "このホストで Tailscale が起動するのを待っています",
                false,
            ),
            ("off", None, None, "オフ ·", false),
            ("on", None, None, "オン ·", false),
            ("on", Some(TailscaleLockedBy::Main), None, "常にオン", true),
            (
                "off",
                Some(TailscaleLockedBy::Launch),
                None,
                "このホストを起動するコマンド",
                true,
            ),
            ("off", None, Some(true), "ローカルソケット", false),
        ] {
            rt.update(|s, _| {
                let mut info = status(state);
                info.locked_by = lock;
                info.main_is_socket = socket;
                s.remote_settings.devices.tailscale = Some(info);
            });
            rt.frame(0.);
            assert!(shows(&rt, hint), "{hint}");
            assert_eq!(
                rt.find("devices-tailscale-address").is_some(),
                state == "on"
            );
            if state == "on" {
                assert!(shows(&rt, "100.90.0.2:6767"));
            }
            assert!(
                rt.accessibility_tree()
                    .nodes
                    .iter()
                    .any(|(_, n)| n.author_id() == Some("devices-tailscale")
                        && n.is_disabled() == disabled)
            );
        }
    }

    #[test]
    fn tailscale_confirm_resends_only_on_confirmation() {
        let (mut rt, rx) = devices();
        let command = |confirmed| BridgeCommand::SetHostTailscale {
            server_id: "host".into(),
            enabled: false,
            confirmed,
        };
        rt.click("devices-tailscale");
        assert_eq!(rx.try_recv().unwrap(), command(None));
        rt.update(|s, _| {
            s.apply_device_part(
                "host".into(),
                DevicePart::Changed(
                    false,
                    Ok(paseo_protocol::DaemonTailscaleSetResponsePayload {
                        request_id: "test".into(),
                        confirmation_required: true,
                        tailscale: status("on"),
                        extra_listeners: vec![],
                    }),
                ),
            )
        });
        rt.frame(0.);
        assert!(shows(&rt, "ホストとの接続が切れます"));
        assert!(rx.try_recv().is_err());
        rt.click("devices-confirm");
        assert_eq!(rx.try_recv().unwrap(), command(Some(true)));
    }

    #[test]
    fn refresh_and_relay_target_the_selected_host() {
        let (mut rt, rx) = devices();
        rt.click("devices-refresh");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::FetchHostDevices {
                server_id: "host".into()
            }
        );
        rt.click("devices-relay");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::SetHostDaemonConfig {
                server_id: "host".into(),
                patch: json!({"relay":{"enabled":false}})
            }
        );
    }

    #[test]
    fn pairing_copy_disabled_unsupported_and_stale() {
        let (mut rt, _) = devices();
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        let url = "https://example.com/pair#test";
        let offer = |link: &str, relay: bool| {
            DevicePart::Pairing(Ok(Some(
                serde_json::from_value(json!({"requestId":"test","url":link,"relayEnabled":relay}))
                    .unwrap(),
            )))
        };
        rt.update(|s, _| {
            s.apply_device_part("host".into(), offer(url, true));
            s.apply_device_part("old-host".into(), DevicePart::Pairing(Ok(None)));
        });
        rt.frame(0.);
        assert!(!rt.state.remote_settings.devices.unsupported);
        assert!(shows(&rt, url));
        assert!(shows(&rt, "スマートフォンのPaseoでこのQRコード"));
        assert!(rt.find("devices-pair-qr").is_some());
        rt.click("devices-pair-url-copy");
        assert_eq!(clipboard.text().as_deref().map(String::as_str), Some(url));
        for (link, relay) in [(url, false), ("", true)] {
            rt.update(|s, _| s.apply_device_part("host".into(), offer(link, relay)));
            rt.frame(0.);
            assert!(shows(&rt, "リレーを有効にしてください"));
            assert!(rt.find("devices-pair-url").is_none());
            assert!(rt.find("devices-pair-qr").is_none());
            assert!(rt.find("devices-pair-intro").is_none());
        }
        rt.update(|s, _| s.apply_device_part("host".into(), DevicePart::Pairing(Ok(None))));
        rt.frame(0.);
        assert!(shows(
            &rt,
            "このホストはデバイスのペアリングに対応していません。"
        ));
    }

    #[test]
    fn password_feature_and_set_validation() {
        let (mut rt, rx) = devices();
        assert!(rt.find("devices-password").is_none());
        rt.update(|s, _| s.remote_settings.password_configured = Some(false));
        rt.frame(0.);
        rt.click("devices-password-edit");
        rt.frame(0.);
        assert!(rt.find("devices-password-current").is_none());
        for (value, confirm, message) in [
            ("short", "short", "8文字以上"),
            ("abcdefgh", "different", "パスワードが一致しません"),
            ("あいうえお".repeat(5).as_str(), "", "72バイト以内"),
            ("abcdefgh", "abcdefgh", ""),
        ] {
            rt.update(|s, _| {
                let edit = &mut s.remote_settings.password_editor;
                edit.new_password = TextEdit::new(value).secure();
                edit.confirm = TextEdit::new(confirm).secure();
            });
            rt.frame(0.);
            rt.click("devices-password-save");
            rt.frame(0.);
            if !message.is_empty() {
                assert!(shows(&rt, message));
                assert!(rx.try_recv().is_err());
            }
        }
        assert!(
            matches!(rx.try_recv(), Ok(BridgeCommand::SetHostDaemonPassword {
            server_id, password:Some(value), current_password:None
        }) if server_id == "host" && value == "abcdefgh")
        );
    }

    #[test]
    fn password_environment_disables_editor() {
        let (mut rt, rx) = devices();
        rt.update(|s, _| {
            s.settings.set_language("en");
            s.remote_settings.password_configured = Some(true);
            s.remote_settings.password_managed_by_env = true;
        });
        rt.frame(0.);
        assert!(shows(&rt, "Set by environment"));
        rt.click("devices-password-edit");
        rt.frame(0.);
        assert!(rt.find("devices-password-current").is_none());
        assert!(rx.try_recv().is_err());
    }

    fn session(current: bool, method: &str) -> DaemonSessionSummary {
        let id = if current { "current" } else { "other" };
        serde_json::from_value(json!({
            "sessionId":id,"principalId":id,"isCurrentSession":current,"name":null,
            "platform":"macos","clientType":"browser","appVersion":"0.21.1",
            "transport":"direct","authMethod":method,"permissions":[],
            "socketCount":1,"connectedAt":"2026-12-10T12:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn password_local_credential_change_and_confirmed_removal() {
        for remove in [false, true] {
            let (mut rt, rx) = devices();
            rt.update(|s, _| {
                s.settings.set_language("en");
                s.remote_settings.password_configured = Some(true);
                s.remote_settings.devices.clients = vec![
                    session(false, "password"),
                    session(true, "local_credential"),
                ];
            });
            rt.frame(0.);
            rt.click("devices-password-edit");
            rt.frame(0.);
            assert!(rt.find("devices-password-current").is_none());
            if remove {
                rt.click("devices-password-remove");
                rt.frame(0.);
                assert!(shows(&rt, "Anyone with a pairing link or network access"));
                assert!(rx.try_recv().is_err());
                rt.click("devices-password-cancel");
                rt.frame(0.);
                assert!(rt.find("devices-password-new").is_some());
                rt.click("devices-password-remove");
                rt.frame(0.);
                assert!(rx.try_recv().is_err());
                rt.click("devices-password-confirm-remove");
            } else {
                rt.update(|s, _| {
                    let edit = &mut s.remote_settings.password_editor;
                    edit.new_password = TextEdit::new("abcdefgh").secure();
                    edit.confirm = TextEdit::new("abcdefgh").secure();
                });
                rt.frame(0.);
                rt.click("devices-password-save");
            }
            assert_eq!(
                rx.try_recv().unwrap(),
                BridgeCommand::SetHostDaemonPassword {
                    server_id: "host".into(),
                    password: (!remove).then(|| "abcdefgh".to_owned()),
                    current_password: None,
                }
            );
        }
    }

    #[test]
    fn password_remove_requires_current() {
        let (mut rt, rx) = devices();
        rt.update(|s, _| {
            s.remote_settings.password_configured = Some(true);
            s.remote_settings.devices.clients = vec![
                session(false, "local_credential"),
                session(true, "password"),
            ];
        });
        rt.frame(0.);
        rt.click("devices-password-edit");
        rt.frame(0.);
        rt.click("devices-password-remove");
        rt.frame(0.);
        assert!(shows(&rt, "現在のパスワードを入力してください。"));
        assert!(rx.try_recv().is_err());
        rt.update(|s, _| {
            s.remote_settings.password_editor.current = TextEdit::new("existing").secure()
        });
        rt.frame(0.);
        rt.click("devices-password-remove");
        assert!(
            matches!(rx.try_recv(), Ok(BridgeCommand::SetHostDaemonPassword {
            server_id, password:None, current_password:Some(value)
        }) if server_id == "host" && value == "existing")
        );
    }

    #[test]
    fn english_devices_and_current_session_badge() {
        let (mut rt, _) = devices();
        rt.update(|s, _| {
            s.settings.set_language("en");
            let session = |id: &str, name: Option<&str>, count: u64| {
                serde_json::from_value(json!({
                    "sessionId":id,"principalId":id,"isCurrentSession":id=="a","name":name,
                    "platform":"macos","clientType":"browser","appVersion":"0.20.3",
                    "transport":"direct","remoteIp":"192.0.2.10","permissions":[],
                    "socketCount":count,"connectedAt":"2026-12-10T12:00:00Z"
                }))
                .unwrap()
            };
            s.remote_settings.devices.clients =
                vec![session("a", Some("Studio"), 1), session("b", None, 0)];
        });
        rt.frame(0.);
        for key in ["devices-client-a", "devices-client-b", "devices-current"] {
            assert!(rt.find(key).is_some(), "{key}");
        }
        for label in [
            "Ways to connect",
            "Relay",
            "Pair a device",
            "Devices",
            "Studio",
            "This device",
            "Direct",
            "Web",
            "0.20.3",
            "192.0.2.10",
            "Connected",
            "Desktop",
            "Reconnecting",
        ] {
            assert!(shows(&rt, label), "{label}");
        }
    }
}
