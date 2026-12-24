//! Password admission and live mutations share a registry so a connection
//! cannot finish authenticating against a hash that was just replaced.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use paseo_core::auth::{DAEMON_PASSWORD_COST, MAX_PASSWORD_BYTES, bcrypt_hash};
use paseo_protocol::{
    DaemonAuthPasswordSetRequest, DaemonAuthPasswordSetResponsePayload, DaemonPermission,
    SessionOutboundMessage,
};
use tokio::sync::{oneshot, watch};
use tokio::task::spawn_blocking;

use super::DaemonServices;
use super::access::{Access, Actor, PasswordStatus, grant::Grant, session::publish};
use super::clients::{Attachment, Held, Identity, Key, Peer, Registry};
use super::plugin::caller::Caller;
use crate::router::SessionContext;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthMethod {
    Unprotected,
    Password,
    HeaderBearer,
    DeviceKey,
    LocalCredential,
    /// The session of a plugin itself.
    Plugin,
    /// Someone a plugin signed in.
    PluginAccount,
    /// The Hub of this daemon, which the daemon called.
    Hub,
}

impl AuthMethod {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::HeaderBearer => "header_bearer",
            Self::DeviceKey => "device_key",
            Self::Unprotected => "unprotected",
            Self::LocalCredential => "local_credential",
            Self::Plugin | Self::PluginAccount => "plugin",
            Self::Hub => "hub",
        }
    }
}

