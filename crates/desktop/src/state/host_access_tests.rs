use super::*;
use crate::bridge::BridgeCommand;
use crate::state::{DevicePart, HostReach, Page, ServerInfoView, SettingsSection};
use serde_json::{Value, json};
use std::sync::mpsc;

const NOW: i64 = 1_797_336_000_000; // 2026-12-15T12:00:00Z

fn credential(id: &str, account: &str, used: &str) -> Value {
    json!({"id":id,"accountId":account,"alg":"ed25519","publicKeyB64":format!("key-{id}"),
        "label":id,"clientType":"browser","createdAt":used,"lastUsedAt":used,"revokedAt":null})
}

fn account(id: &str, permissions: &[&str], credentials: Vec<Value>) -> Value {
    json!({"id":id,"service":false,"label":format!("Name of {id}"),"avatarRevision":null,
        "permissions":permissions,"credentials":credentials})
}

fn session(id: &str, credential: Option<&str>, auth: &str) -> DaemonSessionSummary {
    serde_json::from_value(json!({
        "sessionId":id,"principalId":"owner","isCurrentSession":id == "me","name":id,
        "platform":null,"clientType":"browser","appVersion":null,"transport":"direct",
        "permissions":[],"connectedAt":"2026-12-15T11:00:00Z","socketCount":1,
        "credentialId":credential,"authMethod":auth
    }))
    .unwrap()
}

fn all() -> Vec<DaemonPermission> {
    DaemonPermission::ALL.to_vec()
}

fn snapshot(mode: &str) -> AccessSnapshot {
    let used = |hour: u8| format!("2026-12-15T{hour:02}:00:00Z");
    let owner = vec![
        credential("old", "owner", &used(1)),
        credential("mine", "owner", &used(2)),
        credential("tablet", "owner", &used(3)),
    ];
    let member = vec![credential("phone", "acc_1", &used(4))];
    let invitation = |id: &str, expires: &str, account: Value, permissions: Value| {
        json!({"id":id,"targetKind":"new_account","targetAccountId":account,"targetLabel":null,
            "targetPermissions":permissions,"expiresAt":expires,"createdByAccountId":"owner",
            "createdAt":used(11)})
    };
    AccessSnapshot {
        permissions: Some(all()),
        policy: serde_json::from_value(
            json!({"mode":mode,"relayRequiresAuth":mode == "protected","updatedAt":used(0)}),
        )
        .unwrap(),
        current_account: serde_json::from_value(json!({"id":"owner","service":false,
            "label":"Me","avatarRevision":null,"permissions":all()}))
        .unwrap(),
        accounts: serde_json::from_value(json!([
            account("owner", &["access.manage"], owner),
            account("acc_1", &["daemon.read"], member),
            {"id":"bot","service":true,"label":"Bot","avatarRevision":null},
        ]))
        .unwrap(),
        invitations: serde_json::from_value(json!([
            invitation(
                "inv_late",
                "2026-12-15T13:30:00Z",
                json!("acc_1"),
                Value::Null
            ),
            invitation("inv_gone", "2026-12-15T11:59:59Z", Value::Null, json!([])),
            invitation(
                "inv_soon",
                "2026-12-15T12:05:00Z",
                Value::Null,
                json!(["access.manage"])
            ),
        ]))
        .unwrap(),
        device_key: Some("key-mine".into()),
    }
}

fn ids<'a>(items: impl IntoIterator<Item = &'a String>) -> Vec<&'a str> {
    items.into_iter().map(String::as_str).collect()
}

