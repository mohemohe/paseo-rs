//! The access requests of a session, and what a change means for the others.
use std::sync::Arc;
use std::time::Duration;

use paseo_protocol::{
    AccessAccountAvatarGetResponsePayload, AccessAccountAvatarSetResponsePayload,
    AccessAccountRevokeResponsePayload, AccessAccountUpdateResponsePayload,
    AccessAccountUpsertExternalResponsePayload, AccessAccountsChangedPayload,
    AccessAccountsListRequest, AccessAccountsListResponsePayload,
    AccessCredentialRevokeResponsePayload, AccessInvitationCreateResponsePayload,
    AccessInvitationListResponsePayload, AccessInvitationRevokeResponsePayload,
    AccessPolicySetRequest, AccessPolicySetResponsePayload, AccessSessionEvictRequest,
    AccessSessionEvictResponsePayload, AccessSessionSetScopeResponsePayload,
    AccessStatusGetResponsePayload, OptionalNullable, SessionInboundMessage as Request,
    SessionOutboundMessage as Response,
};
use serde_json::{Value, json};
use tokio::time::sleep;

use super::{Access, AccessError, Actor, Change, Device, OWNER, Result, scope};
use crate::router::{SessionContext, inbound_message_type, inbound_request_id};
use crate::services::DaemonServices;
use crate::services::clients::{Key, Peer};
use crate::services::password::{AuthMethod, PasswordStore};
use crate::services::plugin::caller::{self, Caller};
use crate::services::plugin::lifecycle;

/// Whom a connection acts for.
#[derive(Clone, Debug)]
pub(crate) struct Principal {
    pub(crate) account_id: String,
    /// The device whose key the connection proved, enrolled or not.
    pub(crate) device: Option<Device>,
}

impl Principal {
    pub(crate) fn owner(device: Option<Device>) -> Self {
        Self {
            account_id: OWNER.to_owned(),
            device,
        }
    }
}

impl Actor {
    pub(crate) fn of(ctx: &SessionContext) -> Self {
        let principal = ctx.principal();
        Self {
            account_id: principal.account_id,
            permissions: ctx.permissions(),
            device: principal.device,
            local: ctx.auth_method() == AuthMethod::LocalCredential,
            relay: ctx.peer == Peer::Relay,
        }
    }
}

/// Runs database work off the async threads.
pub(crate) async fn run<T: Send + 'static>(
    access: &Arc<Access>,
    work: impl FnOnce(&Access) -> Result<T> + Send + 'static,
) -> Result<T> {
    let access = Arc::clone(access);
    tokio::task::spawn_blocking(move || work(&access))
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Access request failed");
            Err(AccessError::new("access_error", "Access request failed"))
        })
}

pub(crate) async fn handle(ctx: &SessionContext, services: &Arc<DaemonServices>, message: Request) {
    let operation = inbound_message_type(&message);
    let request_id = inbound_request_id(&message).unwrap_or_default().to_owned();
    let error = match execute(ctx, services, message).await {
        Ok(Some(reply)) => {
            ctx.send_session(reply).await;
            return;
        }
        Ok(None) => return,
        Err(error) => error,
    };
    if let Some(requirement) = &error.requirement {
        services
            .plugin
            .denied(ctx, operation, requirement.to_json(), &error.message);
    }
    let code = Some(error.code.to_owned());
    ctx.send_rpc_error(request_id, Some(operation.to_owned()), error.message, code)
        .await;
}

