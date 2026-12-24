//! The Devices page of a host with accounts (upstream `devices/access`).
use super::devices::{client_row, copy_row, password_rows, qr_tile, ways_to_connect};
use super::*;
use crate::accounts::AVATAR_POINTS;
use crate::agent_usage::ago;
use crate::state::host_access::{
    AccessChange, AccessConfirm, AccessScreen, AccountView, DeviceView, InvitationView,
    InviteConnection, InviteForm, InviteTarget, access_impact, access_screen, expiry_text,
};
use crate::state::{ProfileField, ProfileForm};
use crate::view::{accounts, action_button};
use paseo_protocol::{DaemonPermission, DaemonSessionSummary};
use rune::spacer;
use rune_kit::{Dialog, Kit, SegmentedControl, TextInput};
use serde_json::json;

/// Wide enough for the avatar, so that the names below it line up.
const LEADING: f32 = 20.;

fn button(key: String, label: &str, enabled: bool, t: &Theme, press: fn(&mut State)) -> El {
    action_button(
        key,
        label,
        label,
        enabled,
        t.surface3,
        t.foreground,
        move |s, _| press(s),
    )
}

fn note(key: &str, message: &str, color: Color) -> El {
    text(message.to_owned())
        .key(key)
        .w_full()
        .wrap()
        .font(type_scale::base())
        .color(color)
}

/// A row with something in front of its name.
fn entry_row(
    leading: El,
    name: &str,
    badge: Option<&str>,
    hint: Option<String>,
    trailing: impl IntoIterator<Item = El>,
    t: &Theme,
) -> El {
    let name = row()
        .flex_wrap()
        .gap(8.)
        .center_y()
        .min_w(0.)
        .child(
            text(name.to_owned())
                .font(type_scale::base())
                .color(t.foreground)
                .shrink()
                .min_w(0.)
                .wrap(),
        )
        .children(badge.map(|badge| {
            text(badge.to_owned())
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .px(6.)
                .py(2.)
                .radius(6.)
                .fill(t.surface3)
        }));
    row()
        .w_full()
        .padding(16.)
        .gap(12.)
        .center_y()
        .child(el().size(LEADING, LEADING).center().child(leading))
        .child(
            col()
                .grow(1.)
                .shrink()
                .min_w(0.)
                .gap(4.)
                .child(name)
                .children(hint.map(|hint| {
                    text(hint)
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .w_full()
                        .wrap()
                })),
        )
        .children(trailing)
}

fn dot(color: Color) -> El {
    el().size(8., 8.).radius(4.).fill(color)
}

fn status_text(value: String, t: &Theme) -> El {
    text(value).font(type_scale::sm()).color(t.foreground_muted)
}

fn avatar(state: &State, account: &AccountView) -> El {
    accounts::avatar(
        state,
        state.settings_target_server_id().unwrap_or_default(),
        (&account.id, &account.label),
        account.avatar_revision.as_deref(),
        LEADING,
    )
}

fn role_name(owner: bool, lang: Lang) -> &'static str {
    tr(
        lang,
        if owner {
            "オーナー"
        } else {
            "コラボレーター"
        },
    )
}

