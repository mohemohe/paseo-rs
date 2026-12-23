//! Password admission and live mutations share a registry so a connection
//! cannot finish authenticating against a hash that was just replaced.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use paseo_core::auth::{DAEMON_PASSWORD_COST, MAX_PASSWORD_BYTES, bcrypt_hash};
use paseo_protocol::{
    DaemonAuthPasswordSetRequest, DaemonAuthPasswordSetResponsePayload, SessionOutboundMessage,
};
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;

use super::DaemonServices;
use super::clients::{Attachment, Identity, Key, Registry};
use crate::router::SessionContext;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthMethod {
    Unprotected,
    Password,
    HeaderBearer,
    LocalCredential,
    Plugin,
}

impl AuthMethod {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::HeaderBearer => "header_bearer",
            Self::Unprotected => "unprotected",
            Self::LocalCredential => "local_credential",
            Self::Plugin => "plugin",
        }
    }
}

struct Connection {
    session: Key,
    evict: oneshot::Sender<&'static str>,
}

struct State {
    hash: Option<String>,
    connections: HashMap<u64, Connection>,
}

pub(crate) use super::password_attempts::Throttled;

pub(crate) struct PasswordStore {
    attempts: super::password_attempts::Attempts,
    pub(super) mcp_token: String,
    pub(crate) mcp_addr: std::sync::OnceLock<std::net::SocketAddr>,
    pub(super) clients: Arc<Registry>,
    managed_by_env: bool,
    state: Mutex<State>,
    pub(super) mutations: Arc<tokio::sync::Mutex<()>>,
}

pub(super) struct HttpRejection(
    pub tokio_tungstenite::tungstenite::http::StatusCode,
    pub &'static str,
);

impl PasswordStore {
    pub(super) async fn authorize_http(
        &self,
        header: Option<&str>,
        bypass: impl FnOnce(&str) -> bool,
    ) -> Result<(), HttpRejection> {
        use tokio_tungstenite::tungstenite::http::StatusCode;
        let Some(hash) = self.hash() else {
            return Ok(());
        };
        let mut parts = header.unwrap_or_default().split_ascii_whitespace();
        if let (Some("Bearer"), Some(token), None) = (parts.next(), parts.next(), parts.next()) {
            if bypass(token) {
                return Ok(());
            }
            match self.verify(token.to_owned(), &hash).await {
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
        Ok(Self {
            attempts: Default::default(),
            mcp_token: uuid::Uuid::new_v4().to_string(),
            mcp_addr: Default::default(),
            clients: Arc::default(),
            managed_by_env: password.is_some(),
            state: Mutex::new(State {
                hash,
                connections: HashMap::new(),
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
        verified_hash: Option<&str>,
        evict: oneshot::Sender<&'static str>,
    ) -> bool {
        let mut state = self.state.lock().expect("password state poisoned");
        if !session.is_password_exempt()
            && state.hash.is_some()
            && state.hash.as_deref() != verified_hash
        {
            return false;
        }
        state.connections.insert(id, Connection { session, evict });
        true
    }

    // Inherit only from a live physical socket. Check and register under the same
    // lock as rotation so an evicted parent cannot admit a new virtual session.
    pub(crate) fn register_child(
        &self,
        parent: u64,
        id: u64,
        session: Key,
        evict: oneshot::Sender<&'static str>,
    ) -> bool {
        let mut state = self.state.lock().expect("password state poisoned");
        if !state.connections.contains_key(&parent) {
            return false;
        }
        state.connections.insert(id, Connection { session, evict });
        true
    }

    // Hold the admission lock through attachment so a racing rotation cannot
    // recreate a revoked session between hello verification and registration.
    pub(crate) fn attach(&self, ctx: &SessionContext, identity: Identity) -> Option<Attachment> {
        let state = self.state.lock().expect("password state poisoned");
        state.connections.get(&ctx.connection_id())?;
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
        if state.hash.is_none() {
            return Some(0);
        }
        let exempt = requester
            .and_then(|id| state.connections.get(&id))
            .map(|c| c.session.clone());
        let mut evicted = self.clients.revoke_except(exempt.as_ref());
        for (_, connection) in state.connections.extract_if(|_, c| {
            !c.session.is_password_exempt() && Some(&c.session) != exempt.as_ref()
        }) {
            if connection.evict.send(reason).is_ok() {
                evicted.insert(connection.session);
            }
        }
        Some(evicted.len() as u64)
    }
}

enum ChangeError {
    Domain(&'static str, &'static str),
    Internal(String),
}

async fn change(
    services: &DaemonServices,
    ctx: &SessionContext,
    password: Option<String>,
    current: Option<String>,
) -> Result<u64, ChangeError> {
    use ChangeError::{Domain, Internal};

    let store = Arc::clone(&services.password);
    if store.managed_by_env {
        return Err(Domain(
            "managed_by_env",
            "Daemon password is controlled by PASEO_PASSWORD",
        ));
    }
    if let Some(value) = &password {
        if value.is_empty() {
            return Err(Domain("invalid_password", "Password cannot be empty"));
        }
        if value.len() > MAX_PASSWORD_BYTES {
            return Err(Domain(
                "invalid_password",
                "Password must be 72 bytes or fewer",
            ));
        }
    }

    // Serialize mutations without blocking admissions or unrelated config
    // writers during the expensive bcrypt operations.
    let mutation = store.mutations.clone().lock_owned().await;
    let old_hash = store.hash();
    if old_hash.is_none() && password.is_none() {
        return Ok(0);
    }
    let local = ctx.auth_method() == AuthMethod::LocalCredential;
    if !local && let Some(hash) = old_hash {
        let candidate = current.filter(|s| !s.is_empty()).ok_or(Domain(
            "current_password_required",
            "Current password is required",
        ))?;
        if !store.verify(candidate, &hash).await.unwrap_or(false) {
            return Err(Domain(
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
    let requester = ctx.connection_id();
    // Keep both guards through publication even if the request task is
    // cancelled while the atomic file replacement is in progress.
    spawn_blocking(move || {
        let _guards = (mutation, gate);
        config.persist_password(hash.as_deref()).map_err(Internal)?;
        Ok(config
            .install_password(hash, Some(requester))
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
