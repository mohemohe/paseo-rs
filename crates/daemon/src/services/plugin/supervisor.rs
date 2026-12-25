//! One supervisor task per enabled server contribution. It is the sole owner
//! of the child and reaps it on exit.
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::future::{BoxFuture, Either, FutureExt, Shared, ready};
use paseo_agent::providers::{PLUGIN_PROTOCOL_VERSION, PluginConnection, PluginInput};
use paseo_plugin_runtime::{
    LifecycleCapabilities, LifecycleReply, PluginAuthenticationSourceMetadata, PluginError,
    PluginHostCommand, PluginHostEvent, PluginLogSink, PluginLogStream, PluginOutput,
    PluginProviderMetadata, PluginTunnelProviderMetadata, PluginUsageSourceMetadata,
    RpcMethodDescriptor, RuntimePluginBundle, default_permissions,
};
use paseo_protocol::DaemonPermission;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};

use super::SubscriptionRelease;
use super::caller::{self, Caller};
use super::paseo::PaseoDelivery;
use super::runtime_controller::WorktreeCall;
use super::subscriptions::Events;
use crate::router::{DeliveryCapabilities, OutboundFrame, SessionContext, outbound_channel};
use crate::services::agent::{AgentRequest, AgentService};
use crate::services::authentication::{AuthenticationService, Operation, PluginRun, SourcePort};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) enum Host {
    Search(Vec<PathBuf>),
    #[cfg(test)]
    InProcess,
}

impl Host {
    pub(super) fn discover() -> Self {
        if let Some(path) = std::env::var_os("PASEO_PLUGIN_HOST_BIN").filter(|s| !s.is_empty()) {
            return Self::Search(vec![PathBuf::from(path)]);
        }
        let Ok(exe) = std::env::current_exe() else {
            return Self::Search(Vec::new());
        };
        let name = format!("paseo-plugin-host{}", std::env::consts::EXE_SUFFIX);
        // mbx also runs test executables under <profile>/build/<crate>/<hash>/out.
        let mbx_profile = exe
            .ancestors()
            .find(|p| p.ends_with("build"))
            .and_then(|build| build.parent())
            .filter(|p| p.ends_with("debug") || p.ends_with("release"));
        Self::Search(
            exe.ancestors()
                .skip(1)
                .take(2)
                .chain(mbx_profile)
                .map(|base| base.join(&name))
                .collect(),
        )
    }

    // Recheck on each start so installing the missing host allows a plugin reload.
    pub(super) fn binary(&self) -> Result<Option<PathBuf>, String> {
        let paths = match self {
            Self::Search(paths) => paths,
            #[cfg(test)]
            Self::InProcess => return Ok(None),
        };
        if let Some(path) = paths.iter().find(|path| path.is_file()) {
            return Ok(Some(path.clone()));
        }
        let searched = if paths.is_empty() {
            "unable to determine the daemon executable directory".to_owned()
        } else {
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        Err(format!(
            "paseo-plugin-host not found (searched: {searched}). Install it beside the daemon executable or set PASEO_PLUGIN_HOST_BIN to its absolute path."
        ))
    }
}

#[cfg(all(test, unix))]
fn test_host_candidate(
    override_path: Option<std::ffi::OsString>,
    discovered: Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    if override_path.is_some_and(|path| !path.is_empty()) {
        discovered
    } else {
        Ok(discovered.ok().flatten())
    }
}

#[cfg(all(test, unix))]
#[test]
fn test_host_skips_missing_override_but_allows_empty_fallback() {
    let missing = || Err("missing host".to_owned());
    assert_eq!(test_host_candidate(None, missing()), Ok(None));
    assert_eq!(test_host_candidate(Some("".into()), missing()), Ok(None));
    assert_eq!(
        test_host_candidate(Some("gone".into()), missing()),
        missing()
    );
    let found = Ok(Some(PathBuf::from("host")));
    assert_eq!(
        test_host_candidate(Some("host".into()), found.clone()),
        found
    );
}

#[cfg(all(test, unix))]
pub(super) fn test_host(test_name: &str) -> Option<PathBuf> {
    match test_host_candidate(
        std::env::var_os("PASEO_PLUGIN_HOST_BIN"),
        Host::discover().binary(),
    ) {
        Ok(Some(path)) => return Some(path),
        Ok(None) => {}
        Err(error) => {
            eprintln!("skipping {test_name}: {error}");
            return None;
        }
    }

    let name = format!("paseo-plugin-host{}", std::env::consts::EXE_SUFFIX);
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let workspace = std::env::var("CARGO_MANIFEST_DIR")
        .ok()
        .map(|dir| PathBuf::from(dir).join("../../target"));
    let host = target
        .into_iter()
        .chain(workspace)
        .map(|dir| dir.join("debug").join(&name))
        .find(|path| path.is_file());
    if host.is_none() {
        eprintln!(
            "skipping {test_name}: paseo-plugin-host not built (run: MBX_DISPLAY=plain mbx build -j 3 -p paseo-plugin-runtime --bin paseo-plugin-host --locked)"
        );
    }
    host
}

// Shared across fresh supervisors (reload/enable).
pub(super) fn next_instance() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// What a caller of `method` needs. Only who manages the daemon hears that there is no such method.
pub(super) fn needed(
    methods: &[RpcMethodDescriptor],
    method: &str,
    subscription: bool,
) -> Vec<DaemonPermission> {
    methods
        .iter()
        .find(|own| own.name == method && own.subscription == subscription)
        .map_or_else(default_permissions, |own| own.permissions.clone())
}

enum Phase {
    Starting,
    Ready {
        generation: u64,
        methods: Vec<RpcMethodDescriptor>,
        lifecycle: LifecycleCapabilities,
        providers: Vec<PluginProviderMetadata>,
        usage_sources: Vec<PluginUsageSourceMetadata>,
        tunnel_providers: Vec<PluginTunnelProviderMetadata>,
        authentication_sources: Vec<PluginAuthenticationSourceMetadata>,
        #[cfg(test)]
        pid: u32,
    },
    Failed(String),
}

enum Reply {
    Rpc(Result<PluginOutput, PluginError>),
    Error(String),
    Stopped,
}

enum Call {
    Request(Request),
    Release(u64),
    ProviderConnect(ProviderConnect),
    ProviderInput(String, PluginInput),
    ProviderClose(String),
    Authentication(AuthenticationCall),
    /// Ends an earlier authentication call.
    AuthenticationCancel(PluginHostCommand),
}

/// No deadline ends it: a person can be part of it, and what is written cannot be taken back.
struct AuthenticationCall {
    request_id: u64,
    source_id: String,
    operation: Operation,
    input: Value,
    /// Gets the answer, or nothing when the call failed.
    reply: oneshot::Sender<Option<Value>>,
}

struct AuthenticationPort {
    source_id: String,
    next_id: Arc<AtomicU64>,
    /// Weak, since a registered source must not keep the process alive.
    calls: mpsc::WeakUnboundedSender<Call>,
}

impl SourcePort for AuthenticationPort {
    fn call(&self, operation: Operation, input: Value) -> BoxFuture<'static, Option<Value>> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        let call = Call::Authentication(AuthenticationCall {
            request_id,
            source_id: self.source_id.clone(),
            operation,
            input,
            reply,
        });
        if let Some(calls) = self.calls.upgrade() {
            let _ = calls.send(call);
        }
        let calls = self.calls.clone();
        let cancel = SubscriptionRelease::new(move || {
            if let Some(calls) = calls.upgrade() {
                let cancel = PluginHostCommand::AuthCancel { request_id };
                let _ = calls.send(Call::AuthenticationCancel(cancel));
            }
        });
        async move {
            let _cancel = cancel;
            answer.await.ok().flatten()
        }
        .boxed()
    }

    fn cancel(&self, attempt_id: &str) {
        if let Some(calls) = self.calls.upgrade() {
            let attempt_id = attempt_id.to_owned();
            let cancel = PluginHostCommand::AuthCancelAttempt { attempt_id };
            let _ = calls.send(Call::AuthenticationCancel(cancel));
        }
    }
}