pub(super) fn accounts_page(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) -> El {
    let lang = state.settings.lang();
    let devices = &state.remote_settings.devices;
    let page = page("settings-devices", tr(lang, "デバイス"), None, t);
    let Some(access) = &devices.access.snapshot else {
        let row = match &devices.access.error {
            Some(error) => setting_row(
                tr(lang, "アクセスを読み込めませんでした"),
                Some(error.clone()),
                Some(button(
                    "devices-refresh".into(),
                    tr(lang, "更新"),
                    state.settings_online(),
                    t,
                    State::fetch_host_devices,
                )),
                t,
            ),
            None => setting_row(tr(lang, "アクセスを読み込み中..."), None, None, t),
        };
        return page.child(
            section("devices-access", tr(lang, "アクセス制御"), t).child(card(
                "devices-access-card",
                vec![row],
                t,
            )),
        );
    };
    let clients = devices.clients_known.then_some(devices.clients.as_slice());
    let screen = access_screen(access, clients, state.access_now_ms());
    if let Some(confirm) = &devices.access.confirm {
        confirm_dialog(state, confirm, t, kit, layer);
    }
    if let Some(form) = &devices.access.invite {
        invite_dialog(state, form, t, kit, layer);
    }
    if let Some(form) = &devices.access.profile {
        profile_dialog(state, form, t, kit, layer);
    }
    let connectivity = access
        .may(DaemonPermission::DaemonManage)
        .then(|| section("devices-ways", tr(lang, "接続方法"), t).child(ways_to_connect(state, t)));
    let yours = screen.yours.as_ref().map(|account| {
        section("devices-your-account", tr(lang, "あなたのアカウント"), t).child(card(
            "devices-your-account-card",
            account_rows(state, account, true, t),
            t,
        ))
    });
    if !screen.manages {
        return page.children(yours).children(connectivity);
    }
    let pair = tr(lang, "ペアリングまたは招待");
    let shared: Vec<_> = screen
        .shared
        .iter()
        .flat_map(|account| account_rows(state, account, false, t))
        .chain(
            screen
                .invitations
                .iter()
                .map(|invitation| invitation_row(state, invitation, t)),
        )
        .collect();
    let sessions = |list: &[DaemonSessionSummary]| {
        list.iter()
            .map(|session| client_row(session, lang, state.access_now_ms(), t))
            .collect::<Vec<_>>()
    };
    let others = match &screen.others {
        Some(others) if others.is_empty() => None,
        Some(others) => Some((tr(lang, "その他の接続"), sessions(others))),
        None => Some((tr(lang, "デバイス"), sessions(&devices.clients)))
            .filter(|(_, rows)| !rows.is_empty()),
    };
    let clients_error = devices.clients_error.as_ref().map(|error| {
        card(
            "devices-clients-card",
            vec![message_row(
                "devices-clients-error".into(),
                error.clone(),
                t.status_danger,
                true,
            )],
            t,
        )
        .mb(24.)
    });
    page.child(row().w_full().mb(24.).child(action_button(
        "devices-pair-button",
        format!("+ {pair}"),
        pair,
        state.settings_online(),
        t.surface3,
        t.foreground,
        |s, _| s.open_invite(None),
    )))
    .child(
        section("devices-access", tr(lang, "アクセス制御"), t).child(card(
            "devices-access-card",
            access_rows(state, &screen, t, kit),
            t,
        )),
    )
    .children(yours)
    .children((!shared.is_empty()).then(|| {
        section("devices-shared", tr(lang, "共有アクセス"), t).child(card(
            "devices-shared-access-card",
            shared,
            t,
        ))
    }))
    .children(others.map(|(title, rows)| {
        section("devices-clients", title, t).child(card("devices-clients-card", rows, t))
    }))
    .children(clients_error)
    .children(connectivity)
}

fn access_rows(state: &State, screen: &AccessScreen, t: &Theme, kit: &Kit) -> Vec<El> {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let managed = settings.password_managed_by_env;
    let password = settings.password_configured;
    let enabled = state.settings_online() && !settings.devices.access.saving;
    let mut rows = password
        .map(|configured| password_rows(state, configured, screen.protected, t, kit))
        .unwrap_or_default();
    let label = tr(lang, "アクセス制御を有効にする");
    let hint = if managed {
        "PASEO_PASSWORD で管理されています"
    } else if password == Some(true) {
        "招待されたアカウントとパスワードを知っている人が接続できます"
    } else {
        "招待されたアカウントだけが接続できます"
    };
    let protected = screen.protected;
    rows.push(
        setting_row(
            label,
            Some(tr(lang, hint).to_owned()),
            Some(switch(
                "devices-access-control",
                label,
                protected,
                managed || !enabled,
                t,
                move |s| {
                    s.confirm_access(if protected {
                        AccessConfirm::Open
                    } else {
                        AccessConfirm::Protect
                    })
                },
            )),
            t,
        )
        .key("devices-access-control-row"),
    );
    if !protected && !screen.relay_requires_auth {
        rows.push(
            setting_row(
                tr(lang, "古いリレーリンクは今も招待なしで接続できます。"),
                None,
                Some(button(
                    "devices-relay-upgrade".into(),
                    tr(lang, "リレー経由は招待を必須にする"),
                    enabled,
                    t,
                    |s| s.confirm_access(AccessConfirm::RequireRelayInvites),
                )),
                t,
            )
            .key("devices-relay-upgrade-row"),
        );
    }
    rows
}