#[test]
fn owners_see_accounts_devices_and_invitations() {
    let clients = [
        session("me", None, "local_credential"),
        session("a", Some("old"), "device_key"),
        session("b", None, "password"),
    ];
    let screen = access_screen(&snapshot("protected"), Some(&clients), NOW);
    let yours = screen.yours.as_ref().unwrap();
    assert_eq!(yours.label, "Name of owner");
    assert!(yours.owner && !yours.can_add_device && !yours.can_revoke);
    // This device, then the ones online, then the ones used last.
    assert_eq!(
        ids(yours.devices.iter().map(|own| &own.id)),
        ["mine", "old", "tablet"]
    );
    let states: Vec<_> = yours
        .devices
        .iter()
        .map(|own| (own.this_device, own.online, own.can_revoke))
        .collect();
    assert_eq!(
        states,
        [
            (true, Some(true), false),
            (false, Some(true), true),
            (false, Some(false), true)
        ]
    );
    assert_eq!(ids(screen.shared.iter().map(|own| &own.id)), ["acc_1"]);
    assert!(!screen.shared[0].owner && screen.shared[0].can_add_device);
    assert!(screen.shared[0].can_revoke);
    let invited: Vec<_> = screen
        .invitations
        .iter()
        .map(|own| (own.id.as_str(), own.label.as_deref(), own.owner))
        .collect();
    assert_eq!(
        invited,
        [
            ("inv_soon", None, true),
            ("inv_late", Some("Name of acc_1"), false)
        ]
    );
    let others = screen.others.unwrap();
    assert_eq!(ids(others.iter().map(|own| &own.session_id)), ["me", "b"]);

    // Nobody is offline before the sessions are known.
    let screen = access_screen(&snapshot("protected"), None, NOW);
    assert_eq!(screen.yours.unwrap().devices[1].online, None);
}

#[test]
fn others_cannot_touch_the_owner_or_grant_more_than_they_hold() {
    let mut access = snapshot("protected");
    let held = vec![DaemonPermission::DaemonRead, DaemonPermission::AccessManage];
    access.permissions = Some(held.clone());
    access.current_account.id = "acc_1".into();
    access.current_account.permissions = held;
    let screen = access_screen(&access, Some(&[]), NOW);
    let owner = &screen.shared[0];
    assert_eq!(owner.id, "owner");
    assert!(!owner.can_add_device && !owner.can_revoke);
    assert!(owner.devices.iter().all(|own| !own.can_revoke));

    access.accounts[0].id = "acc_2".into();
    access.accounts[0].permissions = Some(vec![DaemonPermission::DaemonManage]);
    let screen = access_screen(&access, Some(&[]), NOW);
    assert!(!screen.shared[0].can_add_device && screen.shared[0].can_revoke);

    access.permissions = Some(vec![DaemonPermission::DaemonRead]);
    let screen = access_screen(&access, None, NOW);
    assert!(!screen.manages && screen.shared.is_empty() && screen.others.is_none());
    assert_eq!(screen.yours.unwrap().id, "acc_1");
}

#[test]
fn an_open_host_shows_an_account_only_when_it_has_devices() {
    let mut access = snapshot("open");
    let screen = access_screen(&access, Some(&[]), NOW);
    assert!(screen.yours.is_some() && screen.others.is_some());
    for account in &mut access.accounts {
        account.credentials = None;
    }
    let screen = access_screen(&access, Some(&[]), NOW);
    assert!(screen.yours.is_none() && screen.others.is_none());
}

#[test]
fn turning_access_control_on_ends_only_strangers() {
    let clients = [
        session("me", None, "unprotected"),
        session("stranger", None, "unprotected"),
        session("known", None, "password"),
    ];
    let names = |list: &[&DaemonSessionSummary]| {
        list.iter()
            .map(|own| own.session_id.clone())
            .collect::<Vec<_>>()
    };
    let [stays, ends] = access_impact(&clients, false);
    assert_eq!(names(&stays), ["me", "known"]);
    assert_eq!(names(&ends), ["stranger"]);
    assert!(access_impact(&clients, true).iter().all(Vec::is_empty));
}

#[test]
fn remaining_time_reads_in_one_unit() {
    let units = ["{0}分前", "{0}時間前", "{0}日前"];
    let text = |ms| expiry_text(ms, units, Lang::Ja);
    assert_eq!(text(1), "1分前");
    assert_eq!(text(9 * 60_000 + 1), "10分前");
    assert_eq!(text(59 * 60_000 + 30_000), "1時間前");
    assert_eq!(text(23 * 3_600_000), "23時間前");
    assert_eq!(text(49 * 3_600_000), "2日前");
}

