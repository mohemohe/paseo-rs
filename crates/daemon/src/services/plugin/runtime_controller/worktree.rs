//! Synchronous worktree lifecycle entry points for blocking workspace jobs.
//! Snapshot only running workers, releasing all locks before any plugin call.
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use paseo_core::paths::resolve_path_string;
use paseo_core::workspace_provisioning::validate_branch_slug;
use paseo_plugin_runtime::{LifecycleCapabilities, PluginError, WorktreeManagerMethod};
use serde_json::{Value, json};

use super::{PluginLogStream, PluginRuntimeController, PluginRuntimeState, Worker};

const BEFORE: &str = "worktree.create.before";
const AFTER: &str = "worktree.create.after";
pub(in crate::services::plugin) const HOOK_TIMEOUT: Duration = Duration::from_secs(30);
const MANAGER_TIMEOUT: Duration = Duration::from_secs(120);

// The agent and workspace creation paths share the home, but neither owns
// the daemon's plugin service. Never keep a daemon alive via this index.
static HOMES: LazyLock<Mutex<HashMap<PathBuf, Weak<PluginRuntimeController>>>> =
    LazyLock::new(Mutex::default);

pub(in crate::services::plugin) fn register(home: &Path, runtime: &Arc<PluginRuntimeController>) {
    let mut homes = HOMES.lock().unwrap_or_else(|e| e.into_inner());
    homes.retain(|_, runtime| runtime.strong_count() > 0);
    homes.insert(home.into(), Arc::downgrade(runtime));
}

pub(in crate::services::plugin) fn controller(home: &Path) -> Option<Arc<PluginRuntimeController>> {
    HOMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(home)?
        .upgrade()
}

/// The plugins for a new worktree, once every restarting required plugin is back.
pub(crate) fn worktree_create_plugins(
    home: &Path,
) -> Result<Option<Arc<PluginRuntimeController>>, String> {
    if let Some(runtime) = controller(home) {
        runtime.required.ready_blocking()?;
    }
    Ok(worktree_plugins(home))
}

pub(crate) fn worktree_plugins(home: &Path) -> Option<Arc<PluginRuntimeController>> {
    let runtime = controller(home)?;
    runtime
        .supports(|caps| {
            caps.hooks
                .iter()
                .any(|hook| matches!(hook.as_str(), BEFORE | AFTER))
                || caps.worktree_manager.is_some()
        })
        .then_some(runtime)
}

#[derive(Clone, Copy)]
pub(in crate::services::plugin) enum WorktreeCall {
    Hook(&'static str),
    Create,
    Restore,
    Remove,
    /// Asks an access authenticator who a connection is.
    Authenticate,
}

impl WorktreeCall {
    pub(in crate::services::plugin) fn name(self) -> &'static str {
        match self {
            Self::Hook(name) => name,
            Self::Create => "worktree.create",
            Self::Restore => "worktree.restore",
            Self::Remove => "worktree.remove",
            Self::Authenticate => "access.authenticate",
        }
    }

    fn supported(self, caps: &LifecycleCapabilities) -> bool {
        match self {
            Self::Hook(name) => caps.hooks.iter().any(|hook| hook == name),
            Self::Create => caps.worktree_manager.as_ref().is_some_and(|m| m.create),
            Self::Restore => caps.worktree_manager.as_ref().is_some_and(|m| m.restore),
            Self::Remove => caps.worktree_manager.as_ref().is_some_and(|m| m.remove),
            Self::Authenticate => !caps.access_authenticators.is_empty(),
        }
    }

    pub(in crate::services::plugin) fn failure(self, id: &str, message: &str) -> String {
        format!("Plugin {id} {} failed: {message}", self.name())
    }
}

impl Worker {
    pub(in crate::services::plugin) fn capabilities(&self) -> LifecycleCapabilities {
        match self {
            Self::Thread(runtime, _) => runtime.lifecycle_capabilities(),
            Self::Process(process) => process.lifecycle_capabilities(),
        }
    }

    fn worktree_call(
        &self,
        id: &str,
        call: WorktreeCall,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        self.invoke(id, call, payload, timeout)
            .map_err(|message| call.failure(id, &message))
    }