async fn execute(
    ctx: &SessionContext,
    services: &Arc<DaemonServices>,
    message: Request,
) -> Result<Option<Response>> {
    let password = &services.password;
    let access = &password.access;
    let actor = Actor::of(ctx);
    let publish = |changes: &[Change]| publish(password, Caller::of(ctx), Some(ctx), changes);
    Ok(Some(match message {
        Request::AccessStatusGet(request) => {
            let (policy, current_account) = access.status(&actor)?;
            Response::AccessStatusGetResponse {
                payload: Box::new(AccessStatusGetResponsePayload {
                    request_id: request.request_id,
                    policy,
                    current_account,
                }),
            }
        }
        Request::AccessPolicySet(request) => set_policy(ctx, services, *request).await?,
        Request::AccessAccountsList(request) => {
            list_accounts(ctx, access, *request).await?;
            return Ok(None);
        }
        Request::AccessAccountUpdate(request) => {
            let request_id = request.request_id.clone();
            let (account, changes) = run(access, move |access| {
                access.update_account(&actor, *request)
            })
            .await?;
            publish(&changes);
            services.daemon_config.broadcast_server_info().await;
            Response::AccessAccountUpdateResponse {
                payload: Box::new(AccessAccountUpdateResponsePayload {
                    request_id,
                    account,
                }),
            }
        }
        Request::AccessAccountAvatarSet(request) => {
            let request_id = request.request_id.clone();
            let (account_id, avatar_revision, change) =
                run(access, move |access| access.set_avatar(&actor, *request)).await?;
            publish(&[change]);
            services.daemon_config.broadcast_server_info().await;
            Response::AccessAccountAvatarSetResponse {
                payload: Box::new(AccessAccountAvatarSetResponsePayload {
                    request_id,
                    account_id,
                    avatar_revision: avatar_revision.into(),
                }),
            }
        }
        Request::AccessAccountAvatarGet(request) => {
            let id = request.account_id.clone();
            let (avatar_revision, avatar) =
                run(access, move |access| access.avatar(&id)).await?.unzip();
            Response::AccessAccountAvatarGetResponse {
                payload: Box::new(AccessAccountAvatarGetResponsePayload {
                    request_id: request.request_id,
                    account_id: request.account_id,
                    avatar_revision: avatar_revision.into(),
                    avatar: avatar.into(),
                }),
            }
        }
        Request::AccessAccountUpsertExternal(request) => {
            let request_id = request.request_id.clone();
            let (account, changes) = run(access, move |access| {
                access.upsert_external(&actor, *request)
            })
            .await?;
            publish(&changes);
            services.daemon_config.broadcast_server_info().await;
            Response::AccessAccountUpsertExternalResponse {
                payload: Box::new(AccessAccountUpsertExternalResponsePayload {
                    request_id,
                    account,
                }),
            }
        }
        Request::AccessAccountRevoke(request) => {
            let account_id = request.account_id.clone();
            let changes = run(access, move |access| {
                access.revoke_account(&actor, &account_id)
            })
            .await?;
            publish(&changes);
            Response::AccessAccountRevokeResponse {
                payload: Box::new(AccessAccountRevokeResponsePayload {
                    request_id: request.request_id,
                    account_id: request.account_id,
                    revoked: !changes.is_empty(),
                }),
            }
        }
        Request::AccessCredentialRevoke(request) => {
            let id = request.credential_id.clone();
            let changes = run(access, move |access| access.revoke_credential(&actor, &id)).await?;
            publish(&changes);
            Response::AccessCredentialRevokeResponse {
                payload: Box::new(AccessCredentialRevokeResponsePayload {
                    request_id: request.request_id,
                    credential_id: request.credential_id,
                    revoked: !changes.is_empty(),
                }),
            }
        }
        Request::AccessInvitationCreate(request) => {
            let mut asked = json!(*request);
            asked["kind"] = json!("create");
            if let Some(asked) = asked.as_object_mut() {
                asked.remove("requestId");
            }
            check(services, "access.invitation.before", asked).await?;
            let request_id = request.request_id.clone();
            let (invitation, token, change) = run(access, move |access| {
                access.create_invitation(&actor, *request)
            })
            .await?;
            publish(&[change]);
            Response::AccessInvitationCreateResponse {
                payload: Box::new(AccessInvitationCreateResponsePayload {
                    request_id,
                    invitation,
                    token,
                }),
            }
        }
        Request::AccessInvitationList(request) => Response::AccessInvitationListResponse {
            payload: Box::new(AccessInvitationListResponsePayload {
                request_id: request.request_id,
                invitations: run(access, move |access| access.invitations(&actor)).await?,
            }),
        },
        Request::AccessInvitationRevoke(request) => {
            let id = request.invitation_id.clone();
            let changes = run(access, move |access| access.revoke_invitation(&actor, &id)).await?;
            publish(&changes);
            Response::AccessInvitationRevokeResponse {
                payload: Box::new(AccessInvitationRevokeResponsePayload {
                    request_id: request.request_id,
                    invitation_id: request.invitation_id,
                    revoked: !changes.is_empty(),
                }),
            }
        }
        Request::AccessSessionEvict(request) => {
            let evicted = evict(password, &actor, &request)?;
            Response::AccessSessionEvictResponse {
                payload: Box::new(AccessSessionEvictResponsePayload {
                    request_id: request.request_id,
                    evicted,
                }),
            }
        }
        Request::AccessSessionSetScope(request) => {
            let clients = &password.clients;
            let owner = clients.session_account(&request.session_id);
            access.authorize_evict(&actor, owner.as_deref())?;
            let scope = request.scope.0.map(scope::normalize);
            Response::AccessSessionSetScopeResponse {
                payload: Box::new(AccessSessionSetScopeResponsePayload {
                    request_id: request.request_id,
                    updated: clients.set_scope(&request.session_id, &scope),
                    session_id: request.session_id,
                    scope: scope.into(),
                }),
            }
        }
        _ => return Ok(None),
    }))
}