fn revoke_button(state: &State, label: &str, change: AccessChange, name: &str, t: &Theme) -> El {
    let (kind, id) = match &change {
        AccessChange::RevokeAccount(id) => ("account", id),
        AccessChange::RevokeCredential(id) => ("device", id),
        AccessChange::RevokeInvitation(id) => ("invitation", id),
        _ => unreachable!("not a revocation"),
    };
    let key = format!("devices-revoke-{kind}-{id}");
    let name = name.to_owned();
    action_button(
        key,
        label,
        format!("{label}: {name}"),
        state.settings_online(),
        t.surface3,
        t.foreground,
        move |s, _| {
            s.confirm_access(AccessConfirm::Revoke {
                change: change.clone(),
                name: name.clone(),
            })
        },
    )
}

/// Where a row says `text`: at its end, or under the name in a narrow window, as a hint.
fn beside_or_below(text: String, t: &Theme) -> (Option<String>, Option<El>) {
    if crate::view::is_compact(State::sidebar_window_width()) {
        (Some(text), None)
    } else {
        (None, Some(status_text(text, t)))
    }
}

fn account_rows(state: &State, account: &AccountView, yours: bool, t: &Theme) -> Vec<El> {
    let lang = state.settings.lang();
    let access = &state.remote_settings.devices.access;
    let id = &account.id;
    // Your own account starts open.
    let expanded = yours != access.toggled.contains(id);
    let count = match account.devices.len() {
        0 => tr(lang, "デバイスなし").to_owned(),
        1 => tr(lang, "1 台のデバイス").to_owned(),
        count => trf(lang, "{0} 台のデバイス", &[&count.to_string()]),
    };
    let online = account.devices.iter().any(|own| own.online == Some(true));
    let summary = if online {
        format!("{count} · {}", tr(lang, "オンライン"))
    } else {
        count
    };
    let chevron = if expanded {
        &crate::icons::CHEVRON_DOWN
    } else {
        &crate::icons::CHEVRON_RIGHT
    };
    let toggled = id.clone();
    let edit = yours.then(|| {
        button(
            "devices-edit-profile".into(),
            tr(lang, "編集"),
            state.settings_online(),
            t,
            State::edit_profile,
        )
    });
    let (hint, summary) = beside_or_below(summary, t);
    let mut rows = vec![
        entry_row(
            avatar(state, account),
            &account.label,
            Some(role_name(account.owner, lang)),
            hint,
            edit.into_iter()
                .chain(summary)
                .chain([icon(chevron, 16.).color(t.foreground_muted)]),
            t,
        )
        .key(format!("devices-account-{id}"))
        .role("button")
        .label(account.label.clone())
        .focusable(true)
        .hover_fill(t.interaction_highlight)
        .on_press(move |s: &mut State| {
            let toggled_accounts = &mut s.remote_settings.devices.access.toggled;
            if !toggled_accounts.remove(&toggled) {
                toggled_accounts.insert(toggled.clone());
            }
        }),
    ];
    if !expanded {
        return rows;
    }
    rows.extend(
        account
            .devices
            .iter()
            .map(|device| device_row(state, device, t)),
    );
    if account.devices.is_empty() {
        rows.push(setting_row(tr(lang, "デバイスなし"), None, None, t));
    }
    if account.can_add_device || account.can_revoke {
        let target = InviteTarget {
            id: id.clone(),
            label: account.label.clone(),
            owner: account.owner,
        };
        let add = tr(lang, "デバイスを追加");
        rows.push(
            row()
                .key(format!("devices-account-actions-{id}"))
                .w_full()
                .padding(16.)
                .gap(12.)
                .child(spacer())
                .children(account.can_add_device.then(|| {
                    action_button(
                        format!("devices-add-device-{id}"),
                        format!("+ {add}"),
                        format!("{add}: {}", account.label),
                        state.settings_online(),
                        t.surface3,
                        t.foreground,
                        move |s, _| s.open_invite(Some(target.clone())),
                    )
                }))
                .children(account.can_revoke.then(|| {
                    revoke_button(
                        state,
                        tr(lang, "アクセスを取り消す"),
                        AccessChange::RevokeAccount(id.clone()),
                        &account.label,
                        t,
                    )
                })),
        );
    }
    rows
}