    pub(in crate::services::plugin) fn invoke(
        &self,
        id: &str,
        call: WorktreeCall,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        match self {
            Self::Process(process) => process.invoke_worktree(id, call, payload, timeout),
            Self::Thread(runtime, _) => match call {
                WorktreeCall::Hook(_) | WorktreeCall::Authenticate => {
                    runtime.invoke_hook(call.name(), payload, timeout)
                }
                WorktreeCall::Create => {
                    runtime.invoke_worktree_manager(WorktreeManagerMethod::Create, payload, timeout)
                }
                WorktreeCall::Restore => runtime.invoke_worktree_manager(
                    WorktreeManagerMethod::Restore,
                    payload,
                    timeout,
                ),
                WorktreeCall::Remove => {
                    runtime.invoke_worktree_manager(WorktreeManagerMethod::Remove, payload, timeout)
                }
            }
            .map_err(|error| describe_failure(id, call, error)),
        }
    }

    /// Sends the hook before returning, so later ones cannot overtake it.
    fn start_hook(
        &self,
        id: &str,
        name: &'static str,
        payload: Value,
    ) -> Result<BoxFuture<'static, Result<Option<Value>, String>>, String> {
        let failure = move |id: &str, error| describe_failure(id, WorktreeCall::Hook(name), error);
        match self {
            Self::Process(process) => Ok(Box::pin(process.start_hook(
                id,
                name,
                payload,
                HOOK_TIMEOUT,
            )?)),
            Self::Thread(runtime, _) => {
                let wait = runtime
                    .start_hook(name, payload)
                    .map_err(|error| failure(id, error))?;
                let id = id.to_owned();
                Ok(Box::pin(async move {
                    tokio::task::spawn_blocking(move || wait(HOOK_TIMEOUT))
                        .await
                        .map_err(|error| error.to_string())?
                        .map_err(|error| failure(&id, error))
                }))
            }
        }
    }
}

fn describe_failure(id: &str, call: WorktreeCall, error: PluginError) -> String {
    match error {
        PluginError::RpcHandler { message, .. } => message,
        PluginError::Transport { message }
            if message == "plugin lifecycle invocation timed out" =>
        {
            let operation = if matches!(call, WorktreeCall::Hook(_)) {
                "hook"
            } else {
                call.name()
            };
            format!("Plugin RPC timed out: {id}.{operation}")
        }
        _ => error.to_string(),
    }
}

impl PluginRuntimeController {
    fn supports(&self, predicate: impl Fn(&LifecycleCapabilities) -> bool) -> bool {
        self.states.lock().unwrap_or_else(|e| e.into_inner()).values().any(|state| {
            matches!(state, PluginRuntimeState::Running(plugin) if plugin.runtime.as_ref().is_some_and(|worker| predicate(&worker.capabilities())))
        })
    }