/// Asks the plugins. `hook` is `access.policy.before` or `access.invitation.before`.
pub(crate) async fn check(
    services: &DaemonServices,
    hook: &'static str,
    request: Value,
) -> Result<()> {
    services
        .plugin
        .check_access(hook, request)
        .await
        .map_err(|message| AccessError::new("policy_denied", message))
}

async fn set_policy(
    ctx: &SessionContext,
    services: &Arc<DaemonServices>,
    request: AccessPolicySetRequest,
) -> Result<Response> {
    let password = &services.password;
    let (previous, next) = (password.access.policy(), password.access.preview(&request));
    let asked = json!({
        "kind": "policy",
        "previousMode": previous.mode,
        "mode": next.mode,
        "previousRelayRequiresAuth": previous.relay_requires_auth,
        "relayRequiresAuth": next.relay_requires_auth,
    });
    check(services, "access.policy.before", asked).await?;
    let actor = Actor::of(ctx);
    let request_id = request.request_id.clone();
    let change = run(&password.access, move |access| {
        access.set_policy(&actor, &request)
    })
    .await?;
    let enrolled = match &change {
        Change::Policy { enrolled, .. } => enrolled.clone(),
        _ => None,
    };
    let disconnected_session_count = publish(password, Caller::of(ctx), Some(ctx), &[change]);
    Ok(Response::AccessPolicySetResponse {
        payload: Box::new(AccessPolicySetResponsePayload {
            request_id,
            policy: password.access.policy(),
            enrolled_credential_id: enrolled
                .map_or(OptionalNullable::Null, OptionalNullable::Value),
            disconnected_session_count,
        }),
    })
}

async fn list_accounts(
    ctx: &SessionContext,
    access: &Arc<Access>,
    request: AccessAccountsListRequest,
) -> Result<()> {
    let mut subscription_id = None;
    let mut start = None;
    if request.observe == Some(true) {
        let ids = ctx
            .begin_subscription(&request.request_id, None)
            .map_err(|message| AccessError::new("handler_error", message))?;
        subscription_id = Some(ids.response_id.clone());
        let outbound = ctx.subscription_outbound(&ids.id);
        let subscription_id = ids.response_id.clone();
        let mut changes = access.subscribe();
        let access = Arc::clone(access);
        let mut disconnect = ctx.disconnect_watch();
        let (ready, started) = tokio::sync::oneshot::channel();
        start = Some(ready);
        let owner = ctx.clone();
        let watch = async move {
            if started.await.is_err() {
                return;
            }
            while changes.changed().await.is_ok() {
                sleep(Duration::from_millis(100)).await;
                changes.borrow_and_update();
                let actor = Actor::of(&owner);
                let Ok((accounts, invitations)) =
                    run(&access, move |access| access.directory(&actor)).await
                else {
                    continue;
                };
                let payload = Box::new(AccessAccountsChangedPayload {
                    subscription_id: subscription_id.clone(),
                    accounts,
                    invitations,
                });
                let changed = Response::AccessAccountsChanged { payload };
                if !outbound.send_session(changed).await {
                    break;
                }
            }
        };
        let watcher = tokio::spawn(async move {
            tokio::select! {
                _ = disconnect.wait_for(|done| *done) => {}
                _ = watch => {}
            }
        });
        let stop = move || -> futures_util::future::BoxFuture<'static, ()> {
            Box::pin(async move {
                watcher.abort();
                let _ = watcher.await;
            })
        };
        for release in ctx.register_subscription("access.accounts", ids, Box::new(stop)) {
            release().await;
        }
    }
    let actor = Actor::of(ctx);
    let (accounts, invitations) = run(access, move |access| access.directory(&actor)).await?;
    let payload = Box::new(AccessAccountsListResponsePayload {
        request_id: request.request_id,
        subscription_id,
        accounts,
        invitations,
    });
    if ctx
        .send_session(Response::AccessAccountsListResponse { payload })
        .await
        && let Some(start) = start
    {
        let _ = start.send(());
    }
    Ok(())
}