fn device_row(state: &State, device: &DeviceView, t: &Theme) -> El {
    let lang = state.settings.lang();
    let status = if device.this_device {
        Some(tr(lang, "このデバイス").to_owned())
    } else if device.online == Some(true) {
        Some(tr(lang, "オンライン").to_owned())
    } else {
        ago(&device.last_used_at, state.access_now_ms(), lang)
    };
    let leading = match device.online {
        Some(true) => dot(t.status_dot_success),
        Some(false) => dot(t.foreground_muted),
        None => el(),
    };
    let revoke = device.can_revoke.then(|| {
        revoke_button(
            state,
            tr(lang, "取り消す"),
            AccessChange::RevokeCredential(device.id.clone()),
            &device.label,
            t,
        )
    });
    let (hint, status) = status.map_or((None, None), |status| beside_or_below(status, t));
    entry_row(
        leading,
        &device.label,
        None,
        hint,
        status.into_iter().chain(revoke),
        t,
    )
    .key(format!("devices-device-{}", device.id))
}

fn invitation_row(state: &State, invitation: &InvitationView, t: &Theme) -> El {
    let lang = state.settings.lang();
    let name = invitation
        .label
        .as_deref()
        .unwrap_or_else(|| tr(lang, "招待したアカウント"));
    let expiry = expiry_text(
        invitation.expires_in_ms,
        [
            "招待は {0} 分後に期限切れ",
            "招待は {0} 時間後に期限切れ",
            "招待は {0} 日後に期限切れ",
        ],
        lang,
    );
    let revoke = invitation.can_revoke.then(|| {
        revoke_button(
            state,
            tr(lang, "取り消す"),
            AccessChange::RevokeInvitation(invitation.id.clone()),
            name,
            t,
        )
    });
    entry_row(
        icon(&crate::icons::EXTERNAL_LINK, 16.).color(t.foreground_muted),
        name,
        Some(role_name(invitation.owner, lang)),
        Some(expiry),
        revoke,
        t,
    )
    .key(format!("devices-invitation-{}", invitation.id))
}

