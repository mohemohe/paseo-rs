//! Sign-ins that plugins share. The plugins keep the credentials and know the vendors; the daemon
//! owns the attempts to sign in and tells everyone how the sources are.
//!
//! Ported from upstream `server/authentication/index.ts` (`AuthenticationService`).
mod session;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use paseo_protocol::{
    AuthAttempt, AuthAttemptState, AuthCancelOutcome, AuthPrompt, AuthSignInReason, AuthSource,
    AuthSourceMetadata, AuthStatus, AuthStep,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use super::schedule::{iso, millis};

const MAX_ATTEMPTS: usize = 100;
const UNAVAILABLE: &str = "Authentication source is unavailable";
const BUSY: &str = "Authentication source is busy";
const FINISHING: &str = "Authentication is finishing; wait for save or reload the source plugin";
const INACTIVE: &str = "Attempt is not active";

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Status,
    Authenticate,
    Acquire,
    Disconnect,
    Revoke,
}

impl Operation {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Authenticate => "authenticate",
            Self::Acquire => "acquire",
            Self::Disconnect => "disconnect",
            Self::Revoke => "revoke",
        }
    }
}

/// The plugin process behind a source.
pub(crate) trait SourcePort: Send + Sync {
    /// `None` when the operation failed or the process ended. Dropping it gives up on the answer.
    fn call(&self, operation: Operation, input: Value) -> BoxFuture<'static, Option<Value>>;
    /// Ends the flow of an attempt.
    fn cancel(&self, attempt_id: &str);
}

/// One run of a plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginRun {
    pub(crate) id: String,
    pub(crate) instance: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcquireRequest {
    source_id: String,
    credential_type: String,
    force_refresh: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Options {
    /// Of a read: a source that hangs cannot wedge a check.
    probe: Duration,
    attempt: Duration,
    finalization: Duration,
    retention: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            probe: Duration::from_secs(30),
            attempt: Duration::from_secs(600),
            finalization: Duration::from_secs(30),
            retention: Duration::from_secs(300),
        }
    }
}

/// Runs later unless dropped.
struct Timer(AbortHandle);

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Source {
    /// Tells it from another registration of the same id.
    serial: u64,
    metadata: AuthSourceMetadata,
    /// Sources with the same one share a login.
    binding: Option<String>,
    port: Arc<dyn SourcePort>,
    plugin: PluginRun,
    /// `None` once its plugin stopped. Only one that still writes is kept then.
    lifetime: Option<watch::Sender<()>>,
    status: AuthStatus,
    expiry: Option<Timer>,
    checking: bool,
    revision: u64,
    mutating: bool,
    /// The attempt whose credentials are being saved.
    saving: Option<String>,
}

impl Source {
    fn live(&self) -> bool {
        self.lifetime.is_some()
    }

    fn login(&self) -> Login {
        Login {
            source: self.serial,
            binding: self.binding.clone(),
        }
    }
}

/// Whose status depends on a login.
struct Login {
    source: u64,
    binding: Option<String>,
}

impl Login {
    fn shared_with(&self, other: &Source) -> bool {
        other.serial != self.source && self.binding.is_some() && self.binding == other.binding
    }
}

struct Attempt {
    snapshot: AuthAttempt,
    owner: String,
    plugin: PluginRun,
    source: u64,
    port: Arc<dyn SourcePort>,
    timer: Option<Timer>,
    prompt_timer: Option<Timer>,
    retention: Option<Timer>,
    input: Option<oneshot::Sender<String>>,
    committed: bool,
    observers: Vec<mpsc::UnboundedSender<AuthAttempt>>,
}

impl Attempt {
    fn active(&self) -> bool {
        self.open() || self.snapshot.state == AuthAttemptState::Finishing
    }

    /// Whether it can still end without an effect.
    fn open(&self) -> bool {
        matches!(
            self.snapshot.state,
            AuthAttemptState::Starting | AuthAttemptState::Waiting
        )
    }

    fn announce(&mut self) {
        let snapshot = &self.snapshot;
        self.observers
            .retain(|observer| observer.send(snapshot.clone()).is_ok());
    }

    fn end_prompt(&mut self) {
        self.prompt_timer = None;
        self.input = None;
    }
}

#[derive(Default)]
struct State {
    next_serial: u64,
    /// In the order of registration.
    sources: Vec<Source>,
    attempts: HashMap<String, Attempt>,
    observers: Vec<mpsc::UnboundedSender<String>>,
}

