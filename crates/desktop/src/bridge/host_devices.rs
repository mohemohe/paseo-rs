//! What the Devices page shows. One session reads it all and then reports the changes, so that
//! the list includes only one additional current session. Each result is published as it arrives.
use super::*;
use crate::state::{
    AccessChange, AccessSnapshot, DevicePart, HostReach, ProfileField, ProfileSaved,
};
use paseo_client::{ClientError, Entered};
use paseo_core::device_key::{CLIENT_KEYPAIR_FILENAME, DeviceKey};
use paseo_protocol::{
    AccessAccountAvatarGetRequest, AccessAccountAvatarSetRequest, AccessAccountRevokeRequest,
    AccessAccountUpdateRequest, AccessAccountsListRequest, AccessAvatarSource,
    AccessCredentialRevokeRequest, AccessInvitationCreateRequest, AccessInvitationRevokeRequest,
    AccessMode, AccessPolicySetRequest, AccessStatusGetRequest, DaemonClientsListRequest,
    DaemonGetPairingOfferResponsePayload, DaemonGetStatusResponsePayload, DaemonSessionSummary,
    SessionInboundMessage as Request, SessionOutboundMessage as Response,
};

fn event(server_id: &str, part: DevicePart) -> BridgeEvent {
    BridgeEvent::HostDevices {
        server_id: server_id.to_owned(),
        part,
    }
}

pub(super) fn failed(
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    server_id: String,
    message: String,
) -> BridgeEvent {
    emit(
        events,
        waker,
        event(&server_id, DevicePart::Status(Err(message.clone()))),
    );
    emit(
        events,
        waker,
        event(&server_id, DevicePart::Access(Err(message.clone()))),
    );
    emit(
        events,
        waker,
        event(&server_id, DevicePart::Clients(Err(message.clone()))),
    );
    event(&server_id, DevicePart::Pairing(Err(message)))
}

fn listeners(status: DaemonGetStatusResponsePayload) -> Result<HostReach, String> {
    let tailscale = serde_json::from_value(status.tailscale.unwrap_or_default())
        .map_err(|error| error.to_string())?;
    let extras = status
        .extra_listeners
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    Ok(HostReach {
        tailscale,
        extra_listeners: extras,
        listen: status.listen.0,
    })
}

async fn ask(
    lang: &LangHandle,
    client: &mut DaemonClient,
    request_id: &str,
    request: Request,
) -> Result<Response, String> {
    client
        .request(request, request_id)
        .await
        .map_err(|error| connected_host_error(lang.get(), error))
}

fn unexpected() -> String {
    "unexpected response from daemon".to_owned()
}

fn status_request(request_id: &str) -> Request {
    Request::AccessStatusGet(Box::new(AccessStatusGetRequest {
        request_id: request_id.to_owned(),
    }))
}

/// Lists the accounts, and every change to them from then on.
pub(super) fn accounts_request(request_id: &str) -> Request {
    Request::AccessAccountsList(Box::new(AccessAccountsListRequest {
        request_id: request_id.to_owned(),
        observe: Some(true),
    }))
}