fn confirm_dialog(
    state: &State,
    confirm: &AccessConfirm,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let devices = &settings.devices;
    let access = &devices.access;
    let password = settings.password_configured == Some(true);
    let latched = access
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.policy.relay_requires_auth);
    let mut needs_current = false;
    let mut destructive = true;
    let mut body: Vec<El> = Vec::new();
    let intro = |message: String| note("devices-access-message", &message, t.foreground_muted);
    let (title, action) = match confirm {
        AccessConfirm::Protect | AccessConfirm::RequireRelayInvites => {
            destructive = false;
            let relay_only = *confirm == AccessConfirm::RequireRelayInvites;
            let (title, message, action) = if relay_only {
                (
                    "リレー経由は招待を必須にする",
                    "リレー経由の接続には招待が必要になります。LAN と Tailscale の接続は開放のままです。この操作は元に戻せません。",
                    "招待を必須にする",
                )
            } else {
                (
                    "アクセス制御を有効にする",
                    "招待されたアカウントだけが接続できます。ほかのユーザーは招待があれば再接続できます。",
                    "アクセス制御を有効にする",
                )
            };
            body.push(intro(tr(lang, message).to_owned()));
            if !relay_only && !latched {
                body.push(note(
                    "devices-access-relay-latch",
                    tr(lang, "後でアクセス制御を無効にしても、リレー経由の接続には引き続き招待が必要です。"),
                    t.status_warning,
                ));
            }
            body.extend(impact_rows(state, relay_only, t));
            (tr(lang, title).to_owned(), tr(lang, action))
        }
        AccessConfirm::Open => {
            let mut message = tr(
                lang,
                if password {
                    "ネットワーク上の誰でも招待なしで接続できるようになり、ホストのパスワードは削除されます。"
                } else {
                    "ネットワーク上の誰でも招待なしで接続できるようになります。"
                },
            )
            .to_owned();
            if latched {
                message.push_str(sentence_gap(lang));
                message.push_str(tr(lang, "リレー経由の接続には引き続き招待が必要です。"));
            }
            body.push(intro(message));
            needs_current = password && !super::devices::local_credential(state);
            if needs_current {
                let label = tr(lang, "現在のパスワード");
                body.push(
                    TextInput::new(&access.current_password)
                        .secure()
                        .label(label)
                        .placeholder(label)
                        .width(None)
                        .text_style(type_scale::base())
                        .on_edit(|s: &mut State| {
                            &mut s.remote_settings.devices.access.current_password
                        })
                        .on_submit(|s: &mut State, _| s.change_access(true))
                        .build(kit)
                        .key("devices-access-current-password")
                        .w_full(),
                );
            }
            (
                tr(lang, "アクセス制御を無効にしますか？").to_owned(),
                tr(lang, "無効にする"),
            )
        }
        AccessConfirm::Revoke { change, name } => {
            let (title, message, action) = match change {
                AccessChange::RevokeAccount(_) => (
                    "{0} のアクセスを取り消しますか？",
                    "このアカウントのすべてのデバイスが切断され、アクセスが失われます。",
                    "アクセスを取り消す",
                ),
                AccessChange::RevokeCredential(_) => (
                    "{0} を取り消しますか？",
                    "このデバイスは切断され、アクセスが失われます。",
                    "取り消す",
                ),
                _ => (
                    "{0} の招待を取り消しますか？",
                    "招待リンクは使えなくなります。",
                    "取り消す",
                ),
            };
            let mut message = tr(lang, message).to_owned();
            if password && !matches!(change, AccessChange::RevokeInvitation(_)) {
                message.push_str(sentence_gap(lang));
                message.push_str(tr(
                    lang,
                    "ホストのパスワードを知っている人は引き続き接続できます。",
                ));
            }
            body.push(intro(message));
            (trf(lang, title, &[name]), tr(lang, action))
        }
    };
    body.extend(
        access
            .change_error
            .as_ref()
            .map(|error| note("devices-access-error", error, t.status_danger).role("alert")),
    );
    let (fill, ink) = if destructive {
        (t.destructive, Color::WHITE)
    } else {
        (t.accent, t.accent_foreground)
    };
    let cancel = tr(lang, "キャンセル");
    let footer = row()
        .gap(8.)
        .child(button(
            "devices-access-cancel".into(),
            cancel,
            !access.saving,
            t,
            State::cancel_access,
        ))
        .child(action_button(
            "devices-access-confirm",
            if access.saving {
                tr(lang, "更新中...")
            } else {
                action
            },
            action,
            state.settings_online() && !access.saving,
            fill,
            ink,
            move |s, _| s.change_access(needs_current),
        ));
    Dialog::new("devices-access-dialog", title)
        .open(true)
        .width(460.)
        .fit()
        .child(col().w_full().padding(20.).gap(12.).children(body))
        .footer(footer)
        .on_close(State::cancel_access)
        .build(kit, layer);
}

/// English separates sentences.
fn sentence_gap(lang: Lang) -> &'static str {
    match lang {
        Lang::En => " ",
        Lang::Ja => "",
    }
}

/// Who keeps the connection, and who is cut off.
fn impact_rows(state: &State, relay_only: bool, t: &Theme) -> Vec<El> {
    let lang = state.settings.lang();
    let devices = &state.remote_settings.devices;
    if !devices.clients_known {
        let message = if devices.clients_error.is_some() {
            "接続中の端末を確認できませんでした。一部の接続が切断される可能性があります。"
        } else {
            "接続中の端末を確認しています..."
        };
        return vec![note(
            "devices-access-impact-pending",
            tr(lang, message),
            t.foreground_muted,
        )];
    }
    let titles = [
        ("devices-access-stays", "接続を維持"),
        ("devices-access-ends", "切断される"),
    ];
    titles
        .into_iter()
        .zip(access_impact(&devices.clients, relay_only))
        .filter(|(_, sessions)| !sessions.is_empty())
        .map(|((key, title), sessions)| {
            let rows = sessions
                .into_iter()
                .map(|session| client_row(session, lang, state.access_now_ms(), t))
                .collect();
            col()
                .w_full()
                .gap(8.)
                .child(status_text(tr(lang, title).to_owned(), t))
                .child(card(key, rows, t))
        })
        .collect()
}