fn page(mode: &str) -> (rune::Runtime<State>, mpsc::Receiver<BridgeCommand>) {
    let (tx, rx) = mpsc::channel();
    let mut state = State {
        page: Page::Settings,
        settings_section: SettingsSection::Devices,
        bridge_commands: Some(tx),
        server_info: Some(ServerInfoView {
            server_id: "host".into(),
            features: ["daemonAccounts".into()].into(),
            ..Default::default()
        }),
        ..State::default()
    };
    state.remote_settings.password_configured = Some(false);
    let clients = vec![
        session("me", None, "local_credential"),
        session("stranger", None, "unprotected"),
    ];
    for part in [
        DevicePart::Status(Ok(HostReach {
            tailscale: serde_json::from_value(
                json!({"state":"on","address":"100.90.0.2:6767","ip":"100.90.0.2"}),
            )
            .unwrap(),
            extra_listeners: Vec::new(),
            listen: Some("127.0.0.1:6767, 192.168.1.4:6767".into()),
        })),
        DevicePart::Access(Ok(snapshot(mode))),
        DevicePart::Clients(Ok(clients)),
        DevicePart::Pairing(Ok(None)),
    ] {
        state.apply_device_part("host".into(), part);
    }
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 2400.), rune::Env::new(true, 1.));
    rt.on_key = crate::spec().on_key;
    rt.frame(0.);
    (rt, rx)
}

fn sent(rx: &mpsc::Receiver<BridgeCommand>) -> BridgeCommand {
    rx.try_iter()
        .find(|command| !matches!(command, BridgeCommand::FetchHostDevices { .. }))
        .expect("a command")
}

fn deliver(rt: &mut rune::Runtime<State>, part: DevicePart) {
    rt.update(|state, _| state.apply_device_part("host".into(), part));
    rt.frame(0.);
}

fn shows(rt: &rune::Runtime<State>, needle: &str) -> bool {
    rt.elements().iter().any(|own| {
        !own.exiting
            && own
                .text
                .as_deref()
                .is_some_and(|text| text.contains(needle))
    })
}

#[test]
fn access_control_is_turned_on_after_showing_who_drops() {
    let (mut rt, rx) = page("open");
    rt.click("devices-access-control");
    rt.frame(0.);
    assert!(rt.find("devices-access-stays").is_some());
    assert!(rt.find("devices-access-ends").is_some());
    rt.click("devices-access-confirm");
    assert!(
        sent(&rx)
            == BridgeCommand::ChangeHostAccess {
                server_id: "host".into(),
                change: AccessChange::Protect,
            }
    );
    deliver(&mut rt, DevicePart::AccessChanged(Err("nope".into())));
    assert!(shows(&rt, "nope"));
    rt.click("devices-access-confirm");
    deliver(&mut rt, DevicePart::AccessChanged(Ok(())));
    assert!(rt.state.remote_settings.devices.access.confirm.is_none());
}

#[test]
fn turning_access_control_off_takes_the_password_along() {
    let (mut rt, rx) = page("protected");
    rt.update(|state, _| state.remote_settings.password_configured = Some(true));
    rt.frame(0.);
    rt.click("devices-access-control");
    rt.frame(0.);
    // The local credential stands for the password.
    rt.click("devices-access-confirm");
    let open = |current: Option<&str>| BridgeCommand::ChangeHostAccess {
        server_id: "host".into(),
        change: AccessChange::Open {
            remove_password: true,
            current_password: current.map(str::to_owned),
        },
    };
    assert!(sent(&rx) == open(None));
    deliver(&mut rt, DevicePart::AccessChanged(Ok(())));

    let clients = vec![session("me", None, "password")];
    deliver(&mut rt, DevicePart::Clients(Ok(clients)));
    rt.click("devices-access-control");
    rt.frame(0.);
    rt.click("devices-access-confirm");
    rt.frame(0.);
    assert!(
        rx.try_iter()
            .all(|own| matches!(own, BridgeCommand::FetchHostDevices { .. }))
    );
    assert!(shows(&rt, "現在のパスワードを入力してください。"));
    rt.update(|state, _| {
        state.remote_settings.devices.access.current_password = TextEdit::new("secret");
    });
    rt.frame(0.);
    rt.click("devices-access-confirm");
    assert!(sent(&rx) == open(Some("secret")));
}