async fn access(
    connector: &ComposerConnector,
    client: &mut DaemonClient,
) -> Result<AccessSnapshot, String> {
    let lang = &connector.lang;
    let request_id = new_request_id();
    let request = status_request(&request_id);
    let Response::AccessStatusGetResponse { payload: status } =
        ask(lang, client, &request_id, request).await?
    else {
        return Err(unexpected());
    };
    let request_id = new_request_id();
    let request = accounts_request(&request_id);
    let Response::AccessAccountsListResponse { payload: listed } =
        ask(lang, client, &request_id, request).await?
    else {
        return Err(unexpected());
    };
    let home = connector.home.clone();
    let device_key = tokio::task::spawn_blocking(move || {
        // Reading it would create the key of a device that never paired.
        if !home.join(CLIENT_KEYPAIR_FILENAME).exists() {
            return Ok(None);
        }
        DeviceKey::load_or_create(&home).map(|key| Some(key.public_key_b64().to_owned()))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    Ok(AccessSnapshot {
        permissions: client.server_info().permissions.clone(),
        policy: status.policy,
        current_account: status.current_account,
        accounts: listed.accounts,
        invitations: listed.invitations.unwrap_or_default(),
        device_key,
    })
}

async fn set_policy(
    lang: &LangHandle,
    client: &mut DaemonClient,
    mode: Option<AccessMode>,
    relay_requires_auth: Option<bool>,
) -> Result<(), String> {
    let request_id = new_request_id();
    let request = Request::AccessPolicySet(Box::new(AccessPolicySetRequest {
        request_id: request_id.clone(),
        mode,
        relay_requires_auth,
    }));
    match ask(lang, client, &request_id, request).await? {
        Response::AccessPolicySetResponse { .. } => Ok(()),
        _ => Err(unexpected()),
    }
}

async fn revoke(
    lang: &LangHandle,
    client: &mut DaemonClient,
    change: AccessChange,
) -> Result<(), String> {
    let request_id = new_request_id();
    let id = request_id.clone();
    let request = match change {
        AccessChange::RevokeAccount(account_id) => {
            Request::AccessAccountRevoke(Box::new(AccessAccountRevokeRequest {
                request_id: id,
                account_id,
            }))
        }
        AccessChange::RevokeCredential(credential_id) => {
            Request::AccessCredentialRevoke(Box::new(AccessCredentialRevokeRequest {
                request_id: id,
                credential_id,
            }))
        }
        AccessChange::RevokeInvitation(invitation_id) => {
            Request::AccessInvitationRevoke(Box::new(AccessInvitationRevokeRequest {
                request_id: id,
                invitation_id,
            }))
        }
        AccessChange::Protect | AccessChange::RequireRelayInvites | AccessChange::Open { .. } => {
            unreachable!("not a revocation")
        }
    };
    // Something that is gone already is as good as revoked.
    match ask(lang, client, &request_id, request).await? {
        Response::AccessAccountRevokeResponse { .. }
        | Response::AccessCredentialRevokeResponse { .. }
        | Response::AccessInvitationRevokeResponse { .. } => Ok(()),
        _ => Err(unexpected()),
    }
}

pub(super) async fn change_access(
    connector: &ComposerConnector,
    server_id: String,
    change: AccessChange,
) -> BridgeEvent {
    let lang = &connector.lang;
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let result = match change {
            AccessChange::Protect => {
                set_policy(lang, &mut client, Some(AccessMode::Protected), None).await
            }
            AccessChange::RequireRelayInvites => {
                set_policy(lang, &mut client, None, Some(true)).await
            }
            AccessChange::Open {
                remove_password,
                current_password,
            } => {
                let removed = if remove_password {
                    write_password(connector, &server_id, &mut client, None, current_password)
                        .await
                        .map(drop)
                } else {
                    Ok(())
                };
                match removed {
                    Ok(()) => set_policy(lang, &mut client, Some(AccessMode::Open), None).await,
                    Err(error) => Err(error),
                }
            }
            change => revoke(lang, &mut client, change).await,
        };
        client.completed();
        result
    }
    .await;
    event(&server_id, DevicePart::AccessChanged(result))
}

pub(super) async fn invite(
    connector: &ComposerConnector,
    server_id: String,
    request: Box<AccessInvitationCreateRequest>,
) -> BridgeEvent {
    let request_id = request.request_id.clone();
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let request = Request::AccessInvitationCreate(request);
        let result = ask(&connector.lang, &mut client, &request_id, request).await;
        client.completed();
        match result? {
            Response::AccessInvitationCreateResponse { payload } => Ok(payload),
            _ => Err(unexpected()),
        }
    }
    .await;
    event(&server_id, DevicePart::Invited { request_id, result })
}