    pub(in crate::services::plugin) fn workers_for(
        &self,
        call: WorktreeCall,
    ) -> BTreeMap<String, Worker> {
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(id, state)| {
                let PluginRuntimeState::Running(plugin) = state else {
                    return None;
                };
                let worker = plugin.runtime.as_ref()?;
                call.supported(&worker.capabilities())
                    .then(|| (id.clone(), worker.clone()))
            })
            .collect()
    }

    /// Tells every plugin with the hook, without waiting. Needs a Tokio runtime.
    pub(in crate::services::plugin) fn emit(
        self: &Arc<Self>,
        hook: &'static str,
        payload: impl FnOnce() -> Value,
    ) {
        let workers = self.workers_for(WorktreeCall::Hook(hook));
        if workers.is_empty() {
            return;
        }
        let payload = payload();
        for (id, worker) in workers {
            let started = worker.start_hook(&id, hook, payload.clone());
            let runtime = Arc::downgrade(self);
            tokio::spawn(async move {
                let result = match started {
                    Ok(answer) => answer.await,
                    Err(error) => Err(error),
                };
                if let Err(error) = result
                    && let Some(runtime) = runtime.upgrade()
                {
                    runtime.append_log(
                        &id,
                        PluginLogStream::Stderr,
                        format!("Lifecycle hook {hook} failed: {error}"),
                    );
                }
            });
        }
    }

    pub(crate) fn has_worktree_managers(&self) -> bool {
        self.supports(|caps| WorktreeCall::Create.supported(caps))
    }

    pub(crate) fn run_worktree_create_before(&self, mut request: Value) -> Result<Value, String> {
        let call = WorktreeCall::Hook(BEFORE);
        for (id, worker) in self.workers_for(call) {
            if let Some(next) = worker.worktree_call(&id, call, request.clone(), HOOK_TIMEOUT)? {
                request = replacement(&request, next).map_err(|error| call.failure(&id, &error))?;
            }
            let path = validate_worktree_path(
                Path::new(request["path"].as_str().unwrap_or_default()),
                Path::new(request["repoRoot"].as_str().unwrap_or_default()),
                false,
            )
            .map_err(|error| call.failure(&id, &error))?;
            request["path"] = json!(path);
        }
        Ok(request)
    }

    pub(crate) fn run_worktree_create_after(&self, worktree: Value) -> Result<(), String> {
        let call = WorktreeCall::Hook(AFTER);
        let event = json!({ "worktree": worktree });
        for (id, worker) in self.workers_for(call) {
            worker.worktree_call(&id, call, event.clone(), HOOK_TIMEOUT)?;
        }
        Ok(())
    }

    pub(crate) fn try_worktree_managers_create(
        &self,
        request: Value,
    ) -> Result<Option<(String, String)>, String> {
        let call = WorktreeCall::Create;
        let workers = self.workers_for(call);
        let deadline = Instant::now() + MANAGER_TIMEOUT;
        for (id, worker) in workers {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Worktree creation manager budget expired".into());
            }
            if let Some(result) = worker.worktree_call(&id, call, request.clone(), remaining)? {
                if result["type"] == "created"
                    && let Some(path) = result["path"].as_str().filter(|p| !p.is_empty())
                {
                    return Ok(Some((id, path.into())));
                }
                return Err(call.failure(&id, "Invalid worktree.create result"));
            }
        }
        Ok(None)
    }

    pub(crate) fn worktree_restorer<'a>(
        &self,
        id: &'a str,
    ) -> Option<impl FnOnce(Value) -> Result<Option<String>, String> + use<'a>> {
        let call = WorktreeCall::Restore;
        let worker = {
            let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            let PluginRuntimeState::Running(plugin) = states.get(id)? else {
                return None;
            };
            plugin.runtime.clone()?
        };
        call.supported(&worker.capabilities())
            .then_some(move |request| {
                match worker.worktree_call(id, call, request, MANAGER_TIMEOUT)? {
                    None | Some(Value::Null) => Ok(None),
                    Some(result)
                        if result["type"] == "restored"
                            && result["path"].as_str().is_some_and(|p| !p.is_empty()) =>
                    {
                        Ok(result["path"].as_str().map(str::to_owned))
                    }
                    Some(_) => Err(call.failure(id, "Invalid worktree.restore result")),
                }
            })
    }

    pub(crate) fn try_worktree_managers_remove(
        &self,
        id: &str,
        request: Value,
    ) -> Result<bool, String> {
        let call = WorktreeCall::Remove;
        let Some(worker) = self.workers_for(call).remove(id) else {
            return Ok(false);
        };
        match worker.worktree_call(id, call, request, MANAGER_TIMEOUT)? {
            None => Ok(false),
            Some(result) if result["type"] == "removed" => Ok(true),
            Some(_) => Err(call.failure(id, "Invalid worktree.remove result")),
        }
    }
}

