//! The relationship with a Paseo Hub (upstream `HubRelationshipController`).
//!
//! A daemon belongs to at most one Hub, and only after somebody asked for it. It enrolls with a
//! token that works once, and from then on opens a WebSocket to the Hub with a credential of its
//! own. What the Hub may do there is up to the permissions of the relationship.
//!
//! [`crate::transport`] keeps the connection: it follows [`HubService::lifecycle`] and does what
//! [`HubService::next`] tells it.
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paseo_protocol::{
    DaemonPermission, HubConnectionState, HubDisconnectResponsePayload, HubRelationshipStatus,
    HubStatusResponsePayload, SessionInboundMessage, SessionOutboundMessage,
};
use sha2::{Digest as _, Sha256};
use tokio::sync::watch;

use super::DaemonServices;
use super::access::Account;
use super::password::PasswordStore;
use crate::router::{SessionContext, inbound_message_type, iso8601_utc_now};

pub(crate) mod executions;
mod record;
mod remote;

pub(crate) use record::{Active, Pending};
use record::{Credential, Enrollment, Identity, Record, Relationship, Transport};
use remote::EnrollError;

const FIRST_RETRY_MS: u64 = 500;
const MAX_RETRY_MS: u64 = 30_000;
const REVOKED: u16 = 4403;
const PERMISSION_MISMATCH: &str = "daemon session permissions do not match enrollment";
const UNREACHABLE: &str = "Hub could not be reached; local relationship removed, but server-side \
                           revocation may remain pending.";

fn base64url(bytes: &[u8]) -> String {
    super::upload::base64_encode(bytes)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

/// What the Hub knows the credential by.
fn verifier(secret: &str) -> String {
    base64url(&Sha256::digest(secret))
}

fn same_permissions(named: &[String], own: &[DaemonPermission]) -> bool {
    let own: Vec<_> = own.iter().map(|permission| name(*permission)).collect();
    named.len() == own.len() && own.iter().all(|permission| named.contains(permission))
}

fn name(permission: DaemonPermission) -> String {
    let value = serde_json::to_value(permission).expect("permissions serialize");
    value.as_str().unwrap_or_default().to_owned()
}

fn unique(permissions: impl IntoIterator<Item = DaemonPermission>) -> Vec<DaemonPermission> {
    let mut unique = Vec::new();
    for permission in permissions {
        if !unique.contains(&permission) {
            unique.push(permission);
        }
    }
    unique
}

#[derive(Debug)]
pub(crate) struct HubError {
    code: &'static str,
    message: String,
}

impl HubError {
    fn denied(message: impl Into<String>) -> Self {
        Self {
            code: "access_denied",
            message: message.into(),
        }
    }
}

impl From<String> for HubError {
    fn from(message: String) -> Self {
        Self {
            code: "handler_error",
            message,
        }
    }
}

impl From<&str> for HubError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

/// Nobody gives a Hub more than they have.
fn check_ceiling(
    requested: &[DaemonPermission],
    ceiling: &[DaemonPermission],
) -> Result<(), HubError> {
    let missing: Vec<_> = requested
        .iter()
        .filter(|permission| !ceiling.contains(permission))
        .map(|permission| name(*permission))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(HubError::denied(format!(
        "Caller lacks permission to grant: {}",
        missing.join(", ")
    )))
}

fn check_grant(grant: &[DaemonPermission], caller: &[DaemonPermission]) -> Result<(), HubError> {
    if !caller.contains(&DaemonPermission::AccessManage) {
        return Err(HubError::denied(
            "Caller lacks permission to manage Hub access: access.manage",
        ));
    }
    check_ceiling(grant, caller)
}

/// Which attempt to be connected is the current one. Every other one has to stop.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Lifecycle {
    pub(crate) generation: u64,
    /// The transport has to go on with it.
    pub(crate) driven: bool,
}

pub(crate) enum Next {
    Enroll(Box<Pending>),
    Connect(Box<Active>),
}

/// How a connection to the Hub ended, or why there was none.
pub(crate) enum Ended {
    Refused(u16),
    Closed(u16, String),
    Failed(String),
}

struct State {
    record: Option<Record>,
    state: HubConnectionState,
    connected_at: Option<String>,
    last_error: Option<String>,
    attempts: u32,
    /// The next attempt has to wait.
    retry: bool,
}