struct ProviderConnect {
    connection_id: String,
    provider_id: String,
    request: Value,
    events: mpsc::UnboundedSender<Value>,
    /// Gets the capabilities the provider chose.
    reply: oneshot::Sender<Result<Vec<String>, String>>,
}

/// A provider connection inside the child. It ends with the child, which drops `events`.
struct ProviderLink {
    events: mpsc::UnboundedSender<Value>,
    /// Taken once the provider answered the connect request.
    connecting: Option<oneshot::Sender<Result<Vec<String>, String>>>,
    acceptances: BTreeMap<String, oneshot::Sender<Result<(), String>>>,
}

struct Request {
    generation: u64,
    request_id: u64,
    method: String,
    command: Box<PluginHostCommand>,
    caller: Option<Box<Caller>>,
    /// Limits what the plugin does for the call.
    session: Option<Box<SessionContext>>,
    events: Option<Events>,
    /// Gets what the plugin reports before it answers.
    reports: Option<mpsc::UnboundedSender<Value>>,
    deadline: Instant,
    reply: oneshot::Sender<Reply>,
}

/// What the daemon asks a plugin about the installation of its provider.
#[derive(Clone, Copy)]
pub(crate) enum InstallationCall {
    Inspect,
    CheckUpdates,
    Update,
}

/// What a plugin hears that uses the API of a call after the call.
const API_DISPOSED: &str = "Paseo API is disposed";

const AUTHENTICATION_FAILED: &str = "Authentication request failed";

enum Cancellation {
    Hook,
    Installation,
    Worktree,
}

struct Pending {
    cancellation: Option<Cancellation>,
    method: String,
    deadline: Instant,
    reports: Option<mpsc::UnboundedSender<Value>>,
    reply: oneshot::Sender<Reply>,
}

#[derive(Clone)]
pub(super) struct Process {
    phase: watch::Receiver<Phase>,
    next_id: Arc<AtomicU64>,
    calls: mpsc::UnboundedSender<Call>,
    stop: watch::Sender<Option<Instant>>,
    done: Shared<BoxFuture<'static, Result<(), String>>>,
}

fn lifecycle_reply(
    id: &str,
    reply: Result<Reply, oneshot::error::RecvError>,
) -> Result<Option<Value>, String> {
    match reply {
        Ok(Reply::Rpc(Ok(PluginOutput::Json(value)))) => Ok(value),
        Ok(Reply::Rpc(Ok(PluginOutput::Binary(_)))) => Err("expected JSON lifecycle result".into()),
        Ok(Reply::Rpc(Err(error))) => Err(error.to_string()),
        Ok(Reply::Error(message)) => Err(message),
        Ok(Reply::Stopped) | Err(_) => Err(format!("Plugin stopped: {id}")),
    }
}

impl Process {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start(
        path: PathBuf,
        bundle: RuntimePluginBundle,
        log: PluginLogSink,
        shutting_down: watch::Receiver<bool>,
        agent: Option<AgentService>,
        services: super::paseo::ServicesCell,
        settings_directory: Option<PathBuf>,
        events: Arc<super::EventSources>,
        authentication: AuthenticationService,
    ) -> Result<Self, String> {
        let (phase_tx, phase) = watch::channel(Phase::Starting);
        let (calls, requests) = mpsc::unbounded_channel();
        let (stop, desired) = watch::channel(None);
        let (ready, started) = oneshot::channel();
        let supervisor = Supervisor {
            agent,
            services,
            settings_directory,
            events,
            authentication,
            notifications: Default::default(),
            path,
            bundle,
            log,
            phase: phase_tx,
            stop: desired,
            shutting_down,
            calls: requests,
            ready: Some(ready),
            generation: next_instance(),
        };
        let done = tokio::spawn(supervisor.run())
            .map(|result| result.map_err(|e| format!("plugin supervisor failed: {e}"))?)
            .boxed()
            .shared();
        let process = Self {
            phase,
            next_id: Arc::new(AtomicU64::new(1)),
            calls,
            stop,
            done,
        };
        started
            .await
            .map_err(|_| "plugin host stopped before ready".to_string())??;
        Ok(process)
    }

