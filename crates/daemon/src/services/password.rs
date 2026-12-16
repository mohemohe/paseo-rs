//! Password admission and live mutations share a registry so a connection
//! cannot finish authenticating against a hash that was just replaced.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use paseo_core::auth::{DAEMON_PASSWORD_COST, MAX_PASSWORD_BYTES, bcrypt_hash, bcrypt_verify};
use paseo_protocol::{
    DaemonAuthPasswordSetRequest, DaemonAuthPasswordSetResponsePayload, SessionOutboundMessage,
};
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;

use super::DaemonServices;
use crate::router::SessionContext;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthMethod {
    Unprotected,
    Password,
    HeaderBearer,
    LocalCredential,
}

struct Connection {
    method: AuthMethod,
    evict: oneshot::Sender<&'static str>,
}

struct State {
    hash: Option<String>,
    connections: HashMap<u64, Connection>,
}

pub(crate) struct PasswordStore {
    managed_by_env: bool,
    state: Mutex<State>,
    mutations: Arc<tokio::sync::Mutex<()>>,
}

impl PasswordStore {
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
            managed_by_env: password.is_some(),
            state: Mutex::new(State {
                hash,
                connections: HashMap::new(),
            }),
            mutations: Arc::default(),
        })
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
        method: AuthMethod,
        verified_hash: Option<&str>,
        evict: oneshot::Sender<&'static str>,
    ) -> bool {
        let mut state = self.state.lock().expect("password state poisoned");
        if method != AuthMethod::LocalCredential
            && state.hash.is_some()
            && state.hash.as_deref() != verified_hash
        {
            return false;
        }
        state.connections.insert(id, Connection { method, evict });
        true
    }

    pub(crate) fn unregister(&self, id: u64) {
        self.state
            .lock()
            .expect("password state poisoned")
            .connections
            .remove(&id);
    }

    fn install(&self, hash: Option<String>, requester: u64) -> u64 {
        let mut state = self.state.lock().expect("password state poisoned");
        let reason = if state.hash.is_some() {
            "Incorrect password"
        } else {
            "Password required"
        };
        state.hash = hash;
        if state.hash.is_none() {
            return 0;
        }
        state
            .connections
            .extract_if(|id, connection| {
                *id != requester && connection.method != AuthMethod::LocalCredential
            })
            .map(|(_, connection)| u64::from(connection.evict.send(reason).is_ok()))
            .sum()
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
    let hash = spawn_blocking(move || {
        if !local && let Some(hash) = old_hash {
            let candidate = current.filter(|s| !s.is_empty()).ok_or(Domain(
                "current_password_required",
                "Current password is required",
            ))?;
            if !bcrypt_verify(&candidate, &hash) {
                return Err(Domain(
                    "incorrect_password",
                    "Current password is incorrect",
                ));
            }
        }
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
        Ok(store.install(hash, requester))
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