/// The close code and reason for a connection that has to go.
pub(crate) type Evict = oneshot::Sender<(u16, &'static str)>;

const AUTH_FAILED: u16 = 4401;
const RECONNECT: u16 = 1001;

struct Connection {
    session: Key,
    method: AuthMethod,
    relay: bool,
    evict: Evict,
    /// Once it is admitted.
    grant: Option<Arc<Grant>>,
}

/// The right to a network tunnel. It outlives the connection that asked for it, and ends when
/// the session of that connection is ended.
#[derive(Debug)]
pub(crate) struct TunnelGrant {
    pub(crate) key: Key,
    method: AuthMethod,
    /// Asked for over the relay.
    relay: bool,
    revoked: watch::Sender<bool>,
}

impl TunnelGrant {
    pub(crate) fn new(key: Key, method: AuthMethod, relay: bool) -> Self {
        Self {
            key,
            method,
            relay,
            revoked: watch::Sender::new(false),
        }
    }

    pub(crate) fn revoked(&self) -> watch::Receiver<bool> {
        self.revoked.subscribe()
    }

    /// Whether whoever asked for it did not sign in.
    pub(crate) fn is_unprotected(&self) -> bool {
        self.method == AuthMethod::Unprotected
    }

    fn revoke(&self) {
        self.revoked.send_replace(true);
    }
}

struct State {
    hash: Option<String>,
    connections: HashMap<u64, Connection>,
    tunnels: Vec<Weak<TunnelGrant>>,
}

impl State {
    fn revoke_tunnels(&mut self, matches: impl Fn(&TunnelGrant) -> bool) {
        self.tunnels.retain(|grant| {
            let Some(grant) = grant.upgrade() else {
                return false;
            };
            let revoked = matches(&grant);
            if revoked {
                grant.revoke();
            }
            !revoked
        });
    }
}

pub(crate) use super::password_attempts::Throttled;

pub(crate) struct PasswordStore {
    attempts: super::password_attempts::Attempts,
    /// Signs the tokens that agents use for the internal MCP endpoint.
    pub(super) mcp_key: [u8; 32],
    pub(crate) mcp_addr: std::sync::OnceLock<std::net::SocketAddr>,
    pub(super) clients: Arc<Registry>,
    pub(crate) access: Arc<Access>,
    managed_by_env: bool,
    state: Mutex<State>,
    pub(super) mutations: Arc<tokio::sync::Mutex<()>>,
}

pub(crate) struct HttpRejection(
    pub tokio_tungstenite::tungstenite::http::StatusCode,
    pub &'static str,
);

impl PasswordStore {
    pub(crate) async fn authorize_http(
        &self,
        header: Option<&str>,
        bypass: impl FnOnce(&str) -> bool,
    ) -> Result<(), HttpRejection> {
        use tokio_tungstenite::tungstenite::http::StatusCode;
        let hash = self.hash();
        if hash.is_none() && !self.access.is_protected() {
            return Ok(());
        }
        let mut parts = header.unwrap_or_default().split_ascii_whitespace();
        if let (Some("Bearer"), Some(token), None) = (parts.next(), parts.next(), parts.next()) {
            if bypass(token) {
                return Ok(());
            }
            if let Some(hash) = &hash {
                match self.verify(token.to_owned(), hash).await {
                    Ok(true) => return Ok(()),
                    Err(_) => {
                        return Err(HttpRejection(
                            StatusCode::TOO_MANY_REQUESTS,
                            "Too many authentication attempts",
                        ));
                    }
                    Ok(false) => {}
                }
            }
        }
        Err(HttpRejection(StatusCode::UNAUTHORIZED, "Unauthorized"))
    }

    /// Called on the blocking pool during startup.
    pub(crate) fn load(home: &Path, password_env: Option<String>) -> Result<Self, String> {
        let password = password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let hash = match password {
            Some(value) => {
                Some(bcrypt_hash(value, DAEMON_PASSWORD_COST).map_err(|e| e.to_string())?)
            }
            None => paseo_core::read_persisted_config(home, false)
                .map_err(|e| e.to_string())?
                .daemon
                .and_then(|daemon| daemon.auth)
                .and_then(|auth| auth.password),
        };
        let status = PasswordStatus {
            configured: hash.is_some(),
            managed_by_env: password.is_some(),
        };
        Ok(Self {
            access: Arc::new(Access::open(home, status)?),
            attempts: Default::default(),
            mcp_key: paseo_core::auth::random_bytes().map_err(|e| e.to_string())?,
            mcp_addr: Default::default(),
            clients: Arc::default(),
            managed_by_env: password.is_some(),
            state: Mutex::new(State {
                hash,
                connections: HashMap::new(),
                tunnels: Vec::new(),
            }),
            mutations: Arc::default(),
        })
    }

    pub(crate) async fn verify(&self, candidate: String, hash: &str) -> Result<bool, Throttled> {
        Ok(self.attempts.verify(candidate, hash.to_owned()).await?
            && self.hash().as_deref() == Some(hash))
    }

    pub(crate) fn managed_by_env(&self) -> bool {
        self.managed_by_env
    }

    pub(crate) fn configured(&self) -> bool {
        self.state
            .lock()
            .expect("password state poisoned")
            .hash
            .is_some()
    }

    pub(crate) fn hash(&self) -> Option<String> {
        self.state
            .lock()
            .expect("password state poisoned")
            .hash
            .clone()
    }

    pub(crate) fn register(
        &self,
        id: u64,
        session: Key,
        method: AuthMethod,
        relay: bool,
        verified_hash: Option<&str>,
        evict: Evict,
    ) -> bool {
        let mut state = self.state.lock().expect("password state poisoned");
        // What the hello was checked against may have changed since.
        let current = match method {
            AuthMethod::Password | AuthMethod::HeaderBearer => {
                state.hash.is_none() || state.hash.as_deref() == verified_hash
            }
            _ => self.access.admits(&session, method, relay),
        };
        if current {
            state.connections.insert(
                id,
                Connection {
                    session,
                    method,
                    relay,
                    evict,
                    grant: None,
                },
            );
        }
        current
    }

    // Inherit only from a live physical socket. Check and register under the same
    // lock as rotation so an evicted parent cannot admit a new virtual session.
    pub(crate) fn register_child(
        &self,
        parent: u64,
        id: u64,
        session: Key,
        method: AuthMethod,
        evict: Evict,
    ) -> bool {
        let mut state = self.state.lock().expect("password state poisoned");
        if !state.connections.contains_key(&parent) {
            return false;
        }
        state.connections.insert(
            id,
            Connection {
                session,
                method,
                relay: false,
                evict,
                grant: None,
            },
        );
        true
    }

    pub(super) fn grant_tunnel(&self, ctx: &SessionContext) -> Arc<TunnelGrant> {
        let relay = ctx.peer == Peer::Relay;
        let grant = Arc::new(TunnelGrant::new(Key::of(ctx), ctx.auth_method(), relay));
        let mut state = self.state.lock().expect("password state poisoned");
        if state.connections.contains_key(&ctx.connection_id()) {
            state.revoke_tunnels(|_| false);
            state.tunnels.push(Arc::downgrade(&grant));
        } else {
            grant.revoke();
        }
        grant
    }

    // Hold the admission lock through attachment so a racing rotation cannot
    // recreate a revoked session between hello verification and registration.
    pub(crate) fn attach(&self, ctx: &SessionContext, identity: Identity) -> Option<Attachment> {
        let mut state = self.state.lock().expect("password state poisoned");
        let connection = state.connections.get_mut(&ctx.connection_id())?;
        connection.grant = ctx.grant().cloned();
        Some(self.clients.attach(ctx, identity))
    }

    pub(crate) fn unregister(&self, id: u64) {
        self.state
            .lock()
            .expect("password state poisoned")
            .connections
            .remove(&id);
    }

    pub(super) fn is_registered(&self, id: u64) -> bool {
        self.state
            .lock()
            .expect("password state poisoned")
            .connections
            .contains_key(&id)
    }

    pub(super) fn install(&self, hash: Option<String>, requester: Option<u64>) -> Option<u64> {
        let mut state = self.state.lock().expect("password state poisoned");
        if state.hash == hash {
            return None;
        }
        let reason = if state.hash.is_some() {
            "Incorrect password"
        } else {
            "Password required"
        };
        self.attempts.reset();
        state.hash = hash;
        self.access.set_password(PasswordStatus {
            configured: state.hash.is_some(),
            managed_by_env: self.managed_by_env,
        });
        if state.hash.is_none() {
            return Some(0);
        }
        let exempt = requester
            .and_then(|id| state.connections.get(&id))
            .map(|c| c.session.clone());
        Some(
            self.evict_from(&mut state, reason, "policy_changed", |held| {
                !held.key.is_password_exempt()
                    && held.method != AuthMethod::PluginAccount
                    && Some(held.key) != exempt.as_ref()
            }),
        )
    }

    /// Ends the sessions that match and returns how many. `closed` is what plugins hear.
    pub(crate) fn evict(
        &self,
        reason: &'static str,
        closed: &'static str,
        matches: impl Fn(Held<'_>) -> bool,
    ) -> u64 {
        let mut state = self.state.lock().expect("password state poisoned");
        self.evict_from(&mut state, reason, closed, matches)
    }

    fn evict_from(
        &self,
        state: &mut State,
        reason: &'static str,
        closed: &'static str,
        matches: impl Fn(Held<'_>) -> bool,
    ) -> u64 {
        let mut evicted = self.clients.revoke(closed, &matches);
        let connections: Vec<_> = state
            .connections
            .extract_if(|_, connection| {
                evicted.contains(&connection.session)
                    || matches(Held {
                        key: &connection.session,
                        method: connection.method,
                        relay: connection.relay,
                        session: None,
                    })
            })
            .collect();
        for (_, connection) in connections {
            if connection.evict.send((AUTH_FAILED, reason)).is_ok() {
                evicted.insert(connection.session);
            }
        }
        state.revoke_tunnels(|grant| {
            evicted.contains(&grant.key)
                || matches(Held {
                    key: &grant.key,
                    method: grant.method,
                    relay: grant.relay,
                    session: None,
                })
        });
        evicted.len() as u64
    }

    /// Gives the sessions of an account the permissions it has now.
    pub(crate) fn account_updated(&self, account_id: &str) {
        self.permissions_updated(account_id, || {
            let account = self.access.account(account_id);
            account.map_or_else(Vec::new, |account| account.permissions)
        });
    }

    /// Gives the sessions that act for `account_id` the permissions that `read` finds.
    pub(crate) fn permissions_updated(
        &self,
        account_id: &str,
        read: impl FnOnce() -> Vec<DaemonPermission>,
    ) {
        // Locked before the permissions are read, so the latest are the last to be set.
        let mut state = self.state.lock().expect("password state poisoned");
        let permissions = read();
        if !permissions.contains(&DaemonPermission::WorkspaceWrite) {
            state.revoke_tunnels(|grant| grant.key.account_id() == account_id);
        }
        // One that is still signing in may have read the old permissions.
        for (_, connection) in state.connections.extract_if(|_, connection| {
            if connection.method == AuthMethod::Plugin
                || connection.session.account_id() != account_id
            {
                return false;
            }
            if let Some(grant) = &connection.grant {
                grant.set_account(permissions.clone());
            }
            connection.grant.is_none()
        }) {
            let _ = connection
                .evict
                .send((RECONNECT, "Session permissions changed"));
        }
    }

    /// Call after [`Self::install`]. Setting a password turns access control on, and the policy
    /// keeps it on when the password goes. Needs a Tokio runtime.
    pub(super) fn record(&self, by: Option<&SessionContext>) {
        let actor = by.map(Actor::of);
        match self.access.record_password(actor.as_ref()) {
            Ok(Some(change)) => {
                let caller = by.map_or_else(Caller::system, Caller::of);
                publish(self, caller, by, &[change]);
            }
            Ok(None) => {}
            Err(error) => tracing::error!(%error, "Failed to turn access control on"),
        }
    }
}

enum ChangeError {
    Domain(&'static str, String),
    Internal(String),
}

async fn change(
    services: &DaemonServices,
    ctx: &SessionContext,
    password: Option<String>,
    current: Option<String>,
) -> Result<u64, ChangeError> {
    use ChangeError::Internal;
    let refuse = |code, message: &str| ChangeError::Domain(code, message.to_owned());

    let store = Arc::clone(&services.password);
    if store.managed_by_env {
        return Err(refuse(
            "managed_by_env",
            "Daemon password is controlled by PASEO_PASSWORD",
        ));
    }
    if let Some(value) = &password {
        if value.is_empty() {
            return Err(refuse("invalid_password", "Password cannot be empty"));
        }
        if value.len() > MAX_PASSWORD_BYTES {
            return Err(refuse(
                "invalid_password",
                "Password must be 72 bytes or fewer",
            ));
        }
    }

    let asked = serde_json::json!({
        "kind": "password",
        "action": if password.is_some() { "set" } else { "clear" },
    });
    super::access::session::check(services, "access.policy.before", asked)
        .await
        .map_err(|error| ChangeError::Domain(error.code, error.message))?;

    // Serialize mutations without blocking admissions or unrelated config
    // writers during the expensive bcrypt operations.
    let mutation = store.mutations.clone().lock_owned().await;
    let old_hash = store.hash();
    if old_hash.is_none() && password.is_none() {
        return Ok(0);
    }
    let local = ctx.auth_method() == AuthMethod::LocalCredential;
    if !local && let Some(hash) = old_hash {
        let candidate = current.filter(|s| !s.is_empty()).ok_or(refuse(
            "current_password_required",
            "Current password is required",
        ))?;
        if !store.verify(candidate, &hash).await.unwrap_or(false) {
            return Err(refuse(
                "incorrect_password",
                "Current password is incorrect",
            ));
        }
    }
    let hash = spawn_blocking(move || {
        password
            .map(|value| bcrypt_hash(&value, DAEMON_PASSWORD_COST))
            .transpose()
            .map_err(|e| Internal(e.to_string()))
    })
    .await
    .map_err(|e| Internal(e.to_string()))??;

    let config = services.daemon_config.clone();
    let gate = services.config_gate.clone().write_owned().await;
    let requester = ctx.clone();
    // Keep both guards through publication even if the request task is
    // cancelled while the atomic file replacement is in progress.
    spawn_blocking(move || {
        let _guards = (mutation, gate);
        config.persist_password(hash.as_deref()).map_err(Internal)?;
        Ok(config
            .install_password(hash, &requester)
            .unwrap_or_default())
    })
    .await
    .map_err(|e| Internal(e.to_string()))?
}

pub(crate) async fn set(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: DaemonAuthPasswordSetRequest,
) {
    const KIND: &str = "daemon.auth.password.set.request";
    let request_id = request.request_id;
    let password = request.password.into_option();
    let password_configured = password.is_some();
    match change(services, ctx, password, request.current_password).await {
        Ok(disconnected_session_count) => {
            ctx.send_session(SessionOutboundMessage::DaemonAuthPasswordSetResponse {
                payload: Box::new(DaemonAuthPasswordSetResponsePayload {
                    request_id,
                    password_configured,
                    disconnected_session_count,
                }),
            })
            .await;
        }
        Err(ChangeError::Domain(code, message)) => {
            ctx.send_rpc_error(
                request_id,
                Some(KIND.to_owned()),
                message,
                Some(code.to_owned()),
            )
            .await;
        }
        Err(ChangeError::Internal(error)) => ctx.send_handler_error(request_id, KIND, &error).await,
    }
}