    /// Observe worker failure without keeping the process alive. Yields the failure, if any.
    /// Initial readiness is announced when the controller publishes the catalog.
    pub(super) fn phase_changes(
        &self,
    ) -> impl futures_util::Stream<Item = Option<String>> + Send + 'static {
        let mut phase = self.phase.clone();
        phase.mark_unchanged();
        futures_util::stream::unfold(phase, |mut phase| async move {
            phase.changed().await.ok()?;
            let failure = match &*phase.borrow_and_update() {
                Phase::Failed(error) => Some(error.clone()),
                _ => None,
            };
            Some((failure, phase))
        })
    }

    pub(super) fn failure(&self) -> Option<String> {
        match &*self.phase.borrow() {
            Phase::Failed(error) => Some(error.clone()),
            _ => None,
        }
    }

    pub(super) fn finished(&self) -> bool {
        self.phase.has_changed().is_err()
    }

    #[cfg(test)]
    pub(super) fn pid(&self) -> Option<u32> {
        match &*self.phase.borrow() {
            Phase::Ready { pid, .. } => Some(*pid),
            _ => None,
        }
    }

    pub(super) fn lifecycle_capabilities(&self) -> LifecycleCapabilities {
        match &*self.phase.borrow() {
            Phase::Ready { lifecycle, .. } => lifecycle.clone(),
            _ => LifecycleCapabilities::default(),
        }
    }

    /// The providers with the process generation that registered them.
    pub(super) fn providers(&self) -> Vec<(u64, PluginProviderMetadata)> {
        match &*self.phase.borrow() {
            Phase::Ready {
                generation,
                providers,
                ..
            } => providers
                .iter()
                .map(|provider| (*generation, provider.clone()))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The sources with the process generation that registered them.
    pub(super) fn usage_sources(&self) -> Vec<(u64, PluginUsageSourceMetadata)> {
        match &*self.phase.borrow() {
            Phase::Ready {
                generation,
                usage_sources,
                ..
            } => usage_sources
                .iter()
                .map(|source| (*generation, source.clone()))
                .collect(),
            _ => Vec::new(),
        }
    }

    #[allow(dead_code)]
    pub(super) fn tunnel_providers(&self) -> Vec<PluginTunnelProviderMetadata> {
        match &*self.phase.borrow() {
            Phase::Ready {
                tunnel_providers, ..
            } => tunnel_providers.clone(),
            _ => Vec::new(),
        }
    }

    /// The run of the plugin and the accounts it signs in to.
    pub(super) fn authentication_sources(
        &self,
        id: &str,
    ) -> Option<(PluginRun, Vec<PluginAuthenticationSourceMetadata>)> {
        let phase = self.phase.borrow();
        let Phase::Ready {
            generation,
            authentication_sources,
            ..
        } = &*phase
        else {
            return None;
        };
        let run = PluginRun {
            id: id.to_owned(),
            instance: *generation,
        };
        Some((run, authentication_sources.clone()))
    }

    pub(super) fn authentication_port(&self, source_id: &str) -> Arc<dyn SourcePort> {
        Arc::new(AuthenticationPort {
            source_id: source_id.to_owned(),
            next_id: Arc::clone(&self.next_id),
            calls: self.calls.downgrade(),
        })
    }

    async fn provider_command(
        &self,
        id: &str,
        method: &str,
        build: impl FnOnce(u64) -> PluginHostCommand,
        timeout: Duration,
        reports: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Value, String> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        {
            let phase = self.phase.borrow();
            let Phase::Ready { generation, .. } = &*phase else {
                return Err(format!("Plugin is not available: {id}"));
            };
            self.calls
                .send(Call::Request(Request {
                    generation: *generation,
                    request_id,
                    method: method.to_owned(),
                    command: Box::new(build(request_id)),
                    caller: caller::current().map(Box::new),
                    session: None,
                    events: None,
                    reports,
                    deadline: Instant::now() + timeout,
                    reply,
                }))
                .map_err(|_| format!("Plugin is not available: {id}"))?;
        }
        match response.await {
            Ok(Reply::Rpc(Ok(PluginOutput::Json(value)))) => Ok(value.unwrap_or(Value::Null)),
            Ok(Reply::Rpc(Ok(PluginOutput::Binary(_)))) => {
                Err("expected JSON provider result".into())
            }
            Ok(Reply::Rpc(Err(PluginError::RpcHandler { message, .. }))) => Err(message),
            Ok(Reply::Rpc(Err(error))) => Err(error.to_string()),
            Ok(Reply::Error(message)) => Err(message),
            Ok(Reply::Stopped) | Err(_) => Err(format!("Plugin stopped: {id}")),
        }
    }

    pub(super) async fn provider_status(
        &self,
        id: &str,
        provider_id: &str,
        request: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let provider_id = provider_id.to_owned();
        self.provider_command(
            id,
            "provider.status",
            move |request_id| PluginHostCommand::ProviderStatus {
                request_id,
                provider_id,
                request,
            },
            timeout,
            None,
        )
        .await
    }

    pub(super) async fn provider_instance(
        &self,
        id: &str,
        provider_id: &str,
        request: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let provider_id = provider_id.to_owned();
        self.provider_command(
            id,
            "provider.instance",
            move |request_id| PluginHostCommand::ProviderInstance {
                request_id,
                provider_id,
                request,
            },
            timeout,
            None,
        )
        .await
    }

    pub(super) async fn provider_catalog_key(
        &self,
        id: &str,
        provider_id: &str,
        options: Value,
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        let provider_id = provider_id.to_owned();
        self.provider_command(
            id,
            "provider.catalog_key",
            move |request_id| PluginHostCommand::ProviderCatalogKey {
                request_id,
                provider_id,
                options,
            },
            timeout,
            None,
        )
        .await
        .map(|key| key.as_str().map(str::to_owned))
    }

    pub(super) async fn provider_catalog(
        &self,
        id: &str,
        provider_id: &str,
        options: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let provider_id = provider_id.to_owned();
        self.provider_command(
            id,
            "provider.catalog",
            move |request_id| PluginHostCommand::ProviderCatalog {
                request_id,
                provider_id,
                options,
            },
            timeout,
            None,
        )
        .await
    }

    pub(super) async fn provider_installation(
        &self,
        id: &str,
        provider_id: &str,
        call: InstallationCall,
        request: Value,
        timeout: Duration,
        reports: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Value, String> {
        let provider_id = provider_id.to_owned();
        let method = match call {
            InstallationCall::Inspect => "provider.installation.inspect",
            InstallationCall::CheckUpdates => "provider.installation.check_updates",
            InstallationCall::Update => "provider.installation.update",
        };
        let build = move |request_id| match call {
            InstallationCall::Inspect => PluginHostCommand::ProviderInstallationInspect {
                request_id,
                provider_id,
                request,
            },
            InstallationCall::CheckUpdates => PluginHostCommand::ProviderInstallationCheckUpdates {
                request_id,
                provider_id,
                request,
            },
            InstallationCall::Update => PluginHostCommand::ProviderInstallationUpdate {
                request_id,
                provider_id,
                request,
            },
        };
        self.provider_command(id, method, build, timeout, reports)
            .await
    }

    /// Connects to a provider for one agent session. Dropping the connection's inputs, or this
    /// future before it is done, closes it.
    pub(super) async fn connect_provider(
        &self,
        id: &str,
        provider_id: &str,
        request: Value,
        timeout: Duration,
    ) -> Result<PluginConnection, String> {
        let unavailable = || format!("Plugin is not available: {id}");
        let connection_id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let (events_tx, events) = mpsc::unbounded_channel();
        let (reply, connected) = oneshot::channel();
        {
            let phase = self.phase.borrow();
            if !matches!(&*phase, Phase::Ready { .. }) {
                return Err(unavailable());
            }
            self.calls
                .send(Call::ProviderConnect(ProviderConnect {
                    connection_id: connection_id.clone(),
                    provider_id: provider_id.to_owned(),
                    request,
                    events: events_tx,
                    reply,
                }))
                .map_err(|_| unavailable())?;
        }
        let close = {
            let (calls, connection_id) = (self.calls.clone(), connection_id.clone());
            SubscriptionRelease::new(move || {
                let _ = calls.send(Call::ProviderClose(connection_id));
            })
        };
        let capabilities = tokio::time::timeout(timeout, connected)
            .await
            .map_err(|_| format!("Provider '{provider_id}' did not connect in time"))?
            .map_err(|_| unavailable())??;
        let (inputs, mut pending) = mpsc::unbounded_channel();
        let calls = self.calls.clone();
        tokio::spawn(async move {
            let _close = close;
            while let Some(input) = pending.recv().await {
                let call = Call::ProviderInput(connection_id.clone(), input);
                if calls.send(call).is_err() {
                    break;
                }
            }
        });
        Ok(PluginConnection {
            capabilities,
            inputs,
            events,
        })
    }

    pub(super) async fn usage_discover(
        &self,
        id: &str,
        source_id: &str,
        scope: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let source_id = source_id.to_owned();
        self.provider_command(
            id,
            "usage.discover",
            move |request_id| PluginHostCommand::UsageDiscover {
                request_id,
                source_id,
                scope,
            },
            timeout,
            None,
        )
        .await
    }

    pub(super) async fn usage_fetch(
        &self,
        id: &str,
        source_id: &str,
        input: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let source_id = source_id.to_owned();
        self.provider_command(
            id,
            "usage.fetch",
            move |request_id| PluginHostCommand::UsageFetch {
                request_id,
                source_id,
                input,
            },
            timeout,
            None,
        )
        .await
    }

    pub(super) fn agent_instance(&self, require_hook: bool) -> Option<u64> {
        match &*self.phase.borrow() {
            Phase::Ready {
                generation,
                lifecycle,
                ..
            } if !require_hook
                || lifecycle
                    .hooks
                    .iter()
                    .any(|hook| hook == "agent.open.before") =>
            {
                Some(*generation)
            }
            _ => None,
        }
    }

    pub(super) async fn invoke_agent(
        &self,
        id: &str,
        instance: u64,
        call: super::agent_tools::AgentCall,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        use super::agent_tools::AgentCall;
        let unavailable = || format!("Plugin is not available: {id}");
        if self.agent_instance(false) != Some(instance) {
            return Err(unavailable());
        }
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        let (method, command) = match call {
            AgentCall::Open => (
                "agent.open",
                PluginHostCommand::AgentOpen {
                    request_id,
                    payload,
                },
            ),
            AgentCall::Call => (
                "agent.tool.call",
                PluginHostCommand::AgentToolCall {
                    request_id,
                    payload,
                },
            ),
            AgentCall::Detach => (
                "agent.tool.detach",
                PluginHostCommand::AgentToolDetach {
                    request_id,
                    payload,
                },
            ),
        };
        self.calls
            .send(Call::Request(Request {
                generation: instance,
                request_id,
                method: method.into(),
                command: Box::new(command),
                caller: caller::current().map(Box::new),
                session: None,
                events: None,
                reports: None,
                deadline: Instant::now() + timeout,
                reply,
            }))
            .map_err(|_| unavailable())?;
        match response.await {
            Ok(Reply::Rpc(Ok(PluginOutput::Json(value)))) => Ok(value),
            Ok(Reply::Error(message)) => Err(message),
            Ok(Reply::Stopped) | Err(_) => Err(unavailable()),
            Ok(Reply::Rpc(Err(error))) => Err(error.to_string()),
            Ok(Reply::Rpc(Ok(PluginOutput::Binary(_)))) => {
                Err("expected JSON lifecycle result".into())
            }
        }
    }

    /// Called by the blocking workspace provisioner. The supervisor still owns
    /// the deadline and process generation, just as for ordinary RPCs.
    pub(super) fn invoke_worktree(
        &self,
        id: &str,
        call: WorktreeCall,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        let response = self.send_worktree(id, call, payload, timeout)?;
        lifecycle_reply(id, response.blocking_recv())
    }

    /// Sends a hook behind the earlier ones, then waits for its answer.
    pub(super) fn start_hook(
        &self,
        id: &str,
        name: &'static str,
        payload: Value,
        timeout: Duration,
    ) -> Result<impl Future<Output = Result<Option<Value>, String>> + Send + 'static + use<>, String>
    {
        let response = self.send_worktree(id, WorktreeCall::Hook(name), payload, timeout)?;
        let id = id.to_owned();
        Ok(async move { lifecycle_reply(&id, response.await) })
    }

    fn send_worktree(
        &self,
        id: &str,
        call: WorktreeCall,
        payload: Value,
        timeout: Duration,
    ) -> Result<oneshot::Receiver<Reply>, String> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        {
            let phase = self.phase.borrow();
            let Phase::Ready { generation, .. } = &*phase else {
                return Err(format!("Plugin is not available: {id}"));
            };
            let command = match call {
                WorktreeCall::Hook(_) | WorktreeCall::Authenticate => PluginHostCommand::Hook {
                    request_id,
                    name: call.name().into(),
                    payload,
                },
                WorktreeCall::Create => PluginHostCommand::WorktreeCreate {
                    request_id,
                    payload,
                },
                WorktreeCall::Restore => PluginHostCommand::WorktreeRestore {
                    request_id,
                    payload,
                },
                WorktreeCall::Remove => PluginHostCommand::WorktreeRemove {
                    request_id,
                    payload,
                },
            };
            self.calls
                .send(Call::Request(Request {
                    generation: *generation,
                    request_id,
                    method: match call {
                        WorktreeCall::Hook(_) => "hook",
                        _ => call.name(),
                    }
                    .into(),
                    command: Box::new(command),
                    caller: caller::current().map(Box::new),
                    session: None,
                    events: None,
                    reports: None,
                    deadline: Instant::now() + timeout,
                    reply,
                }))
                .map_err(|_| format!("Plugin is not available: {id}"))?;
        }
        Ok(response)
    }

    /// See [`super::runtime_controller::PluginRuntimeController::call_permissions`].
    pub(super) fn call_permissions(
        &self,
        method: &str,
        subscription: bool,
    ) -> Option<Vec<DaemonPermission>> {
        let phase = self.phase.borrow();
        let Phase::Ready { methods, .. } = &*phase else {
            return None;
        };
        Some(needed(methods, method, subscription))
    }

    pub(super) async fn invoke(
        &self,
        id: &str,
        method: &str,
        input: Option<Value>,
        session: Option<SessionContext>,
        timeout: Duration,
    ) -> Result<PluginOutput, String> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.request(id, method, input, session, timeout, request_id, None)
            .await
    }

    pub(super) async fn subscribe(
        &self,
        id: &str,
        method: &str,
        input: Option<Value>,
        session: Option<SessionContext>,
        timeout: Duration,
        events: Events,
    ) -> Result<SubscriptionRelease, String> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let calls = self.calls.clone();
        // Dropping the setup future before acknowledgement also unsubscribes.
        // Queue release alongside requests so a later invoke observes the abort.
        let release = SubscriptionRelease::new(move || {
            let _ = calls.send(Call::Release(request_id));
        });
        self.request(
            id,
            method,
            input,
            session,
            timeout,
            request_id,
            Some(events),
        )
        .await?;
        Ok(release)
    }

    #[allow(clippy::too_many_arguments)]
    async fn request(
        &self,
        id: &str,
        method: &str,
        input: Option<Value>,
        session: Option<SessionContext>,
        timeout: Duration,
        request_id: u64,
        events: Option<Events>,
    ) -> Result<PluginOutput, String> {
        let (reply, response) = oneshot::channel();
        {
            // Keep the read guard through enqueue. After publishing failure
            // the supervisor can reject every remaining call for this child.
            let phase = self.phase.borrow();
            let Phase::Ready {
                generation,
                methods,
                ..
            } = &*phase
            else {
                return Err(format!("Plugin is not available: {id}"));
            };
            if !methods
                .iter()
                .any(|m| m.name == method && m.subscription == events.is_some())
            {
                let kind = if events.is_some() {
                    "subscription"
                } else {
                    "RPC"
                };
                return Err(format!("Plugin {id} does not contribute {kind} {method}"));
            }
            self.calls
                .send(Call::Request(Request {
                    generation: *generation,
                    request_id,
                    method: method.to_owned(),
                    command: Box::new(if events.is_some() {
                        PluginHostCommand::Subscribe {
                            request_id,
                            method: method.into(),
                            input,
                        }
                    } else {
                        PluginHostCommand::Invoke {
                            request_id,
                            method: method.into(),
                            input,
                        }
                    }),
                    caller: caller::current().map(Box::new),
                    session: session.map(Box::new),
                    events,
                    reports: None,
                    deadline: Instant::now() + timeout,
                    reply,
                }))
                .map_err(|_| format!("Plugin is not available: {id}"))?;
        }
        match response.await {
            Ok(Reply::Rpc(result)) => result.map_err(|e| e.to_string()),
            Ok(Reply::Error(message)) => Err(message),
            Ok(Reply::Stopped) | Err(_) => Err(format!("Plugin stopped: {id}")),
        }
    }

    pub(super) fn shutdown(
        &self,
        deadline: Instant,
    ) -> Shared<BoxFuture<'static, Result<(), String>>> {
        self.stop.send_if_modified(|stop| {
            if stop.is_some_and(|old| old <= deadline) {
                return false;
            }
            *stop = Some(deadline);
            true
        });
        self.done.clone()
    }
}

