use super::*;
use DaemonPermission::{AccessManage, WorkspaceRead, WorkspaceWrite};
use paseo_protocol::{AccessAvatarSource, RequiredNullable};

const NO_PASSWORD: PasswordStatus = PasswordStatus {
    configured: false,
    managed_by_env: false,
};

fn device(name: &str) -> Device {
    Device {
        public_key_b64: name.to_owned(),
        label: name.to_owned(),
        client_type: "desktop".to_owned(),
    }
}

fn protect() -> AccessPolicySetRequest {
    AccessPolicySetRequest {
        request_id: String::new(),
        mode: Some(AccessMode::Protected),
        relay_requires_auth: None,
    }
}

fn open_up() -> AccessPolicySetRequest {
    AccessPolicySetRequest {
        mode: Some(AccessMode::Open),
        ..protect()
    }
}

fn invite(label: &str, permissions: &[DaemonPermission]) -> AccessInvitationCreateRequest {
    AccessInvitationCreateRequest {
        request_id: String::new(),
        target_kind: AccessInvitationTargetKind::NewAccount,
        target_account_id: None,
        target_label: Some(label.to_owned()),
        target_permissions: Some(permissions.to_vec()),
        expires_in_ms: None,
    }
}

fn remote(access: &Access, id: &str, device: Option<Device>) -> Actor {
    Actor {
        account_id: id.to_owned(),
        permissions: access.account(id).unwrap().permissions,
        device,
        local: false,
        relay: false,
    }
}

fn update(
    id: Option<&str>,
    label: Option<&str>,
    permissions: Option<Vec<DaemonPermission>>,
) -> AccessAccountUpdateRequest {
    AccessAccountUpdateRequest {
        request_id: String::new(),
        account_id: id.map(str::to_owned),
        label: label.map(str::to_owned),
        permissions,
        metadata: None,
    }
}

#[test]
fn an_invited_device_signs_in_until_its_account_is_revoked() {
    let home = tempfile::tempdir().unwrap();
    let access = Access::open(home.path(), NO_PASSWORD).unwrap();
    let owner = Actor::owner();
    let (invitation, token, _) = access
        .create_invitation(&owner, invite(" Kim ", &[WorkspaceRead, WorkspaceWrite]))
        .unwrap();
    assert_eq!(
        invitation.target_label,
        RequiredNullable(Some("Kim".into()))
    );
    assert!(access.invited(&token).unwrap().is_some());

    let laptop = device("laptop");
    assert_eq!(access.sign_in("laptop").unwrap(), SignIn::Unknown);
    let (id, changes) = access.redeem(&token, &laptop).unwrap();
    assert_eq!(changes[0], Change::AccountCreated(id.clone()));
    assert_eq!(changes.len(), 2);
    assert_eq!(access.account(&id).unwrap().label, "Kim");
    let error = access.redeem(&token, &device("tablet")).unwrap_err();
    assert_eq!(error.code, "invalid_invite");

    // The next daemon knows the device too.
    drop(access);
    let access = Access::open(home.path(), NO_PASSWORD).unwrap();
    let signed_in = SignIn::Admitted {
        account_id: id.clone(),
    };
    assert_eq!(access.sign_in("laptop").unwrap(), signed_in);
    assert!(access.credential(&id, "laptop").is_some());

    let changes = access.revoke_account(&owner, &id).unwrap();
    assert_eq!(changes, [Change::AccountRevoked(id.clone())]);
    assert!(access.revoke_account(&owner, &id).unwrap().is_empty());
    let SignIn::Revoked(error) = access.sign_in("laptop").unwrap() else {
        panic!("a revoked account signs nobody in");
    };
    assert_eq!(error.code, "account_revoked");
    assert_eq!(access.account(&id), None);
    let error = access.revoke_account(&owner, OWNER).unwrap_err();
    assert_eq!(error.code, "cannot_revoke_owner");
}

#[test]
fn nobody_gets_or_gives_more_than_they_hold() {
    let home = tempfile::tempdir().unwrap();
    let access = Access::open(home.path(), NO_PASSWORD).unwrap();
    let owner = Actor::owner();
    let join = |label: &str, permissions: &[DaemonPermission]| {
        let request = invite(label, permissions);
        let (_, token, _) = access.create_invitation(&owner, request).unwrap();
        let device = device(label);
        let (id, _) = access.redeem(&token, &device).unwrap();
        remote(&access, &id, Some(device))
    };
    let guest = join("guest", &[WorkspaceRead]);
    let manager = join("manager", &[WorkspaceRead, AccessManage]);

    let (accounts, invitations) = access.directory(&guest).unwrap();
    assert_eq!(invitations, None);
    let seen: Vec<_> = accounts
        .iter()
        .filter(|entry| entry.credentials.is_some())
        .map(|entry| entry.label.as_str())
        .collect();
    assert_eq!(seen, ["guest"]);
    let (renamed, _) = access
        .update_account(&guest, update(None, Some("Lee"), None))
        .unwrap();
    assert_eq!(renamed.label, "Lee");

    let denied = |result: Result<_>| {
        let error: AccessError = result.map(|_: ()| ()).unwrap_err();
        assert_eq!(error.code, "permission_denied", "{error}");
        assert!(error.requirement.is_some());
    };
    let everything = DaemonPermission::ALL.to_vec();
    let own = update(None, None, Some(everything.clone()));
    denied(access.update_account(&guest, own.clone()).map(drop));
    denied(access.update_account(&manager, own).map(drop));
    let other = update(Some(&manager.account_id), Some("Mallory"), None);
    denied(access.update_account(&guest, other).map(drop));
    let root = update(Some(OWNER), Some("Mallory"), None);
    denied(access.update_account(&manager, root).map(drop));
    denied(
        access
            .create_invitation(&guest, invite("x", &[WorkspaceRead]))
            .map(drop),
    );
    denied(
        access
            .create_invitation(&manager, invite("x", &everything))
            .map(drop),
    );
    denied(access.authorize_evict(&manager, [OWNER]));

    let laptop = access.credential(&manager.account_id, "manager").unwrap();
    denied(access.revoke_credential(&guest, &laptop).map(drop));
    denied(access.revoke_credential(&guest, "dev_unknown").map(drop));
    let own = access.credential(&guest.account_id, "guest").unwrap();
    let revoked = access.revoke_credential(&guest, &own).unwrap();
    assert_eq!(
        revoked,
        [Change::CredentialRevoked {
            id: own,
            account_id: Some(guest.account_id.clone()),
            device: Some("guest".into()),
        }]
    );
    let SignIn::Revoked(error) = access.sign_in("guest").unwrap() else {
        panic!("a revoked device does not sign in");
    };
    assert_eq!(error.code, "invalid_credential");
}