impl State {
    fn live(&self, id: &str) -> Option<&Source> {
        self.sources
            .iter()
            .find(|source| source.live() && source.metadata.id == id)
    }

    fn source(&mut self, serial: u64) -> Option<&mut Source> {
        self.sources
            .iter_mut()
            .find(|source| source.serial == serial)
    }

    fn announce(&mut self, id: &str) {
        self.observers
            .retain(|observer| observer.send(id.to_owned()).is_ok());
    }

    fn owned(&mut self, owner: &str, id: &str) -> Result<&mut Attempt> {
        self.attempts
            .get_mut(id)
            .filter(|attempt| attempt.owner == owner)
            .ok_or_else(|| "Authentication attempt is unavailable".to_owned())
    }

    /// The save in progress for the login of a source.
    fn saving(&self, source: &Source) -> Option<&Attempt> {
        let login = source.login();
        let id = source.saving.as_ref().or_else(|| {
            self.sources
                .iter()
                .filter(|other| login.shared_with(other))
                .find_map(|other| other.saving.as_ref())
        })?;
        self.attempts.get(id)
    }

    /// Whether another source of the same login changes it.
    fn sibling_busy(&self, source: &Source) -> bool {
        let login = source.login();
        self.sources
            .iter()
            .filter(|other| login.shared_with(other))
            .any(|other| {
                other.mutating
                    || self
                        .attempts
                        .values()
                        .any(|attempt| attempt.source == other.serial && attempt.active())
            })
    }

    fn check_saving(&self, source: &Source, owner: &str) -> Result<()> {
        match self.saving(source) {
            None => Ok(()),
            Some(save) if save.owner != owner && save.active() => Err(BUSY.into()),
            Some(_) => Err(FINISHING.into()),
        }
    }

    /// Drops a stopped source once nothing writes for it.
    fn forget_retired(&mut self, serial: u64) {
        self.sources.retain(|source| {
            source.serial != serial || source.live() || source.saving.is_some() || source.mutating
        });
    }
}

struct Shared {
    options: Options,
    state: Mutex<State>,
}

#[derive(Clone)]
pub(crate) struct AuthenticationService(Arc<Shared>);

impl Default for AuthenticationService {
    fn default() -> Self {
        Self::new(Options::default())
    }
}

fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    elapsed.as_millis() as i64
}

/// Upstream takes only times in UTC.
fn time(value: &str) -> Result<i64> {
    if !value.ends_with('Z') {
        return Err("expected a UTC time".into());
    }
    millis(value)
}

fn until(time: i64) -> Duration {
    Duration::from_millis(u64::try_from(time - now()).unwrap_or_default())
}

fn expired() -> AuthStatus {
    AuthStatus::SignInRequired {
        reason: AuthSignInReason::Expired,
    }
}

fn unavailable(message: &str) -> Value {
    json!({"status": "unavailable", "message": message})
}

fn parse_status(answer: Value) -> Option<AuthStatus> {
    let status = serde_json::from_value(answer).ok()?;
    if let AuthStatus::Connected {
        expires_at: Some(at),
        ..
    } = &status
    {
        time(at).ok()?;
    }
    Some(status)
}

/// The credential of a source, or why there is none.
fn parse_credential(answer: Value) -> Option<Value> {
    if answer["status"] != "available" {
        return match parse_status(answer)? {
            AuthStatus::Connected { .. } => None,
            problem => serde_json::to_value(problem).ok(),
        };
    }
    let mut credential = json!({"status": "available", "value": answer.get("value")?});
    if let Some(at) = answer.get("expiresAt") {
        if time(at.as_str()?).ok()? <= now() {
            return serde_json::to_value(expired()).ok();
        }
        credential["expiresAt"] = at.clone();
    }
    Some(credential)
}

/// Whether a source may be registered like this.
fn check_registration(metadata: &AuthSourceMetadata, binding: Option<&str>) -> Result<()> {
    let methods = &metadata.methods;
    if (1..methods.len()).any(|at| methods[..at].iter().any(|own| own.id == methods[at].id)) {
        return Err("Duplicate authentication method".into());
    }
    if binding == Some("") {
        return Err("Authentication source credentialBindingKey must not be empty".into());
    }
    Ok(())
}