struct Supervisor {
    notifications: super::notifications::Dispatcher,
    agent: Option<AgentService>,
    services: super::paseo::ServicesCell,
    /// `<paseo_home>/plugin-settings/<pluginId>`, sent with `initialize`.
    settings_directory: Option<PathBuf>,
    events: Arc<super::EventSources>,
    authentication: AuthenticationService,
    path: PathBuf,
    bundle: RuntimePluginBundle,
    log: PluginLogSink,
    phase: watch::Sender<Phase>,
    stop: watch::Receiver<Option<Instant>>,
    shutting_down: watch::Receiver<bool>,
    calls: mpsc::UnboundedReceiver<Call>,
    ready: Option<oneshot::Sender<Result<(), String>>>,
    generation: u64,
}

pub(super) async fn append_timeline(
    agent: Option<AgentService>,
    plugin_id: String,
    agent_id: String,
    item: paseo_protocol::AgentTimelineAppendItem,
) -> Result<paseo_protocol::AgentTimelineCursor, String> {
    let plugin_id = paseo_protocol::PluginId::new(plugin_id)?;
    let agent = agent.ok_or("Plugin has no daemon connection")?;
    let (seq, epoch) = agent
        .append_timeline(Some(&plugin_id), &agent_id, item, true)
        .await?;
    Ok(paseo_protocol::AgentTimelineCursor { seq, epoch })
}

/// Runs an existing `AgentService` request through the same handler a
/// full-featured modern client uses, and returns the session messages it
/// emitted for that request.
async fn plugin_agent_messages(
    agent: &AgentService,
    request: AgentRequest,
) -> Result<Vec<Value>, String> {
    let (cancel, disconnect) = watch::channel(false);
    let (outbound, mut frames) = outbound_channel(32, disconnect.clone());
    let ctx = SessionContext::new(0, outbound, disconnect);
    ctx.set_owned_subscriptions(true);
    ctx.set_delivery_capabilities(DeliveryCapabilities {
        background_agents: true,
        agent_active_turn_behaviors: true,
        timeline_rewind_operations: true,
        timeline_notifications: true,
        plugin_timeline_items: true,
        timeline_provider_switches: true,
        reasoning_merge_enum: true,
        workspace_waiting_status: true,
        workspace_archive_warnings: true,
        projectless_workspaces: true,
        ..Default::default()
    });
    agent.handle(&ctx, request).await;
    let mut messages = Vec::new();
    while let Ok(frame) = frames.try_recv() {
        let OutboundFrame::Text(text) = frame else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("Invalid plugin API response: {error}"))?;
        if let Some(message) = value.get("message") {
            messages.push(message.clone());
        }
    }
    drop(cancel);
    Ok(messages)
}

const DEFAULT_TIMELINE_REFETCH_TIMEOUT_MS: f64 = 60_000.0;