pub(crate) struct HubService {
    home: PathBuf,
    hostname: String,
    server_id: String,
    key_fingerprint: String,
    password: Arc<PasswordStore>,
    lifecycle: watch::Sender<Lifecycle>,
    state: Mutex<State>,
    /// Read by every enrollment that waits for its answer.
    enrolling: tokio::sync::RwLock<()>,
    /// One permission update follows the other.
    updates: tokio::sync::Mutex<()>,
    executions: executions::Lanes,
}

impl HubService {
    pub(super) fn open(
        home: PathBuf,
        info: &paseo_protocol::ServerInfoStatusPayload,
        password: Arc<PasswordStore>,
    ) -> Self {
        let mut record = Record::load(&home);
        if matches!(record, Some(Record::Disconnecting { .. })) {
            tracing::warn!("Removed a Hub relationship that was ending");
            let _ = std::fs::remove_file(Record::path(&home));
            record = None;
        }
        let (state, last_error) = match &record {
            None => (HubConnectionState::NotConnected, None),
            Some(Record::Revoked { reason, .. }) => (HubConnectionState::Revoked, reason.clone()),
            Some(_) => (HubConnectionState::Connecting, None),
        };
        let lifecycle = Lifecycle {
            generation: 0,
            driven: state == HubConnectionState::Connecting,
        };
        Self {
            home,
            hostname: info.hostname.clone().unwrap_or_default(),
            server_id: info.server_id.as_str().to_owned(),
            key_fingerprint: record::key_fingerprint(password.access.keys.public_key_b64()),
            password,
            lifecycle: watch::Sender::new(lifecycle),
            state: Mutex::new(State {
                record,
                state,
                connected_at: None,
                last_error,
                attempts: 0,
                retry: false,
            }),
            enrolling: tokio::sync::RwLock::default(),
            updates: tokio::sync::Mutex::default(),
            executions: Default::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("hub state poisoned")
    }

    pub(crate) fn lifecycle(&self) -> watch::Receiver<Lifecycle> {
        self.lifecycle.subscribe()
    }

    /// Only changes while the state is locked.
    fn is_current(&self, generation: u64) -> bool {
        self.lifecycle.borrow().generation == generation
    }

    /// Stops whatever goes on. The state has to be locked.
    fn supersede(&self) -> u64 {
        let mut generation = 0;
        self.lifecycle.send_modify(|lifecycle| {
            lifecycle.generation += 1;
            lifecycle.driven = false;
            generation = lifecycle.generation;
        });
        generation
    }

    fn drive(&self, generation: u64) {
        self.lifecycle.send_if_modified(|lifecycle| {
            let drive = lifecycle.generation == generation && !lifecycle.driven;
            lifecycle.driven |= drive;
            drive
        });
    }

    pub(crate) fn status(&self) -> HubRelationshipStatus {
        let state = self.lock();
        let own = state.record.as_ref().map(Record::relationship);
        HubRelationshipStatus {
            state: state.state,
            daemon_id: own.map(|own| own.daemon_id.clone()).into(),
            hub_origin: own.map(|own| own.hub_origin.clone()).into(),
            permissions: own.map(|own| own.permissions.clone()).unwrap_or_default(),
            connected_at: state.connected_at.clone().into(),
            last_error: state.last_error.clone().into(),
        }
    }

    /// The ID that the Hub knows the daemon by, while `principal_id` is what its connections act
    /// for.
    fn daemon_id_of(&self, principal_id: &str) -> Option<String> {
        match &self.lock().record {
            Some(Record::Active(active)) if active.principal_id() == principal_id => {
                Some(active.relationship.daemon_id.clone())
            }
            _ => None,
        }
    }

    /// The same for a session. `None` for one that is not the Hub's.
    pub(crate) fn session_daemon_id(&self, ctx: &SessionContext) -> Option<String> {
        self.daemon_id_of(&ctx.principal().account_id)
    }

    /// The Hub as an account, while `principal_id` is what its connections act for.
    pub(crate) fn account(&self, principal_id: &str) -> Option<Account> {
        let state = self.lock();
        let Some(Record::Active(active)) = &state.record else {
            return None;
        };
        (active.principal_id() == principal_id).then(|| Account {
            id: principal_id.to_owned(),
            service: true,
            label: principal_id.to_owned(),
            avatar_revision: None,
            permissions: active.relationship.permissions.clone(),
            metadata: Default::default(),
            created_at: active.relationship.created_at.clone(),
            revoked: false,
        })
    }

    pub(crate) async fn connect(
        &self,
        hub_url: &str,
        token: String,
        permissions: Vec<DaemonPermission>,
        caller: &[DaemonPermission],
    ) -> Result<HubRelationshipStatus, HubError> {
        let permissions = unique(permissions);
        check_ceiling(&permissions, caller)?;
        let hub_origin = record::normalize_url(hub_url)?;
        let (pending, generation) = {
            let mut state = self.lock();
            let pending = match &state.record {
                Some(Record::Pending(pending)) => {
                    if pending.relationship.hub_origin != hub_origin {
                        return Err(
                            "A pending Hub enrollment already exists for a different Hub".into(),
                        );
                    }
                    check_ceiling(&pending.relationship.permissions, caller)?;
                    Pending {
                        enrollment: Enrollment { token },
                        ..pending.clone()
                    }
                }
                Some(Record::Active(_) | Record::Disconnecting { .. }) => {
                    return Err("This daemon already has a Hub relationship".into());
                }
                Some(Record::Revoked { .. }) | None => {
                    self.introduce(hub_origin, token, permissions)?
                }
            };
            let record = Record::Pending(pending.clone());
            record.save(&self.home)?;
            state.record = Some(record);
            state.state = HubConnectionState::Connecting;
            state.last_error = None;
            state.attempts = 0;
            state.retry = false;
            (pending, self.supersede())
        };
        self.enroll(&pending, generation).await?;
        self.drive(generation);
        Ok(self.status())
    }

    fn introduce(
        &self,
        hub_origin: String,
        token: String,
        permissions: Vec<DaemonPermission>,
    ) -> Result<Pending, HubError> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|error| error.to_string())?;
        Ok(Pending {
            relationship: Relationship::new(hub_origin, permissions),
            credential: Credential {
                secret: base64url(&secret),
            },
            enrollment: Enrollment { token },
            identity: Identity {
                server_id: self.server_id.clone(),
                daemon_key_fingerprint: self.key_fingerprint.clone(),
            },
        })
    }

    /// Tries once. The error is that the Hub does not take the token, which ends the
    /// relationship. Whatever else goes wrong is tried again.
    pub(crate) async fn enroll(&self, pending: &Pending, generation: u64) -> Result<(), HubError> {
        let enrolled = {
            let _waited_for = self.enrolling.read().await;
            if !self.is_current(generation) {
                return Ok(());
            }
            remote::enroll(pending, &self.hostname).await
        };
        let mut state = self.lock();
        if !self.is_current(generation) {
            return Ok(());
        }
        let saved = enrolled.and_then(|web_socket_url| {
            let active = Record::Active(Active {
                relationship: pending.relationship.clone(),
                credential: pending.credential.clone(),
                transport: Transport::DirectWebsocket { web_socket_url },
            });
            let saved = active.save(&self.home).map_err(EnrollError::Failed);
            saved.map(|()| active)
        });
        match saved {
            Ok(active) => {
                state.record = Some(active);
                state.state = HubConnectionState::Connecting;
                state.attempts = 0;
                state.retry = false;
                Ok(())
            }
            Err(EnrollError::Rejected(status)) => {
                self.remove(&mut state);
                Err(format!("Hub enrollment failed ({status})").into())
            }
            Err(EnrollError::Failed(error)) => {
                state.last_error = Some(error);
                state.state = HubConnectionState::Reconnecting;
                state.retry = true;
                Ok(())
            }
        }
    }

    /// What there is to do to be connected, and how long to wait before that. `None` when it is
    /// not `generation` anymore, or there is no Hub.
    pub(crate) fn next(&self, generation: u64) -> Option<(Duration, Next)> {
        let mut state = self.lock();
        if !self.is_current(generation) {
            return None;
        }
        let next = match &state.record {
            Some(Record::Pending(pending)) => Next::Enroll(Box::new(pending.clone())),
            Some(Record::Active(active)) => Next::Connect(Box::new(active.clone())),
            _ => return None,
        };
        if !std::mem::take(&mut state.retry) {
            return Some((Duration::ZERO, next));
        }
        let doubled = FIRST_RETRY_MS.saturating_mul(1 << state.attempts.min(16));
        state.attempts = state.attempts.saturating_add(1);
        // Not every daemon at once.
        let mut byte = [128];
        let _ = getrandom::fill(&mut byte);
        let jitter = 0.75 + f64::from(byte[0]) / 512.0;
        let base = Duration::from_millis(doubled.min(MAX_RETRY_MS));
        Some((base.mul_f64(jitter), next))
    }

    /// Returns whether the connection is still wanted.
    pub(crate) fn connected(&self, generation: u64) -> bool {
        let mut state = self.lock();
        let current = self.is_current(generation);
        if current {
            state.state = HubConnectionState::Connected;
            state.connected_at = Some(iso8601_utc_now());
            state.last_error = None;
        }
        current
    }

    pub(crate) fn ended(&self, generation: u64, how: Ended) {
        let mut state = self.lock();
        if !self.is_current(generation) {
            return;
        }
        let mut mismatch = false;
        match how {
            Ended::Refused(status @ (401 | 403)) => {
                let reason = format!("Hub rejected socket authentication ({status})");
                return self.revoked(&mut state, reason);
            }
            Ended::Closed(REVOKED, reason) if reason == PERMISSION_MISMATCH => {
                mismatch = true;
                state.last_error = Some(
                    "Hub and daemon permissions differ. Run `paseo-rs hub permissions grant \
                     <permission>` or `paseo-rs hub permissions revoke <permission>` on this \
                     daemon to reapply your intended permissions."
                        .to_owned(),
                );
            }
            Ended::Closed(REVOKED, _) => {
                return self.revoked(&mut state, "Hub revoked this relationship".to_owned());
            }
            Ended::Failed(error) => state.last_error = Some(error),
            Ended::Refused(_) | Ended::Closed(..) => {}
        }
        if state.state == HubConnectionState::Connected && !mismatch {
            state.attempts = 0;
        }
        state.state = HubConnectionState::Reconnecting;
        state.retry = true;
    }

    /// Keeps why, but not the credential.
    fn revoked(&self, state: &mut State, reason: String) {
        self.supersede();
        let Some(record) = &state.record else { return };
        let record = Record::Revoked {
            relationship: record.relationship().without_key(),
            transport: record.transport().cloned(),
            reason: Some(reason.clone()),
        };
        if let Err(error) = record.save(&self.home) {
            tracing::error!(%error, "Failed to forget the credential of a Hub");
        }
        tracing::warn!(reason, "The Hub ended the relationship");
        state.record = Some(record);
        state.state = HubConnectionState::Revoked;
        state.last_error = Some(reason);
    }

    fn remove(&self, state: &mut State) {
        self.supersede();
        match std::fs::remove_file(Record::path(&self.home)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::error!(%error, "Failed to remove the Hub relationship");
            }
            _ => {}
        }
        *state = State {
            record: None,
            state: HubConnectionState::NotConnected,
            connected_at: None,
            last_error: None,
            attempts: 0,
            retry: false,
        };
    }

    /// Returns a warning when the Hub does not know of it.
    pub(crate) async fn disconnect(&self, force: bool) -> Option<String> {
        let (relationship, credential, pending) = {
            let mut state = self.lock();
            self.supersede();
            let (relationship, credential, transport) = match &state.record {
                None | Some(Record::Revoked { .. }) => {
                    self.remove(&mut state);
                    return None;
                }
                Some(Record::Pending(own)) => {
                    (own.relationship.clone(), own.credential.clone(), None)
                }
                Some(Record::Active(own)) => (
                    own.relationship.clone(),
                    own.credential.clone(),
                    Some(own.transport.clone()),
                ),
                Some(Record::Disconnecting {
                    relationship,
                    credential,
                    transport,
                }) => (relationship.clone(), credential.clone(), transport.clone()),
            };
            let pending = matches!(state.record, Some(Record::Pending(_)));
            let record = Record::Disconnecting {
                relationship: relationship.clone(),
                credential: credential.clone(),
                transport,
            };
            if let Err(error) = record.save(&self.home) {
                tracing::warn!(%error, "The end of the Hub relationship is not saved");
            }
            state.record = Some(record);
            state.state = HubConnectionState::Disconnecting;
            (relationship, credential, pending)
        };
        let mut warning = None;
        if !force {
            if pending {
                // The Hub may learn of the daemon only now.
                drop(self.enrolling.write().await);
            }
            if let Err(error) = remote::revoke(&relationship, &credential).await {
                tracing::warn!(%error, "Failed to tell the Hub that its relationship ended");
                warning = Some(UNREACHABLE.to_owned());
            }
        }
        let mut state = self.lock();
        if matches!(state.record, Some(Record::Disconnecting { .. })) {
            self.remove(&mut state);
        }
        warning
    }

    /// `caller` is what the caller may do right now.
    pub(crate) async fn update_permissions(
        &self,
        grant: Vec<DaemonPermission>,
        revoke: Vec<DaemonPermission>,
        caller: impl Fn() -> Vec<DaemonPermission>,
    ) -> Result<HubRelationshipStatus, HubError> {
        check_grant(&grant, &caller())?;
        let active = |state: &State| match &state.record {
            Some(Record::Active(active)) => Some(active.clone()),
            _ => None,
        };
        let submitted = active(&self.lock()).ok_or("This daemon is not connected to a Hub")?;
        let _alone = self.updates.lock().await;
        let current = |state: &State| {
            active(state)
                .filter(|now| now.principal_id() == submitted.principal_id())
                .ok_or("Hub relationship changed while updating permissions")
        };
        let before = current(&self.lock())?;
        check_grant(&grant, &caller())?;
        let kept = before.relationship.permissions.iter().copied();
        let kept: Vec<_> = kept
            .filter(|permission| !revoke.contains(permission))
            .collect();
        let permissions = unique(kept.iter().copied().chain(grant.iter().copied()));
        let named = remote::update_permissions(&before, &permissions).await?;
        check_grant(&grant, &caller())?;
        if !same_permissions(&named, &permissions) {
            return Err("Hub permission response did not match the local grant".into());
        }
        {
            let mut state = self.lock();
            let mut active = current(&state)?;
            active.relationship.permissions = permissions;
            let record = Record::Active(active);
            record.save(&self.home)?;
            state.record = Some(record);
        }
        let principal_id = submitted.principal_id();
        self.password.permissions_updated(&principal_id, || {
            let account = self.account(&principal_id);
            account.map_or_else(Vec::new, |account| account.permissions)
        });
        Ok(self.status())
    }
}