fn field(label: &str, control: El, t: &Theme) -> El {
    col()
        .w_full()
        .gap(8.)
        .child(status_text(label.to_owned(), t))
        .child(control)
}

fn way_name(way: InviteConnection, lang: Lang) -> &'static str {
    match way {
        InviteConnection::Relay => tr(lang, "リレー"),
        InviteConnection::Direct => tr(lang, "直接"),
        InviteConnection::Tailscale => "Tailscale",
    }
}

fn edit_invite(state: &mut State, edit: impl FnOnce(&mut InviteForm)) {
    if let Some(form) = &mut state.remote_settings.devices.access.invite
        && form.creating.is_none()
    {
        edit(form);
        form.error = None;
    }
}

fn close_invite(state: &mut State) {
    let access = &mut state.remote_settings.devices.access;
    if access
        .invite
        .as_ref()
        .is_some_and(|form| form.creating.is_none())
    {
        access.invite = None;
    }
}

fn invite_dialog(state: &State, form: &InviteForm, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let busy = form.creating.is_some();
    let named = |template: &'static str, name: &str| trf(lang, template, &[name]);
    let title = match (&form.share, form.recipient(), &form.target) {
        (Some(_), Some(name), _) => named("{0}を招待", name),
        (Some(_), None, _) => tr(lang, "デバイスをペアリング").to_owned(),
        (None, _, Some(target)) => named("{0}のデバイスを追加", &target.label),
        (None, _, None) => tr(lang, "ペアリングまたは招待").to_owned(),
    };
    let (body, footer) = match &form.share {
        Some(_) => (
            share_step(state, form, t),
            row().child(button(
                "invite-done".into(),
                tr(lang, "閉じる"),
                true,
                t,
                close_invite,
            )),
        ),
        None => {
            let ways = state.remote_settings.devices.invite_ways();
            let way = form.connection(&ways);
            let ready = state.remote_settings.devices.invite_ready()
                && way.is_some_and(|way| ways.contains(&(way, true)));
            let create = tr(lang, "招待を作成");
            (
                form_step(state, form, &ways, t, kit),
                row()
                    .gap(8.)
                    .child(button(
                        "invite-cancel".into(),
                        tr(lang, "キャンセル"),
                        !busy,
                        t,
                        close_invite,
                    ))
                    .child(action_button(
                        "invite-create",
                        if busy {
                            tr(lang, "作成中...")
                        } else {
                            create
                        },
                        create,
                        ready && !busy && state.settings_online(),
                        t.accent,
                        t.accent_foreground,
                        |s, _| s.submit_invite(),
                    )),
            )
        }
    };
    Dialog::new("invite-dialog", title)
        .open(true)
        .width(480.)
        .fit()
        .child(col().w_full().padding(20.).gap(16.).children(body))
        .footer(footer)
        .on_close(close_invite)
        .build(kit, layer);
}