/// Upstream `DaemonClient.fetchAgentTimeline` passes `options.timeout` (milliseconds,
/// default 60s, `<= 0` disables the deadline) to `sendRequest`, which rejects with
/// `No response to fetch_agent_timeline_request after <ms>ms`.
pub(super) fn refetch_timeout(
    options: &mut serde_json::Map<String, Value>,
) -> Result<Option<(Duration, String)>, String> {
    let milliseconds = match options.remove("timeout") {
        None | Some(Value::Null) => DEFAULT_TIMELINE_REFETCH_TIMEOUT_MS,
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| "Timeline refetch timeout must be a number".to_owned())?,
        Some(_) => return Err("Timeline refetch timeout must be a number".into()),
    };
    if milliseconds <= 0.0 {
        return Ok(None);
    }
    let Some(duration) = Duration::try_from_secs_f64(milliseconds / 1000.0).ok() else {
        return Ok(None);
    };
    Ok(Some((duration, format!("{milliseconds}"))))
}

pub(super) async fn refetch_timeline(
    agent: Option<AgentService>,
    agent_id: String,
    options: Value,
) -> Result<Value, String> {
    let agent = agent.ok_or("Plugin has no daemon connection")?;
    let Value::Object(mut object) = options else {
        return Err("Timeline refetch options must be an object".into());
    };
    let request_id = match object.get("requestId") {
        Some(Value::String(request_id)) => request_id.clone(),
        None | Some(Value::Null) => uuid::Uuid::new_v4().to_string(),
        Some(_) => return Err("Timeline refetch requestId must be a string".into()),
    };
    let timeout = refetch_timeout(&mut object)?;
    object.insert("requestId".into(), Value::String(request_id));
    object.insert("agentId".into(), Value::String(agent_id));
    let request: paseo_protocol::FetchAgentTimelineRequestPayload =
        serde_json::from_value(Value::Object(object))
            .map_err(|error| format!("Invalid timeline refetch options: {error}"))?;
    let request = AgentRequest::FetchTimeline(Box::new(request));
    let messages = match timeout {
        Some((duration, milliseconds)) => {
            let started = tokio::time::Instant::now();
            match tokio::time::timeout(duration, plugin_agent_messages(&agent, request)).await {
                Ok(result) if started.elapsed() < duration => result?,
                Ok(_) | Err(_) => {
                    return Err(format!(
                        "No response to fetch_agent_timeline_request after {milliseconds}ms"
                    ));
                }
            }
        }
        None => plugin_agent_messages(&agent, request).await?,
    };
    for message in messages {
        if message.get("type").and_then(Value::as_str) == Some("fetch_agent_timeline_response") {
            let payload = message.get("payload").cloned().unwrap_or(Value::Null);
            if let Some(error) = payload
                .get("error")
                .and_then(Value::as_str)
                .filter(|error| !error.is_empty())
            {
                return Err(error.to_owned());
            }
            return Ok(payload);
        }
    }
    Err("No fetch_agent_timeline_response from daemon".into())
}

pub(super) async fn send_agent_message(
    agent: Option<AgentService>,
    agent_id: String,
    text: String,
    options: Option<Value>,
) -> Result<(), String> {
    let agent = agent.ok_or("Plugin has no daemon connection")?;
    let mut object = match options {
        Some(Value::Object(object)) => object,
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(_) => return Err("Send options must be an object".into()),
    };
    object.insert(
        "requestId".into(),
        Value::String(uuid::Uuid::new_v4().to_string()),
    );
    object.insert("agentId".into(), Value::String(agent_id));
    object.insert("text".into(), Value::String(text));
    // Upstream omits an empty messageId from the wire (`...(messageId ? { messageId } : {})`),
    // so the daemon treats it as a fresh send instead of reusing one dedupe key.
    let missing_message_id = match object.get("messageId") {
        None | Some(Value::Null) => true,
        Some(Value::String(message_id)) => message_id.is_empty(),
        Some(_) => false,
    };
    if missing_message_id {
        object.insert(
            "messageId".into(),
            Value::String(uuid::Uuid::new_v4().to_string()),
        );
    }
    let request: paseo_protocol::SendAgentMessageRequestPayload =
        serde_json::from_value(Value::Object(object))
            .map_err(|error| format!("Invalid send options: {error}"))?;
    let messages = plugin_agent_messages(&agent, AgentRequest::Send(Box::new(request))).await?;
    for message in messages {
        if message.get("type").and_then(Value::as_str) == Some("send_agent_message_response") {
            if message
                .pointer("/payload/accepted")
                .and_then(Value::as_bool)
                == Some(true)
            {
                return Ok(());
            }
            let error = message
                .pointer("/payload/error")
                .and_then(Value::as_str)
                .unwrap_or("sendAgentMessage rejected");
            return Err(error.to_owned());
        }
    }
    Err("No send_agent_message_response from daemon".into())
}

pub(super) async fn respond_to_permission(
    agent: Option<AgentService>,
    agent_id: String,
    permission_request_id: String,
    response: paseo_protocol::AgentPermissionResponse,
) -> Result<(), String> {
    let agent = agent.ok_or("Plugin has no daemon connection")?;
    // Upstream `respondToPermission` is fire-and-forget, but `AgentManager.requireAgent`
    // rejects an unknown live agent (`Unknown agent '<id>'`). Match that cheap check here
    // so the plugin can see the error without waiting for the provider round-trip.
    if !agent.has_live_agent(&agent_id).await {
        return Err(format!("Unknown agent '{agent_id}'"));
    }
    let request = AgentRequest::PermissionResponse {
        agent_id,
        request_id: permission_request_id,
        response,
    };
    // Upstream `respondToPermission` resolves once the response has been sent to the
    // daemon and does not wait for `agent_permission_resolved`.
    tokio::spawn(async move {
        let _ = plugin_agent_messages(&agent, request).await;
    });
    Ok(())
}

impl Supervisor {
    fn desired(&self) -> bool {
        self.stop.borrow().is_none() && !*self.shutting_down.borrow() && !self.calls.is_closed()
    }

    async fn run(mut self) -> Result<(), String> {
        if !self.desired() {
            return Ok(());
        }
        let mut pending = BTreeMap::new();
        let result = self.run_child(&mut pending).await;
        if let Some(ready) = self.ready.take() {
            // Startup errors (including invalid contributions) are
            // reported directly to install, never retried as crashes.
            let _ = ready.send(Err(result
                .err()
                .unwrap_or_else(|| "plugin start cancelled".into())));
            return Ok(());
        }
        if !self.desired() {
            self.reject(pending, None);
            return result;
        }

        let error = PluginError::WorkerExited {
            plugin_id: self.bundle.plugin_id.clone(),
        };
        let detail = result.err().unwrap_or_else(|| "unexpected shutdown".into());
        self.log.emit(
            PluginLogStream::Stderr,
            format!("[paseo] {error} ({detail})"),
        );
        self.phase.send_replace(Phase::Failed(error.to_string()));
        self.authentication.unregister(&self.plugin_run());
        self.reject(pending, Some(error));
        Ok(())
    }

    fn reject(&mut self, pending: BTreeMap<u64, Pending>, error: Option<PluginError>) {
        let reject = |sender: oneshot::Sender<Reply>| {
            let _ = sender.send(match &error {
                Some(error) => Reply::Rpc(Err(error.clone())),
                None => Reply::Stopped,
            });
        };
        for call in pending.into_values() {
            reject(call.reply);
        }
        while let Ok(call) = self.calls.try_recv() {
            if let Call::Request(request) = call {
                reject(request.reply);
            }
        }
    }

    fn plugin_run(&self) -> PluginRun {
        PluginRun {
            id: self.bundle.plugin_id.clone(),
            instance: self.generation,
        }
    }