#[test]
fn a_device_is_revoked_after_a_confirmation() {
    let (mut rt, rx) = page("protected");
    assert!(rt.find("devices-device-tablet").is_some());
    assert!(rt.find("devices-revoke-device-mine").is_none());
    // The accounts of others start closed.
    assert!(rt.find("devices-device-phone").is_none());
    rt.click("devices-account-acc_1");
    rt.frame(0.);
    rt.click("devices-revoke-device-phone");
    rt.frame(0.);
    assert!(rx.try_iter().next().is_none());
    rt.click("devices-access-confirm");
    let BridgeCommand::ChangeHostAccess { change, .. } = sent(&rx) else {
        panic!("not a change");
    };
    assert!(change == AccessChange::RevokeCredential("phone".into()));
}

fn created(request_id: &str) -> DevicePart {
    DevicePart::Invited {
        request_id: request_id.into(),
        result: Ok(Box::new(
            serde_json::from_value(json!({"requestId":request_id,"token":"paseo_inv_x",
                "invitation":{"id":"inv_1","targetKind":"new_account","targetAccountId":null,
                    "targetLabel":"Aki","targetPermissions":[],"createdByAccountId":"owner",
                    "createdAt":"2030-01-01T00:00:00Z","expiresAt":"2030-01-01T00:10:00Z"}}))
            .unwrap(),
        )),
    }
}

#[test]
fn someone_is_invited_over_the_chosen_connection() {
    let (mut rt, rx) = page("open");
    rt.click("devices-pair-button");
    // The page asks the host again, so the answers of before do not count.
    rt.frame(0.);
    assert!(shows(&rt, "読み込み中…"));
    deliver(&mut rt, DevicePart::Pairing(Ok(None)));
    let edit = |rt: &mut rune::Runtime<State>, change: fn(&mut InviteForm)| {
        rt.update(|state, _| {
            change(
                state
                    .remote_settings
                    .devices
                    .access
                    .invite
                    .as_mut()
                    .unwrap(),
            );
        });
        rt.frame(0.);
    };
    // A device of your own is an owner's anyway.
    assert!(!shows(&rt, "アクセス制御がオフです"));
    edit(&mut rt, |form| form.for_other = true);
    assert!(shows(&rt, "アクセス制御がオフです"));
    rt.click("invite-create");
    rt.frame(0.);
    assert!(shows(&rt, "名前を入力してください"));
    edit(&mut rt, |form| {
        form.name = TextEdit::new(" Aki ");
        form.choice = Some(InviteConnection::Tailscale);
    });
    rt.click("invite-create");
    let BridgeCommand::InviteToHost { request, .. } = sent(&rx) else {
        panic!("not an invitation");
    };
    assert_eq!(request.target_label.as_deref(), Some("Aki"));
    assert_eq!(request.target_permissions, Some(role_permissions(false)));
    assert_eq!(request.target_account_id, None);

    deliver(&mut rt, created("another"));
    assert!(rt.find("invite-link").is_none());
    deliver(&mut rt, created(&request.request_id));
    assert!(shows(&rt, "tcp://100.90.0.2:6767?invite=paseo_inv_x"));
    assert!(shows(&rt, "1回限り · 10分後に期限切れ"));
    rt.update(|state, _| state.sidebar_now_ms += 10 * 60_000);
    rt.frame(0.);
    assert!(rt.find("invite-link").is_none());
    rt.click("invite-create-new");
    rt.frame(0.);
    assert!(rt.find("invite-name").is_some());
}

#[test]
fn a_device_of_an_account_is_invited_over_the_first_connection() {
    let (mut rt, rx) = page("protected");
    rt.click("devices-account-acc_1");
    rt.frame(0.);
    rt.click("devices-add-device-acc_1");
    let offer = json!({"requestId":"r","url":"","relayEnabled":false});
    deliver(
        &mut rt,
        DevicePart::Pairing(Ok(Some(serde_json::from_value(offer).unwrap()))),
    );
    // Relay is offered, but it is off.
    let ways = rt.state.remote_settings.devices.invite_ways();
    assert_eq!(
        ways,
        [
            (InviteConnection::Relay, false),
            (InviteConnection::Direct, true),
            (InviteConnection::Tailscale, true)
        ]
    );
    rt.click("invite-create");
    let BridgeCommand::InviteToHost { request, .. } = sent(&rx) else {
        panic!("not an invitation");
    };
    assert_eq!(request.target_account_id.as_deref(), Some("acc_1"));
    deliver(&mut rt, created(&request.request_id));
    assert!(shows(&rt, "tcp://192.168.1.4:6767?invite=paseo_inv_x"));
}