fn form_step(
    state: &State,
    form: &InviteForm,
    ways: &[(InviteConnection, bool)],
    t: &Theme,
    kit: &Kit,
) -> Vec<El> {
    let lang = state.settings.lang();
    let settings = &state.remote_settings;
    let mut body = Vec::new();
    if form.target.is_none() {
        body.push(
            SegmentedControl::new(
                &[tr(lang, "自分のデバイス"), tr(lang, "他の人")],
                Some(usize::from(form.for_other)),
            )
            .fit()
            .label(tr(lang, "ペアリングまたは招待"))
            .on_pick(|s: &mut State, i, _| edit_invite(s, |form| form.for_other = i == 1))
            .build(kit)
            .key("invite-audience"),
        );
    }
    if form.target.is_none() && form.for_other {
        let label = tr(lang, "名前");
        let name = TextInput::new(&form.name)
            .label(label)
            .width(None)
            .text_style(type_scale::base())
            .invalid(form.name_error.is_some())
            .read_only(form.creating.is_some())
            .on_edit(|s: &mut State| {
                let access = &mut s.remote_settings.devices.access;
                let form = access.invite.get_or_insert_default();
                form.name_error = None;
                &mut form.name
            })
            .on_submit(|s: &mut State, _| s.submit_invite())
            .build(kit)
            .key("invite-name")
            .w_full();
        body.push(
            field(label, name, t).children(
                form.name_error
                    .as_ref()
                    .map(|error| note("invite-name-error", error, t.status_danger).role("alert")),
            ),
        );
        let label = tr(lang, "ロール");
        let role = SegmentedControl::new(
            &[role_name(false, lang), role_name(true, lang)],
            Some(usize::from(form.owner)),
        )
        .fit()
        .label(label)
        .on_pick(|s: &mut State, i, _| edit_invite(s, |form| form.owner = i == 1))
        .build(kit)
        .key("invite-role");
        body.push(field(label, role, t).child(status_text(
            tr(lang, "オーナーは人を招待してアクセスを管理できます").to_owned(),
            t,
        )));
    }
    let way = form.connection(ways);
    if !settings.devices.invite_ready() {
        let message = match &settings.devices.access.error {
            Some(error) => note("invite-access-error", error, t.status_danger),
            None => note(
                "invite-loading",
                tr(lang, "読み込み中…"),
                t.foreground_muted,
            ),
        };
        body.push(message);
        return body;
    }
    if ways.is_empty() {
        body.push(note(
            "invite-no-address",
            tr(lang, "このホストには共有できるアドレスがありません"),
            t.status_warning,
        ));
    } else if ways.len() > 1 || way.is_none() {
        let label = tr(lang, "接続");
        let names: Vec<_> = ways.iter().map(|(way, _)| way_name(*way, lang)).collect();
        let choices: Vec<_> = ways.iter().map(|(way, _)| *way).collect();
        let selected = choices.iter().position(|own| Some(*own) == way);
        let control = SegmentedControl::new(&names, selected)
            .fit()
            .label(label)
            .on_pick(move |s: &mut State, i, _| {
                edit_invite(s, |form| {
                    form.choice = choices.get(i).copied();
                    form.shown = form.choice;
                })
            })
            .build(kit)
            .key("invite-connection");
        body.extend(form.lost(ways).map(|lost| {
            let message = trf(
                lang,
                "{0}は利用できなくなりました。別の接続を選んでください。",
                &[way_name(lost, lang)],
            );
            note("invite-connection-lost", &message, t.status_warning)
        }));
        body.push(field(label, control, t));
    }
    if settings
        .devices
        .invite_is_moot(way, settings.password_configured == Some(true))
    {
        body.push(note(
            "invite-open-route",
            tr(
                lang,
                "アクセス制御がオフです。アクセス制御を有効にするまで、このアドレスを知っている人は誰でもオーナーとして接続できます。",
            ),
            t.status_warning,
        ));
    }
    if way.is_some_and(|way| ways.contains(&(way, false))) {
        let enable = tr(lang, "リレーを有効にする");
        body.push(
            row()
                .w_full()
                .gap(12.)
                .center_y()
                .child(
                    note(
                        "invite-relay-off",
                        settings
                            .daemon_config_error
                            .as_deref()
                            .unwrap_or_else(|| tr(lang, "このホストではリレーがオフです")),
                        t.foreground_muted,
                    )
                    .grow(1.)
                    .shrink()
                    .min_w(0.),
                )
                .child(button(
                    "invite-enable-relay".into(),
                    enable,
                    state.settings_online() && !settings.daemon_config_saving,
                    t,
                    |s| s.set_host_daemon_config(json!({"relay":{"enabled":true}})),
                )),
        );
    }
    body.extend(
        form.error
            .as_ref()
            .map(|error| note("invite-error", error, t.status_danger).role("alert")),
    );
    body
}