async fn pairing(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Option<DaemonGetPairingOfferResponsePayload>, String> {
    match client.daemon_pairing_offer().await {
        Ok(offer) => Ok(Some(offer)),
        Err(ClientError::Rpc {
            code: Some(code), ..
        }) if code == "mvp_unsupported" => Ok(None),
        Err(error) => Err(connected_host_error(lang.get(), error)),
    }
}

async fn clients(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Vec<DaemonSessionSummary>, String> {
    let request_id = new_request_id();
    let request = Request::DaemonClientsListRequest(Box::new(DaemonClientsListRequest {
        request_id: request_id.clone(),
        observe: Some(true),
        include_internal: Some(false),
    }));
    match ask(lang, client, &request_id, request).await? {
        Response::DaemonClientsListResponse { payload } => Ok(payload.sessions),
        _ => Err(unexpected()),
    }
}

/// Reads the page, then reports its changes until the task is aborted or the host is gone.
pub(super) async fn watch(
    connector: &ComposerConnector,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    server_id: String,
) {
    let publish = |part| emit(events, waker, event(&server_id, part));
    let mut client = match host_dedicated_client(connector, &server_id).await {
        Ok(client) => client,
        Err(message) => {
            let last = failed(events, waker, server_id.clone(), message);
            emit(events, waker, last);
            return;
        }
    };
    let info = client.server_info();
    let supported = info
        .features
        .as_ref()
        .and_then(|f| f.daemon_password_management)
        == Some(true);
    emit(
        events,
        waker,
        BridgeEvent::HostPasswordStatus {
            server_id: server_id.clone(),
            configured: supported.then_some(info.password_configured.unwrap_or(false)),
            managed_by_env: info.password_managed_by_env.unwrap_or(false),
        },
    );
    let status = host_settings::status(&connector.lang, &mut client).await;
    publish(DevicePart::Status(status.and_then(listeners)));

    let mut snapshot = None;
    if setup::supports(&client, "daemonAccounts") {
        let access = access(connector, &mut client).await;
        snapshot = access.as_ref().ok().cloned();
        publish(DevicePart::Access(access));
    }
    let sessions = clients(&connector.lang, &mut client).await;
    publish(DevicePart::Clients(sessions));
    let pairing = pairing(&connector.lang, &mut client).await;
    publish(DevicePart::Pairing(pairing));

    // The policy and the own account say nothing when they change.
    let mut asked: Option<String> = None;
    loop {
        let part = match client.next_session_message().await {
            Ok(Response::DaemonClientsChanged { payload }) => {
                DevicePart::Clients(Ok(payload.sessions))
            }
            Ok(Response::AccessAccountsChanged { payload }) => {
                let Some(snapshot) = &mut snapshot else {
                    continue;
                };
                snapshot.accounts = payload.accounts;
                snapshot.invitations = payload.invitations.unwrap_or_default();
                let request_id = new_request_id();
                if client.send(status_request(&request_id)).await.is_err() {
                    break;
                }
                asked = Some(request_id);
                DevicePart::Access(Ok(snapshot.clone()))
            }
            Ok(Response::AccessStatusGetResponse { payload })
                if asked.as_ref() == Some(&payload.request_id) =>
            {
                let Some(snapshot) = &mut snapshot else {
                    continue;
                };
                snapshot.permissions = client.server_info().permissions.clone();
                snapshot.policy = payload.policy;
                snapshot.current_account = payload.current_account;
                DevicePart::Access(Ok(snapshot.clone()))
            }
            Ok(_) | Err(ClientError::Rpc { .. } | ClientError::InvalidResponse { .. }) => continue,
            Err(_) => break,
        };
        if !publish(part) {
            return;
        }
    }
    // The page reads everything again, which a host that keeps hanging up must not see at once.
    time::sleep(Duration::from_secs(1)).await;
    publish(DevicePart::Unwatched);
}

pub(super) fn profile_failed(server_id: String, message: String) -> BridgeEvent {
    let saved = ProfileSaved {
        label: None,
        result: Err((ProfileField::Name, message)),
    };
    event(&server_id, DevicePart::Profile(saved))
}

/// Sends what changed, name first. A refusal belongs to the field it concerns.
pub(super) async fn save_profile(
    connector: &ComposerConnector,
    server_id: String,
    label: Option<String>,
    avatar: Option<AccessAvatarSource>,
) -> BridgeEvent {
    let lang = &connector.lang;
    let mut client = match host_client(connector, &server_id).await {
        Ok(client) => client,
        Err(message) => return profile_failed(server_id, message),
    };
    let mut saved = ProfileSaved {
        label: None,
        result: Ok(()),
    };
    if let Some(label) = label {
        let request_id = new_request_id();
        let request = Request::AccessAccountUpdate(Box::new(AccessAccountUpdateRequest {
            request_id: request_id.clone(),
            account_id: None,
            label: Some(label.clone()),
            permissions: None,
            metadata: None,
        }));
        match ask(lang, &mut client, &request_id, request).await {
            Ok(_) => saved.label = Some(label),
            Err(message) => saved.result = Err((ProfileField::Name, message)),
        }
    }
    if saved.result.is_ok()
        && let Some(source) = avatar
    {
        let request_id = new_request_id();
        let request = Request::AccessAccountAvatarSet(Box::new(AccessAccountAvatarSetRequest {
            request_id: request_id.clone(),
            account_id: None,
            source,
        }));
        if let Err(message) = ask(lang, &mut client, &request_id, request).await {
            saved.result = Err((ProfileField::Avatar, message));
        }
    }
    client.completed();
    event(&server_id, DevicePart::Profile(saved))
}

/// The image of an account as base64.
pub(super) async fn avatar(
    connector: &ComposerConnector,
    server_id: &str,
    account_id: &str,
) -> Result<Option<String>, String> {
    let mut client = host_client(connector, server_id).await?;
    let request_id = new_request_id();
    let request = Request::AccessAccountAvatarGet(Box::new(AccessAccountAvatarGetRequest {
        request_id: request_id.clone(),
        account_id: account_id.to_owned(),
    }));
    let result = ask(&connector.lang, &mut client, &request_id, request).await;
    client.completed();
    match result? {
        Response::AccessAccountAvatarGetResponse { payload } => {
            Ok(payload.avatar.0.map(|avatar| avatar.data))
        }
        _ => Err(unexpected()),
    }
}

pub(super) async fn set_tailscale(
    connector: &ComposerConnector,
    server_id: String,
    enabled: bool,
    confirmed: Option<bool>,
) -> BridgeEvent {
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let result = client
            .daemon_tailscale_set(enabled, confirmed)
            .await
            .map_err(|e| connected_host_error(connector.lang.get(), e));
        client.completed();
        result
    }
    .await;
    event(&server_id, DevicePart::Changed(enabled, result))
}

pub(super) async fn set_password(
    connector: &ComposerConnector,
    server_id: String,
    password: Option<String>,
    current_password: Option<String>,
) -> BridgeEvent {
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let result = write_password(
            connector,
            &server_id,
            &mut client,
            password,
            current_password,
        )
        .await;
        client.completed();
        result
    }
    .await;
    BridgeEvent::HostDaemonPassword { server_id, result }
}