    /// What the plugin wants for its sources or from those of others. It learns that a request
    /// failed, but not why.
    fn authentication_request(
        &self,
        operation: &str,
        input: Value,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static + use<> {
        let service = &self.authentication;
        let run = self.plugin_run();
        let attempt = input["attemptId"].as_str().unwrap_or_default();
        let step = || input["step"].clone();
        let done = |result: Result<(), String>| Either::Left(ready(result.map(|()| Value::Null)));
        match operation {
            "acquire" => {
                let service = service.clone();
                Either::Right(Either::Left(async move {
                    let request = serde_json::from_value(input).map_err(|e| e.to_string())?;
                    service.acquire(&run.id, request).await
                }))
            }
            "input" => {
                let answer = service.request_input(&run, attempt, step());
                Either::Right(Either::Right(async move {
                    let answer = answer?.await;
                    answer.map(Value::String).map_err(|e| e.to_string())
                }))
            }
            "changed" => {
                let source = input["sourceId"].as_str().unwrap_or_default();
                done(service.changed_by(&run, source))
            }
            "publish" => done(service.publish(&run, attempt, step())),
            "commit" => done(service.admit_commit(&run, attempt)),
            "saved" => done(service.saved(&run, attempt)),
            _ => done(Err("Unknown authentication operation".into())),
        }
    }

    async fn run_child(&mut self, pending: &mut BTreeMap<u64, Pending>) -> Result<(), String> {
        let mut command = Command::new(&self.path);
        paseo_core::bounded_command::configure_background_command(command.as_std_mut());
        crate::services::process::strip_daemon_password(command.as_std_mut());
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("failed to start {}: {e}", self.path.display()))?;
        #[cfg(test)]
        let pid = child.id().unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let stderr = tokio::spawn(drain_stderr(child.stderr.take().unwrap(), self.log.clone()));
        // A blocked pipe write must never prevent reading events, enforcing
        // a deadline, or killing the child.
        let (commands, rx) = mpsc::unbounded_channel();
        let _ = commands.send(PluginHostCommand::initialize_for_daemon(
            &self.bundle.plugin_id,
            self.bundle.clone(),
            self.settings_directory.clone(),
            super::paseo::server_id(&self.services),
        ));
        let mut writer = tokio::spawn(write_commands(stdin, rx));
        let mut initialized = false;
        let mut stopping = None;
        let mut shutdown_complete = false;
        let mut exited = None;
        // Scoped to this generation. EOF on each event stream also notifies
        // the session when the child dies without a subscription.closed.
        // A slow database or subscriber must not stall the child watchdog.
        // Dropping the set cancels outstanding work when the worker exits.
        let mut host_calls = tokio::task::JoinSet::new();
        let paseo_host = {
            let delivery_commands = commands.clone();
            Arc::new(super::paseo::PaseoHost::new(
                Arc::clone(&self.services),
                self.bundle.plugin_id.clone(),
                Arc::new(move |delivery| {
                    let command = match delivery {
                        PaseoDelivery::Subscribed {
                            subscription_id,
                            result,
                        } => PluginHostCommand::PaseoSubscribeResult {
                            subscription_id,
                            result,
                        },
                        PaseoDelivery::Event {
                            subscription_id,
                            event,
                        } => PluginHostCommand::PaseoEvent {
                            subscription_id,
                            event,
                        },
                        PaseoDelivery::Closed {
                            subscription_id,
                            error,
                        } => PluginHostCommand::PaseoSubscriptionClosed {
                            subscription_id,
                            error,
                        },
                    };
                    delivery_commands.send(command).is_ok()
                }),
            ))
        };
        let mut subscriptions = BTreeMap::<u64, Events>::new();
        // What the plugin does for the calls that are not over.
        let mut scopes = BTreeMap::<u64, Arc<super::paseo::PaseoHost>>::new();
        let mut links = BTreeMap::<String, ProviderLink>::new();
        let mut next_acceptance = 0_u64;
        let mut auth_calls = BTreeMap::<u64, oneshot::Sender<Option<Value>>>::new();
        let mut auth_requests = BTreeMap::<u64, tokio::task::AbortHandle>::new();
        let mut auth_changes = self.authentication.changes();
        let init_deadline = Instant::now() + INITIALIZE_TIMEOUT;
        let mut reason = None;
        loop {
            scopes.retain(|id, _| pending.contains_key(id) || subscriptions.contains_key(id));
            let first = pending
                .iter()
                .min_by_key(|(_, p)| p.deadline)
                .map(|(&id, p)| (id, p.deadline));
            let deadline = stopping
                .or_else(|| (!initialized).then_some(init_deadline))
                .or_else(|| first.map(|(_, at)| at));
            tokio::select! {
                biased;
                changed = self.stop.changed() => {
                    if changed.is_err() { break; }
                    if stopping.is_none() {
                        self.authentication.unregister(&self.plugin_run());
                        for (request_id, request) in std::mem::take(&mut auth_requests) {
                            request.abort();
                            let result = Err(AUTHENTICATION_FAILED.to_owned());
                            let _ = commands.send(PluginHostCommand::AuthResponse { request_id, result });
                        }
                        let _ = commands.send(PluginHostCommand::Shutdown { request_id: 0 });
                        self.reject(std::mem::take(pending), None);
                    }
                    stopping = *self.stop.borrow_and_update();
                }
                _ = self.shutting_down.changed(), if !initialized && stopping.is_none() => break,
                _ = sleep_until(deadline.unwrap_or(init_deadline)), if deadline.is_some() => {
                    if stopping.is_some() {
                        reason = Some("plugin shutdown timed out".to_string());
                    } else if let Some((id, _)) = first {
                        let call = pending.remove(&id).unwrap();
                        let message = format!("Plugin RPC timed out: {}.{}", self.bundle.plugin_id, call.method);
                        self.log.emit(PluginLogStream::Stderr, format!("[paseo] {message}"));
                        let _ = call.reply.send(Reply::Error(message));
                        // Cancellation is best effort. Late replies have no pending entry.
                        if subscriptions.remove(&id).is_some() {
                            let _ = commands.send(PluginHostCommand::Release { subscription_id: id });
                        }
                        if let Some(kind) = call.cancellation {
                            let _ = commands.send(match kind {
                                Cancellation::Hook => PluginHostCommand::HookCancel { request_id: id },
                                Cancellation::Installation => {
                                    PluginHostCommand::ProviderInstallationCancel { request_id: id }
                                }
                                Cancellation::Worktree => PluginHostCommand::WorktreeCancel { request_id: id },
                            });
                        }
                        continue;
                    } else {
                        reason = Some("plugin host initialization timed out".into());
                    }
                    break;
                }
                Some(reply) = host_calls.join_next(), if !host_calls.is_empty() => {
                    match reply {
                        Ok(command) => {
                            if let PluginHostCommand::AuthResponse { request_id, .. } = &command {
                                auth_requests.remove(request_id);
                            }
                            let _ = commands.send(command);
                        }
                        Err(error) if error.is_cancelled() => {}
                        Err(error) => {
                            reason = Some(format!("plugin host call failed: {error}"));
                            break;
                        }
                    }
                }
                Some(source_id) = auth_changes.recv(), if initialized && stopping.is_none() => {
                    let _ = commands.send(PluginHostCommand::AuthChanged { source_id });
                }
                result = &mut writer => {
                    reason = Some(format!("plugin host stdin closed: {result:?}"));
                    break;
                }
                // Even idle hosts must be observed. Drain the final buffered
                // events (especially initialization errors) before handling EOF.
                status = child.wait(), if exited.is_none() => exited = Some(status),
                line = lines.next_line() => {
                    let event = match line {
                        Ok(Some(line)) => serde_json::from_str::<PluginHostEvent>(&line).ok(),
                        Ok(None) => break,
                        Err(_) => None,
                    };
                    let (api, event) = match event {
                        Some(PluginHostEvent::Scoped { call, event }) => {
                            (scopes.get(&call).cloned(), Some(*event))
                        }
                        event => (Some(Arc::clone(&paseo_host)), event),
                    };
                    match event {
                        Some(PluginHostEvent::Ready {
                            plugin_id,
                            methods,
                            lifecycle,
                            providers,
                            usage_sources,
                            tunnel_providers,
                            authentication_sources,
                        })
                            if !initialized && plugin_id == self.bundle.plugin_id => {
                            if !self.desired() { break; }
                            initialized = true;
                            self.phase.send_replace(Phase::Ready {
                                generation: self.generation, methods, lifecycle,
                                providers, usage_sources, tunnel_providers, authentication_sources,
                                #[cfg(test)]
                                pid,
                            });
                            if let Some(ready) = self.ready.take() {
                                let _ = ready.send(Ok(()));
                            }
                        }
                        Some(PluginHostEvent::NotificationSend { request_id, input })
                            if initialized && stopping.is_none() => {
                            let send = self.notifications.dispatch(
                                self.agent.clone(), self.bundle.plugin_id.clone(), input,
                            );
                            host_calls.spawn(async move {
                                let result = send.await;
                                PluginHostCommand::NotificationSendResult { request_id, result }
                            });
                        }
                        Some(PluginHostEvent::LifecycleChanged { lifecycle }) if initialized => {
                            // Capability changes do not change process health or catalog status.
                            self.phase.send_if_modified(|phase| {
                                if let Phase::Ready { lifecycle: current, .. } = phase {
                                    *current = lifecycle;
                                }
                                false
                            });
                        }
                        Some(PluginHostEvent::LifecycleCanceled { .. }) => {}
                        Some(PluginHostEvent::LifecycleResult { request_id, reply }) => {
                            if let Some(call) = pending.remove(&request_id) {
                                let _ = call.reply.send(match reply {
                                    LifecycleReply::Ok(value) => Reply::Rpc(Ok(PluginOutput::Json(value))),
                                    LifecycleReply::Error(message) => Reply::Error(message),
                                });
                            }
                        }
                        Some(PluginHostEvent::TimelineAppend { request_id, agent_id, item })
                            if initialized && stopping.is_none() => {
                            // As with upstream's private plugin socket, the supervised bundle
                            // owns the session and the worker cannot choose its identity.
                            let append = append_timeline(self.agent.clone(), self.bundle.plugin_id.clone(), agent_id, item);
                            host_calls.spawn(async move {
                                let result = append.await;
                                PluginHostCommand::TimelineAppendResult { request_id, result }
                            });
                        }
                        Some(PluginHostEvent::TimelineRefetch { request_id, agent_id, options })
                            if initialized && stopping.is_none() => {
                            let refetch = refetch_timeline(self.agent.clone(), agent_id, options);
                            host_calls.spawn(async move {
                                let result = refetch.await;
                                PluginHostCommand::TimelineRefetchResult { request_id, result }
                            });
                        }
                        Some(PluginHostEvent::AgentSend { request_id, agent_id, text, options })
                            if initialized && stopping.is_none() => {
                            let send = send_agent_message(self.agent.clone(), agent_id, text, options);
                            host_calls.spawn(async move {
                                let result = send.await;
                                PluginHostCommand::AgentSendResult { request_id, result }
                            });
                        }
                        Some(PluginHostEvent::RespondToPermission { request_id, agent_id, permission_request_id, response })
                            if initialized && stopping.is_none() => {
                            let respond = respond_to_permission(self.agent.clone(), agent_id, permission_request_id, response);
                            host_calls.spawn(async move {
                                let result = respond.await;
                                PluginHostCommand::RespondPermissionResult { request_id, result }
                            });
                        }
                        Some(PluginHostEvent::PaseoCall { request_id, method, payload })
                            if initialized && stopping.is_none() => {
                            let Some(api) = api else {
                                let result = Err(API_DISPOSED.to_owned());
                                let _ = commands.send(PluginHostCommand::PaseoCallResult { request_id, result });
                                continue;
                            };
                            let services = Arc::clone(&self.services);
                            let plugin_id = &self.bundle.plugin_id;
                            let call = super::paseo::call(api, services, plugin_id, method, payload);
                            host_calls.spawn(async move {
                                // Detach accepted daemon work from this plugin's
                                // lifetime: a call such as config.patch may stop
                                // the caller, cancelling only this relay.
                                let (sender, receiver) = oneshot::channel();
                                tokio::spawn(async move {
                                    let _ = sender.send(call.await);
                                });
                                let result = receiver.await.unwrap_or_else(|_| {
                                    Err("Plugin Paseo API task stopped before producing a result".to_string())
                                });
                                PluginHostCommand::PaseoCallResult { request_id, result }
                            });
                        }
                        Some(PluginHostEvent::PaseoSubscribe { request_id, method, payload })
                            if initialized && stopping.is_none() => {
                            match api {
                                Some(api) => api.subscribe(request_id, method, payload),
                                None => {
                                    let _ = commands.send(PluginHostCommand::PaseoSubscribeResult {
                                        subscription_id: request_id,
                                        result: Err(API_DISPOSED.to_owned()),
                                    });
                                }
                            }
                        }
                        Some(PluginHostEvent::PaseoSubscribe { .. }) => {}
                        Some(PluginHostEvent::PaseoRelease { subscription_id }) => {
                            if let Some(api) = api {
                                api.release(subscription_id);
                            }
                        }
                        Some(PluginHostEvent::Log { entry }) => self.log.emit(entry.stream, entry.message),
                        Some(PluginHostEvent::AuthRequest { request_id, operation, input }) => {
                            let request = self.authentication_request(&operation, input);
                            let task = host_calls.spawn(async move {
                                let result = request.await.map_err(|error| {
                                    tracing::debug!(%error, operation, "Plugin authentication request failed");
                                    AUTHENTICATION_FAILED.to_owned()
                                });
                                PluginHostCommand::AuthResponse { request_id, result }
                            });
                            auth_requests.insert(request_id, task);
                        }
                        Some(PluginHostEvent::AuthAbort { request_id }) => {
                            if let Some(request) = auth_requests.remove(&request_id) {
                                request.abort();
                            }
                        }
                        Some(PluginHostEvent::Result { request_id, output }) => {
                            if let Some(reply) = auth_calls.remove(&request_id) {
                                let _ = reply.send(Some(output.unwrap_or_default()));
                            } else if let Some(call) = pending.remove(&request_id) {
                                let _ = call.reply.send(Reply::Rpc(Ok(PluginOutput::Json(output))));
                            }
                        }
                        Some(PluginHostEvent::BinaryResult { request_id, output }) => {
                            if let Some(call) = pending.remove(&request_id) {
                                let _ = call.reply.send(Reply::Rpc(Ok(PluginOutput::Binary(output))));
                            }
                        }
                        Some(event @ PluginHostEvent::SubscriptionEvent { subscription_id, .. }) => {
                            if let Some(events) = subscriptions.get(&subscription_id)
                                && events.send(event).is_err()
                            {
                                subscriptions.remove(&subscription_id);
                                let _ = commands.send(PluginHostCommand::Release { subscription_id });
                            }
                        }
                        Some(event @ PluginHostEvent::SubscriptionClosed { subscription_id, .. }) => {
                            if let Some(events) = subscriptions.remove(&subscription_id) {
                                let _ = events.send(event);
                            }
                        }
                        Some(PluginHostEvent::Error { request_id: Some(id), error }) if id != 0 => {
                            subscriptions.remove(&id);
                            if let Some(reply) = auth_calls.remove(&id) {
                                let _ = reply.send(None);
                            } else if let Some(call) = pending.remove(&id) {
                                let _ = call.reply.send(Reply::Rpc(Err(error)));
                            }
                        }
                        Some(PluginHostEvent::Error { error, .. }) => {
                            reason = Some(error.to_string());
                            break;
                        }
                        Some(PluginHostEvent::ProviderInstallationReport { request_id, report }) => {
                            if let Some(reports) = pending.get(&request_id).and_then(|call| call.reports.as_ref()) {
                                let _ = reports.send(report);
                            }
                        }
                        Some(PluginHostEvent::ProviderConnected { connection_id, version, capabilities }) => {
                            let connecting = links
                                .get_mut(&connection_id)
                                .and_then(|link| link.connecting.take());
                            let result = if version == PLUGIN_PROTOCOL_VERSION {
                                Ok(capabilities)
                            } else {
                                Err(format!("Provider selected unsupported version {version}"))
                            };
                            let failed = result.is_err();
                            // The caller may have given up before the provider answered.
                            let kept = connecting.is_some_and(|reply| reply.send(result).is_ok());
                            if failed || !kept {
                                links.remove(&connection_id);
                                let _ = commands.send(PluginHostCommand::ProviderClose { connection_id });
                            }
                        }
                        Some(PluginHostEvent::ProviderConnectFailed { connection_id, error }) => {
                            if let Some(reply) = links
                                .remove(&connection_id)
                                .and_then(|link| link.connecting)
                            {
                                let _ = reply.send(Err(error));
                            }
                        }
                        Some(PluginHostEvent::ProviderAccepted { connection_id, acceptance_id }) => {
                            if let Some(accepted) = links
                                .get_mut(&connection_id)
                                .and_then(|link| link.acceptances.remove(&acceptance_id))
                            {
                                let _ = accepted.send(Ok(()));
                            }
                        }
                        Some(PluginHostEvent::ProviderRejected { connection_id, acceptance_id, error }) => {
                            if let Some(accepted) = links
                                .get_mut(&connection_id)
                                .and_then(|link| link.acceptances.remove(&acceptance_id))
                            {
                                let _ = accepted.send(Err(error));
                            }
                        }
                        Some(PluginHostEvent::ProviderEvent { connection_id, event }) => {
                            if let Some(link) = links.get(&connection_id) {
                                let _ = link.events.send(event);
                            }
                        }
                        Some(PluginHostEvent::ProviderClosed { connection_id, error }) => {
                            links.remove(&connection_id);
                            if let Some(error) = error {
                                self.log.emit(
                                    PluginLogStream::Stderr,
                                    format!("[paseo] provider connection failed to close: {error}"),
                                );
                            }
                        }
                        Some(PluginHostEvent::TunnelProvidersChanged { .. }) => {}
                        Some(PluginHostEvent::SettingsChanged { settings_id }) => {
                            let events = Arc::clone(&self.events);
                            let plugin_id = self.bundle.plugin_id.clone();
                            tokio::spawn(async move {
                                events.settings_changed(&plugin_id, settings_id).await;
                            });
                        }
                        Some(PluginHostEvent::ShutdownComplete { request_id: 0, cleanup_error })
                            if stopping.is_some() => {
                            shutdown_complete = true;
                            if let Some(e) = cleanup_error {
                                self.log.emit(PluginLogStream::Stderr, format!("[paseo] {e}"));
                            }
                        }
                        _ => {
                            reason = Some("invalid plugin host event".into());
                            break;
                        }
                    }
                }
                call = self.calls.recv(), if initialized && stopping.is_none() => {
                    let call = match call {
                        Some(Call::Request(call)) => call,
                        Some(Call::Release(subscription_id)) => {
                            if subscriptions.remove(&subscription_id).is_some() {
                                let _ = commands.send(PluginHostCommand::Release { subscription_id });
                            }
                            continue;
                        }
                        Some(Call::ProviderConnect(connect)) => {
                            let ProviderConnect { connection_id, provider_id, request, events, reply } = connect;
                            links.insert(connection_id.clone(), ProviderLink {
                                events,
                                connecting: Some(reply),
                                acceptances: BTreeMap::new(),
                            });
                            let _ = commands.send(PluginHostCommand::ProviderConnect {
                                connection_id, provider_id, request,
                            });
                            continue;
                        }
                        Some(Call::ProviderInput(connection_id, input)) => {
                            // Without a link the input is dropped, which reports it as refused.
                            if let Some(link) = links.get_mut(&connection_id) {
                                next_acceptance += 1;
                                let acceptance_id = next_acceptance.to_string();
                                link.acceptances.insert(acceptance_id.clone(), input.accepted);
                                let _ = commands.send(PluginHostCommand::ProviderSend {
                                    connection_id, acceptance_id, input: input.value,
                                });
                            }
                            continue;
                        }
                        Some(Call::ProviderClose(connection_id)) => {
                            // One still connecting is closed when the provider answers.
                            if links.get(&connection_id).is_some_and(|link| link.connecting.is_none()) {
                                links.remove(&connection_id);
                                let _ = commands.send(PluginHostCommand::ProviderClose { connection_id });
                            }
                            continue;
                        }
                        Some(Call::Authentication(call)) => {
                            let AuthenticationCall { request_id, source_id, operation, input, reply } = call;
                            auth_calls.insert(request_id, reply);
                            let _ = commands.send(PluginHostCommand::AuthCall {
                                request_id, source_id, operation: operation.name().to_owned(), input,
                            });
                            continue;
                        }
                        Some(Call::AuthenticationCancel(cancel)) => {
                            if let PluginHostCommand::AuthCancel { request_id } = &cancel
                                && auth_calls.remove(request_id).is_none()
                            {
                                continue;
                            }
                            let _ = commands.send(cancel);
                            continue;
                        }
                        None => break,
                    };
                    if call.generation != self.generation {
                        let _ = call.reply.send(Reply::Rpc(Err(PluginError::WorkerExited {
                            plugin_id: self.bundle.plugin_id.clone(),
                        })));
                        continue;
                    }
                    let Request { request_id, method, command, caller, session, events, reports, deadline, reply, .. } = call;
                    let cancellation = match &*command {
                        PluginHostCommand::AgentToolCall { .. } |
                        PluginHostCommand::AgentOpen { .. } | PluginHostCommand::AgentToolDetach { .. } |
                        PluginHostCommand::Hook { .. } => Some(Cancellation::Hook),
                        PluginHostCommand::WorktreeCreate { .. }
                        | PluginHostCommand::WorktreeRemove { .. }
                        | PluginHostCommand::WorktreeRestore { .. } => Some(Cancellation::Worktree),
                        PluginHostCommand::ProviderInstallationInspect { .. }
                        | PluginHostCommand::ProviderInstallationCheckUpdates { .. }
                        | PluginHostCommand::ProviderInstallationUpdate { .. } => {
                            Some(Cancellation::Installation)
                        }
                        _ => None,
                    };
                    pending.insert(request_id, Pending {
                        cancellation,
                        method, deadline, reports, reply,
                    });
                    if let Some(events) = events {
                        // Install the route before sending. The session drains
                        // this channel only after responding to the subscriber.
                        subscriptions.insert(request_id, events);
                    }
                    if let Some(caller) = caller {
                        let mut caller = serde_json::to_value(caller).unwrap_or_default();
                        if let Some(session) = session {
                            scopes.insert(request_id, Arc::new(paseo_host.for_caller(*session)));
                            caller["scope"] = json!(request_id);
                        }
                        let _ = commands.send(PluginHostCommand::Caller { caller });
                    }
                    let _ = commands.send(*command);
                }
            }
        }
        writer.abort();
        if exited.is_none()
            && shutdown_complete
            && let Some(deadline) = stopping
        {
            exited = tokio::time::timeout_at(deadline, child.wait()).await.ok();
            if exited.is_none() {
                reason = Some("plugin shutdown timed out".into());
            }
        }
        let status = match exited {
            Some(status) => status,
            None => {
                // start_kill is the signal half of Child::kill. Always wait
                // for reaping, even if the controller deadline has elapsed.
                let _ = child.start_kill();
                child.wait().await
            }
        }
        .map_err(|e| format!("waiting for plugin host failed: {e}"))?;
        let tail = stderr.await.unwrap_or_default();
        if shutdown_complete && status.success() && reason.is_none() {
            return Ok(());
        }
        if self.ready.is_some()
            && let Some(reason) = reason
        {
            return Err(reason);
        }
        let reason = reason.unwrap_or_else(|| "EOF without shutdownComplete".into());
        Err(format!("{reason}, {status}, stderr tail: {tail}"))
    }
}

async fn write_commands(
    mut stdin: ChildStdin,
    mut commands: mpsc::UnboundedReceiver<PluginHostCommand>,
) -> io::Result<()> {
    while let Some(command) = commands.recv().await {
        let mut bytes = serde_json::to_vec(&command)?;
        bytes.push(b'\n');
        stdin.write_all(&bytes).await?;
    }
    Ok(())
}

async fn drain_stderr(mut stderr: ChildStderr, log: PluginLogSink) -> String {
    const TAIL: usize = 4096;
    let mut tail = Vec::new();
    let mut buf = [0; TAIL];
    while let Ok(n) = stderr.read(&mut buf).await {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        tail.drain(..tail.len().saturating_sub(TAIL));
        for line in String::from_utf8_lossy(&buf[..n]).lines() {
            log.emit(PluginLogStream::Stderr, line);
        }
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}