/// Serves `hub.management.daemon.*`.
pub(crate) async fn handle(
    ctx: &SessionContext,
    services: &DaemonServices,
    message: SessionInboundMessage,
) {
    let kind = inbound_message_type(&message);
    let hub = &services.hub;
    let payload = |request_id, status| Box::new(HubStatusResponsePayload { request_id, status });
    let (request_id, reply) = match message {
        SessionInboundMessage::HubConnect(request) => {
            let id = request.request_id;
            let caller = ctx.permissions();
            let connected = hub
                .connect(
                    &request.hub_url,
                    request.token,
                    request.permissions,
                    &caller,
                )
                .await;
            let reply = connected.map(|status| SessionOutboundMessage::HubConnectResponse {
                payload: payload(id.clone(), status),
            });
            (id, reply)
        }
        SessionInboundMessage::HubPermissionsUpdate(request) => {
            let id = request.request_id;
            let updated = hub
                .update_permissions(request.grant, request.revoke, || ctx.permissions())
                .await;
            let reply =
                updated.map(
                    |status| SessionOutboundMessage::HubPermissionsUpdateResponse {
                        payload: payload(id.clone(), status),
                    },
                );
            (id, reply)
        }
        SessionInboundMessage::HubDisconnect(request) => {
            let id = request.request_id;
            let warning = hub.disconnect(request.force == Some(true)).await;
            let reply = SessionOutboundMessage::HubDisconnectResponse {
                payload: Box::new(HubDisconnectResponsePayload {
                    request_id: id.clone(),
                    status: hub.status(),
                    warning,
                }),
            };
            (id, Ok(reply))
        }
        SessionInboundMessage::HubGetStatus(request) => {
            let id = request.request_id;
            let reply = SessionOutboundMessage::HubGetStatusResponse {
                payload: payload(id.clone(), hub.status()),
            };
            (id, Ok(reply))
        }
        _ => return,
    };
    match reply {
        Ok(reply) => {
            ctx.send_session(reply).await;
        }
        Err(HubError { code, message }) => {
            tracing::error!(
                error = message,
                "Failed to handle a Hub relationship request"
            );
            let (kind, code) = (Some(kind.to_owned()), Some(code.to_owned()));
            ctx.send_rpc_error(request_id, kind, message, code).await;
        }
    }
}