impl AuthenticationService {
    pub(crate) fn new(options: Options) -> Self {
        Self(Arc::new(Shared {
            options,
            state: Mutex::default(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("authentication mutex poisoned")
    }

    fn after(
        &self,
        delay: Duration,
        run: impl FnOnce(&Self, &mut State) + Send + 'static,
    ) -> Timer {
        let shared = Arc::downgrade(&self.0);
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(shared) = shared.upgrade() {
                let service = Self(shared);
                run(&service, &mut service.lock());
            }
        });
        Timer(task.abort_handle())
    }

    pub(crate) fn register(
        &self,
        plugin: &PluginRun,
        metadata: AuthSourceMetadata,
        binding: Option<String>,
        port: Arc<dyn SourcePort>,
    ) -> Result<()> {
        check_registration(&metadata, binding.as_deref())?;
        let mut state = self.lock();
        for source in &state.sources {
            if source.metadata.id != metadata.id {
                continue;
            }
            return Err(if source.live() {
                format!("Duplicate authentication source: {}", metadata.id)
            } else {
                "Authentication is finishing".into()
            });
        }
        state.next_serial += 1;
        let serial = state.next_serial;
        state.sources.push(Source {
            serial,
            metadata,
            binding,
            port,
            plugin: plugin.clone(),
            lifetime: Some(watch::channel(()).0),
            status: AuthStatus::Unavailable {
                message: "Checking authentication".into(),
            },
            expiry: None,
            checking: false,
            revision: 0,
            mutating: false,
            saving: None,
        });
        self.refresh(&mut state, serial);
        Ok(())
    }

    /// The plugin stopped. What it still saves stays its own until it answers.
    pub(crate) fn unregister(&self, plugin: &PluginRun) {
        let mut state = self.lock();
        let retired: Vec<_> = state
            .sources
            .iter_mut()
            .filter(|source| source.live() && source.plugin == *plugin)
            .map(|source| {
                source.lifetime = None;
                source.expiry = None;
                (source.serial, source.metadata.id.clone())
            })
            .collect();
        for (serial, id) in retired {
            state.forget_retired(serial);
            let attempts: Vec<_> = state
                .attempts
                .iter()
                .filter(|(_, attempt)| attempt.source == serial && attempt.active())
                .map(|(id, _)| id.clone())
                .collect();
            for attempt in attempts {
                let error = "Authentication source stopped; check its status before retrying";
                self.finish(
                    &mut state,
                    &attempt,
                    AuthAttemptState::Failed,
                    Some(error.into()),
                );
            }
            state.announce(&id);
        }
    }

    pub(crate) fn list(&self) -> Vec<AuthSource> {
        self.lock()
            .sources
            .iter()
            .filter(|source| source.live())
            .map(|source| AuthSource {
                metadata: source.metadata.clone(),
                status: source.status.clone(),
            })
            .collect()
    }

    /// The ids of the sources that change from now on.
    pub(crate) fn changes(&self) -> mpsc::UnboundedReceiver<String> {
        let (observer, changes) = mpsc::unbounded_channel();
        self.lock().observers.push(observer);
        changes
    }

    /// A plugin says that one of its sources changed.
    pub(crate) fn changed_by(&self, plugin: &PluginRun, id: &str) -> Result<()> {
        let mut state = self.lock();
        let source = state.live(id).filter(|source| source.plugin == *plugin);
        let login = source.ok_or("Unknown source")?.login();
        self.changed(&mut state, &login);
        Ok(())
    }

    /// Everyone with this login has to look again.
    fn changed(&self, state: &mut State, login: &Login) {
        let affected: Vec<_> = state
            .sources
            .iter()
            .filter(|source| {
                source.live() && (source.serial == login.source || login.shared_with(source))
            })
            .map(|source| (source.serial, source.metadata.id.clone()))
            .collect();
        for (serial, id) in affected {
            state.announce(&id);
            self.refresh(state, serial);
        }
    }

    fn refresh(&self, state: &mut State, serial: u64) {
        let Some(source) = state.source(serial).filter(|source| source.live()) else {
            return;
        };
        source.revision += 1;
        if !source.checking {
            source.checking = true;
            let service = self.clone();
            tokio::spawn(async move { service.check(serial).await });
        }
    }

    async fn probe(
        &self,
        port: &dyn SourcePort,
        operation: Operation,
        input: Value,
        mut lifetime: watch::Receiver<()>,
    ) -> Option<Value> {
        tokio::select! {
            biased;
            _ = lifetime.changed() => None,
            answer = tokio::time::timeout(self.0.options.probe, port.call(operation, input)) => {
                answer.ok().flatten()
            }
        }
    }

    async fn check(self, serial: u64) {
        loop {
            let (revision, port, lifetime) = {
                let mut state = self.lock();
                let Some(source) = state.source(serial) else {
                    return;
                };
                let Some(lifetime) = &source.lifetime else {
                    return;
                };
                (
                    source.revision,
                    Arc::clone(&source.port),
                    lifetime.subscribe(),
                )
            };
            let answer = self
                .probe(&*port, Operation::Status, json!({}), lifetime)
                .await;
            let mut status = answer
                .and_then(parse_status)
                .unwrap_or_else(|| AuthStatus::Error {
                    message: "Unable to check authentication".into(),
                });
            let mut state = self.lock();
            let Some(source) = state.source(serial).filter(|source| source.live()) else {
                return;
            };
            if source.revision != revision {
                continue;
            }
            source.checking = false;
            source.expiry = None;
            let expires = match &status {
                AuthStatus::Connected {
                    expires_at: Some(at),
                    ..
                } => time(at).ok(),
                _ => None,
            };
            if let Some(at) = expires {
                if at <= now() {
                    status = expired();
                } else {
                    source.expiry = Some(self.after(until(at), move |service, state| {
                        let Some(source) = state.source(serial).filter(|source| {
                            matches!(&source.status, AuthStatus::Connected { expires_at: Some(own), .. }
                                if time(own) == Ok(at))
                        }) else {
                            return;
                        };
                        source.status = expired();
                        let login = source.login();
                        service.changed(state, &login);
                    }));
                }
            }
            if source.status != status {
                source.status = status;
                let id = source.metadata.id.clone();
                state.announce(&id);
            }
            return;
        }
    }

    /// The credential of a source for another plugin. It never goes to a client.
    pub(crate) async fn acquire(&self, consumer: &str, request: AcquireRequest) -> Result<Value> {
        let result = self.acquire_credential(&request).await;
        let outcome = match &result {
            Ok(result) => result["status"].as_str().unwrap_or_default(),
            Err(_) => "format_mismatch",
        };
        tracing::info!(
            plugin_id = consumer,
            source_id = request.source_id,
            outcome,
            "Plugin authentication acquisition"
        );
        result
    }

    async fn acquire_credential(&self, request: &AcquireRequest) -> Result<Value> {
        let (login, port, lifetime) = {
            let state = self.lock();
            let source = state.live(&request.source_id);
            let Some((source, lifetime)) =
                source.and_then(|own| Some((own, own.lifetime.as_ref()?)))
            else {
                return Ok(unavailable(UNAVAILABLE));
            };
            match &source.metadata.credential_type {
                None => {
                    return Ok(unavailable(
                        "Authentication source does not provide credentials",
                    ));
                }
                Some(own) if *own != request.credential_type => {
                    return Err("Credential type mismatch".into());
                }
                Some(_) => {}
            }
            (
                source.login(),
                Arc::clone(&source.port),
                lifetime.subscribe(),
            )
        };
        let input = json!({"forceRefresh": request.force_refresh});
        let answer = self
            .probe(&*port, Operation::Acquire, input, lifetime)
            .await;
        let result = answer.and_then(parse_credential).unwrap_or_else(
            || json!({"status": "error", "message": "Unable to acquire authentication"}),
        );
        let mut state = self.lock();
        if !state
            .source(login.source)
            .is_some_and(|source| source.live())
        {
            return Ok(unavailable(UNAVAILABLE));
        }
        self.refresh(&mut state, login.source);
        if request.force_refresh || result["status"] != "available" {
            let siblings: Vec<_> = state
                .sources
                .iter()
                .filter(|source| login.shared_with(source))
                .map(|source| source.serial)
                .collect();
            for sibling in siblings {
                self.refresh(&mut state, sibling);
            }
        }
        Ok(result)
    }

    /// Starts to sign in, or returns the attempt that the same owner started before.
    pub(crate) fn start(
        &self,
        owner: &str,
        source_id: &str,
        method_id: &str,
        is_local_client: bool,
    ) -> Result<AuthAttempt> {
        let mut state = self.lock();
        let source = state.live(source_id).ok_or(UNAVAILABLE)?;
        if source.mutating {
            return Err(BUSY.into());
        }
        let running = state
            .attempts
            .values()
            .find(|attempt| attempt.source == source.serial && attempt.active());
        if let Some(attempt) = running {
            if attempt.owner != owner {
                return Err(BUSY.into());
            }
            return Ok(attempt.snapshot.clone());
        }
        state.check_saving(source, owner)?;
        if state.sibling_busy(source) {
            return Err(BUSY.into());
        }
        let methods = &source.metadata.methods;
        if !methods.iter().any(|method| method.id == method_id) {
            return Err("Unknown authentication method".into());
        }
        if state.attempts.len() >= MAX_ATTEMPTS {
            return Err("Too many authentication attempts; retry later".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        let limit = self.0.options.attempt;
        let snapshot = AuthAttempt {
            id: id.clone(),
            source_id: source_id.to_owned(),
            method_id: method_id.to_owned(),
            state: AuthAttemptState::Starting,
            deadline: iso(now() + limit.as_millis() as i64)?,
            step: None,
            prompt: None,
            error: None,
        };
        let port = Arc::clone(&source.port);
        let expiring = id.clone();
        let attempt = Attempt {
            snapshot: snapshot.clone(),
            owner: owner.to_owned(),
            plugin: source.plugin.clone(),
            source: source.serial,
            port: Arc::clone(&port),
            timer: Some(self.after(limit, move |service, state| {
                service.expire(state, &expiring);
            })),
            prompt_timer: None,
            retention: None,
            input: None,
            committed: false,
            observers: Vec::new(),
        };
        state.attempts.insert(id.clone(), attempt);
        drop(state);
        let service = self.clone();
        let input =
            json!({"attemptId": id, "methodId": method_id, "isLocalClient": is_local_client});
        let call = port.call(Operation::Authenticate, input);
        tokio::spawn(async move { service.settle(&id, call.await) });
        Ok(snapshot)
    }

    /// The flow of an attempt ended. Only a save can have changed the account, so nothing else
    /// announces a change.
    fn settle(&self, id: &str, answer: Option<Value>) {
        let mut state = self.lock();
        let Some(attempt) = state.attempts.get(id) else {
            return;
        };
        let (serial, active, committed) = (attempt.source, attempt.active(), attempt.committed);
        let mut saved = None;
        if let Some(source) = state.source(serial)
            && source.saving.as_deref() == Some(id)
        {
            source.saving = None;
            saved = Some(source.login());
        }
        state.forget_retired(serial);
        if active {
            let error = match answer {
                None => Some("Authentication failed; check source status and retry".to_owned()),
                Some(answer) => match answer["failure"].as_str() {
                    Some(failure) if (1..=1024).contains(&failure.encode_utf16().count()) => {
                        Some(failure.to_owned())
                    }
                    _ if committed => None,
                    _ => Some("Authentication completed without saving".to_owned()),
                },
            };
            let end = match error {
                Some(_) => AuthAttemptState::Failed,
                None => AuthAttemptState::Succeeded,
            };
            self.finish(&mut state, id, end, error);
        } else {
            self.retain(&mut state, id);
        }
        if let Some(login) = saved {
            self.changed(&mut state, &login);
        }
    }

    /// The attempt and what becomes of it.
    pub(crate) fn observe(
        &self,
        owner: &str,
        id: &str,
    ) -> Result<(AuthAttempt, mpsc::UnboundedReceiver<AuthAttempt>)> {
        let mut state = self.lock();
        let attempt = state.owned(owner, id)?;
        let (observer, updates) = mpsc::unbounded_channel();
        attempt.observers.push(observer);
        Ok((attempt.snapshot.clone(), updates))
    }

    fn expire(&self, state: &mut State, id: &str) {
        if state.attempts.get(id).is_some_and(Attempt::open) {
            self.finish(state, id, AuthAttemptState::Expired, None);
            state.attempts[id].port.cancel(id);
        }
    }

    /// A timer can be late.
    fn expire_if_due(&self, state: &mut State, id: &str) {
        let Some(attempt) = state.attempts.get(id) else {
            return;
        };
        let step = attempt.snapshot.step.as_ref();
        let ends = [
            Some(&attempt.snapshot.deadline),
            step.and_then(|step| step.expires_at.as_ref()),
        ];
        let due = ends
            .into_iter()
            .flatten()
            .any(|at| time(at).is_ok_and(|at| at <= now()));
        if due {
            self.expire(state, id);
        }
    }

    /// The attempt that a plugin works on.
    fn flow<'a>(
        &self,
        state: &'a mut State,
        plugin: &PluginRun,
        id: &str,
    ) -> Result<&'a mut Attempt> {
        self.expire_if_due(state, id);
        state
            .attempts
            .get_mut(id)
            .filter(|attempt| attempt.plugin == *plugin && attempt.open())
            .ok_or_else(|| INACTIVE.to_owned())
    }

    pub(crate) fn publish(&self, plugin: &PluginRun, id: &str, step: Value) -> Result<()> {
        self.publish_step(&mut self.lock(), plugin, id, step)
    }

    fn publish_step(
        &self,
        state: &mut State,
        plugin: &PluginRun,
        id: &str,
        step: Value,
    ) -> Result<()> {
        self.flow(state, plugin, id)?;
        let step: AuthStep = serde_json::from_value(step).map_err(|error| error.to_string())?;
        let expires = step.expires_at.as_deref().map(time).transpose()?;
        let attempt = self.flow(state, plugin, id)?;
        attempt.end_prompt();
        attempt.snapshot.state = AuthAttemptState::Waiting;
        attempt.snapshot.step = Some(step);
        attempt.snapshot.prompt = None;
        if let Some(at) = expires {
            if at <= now() {
                self.expire(state, id);
                return Ok(());
            }
            let expiring = id.to_owned();
            attempt.prompt_timer = Some(self.after(until(at), move |service, state| {
                service.expire_if_due(state, &expiring);
            }));
        }
        attempt.announce();
        Ok(())
    }

    /// Asks the person for something. The answer fails once the prompt ends without one.
    pub(crate) fn request_input(
        &self,
        plugin: &PluginRun,
        id: &str,
        step: Value,
    ) -> Result<oneshot::Receiver<String>> {
        let mut input = step["input"].clone();
        if !input.is_object() {
            return Err("expected an input".into());
        }
        input["id"] = uuid::Uuid::new_v4().to_string().into();
        let prompt: AuthPrompt =
            serde_json::from_value(input).map_err(|error| error.to_string())?;
        let mut state = self.lock();
        self.publish_step(&mut state, plugin, id, step)?;
        let attempt = self.flow(&mut state, plugin, id)?;
        let (answer, answered) = oneshot::channel();
        attempt.snapshot.prompt = Some(prompt);
        attempt.input = Some(answer);
        attempt.announce();
        Ok(answered)
    }

    pub(crate) fn input(
        &self,
        owner: &str,
        id: &str,
        prompt_id: &str,
        value: String,
    ) -> Result<AuthAttempt> {
        let mut state = self.lock();
        state.owned(owner, id)?;
        self.expire_if_due(&mut state, id);
        let attempt = state.owned(owner, id)?;
        let prompt = attempt.snapshot.prompt.as_ref();
        let input = if prompt.is_some_and(|prompt| prompt.id == prompt_id) {
            attempt.input.take()
        } else {
            None
        };
        let input = input.ok_or("Authentication prompt is stale")?;
        attempt.snapshot.prompt = None;
        let _ = input.send(value);
        attempt.announce();
        Ok(attempt.snapshot.clone())
    }

    /// From here on the credentials are being saved, which nothing takes back.
    pub(crate) fn admit_commit(&self, plugin: &PluginRun, id: &str) -> Result<()> {
        let mut state = self.lock();
        let serial = self.flow(&mut state, plugin, id)?.source;
        state.source(serial).ok_or(INACTIVE)?.saving = Some(id.to_owned());
        let finishing = id.to_owned();
        let timer = self.after(self.0.options.finalization, move |service, state| {
            let saving = state
                .attempts
                .get(&finishing)
                .is_some_and(|own| own.snapshot.state == AuthAttemptState::Finishing);
            if !saving {
                return;
            }
            let error = "Authentication save timed out; result unknown. Check source status";
            service.finish(
                state,
                &finishing,
                AuthAttemptState::Failed,
                Some(error.into()),
            );
            if let Some(login) = state.source(serial).map(|source| source.login()) {
                service.changed(state, &login);
            }
        });
        let attempt = self.flow(&mut state, plugin, id)?;
        attempt.end_prompt();
        attempt.timer = Some(timer);
        attempt.snapshot.state = AuthAttemptState::Finishing;
        attempt.snapshot.step = None;
        attempt.snapshot.prompt = None;
        attempt.announce();
        Ok(())
    }

    pub(crate) fn saved(&self, plugin: &PluginRun, id: &str) -> Result<()> {
        let mut state = self.lock();
        let saving = state
            .sources
            .iter()
            .any(|source| source.saving.as_deref() == Some(id));
        let attempt = state
            .attempts
            .get_mut(id)
            .filter(|attempt| saving && attempt.plugin == *plugin)
            .ok_or("Attempt is not finalizing")?;
        attempt.committed = true;
        Ok(())
    }

    pub(crate) fn cancel(&self, owner: &str, id: &str) -> Result<(AuthCancelOutcome, AuthAttempt)> {
        let mut state = self.lock();
        let attempt = state.owned(owner, id)?;
        let (active, snapshot) = (attempt.active(), attempt.snapshot.clone());
        let mut sources = state.sources.iter();
        if sources.any(|source| source.saving.as_deref() == Some(id)) {
            return Ok((AuthCancelOutcome::TooLate, snapshot));
        }
        if !active {
            return Ok((AuthCancelOutcome::Terminal, snapshot));
        }
        self.finish(&mut state, id, AuthAttemptState::Cancelled, None);
        let attempt = state.owned(owner, id)?;
        attempt.port.cancel(id);
        Ok((AuthCancelOutcome::Cancelled, attempt.snapshot.clone()))
    }

    /// Signs out. It goes on when nobody waits for it anymore.
    pub(crate) async fn disconnect(
        &self,
        owner: &str,
        source_id: &str,
        revoke: bool,
    ) -> Result<()> {
        let (login, port) = self.begin_disconnect(owner, source_id, revoke)?;
        let service = self.clone();
        let task = tokio::spawn(async move {
            let revoked = !revoke || port.call(Operation::Revoke, json!({})).await.is_some();
            let result = if !revoked {
                Err("Unable to revoke authentication; local login retained")
            } else if port.call(Operation::Disconnect, json!({})).await.is_some() {
                Ok(())
            } else if revoke {
                Err(
                    "Authentication was revoked, but the local login could not be cleared; disconnect to finish",
                )
            } else {
                Err("Unable to disconnect authentication")
            };
            let mut state = service.lock();
            if let Some(source) = state.source(login.source) {
                source.mutating = false;
            }
            state.forget_retired(login.source);
            service.changed(&mut state, &login);
            result.map_err(str::to_owned)
        });
        task.await.unwrap_or_else(|error| Err(error.to_string()))
    }

    fn begin_disconnect(
        &self,
        owner: &str,
        source_id: &str,
        revoke: bool,
    ) -> Result<(Login, Arc<dyn SourcePort>)> {
        let mut state = self.lock();
        let source = state.live(source_id).ok_or(UNAVAILABLE)?;
        state.check_saving(source, owner)?;
        if source.mutating || state.sibling_busy(source) {
            return Err(BUSY.into());
        }
        if revoke && !source.metadata.supports_revoke {
            return Err("Revocation is unavailable".into());
        }
        let (login, port) = (source.login(), Arc::clone(&source.port));
        let running = state
            .attempts
            .iter()
            .find(|(_, attempt)| attempt.source == login.source && attempt.active())
            .map(|(id, attempt)| (id.clone(), attempt.owner == owner));
        if let Some((id, own)) = running {
            if !own {
                return Err(BUSY.into());
            }
            self.finish(&mut state, &id, AuthAttemptState::Cancelled, None);
            port.cancel(&id);
        }
        if let Some(source) = state.source(login.source) {
            source.mutating = true;
        }
        Ok((login, port))
    }

    fn finish(&self, state: &mut State, id: &str, end: AuthAttemptState, error: Option<String>) {
        let Some(attempt) = state.attempts.get_mut(id) else {
            return;
        };
        attempt.end_prompt();
        attempt.timer = None;
        attempt.snapshot.state = end;
        attempt.snapshot.step = None;
        attempt.snapshot.prompt = None;
        attempt.snapshot.error = error;
        attempt.announce();
        self.retain(state, id);
    }

    /// Forgets the attempt after a while, but not while it saves.
    fn retain(&self, state: &mut State, id: &str) {
        let Some(attempt) = state.attempts.get_mut(id) else {
            return;
        };
        let ended = id.to_owned();
        attempt.retention = Some(self.after(self.0.options.retention, move |_, state| {
            let mut sources = state.sources.iter();
            if !sources.any(|source| source.saving.as_ref() == Some(&ended)) {
                state.attempts.remove(&ended);
            }
        }));
    }
}