fn evict(
    password: &PasswordStore,
    actor: &Actor,
    request: &AccessSessionEvictRequest,
) -> Result<u64> {
    let text = |value: &Option<String>| value.as_deref().unwrap_or_default().trim().to_owned();
    let (session_id, account_id) = (text(&request.session_id), text(&request.account_id));
    if session_id.is_empty() == account_id.is_empty() {
        return Err(AccessError::invalid(
            "Specify exactly one of sessionId or accountId",
        ));
    }
    if !account_id.is_empty() {
        password.access.authorize_evict(actor, [&*account_id])?;
        return Ok(password.evict("Session evicted", "evicted", |held| {
            held.method != AuthMethod::Plugin && held.key.account_id() == account_id
        }));
    }
    let owner = password.clients.session_account(&session_id);
    password.access.authorize_evict(actor, owner.as_deref())?;
    Ok(password.evict("Session evicted", "evicted", |held| {
        held.session.is_some_and(|session| {
            session.session_id == session_id
                || session.via_session_id.as_deref() == Some(&session_id)
        })
    }))
}

/// Ends the sessions a change shuts out and tells the plugins. `by` made the change and stays.
/// Returns the number of ended sessions. Needs a Tokio runtime.
pub(crate) fn publish(
    password: &PasswordStore,
    caller: Caller,
    by: Option<&SessionContext>,
    changes: &[Change],
) -> u64 {
    let access = &password.access;
    let mut evicted = 0;
    for change in changes {
        let (hook, payload) = match change {
            Change::Policy {
                previous,
                policy,
                enrolled,
            } => {
                if policy.relay_requires_auth {
                    let spare = by.map(Key::of);
                    let reason = ("Authentication required", "policy_changed");
                    evicted += password.evict(reason.0, reason.1, |held| {
                        Some(held.key) != spare.as_ref()
                            && !access.admits(held.key, held.method, held.relay)
                    });
                }
                let payload = json!({
                    "previousMode": previous.mode,
                    "mode": policy.mode,
                    "previousRelayRequiresAuth": previous.relay_requires_auth,
                    "relayRequiresAuth": policy.relay_requires_auth,
                    "enrolledCredentialId": enrolled,
                });
                ("access.policy.change.after", payload)
            }
            Change::AccountCreated(id) => (
                "access.account.change.after",
                json!({"action": "created", "accountId": id, "labelChanged": false,
                    "permissionsChanged": false}),
            ),
            Change::AccountUpdated {
                id,
                label_changed,
                permissions_changed,
            } => {
                if *permissions_changed {
                    password.renegotiate(id);
                }
                let payload = json!({"action": "updated", "accountId": id,
                    "labelChanged": label_changed, "permissionsChanged": permissions_changed});
                ("access.account.change.after", payload)
            }
            Change::AccountRevoked(id) => {
                evicted += password.evict("Account revoked", "revoked", |held| {
                    held.key.account_id() == id
                });
                let payload = json!({"action": "revoked", "accountId": id});
                ("access.account.change.after", payload)
            }
            Change::CredentialRevoked {
                id,
                account_id,
                device,
            } => {
                evicted += password.evict("Credential revoked", "revoked", |held| {
                    device.is_some() && held.key.device() == device.as_deref()
                });
                let payload = json!({"action": "credential_revoked", "credentialId": id,
                    "accountId": account_id});
                ("access.account.change.after", payload)
            }
            Change::Invitation {
                action,
                id,
                account_id,
            } => (
                "access.invitation.change.after",
                json!({"action": action, "invitationId": id, "targetAccountId": account_id}),
            ),
        };
        if let Some(home) = password.clients.home() {
            caller::sync_scope(caller.clone(), || lifecycle::emit(home, hook, || payload));
        }
    }
    evicted
}

impl Access {
    /// Whether a connection that signed in this way would still be let in.
    pub(crate) fn admits(&self, key: &Key, method: AuthMethod, relay: bool) -> bool {
        let signs_in = || {
            key.device()
                .is_some_and(|device| self.credential(key.account_id(), device).is_some())
        };
        match method {
            AuthMethod::Unprotected => !self.requires_auth(relay) || signs_in(),
            AuthMethod::DeviceKey => signs_in(),
            // The password store looks after the others.
            _ => true,
        }
    }
}