// The lifecycle schema strips unknown keys, including fields left over when
// changing kinds. Never merge a partial response into the previous request.
fn replacement(previous: &Value, mut next: Value) -> Result<Value, String> {
    const COMMON: &[&str] = &[
        "kind",
        "repoRoot",
        "sourceCheckout",
        "path",
        "branch",
        "slug",
    ];
    const CHANGE: &[&str] = &[
        "baseRef",
        "headRef",
        "headRepositoryOwner",
        "checkoutRefs",
        "pushRemoteUrl",
        "trackOriginHead",
    ];
    let invalid = |key: &str| format!("Invalid worktree.create.before request: {key}");
    let nonempty = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    for key in ["branch", "path"] {
        if !nonempty(&next[key]) {
            return Err(invalid(key));
        }
    }
    validate_branch_slug(next["slug"].as_str().unwrap_or_default())
        .map_err(|_| "Invalid worktree slug")?;
    if previous["repoRoot"] != next["repoRoot"]
        || previous["sourceCheckout"] != next["sourceCheckout"]
    {
        return Err("worktree.create.before hooks cannot change repoRoot or sourceCheckout".into());
    }
    let kind = next["kind"].as_str().ok_or_else(|| invalid("kind"))?;
    if kind != "checkout-branch" && !nonempty(&next["baseRef"]) {
        return Err(invalid("baseRef"));
    }
    let mut fields = COMMON.to_vec();
    match kind {
        "branch-off" => {
            fields.extend(["baseRef", "startPoint"]);
            if let Some(start) = next.get("startPoint") {
                if !nonempty(start) || Some(start) != previous.get("startPoint") {
                    return Err("worktree.create.before hooks cannot change startPoint".into());
                }
            } else if let Some(start) = previous.get("startPoint") {
                next["startPoint"] = start.clone();
            }
        }
        "checkout-branch" => {}
        "checkout-change-request" | "checkout-github-pr" => {
            fields.extend_from_slice(CHANGE);
            let number = if kind == "checkout-change-request" {
                if !next["forge"].is_string()
                    || next.get("headRepository").is_some_and(|v| !v.is_string())
                {
                    return Err(invalid("forge or headRepository"));
                }
                fields.extend(["forge", "headRepository"]);
                "changeRequestNumber"
            } else {
                "githubPrNumber"
            };
            fields.push(number);
            if next[number].as_u64().unwrap_or_default() == 0 {
                return Err(invalid(number));
            }
            if !nonempty(&next["headRef"]) {
                return Err(invalid("headRef"));
            }
            for key in ["headRepositoryOwner", "pushRemoteUrl"] {
                if next.get(key).is_some_and(|v| !v.is_string()) {
                    return Err(invalid(key));
                }
            }
            if next.get("trackOriginHead").is_some_and(|v| !v.is_boolean()) {
                return Err(invalid("trackOriginHead"));
            }
            if let Some(refs) = next.get_mut("checkoutRefs") {
                for entry in refs.as_array_mut().ok_or_else(|| invalid("checkoutRefs"))? {
                    if !entry["remoteRef"].is_string()
                        || entry.get("remoteName").is_some_and(|v| !v.is_string())
                    {
                        return Err(invalid("checkoutRefs"));
                    }
                    entry
                        .as_object_mut()
                        .unwrap()
                        .retain(|key, _| matches!(key.as_str(), "remoteName" | "remoteRef"));
                }
            }
        }
        _ => return Err(invalid("kind")),
    }
    next.as_object_mut()
        .unwrap()
        .retain(|key, _| fields.contains(&key.as_str()));
    Ok(next)
}

fn exists(path: &Path) -> Result<bool, String> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

pub(crate) fn validate_worktree_path(
    candidate: &Path,
    repo: &Path,
    allow_existing: bool,
) -> Result<PathBuf, String> {
    if !candidate.is_absolute() {
        return Err(format!(
            "The returned path is relative: {}. Use an absolute path.",
            candidate.display()
        ));
    }
    // Resolve the nearest existing parent first, including symlinked parents.
    let lexical = PathBuf::from(resolve_path_string(&candidate.to_string_lossy()));
    let mut parent = lexical.as_path();
    while !exists(parent)? {
        let Some(ancestor) = parent.parent() else {
            break;
        };
        parent = ancestor;
    }
    let mut normalized = parent.canonicalize().unwrap_or_else(|_| parent.to_owned());
    if parent != lexical {
        normalized.push(lexical.strip_prefix(parent).unwrap());
    }
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_owned());
    if normalized.parent().is_none() {
        return Err("The filesystem root cannot be a worktree destination".into());
    }
    if std::env::home_dir().is_some_and(|home| home.canonicalize().unwrap_or(home) == normalized) {
        return Err("The user's home directory cannot be a worktree destination".into());
    }
    if normalized == repo {
        return Err("The repository root cannot be a worktree destination".into());
    }
    if [&lexical, &normalized].iter().any(|path| {
        path.iter().any(|part| {
            if cfg!(windows) {
                part.eq_ignore_ascii_case(".git")
            } else {
                part == ".git"
            }
        })
    }) {
        return Err(format!(
            "The returned path is inside a .git directory: {}",
            normalized.display()
        ));
    }
    if repo.starts_with(&normalized) {
        return Err(format!(
            "The returned path is an ancestor of the repository: {}",
            normalized.display()
        ));
    }
    if !allow_existing && (exists(&normalized)? || exists(candidate)?) {
        return Err(format!(
            "The returned path already exists: {}. Paseo creates the returned path.",
            normalized.display()
        ));
    }
    Ok(normalized)
}