async fn write_password(
    connector: &ComposerConnector,
    server_id: &str,
    client: &mut host_settings::HostClientLease,
    password: Option<String>,
    current_password: Option<String>,
) -> Result<(bool, u64), String> {
    let local_auth = client.server_info().local_credential_auth == Some(true);
    let result = client
        .set_daemon_password(password.clone(), current_password)
        .await
        .map(|response| {
            (
                response.password_configured,
                response.disconnected_session_count,
            )
        })
        .map_err(|e| connected_host_error(connector.lang.get(), e));
    // The connection only knew at its start whether there is a password.
    client.retire();
    sync_password(
        &connector.identity,
        &connector.manager_id,
        server_id,
        local_auth,
        password.clone(),
        &result,
    );
    if server_id == connector.manager_id && result.is_ok() {
        let identity = connector.identity.snapshot();
        let info = client.server_info();
        passwords::changed(
            &connector.home,
            &connector.endpoint,
            &identity,
            password.as_ref(),
            info,
        );
    }
    result
}

// Routed sessions authenticate only their carrier with the manager identity.
fn sync_password(
    identity: &ManagerIdentity,
    manager_id: &str,
    server_id: &str,
    local_auth: bool,
    password: Option<String>,
    result: &Result<(bool, u64), String>,
) {
    if server_id != manager_id || result.is_err() {
        return;
    }
    let mut identity = identity.0.lock().expect("manager identity");
    if let Some(Entered::Password(_)) = &identity.entered {
        identity.entered = password.map(Entered::Password);
        return;
    }
    // The daemon can advertise local auth even when a password took precedence.
    if identity.password.is_some() || !local_auth {
        identity.password = password;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> ManagerIdentity {
        ManagerIdentity::new(identity_with_password(Some("old".into())))
    }

    #[test]
    fn t5_password_reaches_existing_and_future_windows() {
        let store = ManagerIdentities::default();
        let open = || {
            ManagerIdentity::for_window(&store, Path::new("home"), "endpoint", || {
                identity_with_password(Some("old".into()))
            })
        };
        let first = open();
        let second = open();
        sync_password(&first, "a", "a", true, Some("new".into()), &Ok((true, 1)));
        assert_eq!(second.snapshot().password.as_deref(), Some("new"));
        assert_eq!(open().snapshot().password.as_deref(), Some("new"));
        sync_password(&second, "a", "a", true, None, &Ok((false, 0)));
        assert_eq!(first.snapshot().password, None);
        assert_eq!(open().snapshot().password, None);
    }

    #[test]
    fn t5_password_is_scoped_to_home_and_resolved_endpoint() {
        let store = ManagerIdentities::default();
        let open = |home: &str, endpoint: &str| {
            ManagerIdentity::for_window(&store, Path::new(home), endpoint, || {
                identity_with_password(Some("old".into()))
            })
        };
        let first = open("home-a", "one");
        sync_password(&first, "a", "a", true, Some("new".into()), &Ok((true, 1)));
        for other in [open("home-b", "one"), open("home-a", "two")] {
            assert_eq!(other.snapshot().password.as_deref(), Some("old"));
        }
    }

    #[test]
    fn change_reaches_existing_connector_clones() {
        let manager = manager();
        let connector = manager.clone();
        sync_password(
            &connector,
            "a",
            "a",
            true,
            Some("new".into()),
            &Ok((true, 1)),
        );
        assert_eq!(manager.snapshot().password.as_deref(), Some("new"));
    }

    #[test]
    fn removal_clears_reconnect_password() {
        let manager = manager();
        sync_password(&manager.clone(), "a", "a", true, None, &Ok((false, 0)));
        assert_eq!(manager.snapshot().password, None);
    }

    #[test]
    fn failure_preserves_password() {
        let manager = manager();
        sync_password(&manager, "a", "a", true, None, &Err("rejected".into()));
        assert_eq!(manager.snapshot().password.as_deref(), Some("old"));
    }

    #[test]
    fn routed_change_preserves_manager_password() {
        let manager = manager();
        sync_password(
            &manager,
            "a",
            "b",
            false,
            Some("remote".into()),
            &Ok((true, 0)),
        );
        assert_eq!(manager.snapshot().password.as_deref(), Some("old"));
    }
}