#[test]
fn turning_access_control_on_keeps_the_caller_in() {
    let home = tempfile::tempdir().unwrap();
    let access = Access::open(home.path(), NO_PASSWORD).unwrap();
    assert!(!access.is_protected());
    let unknown = remote(&access, OWNER, None);
    let error = access.set_policy(&unknown, &protect()).unwrap_err();
    assert_eq!(error.requirement, Some(Requirement::ProvenDevice));

    let desk = remote(&access, OWNER, Some(device("desk")));
    let change = access.set_policy(&desk, &protect()).unwrap();
    let Change::Policy { enrolled, .. } = change else {
        panic!("a policy change");
    };
    assert_eq!(enrolled, access.credential(OWNER, "desk"));
    assert!(enrolled.is_some());
    assert!(access.policy().relay_requires_auth);

    access.set_policy(&desk, &open_up()).unwrap();
    assert!(!access.is_protected());
}

#[test]
fn a_password_turns_access_control_on_for_good() {
    let home = tempfile::tempdir().unwrap();
    let password = PasswordStatus {
        configured: true,
        managed_by_env: false,
    };
    let access = Access::open(home.path(), password).unwrap();
    let error = access.set_policy(&Actor::owner(), &open_up()).unwrap_err();
    assert_eq!(error.code, "invalid_input");
    access.set_password(NO_PASSWORD);
    assert!(access.is_protected());
    drop(access);
    assert!(
        Access::open(home.path(), NO_PASSWORD)
            .unwrap()
            .is_protected()
    );

    // Without `PASEO_PASSWORD` the stored policy is back.
    let home = tempfile::tempdir().unwrap();
    let from_env = PasswordStatus {
        managed_by_env: true,
        ..password
    };
    let access = Access::open(home.path(), from_env).unwrap();
    assert!(access.is_protected());
    drop(access);
    assert!(
        !Access::open(home.path(), NO_PASSWORD)
            .unwrap()
            .is_protected()
    );
}

#[test]
fn an_account_has_the_image_it_uploads() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let home = tempfile::tempdir().unwrap();
    let access = Access::open(home.path(), NO_PASSWORD).unwrap();
    let owner = Actor::owner();
    let (_, token, _) = access
        .create_invitation(&owner, invite("Kim", &[WorkspaceRead]))
        .unwrap();
    let (id, _) = access.redeem(&token, &device("laptop")).unwrap();
    let kim = remote(&access, &id, None);
    let set = |actor: &Actor, id: Option<&str>, source| {
        let request = AccessAccountAvatarSetRequest {
            request_id: String::new(),
            account_id: id.map(str::to_owned),
            source,
        };
        access.set_avatar(actor, request)
    };
    let upload = |data: &str| AccessAvatarSource::Upload { data: data.into() };
    assert_eq!(access.avatar(&id).unwrap(), None);

    for data in ["", "YmFk", "Ym Fk", "YmF", "iVBORw0KGgo_"] {
        let error = set(&kim, None, upload(data)).unwrap_err();
        assert_eq!(error.code, "invalid_avatar", "{data}");
    }
    let (changed, revision, _) = set(&kim, None, upload(PNG)).unwrap();
    assert_eq!(changed, id);
    assert!(revision.as_ref().unwrap().starts_with("custom:"));
    assert_eq!(access.account(&id).unwrap().avatar_revision, revision);
    let (shown, image) = access.avatar(&id).unwrap().unwrap();
    assert_eq!(Some(shown), revision);
    assert_eq!(
        (image.mime_type.as_str(), image.data.as_str()),
        ("image/png", PNG)
    );

    let error = set(&kim, Some(OWNER), upload(PNG)).unwrap_err();
    assert_eq!(error.code, "permission_denied");
    let (_, revision, _) = set(&owner, Some(&id), AccessAvatarSource::Default).unwrap();
    assert_eq!(revision, None);
    assert_eq!(access.avatar(&id).unwrap(), None);

    set(&kim, None, upload(PNG)).unwrap();
    access.revoke_account(&owner, &id).unwrap();
    let images = std::fs::read_dir(home.path().join("accounts/avatars")).unwrap();
    assert_eq!(images.count(), 0);
    let error = set(&owner, Some(&id), upload(PNG)).unwrap_err();
    assert_eq!(error.code, "account_revoked");
}