#[test]
fn a_connection_that_goes_away_is_not_replaced_silently() {
    let (mut rt, _rx) = page("protected");
    rt.click("devices-pair-button");
    deliver(&mut rt, DevicePart::Pairing(Ok(None)));
    assert!(rt.find("invite-connection-lost").is_none());
    deliver(
        &mut rt,
        DevicePart::Status(Ok(HostReach {
            tailscale: serde_json::from_value(
                json!({"state":"on","address":"100.90.0.2:6767","ip":"100.90.0.2"}),
            )
            .unwrap(),
            extra_listeners: Vec::new(),
            listen: Some("127.0.0.1:6767".into()),
        })),
    );
    assert!(shows(
        &rt,
        "直接は利用できなくなりました。別の接続を選んでください。"
    ));
    let form = |rt: &rune::Runtime<State>| {
        let devices = &rt.state.remote_settings.devices;
        let form = devices.access.invite.as_ref().unwrap();
        form.connection(&devices.invite_ways())
    };
    assert_eq!(form(&rt), None);
    rt.update(|state, _| {
        let form = state.remote_settings.devices.access.invite.as_mut();
        form.unwrap().choice = Some(InviteConnection::Tailscale);
    });
    assert_eq!(form(&rt), Some(InviteConnection::Tailscale));
}

#[test]
fn a_profile_is_edited_and_saved_once() {
    use crate::state::{ProfileField, ProfileSaved};
    use paseo_protocol::AccessAvatarSource;
    let (mut rt, rx) = page("protected");
    rt.click("devices-edit-profile");
    rt.frame(0.);
    // Nothing changed yet, and the account has no image to drop.
    rt.click("profile-save");
    assert!(rx.try_iter().next().is_none());
    assert!(rt.find("profile-use-initials").is_none());
    rt.update(|state, _| {
        let form = state.remote_settings.devices.access.profile.as_mut();
        form.unwrap().name = TextEdit::new(" Aki ");
        state.take_profile_image(vec![0; 512 * 1024 + 1]);
    });
    rt.frame(0.);
    assert!(shows(&rt, "画像が大きすぎます"));
    rt.update(|state, _| state.take_profile_image(vec![1, 2, 3]));
    rt.frame(0.);
    assert!(rt.find("profile-use-initials").is_some());
    rt.click("profile-save");
    let upload = || {
        Some(AccessAvatarSource::Upload {
            data: "AQID".into(),
        })
    };
    let save = |label: Option<&str>, avatar| BridgeCommand::SaveHostProfile {
        server_id: "host".into(),
        label: label.map(str::to_owned),
        avatar,
    };
    assert!(sent(&rx) == save(Some("Aki"), upload()));
    // The name stays saved when the host refuses the image.
    deliver(
        &mut rt,
        DevicePart::Profile(ProfileSaved {
            label: Some("Aki".into()),
            result: Err((ProfileField::Avatar, "not an image".into())),
        }),
    );
    assert!(shows(&rt, "not an image"));
    rt.click("profile-save");
    assert!(sent(&rx) == save(None, upload()));
    deliver(
        &mut rt,
        DevicePart::Profile(ProfileSaved {
            label: None,
            result: Ok(()),
        }),
    );
    assert!(rt.state.remote_settings.devices.access.profile.is_none());
}

#[test]
fn the_host_is_watched_while_the_page_is_shown() {
    let (mut rt, rx) = page("protected");
    let tick = |rt: &mut rune::Runtime<State>| {
        rt.update(|state, tx| {
            state.tick_access(tx);
        });
        rx.try_iter().collect::<Vec<_>>()
    };
    rt.update(|state, _| {
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "local".into(),
        };
    });
    let watch = || BridgeCommand::FetchHostDevices {
        server_id: "host".into(),
    };
    assert!(tick(&mut rt) == [watch()]);
    assert!(tick(&mut rt).is_empty());
    deliver(&mut rt, DevicePart::Unwatched);
    assert!(tick(&mut rt) == [watch()]);
    rt.update(|state, _| state.settings_section = SettingsSection::General);
    assert!(tick(&mut rt) == [BridgeCommand::LeaveHostDevices]);
    assert!(tick(&mut rt).is_empty());
}