/// Upstream `EditAccountSheet`: the name and the image, decided together and saved once.
fn profile_dialog(state: &State, form: &ProfileForm, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let lang = state.settings.lang();
    let error = |field: ProfileField| {
        form.error
            .as_ref()
            .filter(|(own, _)| *own == field)
            .map(|(_, error)| note("profile-error", error, t.status_danger).role("alert"))
    };
    let label = tr(lang, "名前");
    let name = TextInput::new(&form.name)
        .label(label)
        .width(None)
        .text_style(type_scale::base())
        .read_only(form.saving)
        .on_edit(|s: &mut State| {
            let access = &mut s.remote_settings.devices.access;
            let form = access.profile.get_or_insert_default();
            form.error = None;
            &mut form.name
        })
        .on_submit(|s: &mut State, _| s.save_profile())
        .build(kit)
        .key("profile-name")
        .w_full();
    let mark = match form.preview() {
        Some(image) => accounts::mark(&form.account_id, form.label(), image, AVATAR_POINTS),
        None => accounts::avatar(
            state,
            state.settings_target_server_id().unwrap_or_default(),
            (&form.account_id, form.label()),
            form.revision.as_deref(),
            AVATAR_POINTS,
        ),
    };
    let idle = !form.saving && !form.picking();
    let mut image = row().w_full().gap(8.).center_y().child(mark);
    #[cfg(target_os = "macos")]
    image.push_child(button(
        "profile-choose-image".into(),
        tr(lang, "画像を選択"),
        idle,
        t,
        State::pick_profile_image,
    ));
    if form.has_image() {
        image.push_child(button(
            "profile-use-initials".into(),
            tr(lang, "イニシャルを使用"),
            idle,
            t,
            State::use_profile_initials,
        ));
    }
    let save = tr(lang, "変更を保存");
    let footer = row()
        .gap(8.)
        .child(button(
            "profile-cancel".into(),
            tr(lang, "キャンセル"),
            !form.saving,
            t,
            State::close_profile,
        ))
        .child(action_button(
            "profile-save",
            if form.saving {
                tr(lang, "保存中...")
            } else {
                save
            },
            save,
            form.can_save() && !form.picking() && state.settings_online(),
            t.accent,
            t.accent_foreground,
            |s, _| s.save_profile(),
        ));
    let body = [
        field(label, name, t).children(error(ProfileField::Name)),
        field(tr(lang, "アバター"), image, t).children(error(ProfileField::Avatar)),
    ];
    Dialog::new("profile-dialog", tr(lang, "プロフィールを編集"))
        .open(true)
        .width(440.)
        .fit()
        .child(col().w_full().padding(20.).gap(16.).children(body))
        .footer(footer)
        .on_close(State::close_profile)
        .build(kit, layer);
}

fn share_step(state: &State, form: &InviteForm, t: &Theme) -> Vec<El> {
    let lang = state.settings.lang();
    let Some(share) = &form.share else {
        return Vec::new();
    };
    let remaining = share.expires_at_ms - state.access_now_ms();
    if remaining <= 0 {
        return vec![
            note(
                "invite-expired",
                tr(lang, "招待の有効期限が切れました"),
                t.status_warning,
            ),
            row().child(button(
                "invite-create-new".into(),
                tr(lang, "新しい招待を作成"),
                true,
                t,
                |s| edit_invite(s, |form| form.share = None),
            )),
        ];
    }
    let hint = match (share.opens, form.recipient()) {
        (true, None) => tr(lang, "Paseoでスキャンするか、リンクを開いてください").to_owned(),
        (true, Some(name)) => trf(
            lang,
            "{0}はPaseoでスキャンするか、リンクを開けます",
            &[name],
        ),
        (false, None) => tr(
            lang,
            "Paseoでスキャンするか、リンクを「ホストを追加」に貼り付けてください",
        )
        .to_owned(),
        (false, Some(name)) => trf(
            lang,
            "{0}はPaseoでスキャンするか、リンクを「ホストを追加」に貼り付けられます",
            &[name],
        ),
    };
    let expiry = expiry_text(
        remaining,
        [
            "1回限り · {0}分後に期限切れ",
            "1回限り · {0}時間後に期限切れ",
            "1回限り · {0}日後に期限切れ",
        ],
        lang,
    );
    vec![
        note("invite-hint", &hint, t.foreground_muted),
        row()
            .w_full()
            .center()
            .child(qr_tile(state, Some(&share.link), t)),
        copy_row("invite-link", &share.link, lang, t),
        note("invite-expiry", &expiry, t.foreground_muted),
    ]
}
