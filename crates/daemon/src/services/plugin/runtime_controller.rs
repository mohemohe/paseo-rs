use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::{BoxFuture, FutureExt, Shared, join_all};
use paseo_plugin_compiler::{CompiledPlugin, PluginRequirements, emit_client_bundle};
use paseo_plugin_runtime::{
    PluginError, PluginHostEvent, PluginLogEntry, PluginLogSink, PluginLogStore, PluginLogStream,
    PluginOutput, PluginProviderMetadata, PluginRuntime, PluginTunnelProviderMetadata,
    RuntimePluginBundle,
};
use paseo_protocol::DaemonPermission;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use super::paseo::PaseoDelivery;
use super::subscriptions::Events;
use super::supervisor::{Host, InstallationCall, Process, needed};
use super::{EventSources, SubscriptionRelease, validate_manifest_compatibility};
use crate::router::SessionContext;
use crate::services::authentication::AuthenticationService;
use crate::services::usage::plugin_sources::PluginUsageSource;

mod agent_tools;
pub(super) mod decisions;
mod required;
pub(super) mod worktree;
pub(super) use worktree::WorktreeCall;

const PLUGIN_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const PLUGIN_RPC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PluginRuntimeStatus {
    Running,
    Stopped,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginRuntimeStatusSnapshot {
    pub(crate) status: PluginRuntimeStatus,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct PluginCatalogData {
    name: Option<String>,
    pub(crate) client_bundle: String,
    pub(crate) client_bundle_hash: String,
    pub(crate) requirements: Option<PluginRequirements>,
}

#[derive(Clone)]
pub(super) enum Worker {
    Process(Process),
    Thread(Arc<PluginRuntime>, u64),
}

struct RunningPlugin {
    runtime: Option<Worker>,
    /// The pictures of its providers.
    provider_icons: BTreeMap<String, String>,
    catalog: PluginCatalogData,
}

impl RunningPlugin {
    fn failure(&self) -> Option<String> {
        match &self.runtime {
            Some(Worker::Process(process)) => process.failure(),
            _ => None,
        }
    }
}

enum PluginRuntimeState {
    Running(RunningPlugin),
    Stopping(RunningPlugin),
    Stopped,
    Failed(String),
}

struct PluginLogState {
    store: PluginLogStore,
    sink: PluginLogSink,
}

impl Default for PluginLogState {
    fn default() -> Self {
        let store = PluginLogStore::default();
        let sink = PluginLogSink::memory(store.clone());
        Self { store, sink }
    }
}

type InvocationResult = Result<PluginOutput, String>;

struct PendingInvocation {
    plugin_id: String,
    sender: oneshot::Sender<InvocationResult>,
}

#[derive(Clone)]
struct InFlightStartTracker {
    inner: Arc<InFlightStartTrackerInner>,
}

struct InFlightStartTrackerInner {
    active: Mutex<HashMap<String, usize>>,
    active_tx: watch::Sender<HashMap<String, usize>>,
}

impl Default for InFlightStartTracker {
    fn default() -> Self {
        let (active_tx, _) = watch::channel(HashMap::new());
        Self {
            inner: Arc::new(InFlightStartTrackerInner {
                active: Mutex::new(HashMap::new()),
                active_tx,
            }),
        }
    }
}

struct InFlightStartGuard {
    tracker: InFlightStartTracker,
    plugin_id: String,
}

impl InFlightStartTracker {
    fn begin(&self, plugin_id: &str) -> Result<InFlightStartGuard, String> {
        let mut active = self
            .inner
            .active
            .lock()
            .expect("plugin start tracker mutex poisoned");
        if active.contains_key(plugin_id) {
            return Err(format!("Plugin is already starting: {plugin_id}"));
        }
        *active.entry(plugin_id.to_owned()).or_default() += 1;
        self.publish_locked(&active);
        Ok(InFlightStartGuard {
            tracker: self.clone(),
            plugin_id: plugin_id.to_owned(),
        })
    }

    fn finish(&self, plugin_id: &str) {
        let mut active = self
            .inner
            .active
            .lock()
            .expect("plugin start tracker mutex poisoned");
        let remove_entry = if let Some(count) = active.get_mut(plugin_id) {
            *count = count.saturating_sub(1);
            *count == 0
        } else {
            false
        };
        if remove_entry {
            active.remove(plugin_id);
        }
        self.publish_locked(&active);
    }

    fn publish_locked(&self, active: &HashMap<String, usize>) {
        self.inner.active_tx.send_replace(active.clone());
    }

    async fn wait_empty_until(&self, deadline: Instant) -> bool {
        let mut receiver = self.inner.active_tx.subscribe();
        if receiver.borrow().is_empty() {
            return true;
        }
        matches!(
            tokio::time::timeout_at(deadline, receiver.wait_for(|active| active.is_empty()),).await,
            Ok(Ok(_))
        )
    }

    async fn wait_plugin_until(&self, plugin_id: &str, deadline: Instant) -> bool {
        let mut receiver = self.inner.active_tx.subscribe();
        if !receiver.borrow().contains_key(plugin_id) {
            return true;
        }
        matches!(
            tokio::time::timeout_at(
                deadline,
                receiver.wait_for(|active| !active.contains_key(plugin_id)),
            )
            .await,
            Ok(Ok(_))
        )
    }
}

impl Drop for InFlightStartGuard {
    fn drop(&mut self) {
        self.tracker.finish(&self.plugin_id);
    }
}

type DrainingWorker = Shared<BoxFuture<'static, ()>>;

/// Keep the supervisor's reap task (or the fallback thread's join task)
/// independently of the plugin's visible failure state after a stop timeout.
/// Starts for the same ID wait up to another shutdown timeout and fail if the
/// old worker is still running. Daemon shutdown uses one deadline for all workers.
#[derive(Clone)]
pub(crate) struct PluginRuntimeController {
    agent: Option<crate::services::agent::AgentService>,
    services: super::paseo::ServicesCell,
    pub(super) events: Arc<EventSources>,
    /// `<paseo_home>/plugin-settings`; each plugin gets `<root>/<pluginId>`.
    settings_root: Option<PathBuf>,
    states: Arc<Mutex<HashMap<String, PluginRuntimeState>>>,
    draining: Arc<Mutex<HashMap<String, DrainingWorker>>>,
    shutdown_timeout: Duration,
    logs: Arc<Mutex<HashMap<String, PluginLogState>>>,
    pending: Arc<Mutex<HashMap<u64, PendingInvocation>>>,
    next_invocation: Arc<AtomicU64>,
    shutting_down: watch::Sender<bool>,
    host: Host,
    rpc_timeout: Duration,
    inflight_starts: InFlightStartTracker,
    /// Receives the ID and reason of each running plugin that exits on its own.
    exits: mpsc::UnboundedSender<(String, String)>,
    pub(super) required: required::RequiredPlugins,
    pub(super) authentication: AuthenticationService,
}

impl Default for PluginRuntimeController {
    fn default() -> Self {
        Self::new(Arc::default(), None, None, mpsc::unbounded_channel().0)
    }
}

impl PluginRuntimeController {
    #[cfg(all(test, unix))]
    pub(super) fn with_test_host(path: std::path::PathBuf) -> Self {
        Self {
            host: Host::Search(vec![path]),
            ..Self::default()
        }
    }

    pub(super) fn new(
        events: Arc<EventSources>,
        agent: Option<crate::services::agent::AgentService>,
        settings_root: Option<PathBuf>,
        exits: mpsc::UnboundedSender<(String, String)>,
    ) -> Self {
        Self {
            agent,
            services: Arc::new(OnceLock::new()),
            events,
            settings_root,
            states: Arc::new(Mutex::new(HashMap::new())),
            draining: Arc::new(Mutex::new(HashMap::new())),
            shutdown_timeout: PLUGIN_SHUTDOWN_TIMEOUT,
            logs: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_invocation: Arc::new(AtomicU64::new(1)),
            shutting_down: watch::channel(false).0,
            host: Host::discover(),
            rpc_timeout: PLUGIN_RPC_TIMEOUT,
            inflight_starts: InFlightStartTracker::default(),
            exits,
            required: Default::default(),
            authentication: Default::default(),
        }
    }

    pub(crate) fn attach_services(&self, services: Weak<crate::services::DaemonServices>) {
        let _ = self.services.set(services);
    }
}

fn catalog_data(compiled: &CompiledPlugin) -> Result<PluginCatalogData, String> {
    let client_bundle = compiled
        .client
        .as_ref()
        .map(emit_client_bundle)
        .transpose()
        .map_err(|error| format!("failed to emit client bundle: {error}"))?
        .unwrap_or_default();
    Ok(PluginCatalogData {
        name: compiled.manifest.name.clone(),
        client_bundle_hash: sha256_hex(client_bundle.as_bytes()),
        client_bundle,
        requirements: compiled.manifest.requirements.clone(),
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

impl PluginRuntimeController {
    pub(crate) async fn start(&self, plugin_id: &str, source_path: &Path) -> Result<(), String> {
        let inflight_start = self.begin_start(plugin_id)?;
        self.append_log(plugin_id, PluginLogStream::Stdout, "[paseo] Loading plugin");

        let controller = self.clone();
        let task_plugin_id = plugin_id.to_owned();
        let directory = source_path.to_path_buf();
        let (sender, receiver) = oneshot::channel();
        drop(tokio::spawn(async move {
            let result = controller.run_start(&task_plugin_id, &directory).await;
            drop(inflight_start);
            controller.events.catalog_changed(&task_plugin_id).await;
            let _ = sender.send(result);
        }));

        receiver.await.unwrap_or_else(|_| {
            Err(format!(
                "plugin runtime start task stopped before producing a result: {plugin_id}"
            ))
        })
    }

    fn begin_start(&self, plugin_id: &str) -> Result<InFlightStartGuard, String> {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        if *self.shutting_down.borrow() {
            return Err(format!("Plugin runtime is shutting down: {plugin_id}"));
        }
        if let Some(PluginRuntimeState::Running(running)) = states.get(plugin_id)
            && !matches!(&running.runtime, Some(Worker::Process(process)) if process.finished())
        {
            return Err(format!("Plugin is already running: {plugin_id}"));
        }
        if matches!(states.get(plugin_id), Some(PluginRuntimeState::Stopping(_))) {
            return Err(format!("Plugin is stopping: {plugin_id}"));
        }
        self.inflight_starts.begin(plugin_id)
    }

    async fn run_start(&self, plugin_id: &str, source_path: &Path) -> Result<(), String> {
        if !self
            .wait_for_draining(Some(plugin_id), Instant::now() + self.shutdown_timeout)
            .await
        {
            return Err(self.record_start_failure(
                plugin_id,
                format!(
                    "previous worker for plugin {plugin_id} is still running after shutdown timeout"
                ),
            ));
        }
        let directory = source_path.to_path_buf();
        let runtime_plugin_id = plugin_id.to_owned();
        let compiled = tokio::task::spawn_blocking(
            move || -> Result<(Option<RuntimePluginBundle>, PluginCatalogData), String> {
                let compiled = paseo_plugin_compiler::compile_directory(&directory, None)
                    .map_err(|error| error.to_string())?;
                validate_manifest_compatibility(&compiled.manifest)
                    .map_err(|error| error.message)?;
                let catalog = catalog_data(&compiled)?;
                if compiled.server.is_none() {
                    return Ok((None, catalog));
                }
                let mut bundle = RuntimePluginBundle::from_compiled(&compiled)
                    .map_err(|error| error.to_string())?;
                bundle.plugin_id = runtime_plugin_id;
                Ok((Some(bundle), catalog))
            },
        )
        .await
        .map_err(|error| format!("plugin runtime start task failed: {error}"))
        .and_then(|result| result);

        let started = match compiled {
            Ok((Some(bundle), catalog)) => match self.start_worker(bundle).await {
                Ok(worker) => self
                    .publish(plugin_id, &worker, source_path)
                    .await
                    .map(|icons| (Some(worker), icons, catalog)),
                Err(error) => Err(error),
            },
            Ok((None, catalog)) => Ok((None, BTreeMap::new(), catalog)),
            Err(error) => Err(error),
        };

        match started {
            Ok((runtime, provider_icons, catalog)) => {
                let mut runtime = runtime;
                let reject_for_shutdown = {
                    let mut states = self
                        .states
                        .lock()
                        .expect("plugin runtime state mutex poisoned");
                    if *self.shutting_down.borrow() {
                        true
                    } else {
                        states.insert(
                            plugin_id.to_owned(),
                            PluginRuntimeState::Running(RunningPlugin {
                                runtime: runtime.take(),
                                provider_icons,
                                catalog,
                            }),
                        );
                        false
                    }
                };
                if reject_for_shutdown {
                    if let Some(runtime) = runtime {
                        let _ = self
                            .shutdown_worker(
                                plugin_id,
                                runtime,
                                Instant::now() + self.shutdown_timeout,
                            )
                            .await;
                    }
                    return Err(format!("Plugin runtime is shutting down: {plugin_id}"));
                }
                self.append_log(plugin_id, PluginLogStream::Stdout, "[paseo] Plugin ready");
                Ok(())
            }
            Err(error) => Err(self.record_start_failure(plugin_id, error)),
        }
    }

    /// Offers the accounts that the plugin signs in to and returns the icons of its providers. If
    /// something is wrong with them, the plugin stops.
    async fn publish(
        &self,
        plugin_id: &str,
        worker: &Worker,
        directory: &Path,
    ) -> Result<BTreeMap<String, String>, String> {
        let Worker::Process(process) = worker else {
            return Ok(BTreeMap::new());
        };
        let Some((run, sources)) = process.authentication_sources(plugin_id) else {
            return Ok(BTreeMap::new());
        };
        let read = async |path: String| {
            let directory = directory.to_path_buf();
            tokio::task::spawn_blocking(move || super::icon::read(&directory, &path))
                .await
                .map_err(|error| error.to_string())?
        };
        let register = async {
            let mut icons = BTreeMap::new();
            for (_, provider) in process.providers() {
                if let Some(path) = provider.icon {
                    icons.insert(provider.id, read(path).await?);
                }
            }
            for own in sources {
                let (mut source, binding) = (own.source, own.credential_binding_key);
                if let Some(path) = source.icon.take() {
                    source.icon = Some(read(path).await?);
                }
                let port = process.authentication_port(&source.id);
                self.authentication.register(&run, source, binding, port)?;
            }
            Ok(icons)
        };
        let result = register.await;
        if result.is_err() || process.failure().is_some() || process.finished() {
            self.authentication.unregister(&run);
        }
        if result.is_err() {
            let deadline = Instant::now() + self.shutdown_timeout;
            let _ = self
                .shutdown_worker(plugin_id, worker.clone(), deadline)
                .await;
        }
        result
    }

    async fn start_worker(&self, bundle: RuntimePluginBundle) -> Result<Worker, String> {
        if *self.shutting_down.borrow() {
            return Err(format!(
                "Plugin runtime is shutting down: {}",
                bundle.plugin_id
            ));
        }
        let (store, sink) = self.log_store_and_sink(&bundle.plugin_id);
        let settings_directory = self
            .settings_root
            .as_ref()
            .map(|root| root.join(&bundle.plugin_id));
        if let Some(path) = self.host.binary()? {
            let plugin_id = bundle.plugin_id.clone();
            let process = Process::start(
                path,
                bundle,
                sink,
                self.shutting_down.subscribe(),
                self.agent.clone(),
                Arc::clone(&self.services),
                settings_directory,
                Arc::clone(&self.events),
                self.authentication.clone(),
            )
            .await?;
            let changes = process.phase_changes();
            let events = Arc::clone(&self.events);
            let exits = self.exits.clone();
            tokio::spawn(async move {
                tokio::pin!(changes);
                while let Some(failure) = changes.next().await {
                    if let Some(reason) = failure {
                        let _ = exits.send((plugin_id.clone(), reason));
                    }
                    events.catalog_changed(&plugin_id).await;
                }
            });
            return Ok(Worker::Process(process));
        }
        let plugin_id = bundle.plugin_id.clone();
        let runtime = tokio::task::spawn_blocking(move || {
            PluginRuntime::start_bundle_with_settings(bundle, sink, store, settings_directory)
        })
        .await
        .map_err(|e| format!("plugin runtime start task failed: {e}"))?
        .map_err(|error| error.to_string())?;
        let runtime = Arc::new(runtime);
        let worker = Arc::downgrade(&runtime);
        let agent = self.agent.clone();
        let services = Arc::clone(&self.services);
        let handle = tokio::runtime::Handle::current();
        let settings_events = Arc::clone(&self.events);
        let notifications = Mutex::new(super::notifications::Dispatcher::default());
        let paseo_host = {
            let delivery_worker = worker.clone();
            Arc::new(super::paseo::PaseoHost::new(
                Arc::clone(&self.services),
                plugin_id.clone(),
                Arc::new(move |delivery| {
                    let Some(delivery_runtime) = delivery_worker.upgrade() else {
                        return false;
                    };
                    match delivery {
                        PaseoDelivery::Subscribed {
                            subscription_id,
                            result,
                        } => delivery_runtime
                            .paseo_subscribe_result(subscription_id, result)
                            .is_ok(),
                        PaseoDelivery::Event {
                            subscription_id,
                            event,
                        } => delivery_runtime.paseo_event(subscription_id, event).is_ok(),
                        PaseoDelivery::Closed {
                            subscription_id,
                            error,
                        } => delivery_runtime
                            .paseo_subscription_closed(subscription_id, error)
                            .is_ok(),
                    }
                }),
            ))
        };
        runtime
            .set_daemon_sink(Arc::new(move |event| {
                let Some(worker) = worker.upgrade() else {
                    return;
                };
                match event.clone() {
                    PluginHostEvent::NotificationSend { request_id, input } => {
                        let send = notifications
                            .lock()
                            .expect("notification dispatcher poisoned")
                            .dispatch(agent.clone(), plugin_id.clone(), input);
                        handle.spawn(async move {
                            let _ = worker.notification_send_result(request_id, send.await);
                        });
                    }
                    PluginHostEvent::TimelineAppend {
                        request_id,
                        agent_id,
                        item,
                    } => {
                        let append = super::supervisor::append_timeline(
                            agent.clone(),
                            plugin_id.clone(),
                            agent_id,
                            item,
                        );
                        handle.spawn(async move {
                            let _ = worker.timeline_append_result(request_id, append.await);
                        });
                    }
                    PluginHostEvent::TimelineRefetch {
                        request_id,
                        agent_id,
                        options,
                    } => {
                        let refetch =
                            super::supervisor::refetch_timeline(agent.clone(), agent_id, options);
                        handle.spawn(async move {
                            let _ = worker.timeline_refetch_result(request_id, refetch.await);
                        });
                    }
                    PluginHostEvent::AgentSend {
                        request_id,
                        agent_id,
                        text,
                        options,
                    } => {
                        let send = super::supervisor::send_agent_message(
                            agent.clone(),
                            agent_id,
                            text,
                            options,
                        );
                        handle.spawn(async move {
                            let _ = worker.agent_send_result(request_id, send.await);
                        });
                    }
                    PluginHostEvent::RespondToPermission {
                        request_id,
                        agent_id,
                        permission_request_id,
                        response,
                    } => {
                        let respond = super::supervisor::respond_to_permission(
                            agent.clone(),
                            agent_id,
                            permission_request_id,
                            response,
                        );
                        handle.spawn(async move {
                            let _ = worker.respond_to_permission_result(request_id, respond.await);
                        });
                    }
                    PluginHostEvent::PaseoCall {
                        request_id,
                        method,
                        payload,
                    } => {
                        let services = Arc::clone(&services);
                        let plugin_id = plugin_id.clone();
                        let paseo_host = Arc::clone(&paseo_host);
                        let (sender, receiver) = oneshot::channel();
                        // Detach accepted daemon work from the plugin runtime:
                        // stopping the caller must not abort effects such as
                        // config.patch. The result is dropped if the plugin is gone.
                        handle.spawn(async move {
                            let result = super::paseo::call(
                                paseo_host, services, &plugin_id, method, payload,
                            )
                            .await;
                            let _ = sender.send(result);
                        });
                        handle.spawn(async move {
                            if let Ok(result) = receiver.await {
                                let _ = worker.paseo_call_result(request_id, result);
                            }
                        });
                    }
                    PluginHostEvent::PaseoSubscribe {
                        request_id,
                        method,
                        payload,
                    } => {
                        paseo_host.subscribe(request_id, method, payload);
                    }
                    PluginHostEvent::PaseoRelease { subscription_id } => {
                        paseo_host.release(subscription_id);
                    }
                    PluginHostEvent::SettingsChanged { settings_id } => {
                        let events = Arc::clone(&settings_events);
                        let plugin_id = plugin_id.clone();
                        handle.spawn(async move {
                            events.settings_changed(&plugin_id, settings_id).await;
                        });
                    }
                    _ => {}
                }
            }))
            .map_err(|error| error.to_string())?;
        Ok(Worker::Thread(runtime, super::supervisor::next_instance()))
    }

    fn record_start_failure(&self, plugin_id: &str, error: String) -> String {
        self.states
            .lock()
            .expect("plugin runtime state mutex poisoned")
            .insert(
                plugin_id.to_owned(),
                PluginRuntimeState::Failed(error.clone()),
            );
        self.append_log(
            plugin_id,
            PluginLogStream::Stderr,
            format!("[paseo] Plugin failed to load: {error}"),
        );
        error
    }

    pub(crate) async fn stop(&self, plugin_id: &str) -> Result<(), String> {
        let deadline = Instant::now() + self.shutdown_timeout;
        let controller = self.clone();
        let task_plugin_id = plugin_id.to_owned();
        let (sender, receiver) = oneshot::channel();
        drop(tokio::spawn(async move {
            let result = controller
                .stop_with_deadline(&task_plugin_id, deadline)
                .await;
            controller.events.catalog_changed(&task_plugin_id).await;
            let _ = sender.send(result);
        }));
        receiver.await.unwrap_or_else(|_| {
            Err(format!(
                "plugin runtime stop task stopped before producing a result: {plugin_id}"
            ))
        })
    }

    async fn stop_with_deadline(&self, plugin_id: &str, deadline: Instant) -> Result<(), String> {
        if !self
            .inflight_starts
            .wait_plugin_until(plugin_id, deadline)
            .await
        {
            return Err(format!(
                "plugin start did not finish before the stop deadline: {plugin_id}"
            ));
        }
        let runtime = {
            let mut states = self
                .states
                .lock()
                .expect("plugin runtime state mutex poisoned");
            match states.remove(plugin_id) {
                Some(PluginRuntimeState::Running(running))
                | Some(PluginRuntimeState::Stopping(running)) => {
                    let runtime = running.runtime.clone();
                    states.insert(plugin_id.to_owned(), PluginRuntimeState::Stopping(running));
                    runtime
                }
                Some(state) => {
                    states.insert(plugin_id.to_owned(), state);
                    return Ok(());
                }
                None => return Ok(()),
            }
        };

        self.reject_pending(plugin_id, &format!("Plugin stopped: {plugin_id}"));
        self.append_log(
            plugin_id,
            PluginLogStream::Stdout,
            "[paseo] Stopping plugin",
        );

        let result = if let Some(runtime) = runtime {
            self.shutdown_worker(plugin_id, runtime, deadline).await
        } else {
            Ok(())
        };

        match result {
            Ok(()) => {
                self.states
                    .lock()
                    .expect("plugin runtime state mutex poisoned")
                    .insert(plugin_id.to_owned(), PluginRuntimeState::Stopped);
                self.append_log(plugin_id, PluginLogStream::Stdout, "[paseo] Plugin stopped");
                Ok(())
            }
            Err(error) => {
                self.states
                    .lock()
                    .expect("plugin runtime state mutex poisoned")
                    .insert(
                        plugin_id.to_owned(),
                        PluginRuntimeState::Failed(error.clone()),
                    );
                self.append_log(
                    plugin_id,
                    PluginLogStream::Stderr,
                    format!("[paseo] Plugin failed to stop: {error}"),
                );
                Err(error)
            }
        }
    }

    async fn shutdown_worker(
        &self,
        plugin_id: &str,
        runtime: Worker,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut shutdown = match runtime {
            Worker::Process(process) => process.shutdown(deadline),
            Worker::Thread(runtime, _) => tokio::task::spawn_blocking(move || runtime.shutdown())
                .map(|result| {
                    result
                        .map_err(|e| format!("plugin shutdown task failed: {e}"))?
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })
                .boxed()
                .shared(),
        };
        match tokio::time::timeout_at(deadline, &mut shutdown).await {
            Ok(result) => result,
            Err(_) => {
                // Register before changing Stopping to Failed, which permits a retry.
                self.draining
                    .lock()
                    .expect("plugin drain mutex poisoned")
                    .insert(plugin_id.to_owned(), shutdown.map(drop).boxed().shared());
                eprintln!(
                    "plugin worker for {plugin_id} did not stop within the shutdown deadline"
                );
                Err(format!(
                    "plugin shutdown timed out after {}ms",
                    self.shutdown_timeout.as_millis()
                ))
            }
        }
    }

    async fn wait_for_draining(&self, plugin_id: Option<&str>, deadline: Instant) -> bool {
        // Keep the handle in the registry across retries and concurrent stop_all.
        let workers = {
            let mut draining = self.draining.lock().expect("plugin drain mutex poisoned");
            draining.retain(|_, worker| worker.clone().now_or_never().is_none());
            match plugin_id {
                Some(id) => draining.get(id).cloned().into_iter().collect::<Vec<_>>(),
                None => draining.values().cloned().collect(),
            }
        };
        if workers.is_empty() {
            return true;
        }
        let finished = tokio::time::timeout_at(deadline, join_all(workers))
            .await
            .is_ok();
        self.draining
            .lock()
            .expect("plugin drain mutex poisoned")
            .retain(|_, worker| worker.peek().is_none());
        finished
    }

    pub(crate) async fn stop_all(&self) {
        self.shutting_down.send_replace(true);
        let deadline = Instant::now() + self.shutdown_timeout;
        let plugin_ids = {
            let states = self
                .states
                .lock()
                .expect("plugin runtime state mutex poisoned");
            states
                .iter()
                .filter(|(_, state)| {
                    matches!(
                        state,
                        PluginRuntimeState::Running(_) | PluginRuntimeState::Stopping(_)
                    )
                })
                .map(|(plugin_id, _)| plugin_id.clone())
                .collect::<Vec<_>>()
        };

        let stop_running = async {
            join_all(plugin_ids.into_iter().map(|plugin_id| async move {
                let _ = self.stop_with_deadline(&plugin_id, deadline).await;
            }))
            .await;
        };
        let starts_empty = self.inflight_starts.wait_empty_until(deadline);
        let draining = self.wait_for_draining(None, deadline);
        let (starts_empty, _, _) = tokio::join!(starts_empty, stop_running, draining);
        if !starts_empty {
            eprintln!(
                "one or more plugin starts did not finish within the shutdown deadline; a plugin worker may still be stopping"
            );
        }
    }

    /// The name in a running plugin's manifest.
    pub(super) fn name(&self, plugin_id: &str) -> Option<String> {
        match self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned")
            .get(plugin_id)?
        {
            PluginRuntimeState::Running(running) => running.catalog.name.clone(),
            _ => None,
        }
    }

    pub(crate) fn catalog(&self) -> Vec<(String, PluginCatalogData)> {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        let mut entries = states
            .iter()
            .filter_map(|(plugin_id, state)| match state {
                PluginRuntimeState::Running(running) if running.failure().is_none() => {
                    Some((plugin_id.clone(), running.catalog.clone()))
                }
                PluginRuntimeState::Running(_)
                | PluginRuntimeState::Stopping(_)
                | PluginRuntimeState::Stopped
                | PluginRuntimeState::Failed(_) => None,
            })
            .collect::<Vec<_>>();
        entries.sort_by(|(left, _), (right, _)| left.cmp(right));
        entries
    }

    /// The providers with their plugin and the process generation that registered them.
    pub(crate) fn plugin_providers(&self) -> Vec<(String, u64, PluginProviderMetadata)> {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        let mut entries = states
            .iter()
            .filter_map(|(plugin_id, state)| match state {
                PluginRuntimeState::Running(running) if running.failure().is_none() => {
                    match &running.runtime {
                        Some(Worker::Process(process)) => Some(
                            process
                                .providers()
                                .into_iter()
                                .map(|(generation, mut provider)| {
                                    provider.icon =
                                        running.provider_icons.get(&provider.id).cloned();
                                    (plugin_id.clone(), generation, provider)
                                })
                                .collect::<Vec<_>>(),
                        ),
                        _ => None,
                    }
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        entries.sort_by(|(left_plugin, _, left), (right_plugin, _, right)| {
            (left_plugin, &left.id).cmp(&(right_plugin, &right.id))
        });
        entries
    }

    pub(crate) fn plugin_usage_sources(&self) -> Vec<PluginUsageSource> {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        let mut entries = states
            .iter()
            .filter_map(|(plugin_id, state)| match state {
                PluginRuntimeState::Running(running) if running.failure().is_none() => {
                    match &running.runtime {
                        Some(Worker::Process(process)) => Some(
                            process
                                .usage_sources()
                                .into_iter()
                                .map(|(instance, metadata)| PluginUsageSource {
                                    plugin_id: plugin_id.clone(),
                                    instance,
                                    metadata,
                                })
                                .collect::<Vec<_>>(),
                        ),
                        _ => None,
                    }
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            (&left.plugin_id, &left.metadata.id).cmp(&(&right.plugin_id, &right.metadata.id))
        });
        entries
    }

    #[allow(dead_code)]
    pub(crate) fn plugin_tunnel_providers(&self) -> Vec<(String, PluginTunnelProviderMetadata)> {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        let mut entries = states
            .iter()
            .filter_map(|(plugin_id, state)| match state {
                PluginRuntimeState::Running(running) if running.failure().is_none() => {
                    match &running.runtime {
                        Some(Worker::Process(process)) => Some(
                            process
                                .tunnel_providers()
                                .into_iter()
                                .map(|provider| (plugin_id.clone(), provider))
                                .collect::<Vec<_>>(),
                        ),
                        _ => None,
                    }
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        entries.sort_by(|(left_plugin, left), (right_plugin, right)| {
            (left_plugin, &left.id).cmp(&(right_plugin, &right.id))
        });
        entries
    }

    fn provider_process(&self, plugin_id: &str) -> Result<Process, String> {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        let Some(PluginRuntimeState::Running(running)) = states.get(plugin_id) else {
            return Err(format!("Plugin is not available: {plugin_id}"));
        };
        match &running.runtime {
            Some(Worker::Process(process)) if !process.finished() => Ok(process.clone()),
            _ => Err(format!(
                "Plugin {plugin_id} does not contribute a provider host"
            )),
        }
    }

    pub(crate) async fn provider_status(
        &self,
        plugin_id: &str,
        provider_id: &str,
        request: Value,
    ) -> Result<Value, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .provider_status(plugin_id, provider_id, request, self.rpc_timeout)
            .await
    }

    pub(crate) async fn provider_instance(
        &self,
        plugin_id: &str,
        provider_id: &str,
        request: Value,
    ) -> Result<Value, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .provider_instance(plugin_id, provider_id, request, self.rpc_timeout)
            .await
    }

    pub(crate) async fn provider_catalog_key(
        &self,
        plugin_id: &str,
        provider_id: &str,
        options: Value,
    ) -> Result<Option<String>, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .provider_catalog_key(plugin_id, provider_id, options, self.rpc_timeout)
            .await
    }

    pub(crate) async fn provider_catalog(
        &self,
        plugin_id: &str,
        provider_id: &str,
        options: Value,
    ) -> Result<Value, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .provider_catalog(plugin_id, provider_id, options, self.rpc_timeout)
            .await
    }

    pub(crate) async fn provider_installation(
        &self,
        plugin_id: &str,
        provider_id: &str,
        call: InstallationCall,
        request: Value,
        timeout: Duration,
        reports: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Value, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .provider_installation(plugin_id, provider_id, call, request, timeout, reports)
            .await
    }

    pub(crate) async fn connect_provider(
        &self,
        plugin_id: &str,
        provider_id: &str,
        request: Value,
    ) -> Result<paseo_agent::providers::PluginConnection, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .connect_provider(plugin_id, provider_id, request, self.rpc_timeout)
            .await
    }

    pub(crate) async fn usage_discover(
        &self,
        plugin_id: &str,
        source_id: &str,
        scope: Value,
    ) -> Result<Value, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .usage_discover(plugin_id, source_id, scope, self.rpc_timeout)
            .await
    }

    pub(crate) async fn usage_fetch(
        &self,
        plugin_id: &str,
        source_id: &str,
        input: Value,
    ) -> Result<Value, String> {
        let process = self.provider_process(plugin_id)?;
        process
            .usage_fetch(plugin_id, source_id, input, self.rpc_timeout)
            .await
    }

    /// A caller of `method` needs one of these. `None` when the plugin does not run.
    pub(super) fn call_permissions(
        &self,
        plugin_id: &str,
        method: &str,
        subscription: bool,
    ) -> Option<Vec<DaemonPermission>> {
        match self.worker(plugin_id, "RPC", method).ok()? {
            Worker::Process(process) => process.call_permissions(method, subscription),
            Worker::Thread(runtime, _) => Some(needed(&runtime.methods(), method, subscription)),
        }
    }

    fn worker(&self, plugin_id: &str, kind: &str, method: &str) -> Result<Worker, String> {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        let Some(PluginRuntimeState::Running(running)) = states.get(plugin_id) else {
            return Err(format!("Plugin is not available: {plugin_id}"));
        };
        running
            .runtime
            .clone()
            .ok_or_else(|| format!("Plugin {plugin_id} does not contribute {kind} {method}"))
    }

    pub(super) async fn subscribe(
        &self,
        plugin_id: &str,
        method: &str,
        input: Option<Value>,
        session: Option<SessionContext>,
        events: Events,
    ) -> Result<SubscriptionRelease, String> {
        let runtime = match self.worker(plugin_id, "subscription", method)? {
            Worker::Process(process) => {
                return process
                    .subscribe(plugin_id, method, input, session, self.rpc_timeout, events)
                    .await;
            }
            Worker::Thread(runtime, _) => runtime,
        };
        if !runtime
            .methods()
            .iter()
            .any(|m| m.subscription && m.name == method)
        {
            return Err(format!(
                "Plugin {plugin_id} does not contribute subscription {method}"
            ));
        }

        let id = self.next_invocation.fetch_add(1, Ordering::Relaxed);
        let name = method.to_owned();
        let controller = self.clone();
        let setup = tokio::task::spawn_blocking(move || {
            let worker = Arc::downgrade(&runtime);
            let sink = Arc::new(move |event: &PluginHostEvent| {
                if events.send(event.clone()).is_err()
                    && let Some(worker) = worker.upgrade()
                {
                    worker.request_release(id);
                }
            });
            if let Err(error) = runtime.subscribe(id, &name, input, sink) {
                if matches!(error, PluginError::Transport { .. }) {
                    controller.handle_worker_exit(runtime.plugin_id(), &runtime);
                }
                return Err(error.to_string());
            }
            // A timed-out or disconnected caller drops the task result too.
            Ok(SubscriptionRelease::new(move || {
                runtime.request_release(id)
            }))
        });
        tokio::time::timeout(self.rpc_timeout, setup)
            .await
            .map_err(|_| format!("Plugin RPC timed out: {plugin_id}.{method}"))?
            .map_err(|error| format!("Plugin subscription setup failed: {error}"))?
    }

    #[cfg(test)]
    pub(crate) async fn invoke(
        &self,
        plugin_id: &str,
        method: &str,
        input: Option<Value>,
    ) -> InvocationResult {
        self.invoke_for(None, plugin_id, method, input).await
    }

    /// While the call runs, the plugin may do for it what `session` may.
    pub(crate) async fn invoke_for(
        &self,
        session: Option<SessionContext>,
        plugin_id: &str,
        method: &str,
        input: Option<Value>,
    ) -> InvocationResult {
        let runtime = match self.worker(plugin_id, "RPC", method)? {
            Worker::Process(process) => {
                return process
                    .invoke(plugin_id, method, input, session, self.rpc_timeout)
                    .await;
            }
            Worker::Thread(runtime, _) => runtime,
        };
        if !runtime
            .methods()
            .iter()
            .any(|descriptor| !descriptor.subscription && descriptor.name == method)
        {
            return Err(format!(
                "Plugin {plugin_id} does not contribute RPC {method}"
            ));
        }

        let invocation_id = self.next_invocation.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .expect("plugin invocation mutex poisoned")
            .insert(
                invocation_id,
                PendingInvocation {
                    plugin_id: plugin_id.to_owned(),
                    sender,
                },
            );

        let controller = self.clone();
        let plugin_id_for_worker = plugin_id.to_owned();
        let method_for_worker = method.to_owned();
        drop(tokio::task::spawn_blocking(move || {
            let result = runtime.invoke_output(&method_for_worker, input);
            if matches!(result, Err(PluginError::Transport { .. })) {
                controller.handle_worker_exit(&plugin_id_for_worker, &runtime);
            }
            let completion = controller
                .pending
                .lock()
                .expect("plugin invocation mutex poisoned")
                .remove(&invocation_id);
            if let Some(completion) = completion {
                let _ = completion
                    .sender
                    .send(result.map_err(|error| error.to_string()));
            }
        }));

        match tokio::time::timeout(self.rpc_timeout, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!(
                "Plugin invocation task stopped before producing a result: {plugin_id}"
            )),
            Err(_) => {
                self.pending
                    .lock()
                    .expect("plugin invocation mutex poisoned")
                    .remove(&invocation_id);
                // Same message as upstream `plugins/runtime.ts:1140`. Upstream
                // only rejects the request there; the plugin log entry is the
                // spec's "plugin RPC failure is visible in log" requirement,
                // using the daemon-side `[paseo]` stderr convention of
                // `plugins/runtime.ts:1390,1765`. Only plugin and method names
                // are recorded, never the RPC input or output.
                let message = format!("Plugin RPC timed out: {plugin_id}.{method}");
                self.append_log(
                    plugin_id,
                    PluginLogStream::Stderr,
                    format!("[paseo] {message}"),
                );
                Err(message)
            }
        }
    }

    /// Mirrors upstream `handleChildClose` (`plugins/runtime.ts:1793-1814`)
    /// for a worker that disappeared while its plugin was still published:
    /// the plugin is unpublished with `Plugin process exited: <id>` as its
    /// error and in-flight requests are rejected with that message. Upstream's
    /// plugin log receives the crashed child's stderr; the Boa worker has no
    /// separate stderr, so the exit is recorded as a `[paseo]` stderr entry.
    /// A worker stopped through `stop`/`stop_all` is already `Stopping` and is
    /// not treated as an exit.
    fn handle_worker_exit(&self, plugin_id: &str, runtime: &Arc<PluginRuntime>) {
        let message = format!("Plugin process exited: {plugin_id}");
        {
            let mut states = self
                .states
                .lock()
                .expect("plugin runtime state mutex poisoned");
            let published = matches!(
                states.get(plugin_id),
                Some(PluginRuntimeState::Running(RunningPlugin {
                    runtime: Some(Worker::Thread(current, _)),
                    ..
                })) if Arc::ptr_eq(current, runtime)
            );
            if !published {
                return;
            }
            states.insert(
                plugin_id.to_owned(),
                PluginRuntimeState::Failed(message.clone()),
            );
        }
        self.append_log(
            plugin_id,
            PluginLogStream::Stderr,
            format!("[paseo] {message}"),
        );
        self.reject_pending(plugin_id, &message);
        let _ = self.exits.send((plugin_id.to_owned(), message));
        let events = Arc::clone(&self.events);
        let id = plugin_id.to_owned();
        tokio::spawn(async move { events.catalog_changed(&id).await });
    }

    pub(crate) fn status(&self, plugin_id: &str) -> PluginRuntimeStatusSnapshot {
        let states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        match states.get(plugin_id) {
            Some(PluginRuntimeState::Running(running)) => {
                let error = running.failure();
                PluginRuntimeStatusSnapshot {
                    status: if error.is_some() {
                        PluginRuntimeStatus::Failed
                    } else {
                        PluginRuntimeStatus::Running
                    },
                    error,
                }
            }
            Some(PluginRuntimeState::Failed(error)) => PluginRuntimeStatusSnapshot {
                status: PluginRuntimeStatus::Failed,
                error: Some(error.clone()),
            },
            Some(PluginRuntimeState::Stopping(_)) | Some(PluginRuntimeState::Stopped) | None => {
                PluginRuntimeStatusSnapshot {
                    status: PluginRuntimeStatus::Stopped,
                    error: None,
                }
            }
        }
    }

    pub(crate) fn clear_failure(&self, plugin_id: &str) {
        let mut states = self
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        if matches!(states.get(plugin_id), Some(PluginRuntimeState::Failed(_))) {
            states.insert(plugin_id.to_owned(), PluginRuntimeState::Stopped);
        }
    }

    pub(crate) fn logs(&self, plugin_id: &str) -> Vec<PluginLogEntry> {
        self.logs
            .lock()
            .expect("plugin log mutex poisoned")
            .get(plugin_id)
            .map(|state| state.store.snapshot())
            .unwrap_or_default()
    }

    pub(crate) fn clear_logs(&self, plugin_id: &str) {
        self.logs
            .lock()
            .expect("plugin log mutex poisoned")
            .remove(plugin_id);
    }

    fn reject_pending(&self, plugin_id: &str, message: &str) {
        let completions = {
            let mut pending = self
                .pending
                .lock()
                .expect("plugin invocation mutex poisoned");
            let invocation_ids = pending
                .iter()
                .filter_map(|(invocation_id, invocation)| {
                    (invocation.plugin_id == plugin_id).then_some(*invocation_id)
                })
                .collect::<Vec<_>>();
            invocation_ids
                .into_iter()
                .filter_map(|invocation_id| pending.remove(&invocation_id))
                .collect::<Vec<_>>()
        };
        for completion in completions {
            let _ = completion.sender.send(Err(message.to_owned()));
        }
    }

    pub(super) fn append_log(
        &self,
        plugin_id: &str,
        stream: PluginLogStream,
        message: impl Into<String>,
    ) {
        let mut logs = self.logs.lock().expect("plugin log mutex poisoned");
        logs.entry(plugin_id.to_owned())
            .or_default()
            .sink
            .emit(stream, message);
    }

    fn log_store_and_sink(&self, plugin_id: &str) -> (PluginLogStore, PluginLogSink) {
        let mut logs = self.logs.lock().expect("plugin log mutex poisoned");
        let state = logs.entry(plugin_id.to_owned()).or_default();
        (state.store.clone(), state.sink.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[tokio::test]
    async fn missing_host_fails_server_plugin_and_reports_search_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [
            dir.path().join("bin/paseo-plugin-host"),
            dir.path().join("paseo-plugin-host"),
        ];
        let controller = PluginRuntimeController {
            host: Host::Search(paths.to_vec()),
            ..Default::default()
        };
        let id = "local-example";
        let error = controller
            .start(id, &local_plugin_fixture())
            .await
            .unwrap_err();
        assert!(error.contains("paseo-plugin-host not found"));
        assert!(error.contains("PASEO_PLUGIN_HOST_BIN"));
        for path in paths {
            assert!(error.contains(&path.display().to_string()));
        }
        assert_eq!(
            controller.status(id),
            PluginRuntimeStatusSnapshot {
                status: PluginRuntimeStatus::Failed,
                error: Some(error),
            }
        );
        assert!(controller.catalog().is_empty());
    }

    #[tokio::test]
    async fn test_thread_routes_binary_results_events_and_release() {
        let controller = PluginRuntimeController {
            host: Host::InProcess,
            ..Default::default()
        };
        let fixture = crate::test_paths::manifest_dir().join("tests/fixtures/subscriptions");
        let id = "subscriptions";
        controller.start(id, &fixture).await.unwrap();
        let (sink, mut events) = Events::channel(1024);
        let release = controller
            .subscribe(id, "watch", Some(json!("mixed")), None, sink)
            .await
            .unwrap();
        assert_eq!(
            controller
                .invoke(id, "bytes", Some(json!({})))
                .await
                .unwrap(),
            PluginOutput::Binary(vec![0, 255]),
        );
        for expected in [
            PluginOutput::Json(Some(json!("mixed"))),
            PluginOutput::Binary(vec![1, 0, 254]),
            PluginOutput::Json(Some(json!("ready"))),
            PluginOutput::Json(Some(json!("live"))),
        ] {
            let (PluginHostEvent::SubscriptionEvent { event, .. }, _) = events.try_recv().unwrap()
            else {
                panic!("missing event")
            };
            assert_eq!(event, expected);
        }
        drop(release);
        assert_eq!(
            controller
                .invoke(id, "stats", Some(json!({})))
                .await
                .unwrap(),
            PluginOutput::Json(Some(json!({"aborted":"mixed", "cleaned":1}))),
        );
        controller.stop_all().await;
    }

    fn local_plugin_fixture() -> PathBuf {
        let path = crate::test_paths::manifest_dir()
            .join("../../tests/fixtures/upstream/plugin-examples/local-plugin");
        assert!(path.is_dir(), "local-plugin fixture should exist");
        path
    }

    fn published_runtime(
        controller: &PluginRuntimeController,
        plugin_id: &str,
    ) -> Arc<PluginRuntime> {
        let states = controller
            .states
            .lock()
            .expect("plugin runtime state mutex poisoned");
        match states.get(plugin_id) {
            Some(PluginRuntimeState::Running(RunningPlugin {
                runtime: Some(Worker::Thread(runtime, _)),
                ..
            })) => Arc::clone(runtime),
            _ => panic!("plugin {plugin_id} should be running with a server worker"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_waits_for_timed_out_worker_before_creating_a_replacement() {
        let id = "local-example";
        let controller = PluginRuntimeController {
            host: Host::InProcess,
            shutdown_timeout: Duration::from_millis(200),
            ..Default::default()
        };
        let plugin = tempfile::tempdir().unwrap();
        std::fs::copy(
            local_plugin_fixture().join("paseo-plugin.json"),
            plugin.path().join("paseo-plugin.json"),
        )
        .unwrap();
        std::fs::write(
            plugin.path().join("index.server.ts"),
            r#"export default function contribute() {
                console.log("worker started");
                return () => {
                    console.log("cleanup started");
                    console.log("cleanup finished");
                };
            }"#,
        )
        .unwrap();

        // Hold the real Boa thread inside its cleanup callback without a JS busy loop.
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let store = PluginLogStore::default();
        let output = store.clone();
        let sink = PluginLogSink::from_handler(move |entry| {
            let cleanup = entry.message == "cleanup started";
            output.push(entry);
            if cleanup {
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
        });
        controller
            .logs
            .lock()
            .unwrap()
            .insert(id.to_owned(), PluginLogState { store, sink });
        controller.start(id, plugin.path()).await.unwrap();
        assert_eq!(
            controller.stop(id).await.unwrap_err(),
            "plugin shutdown timed out after 200ms"
        );

        // Reload clears the failure and calls stop again before starting.
        controller.clear_failure(id);
        controller.stop(id).await.unwrap();
        let retry = Instant::now();
        let error = controller.start(id, plugin.path()).await.unwrap_err();
        assert!(retry.elapsed() >= controller.shutdown_timeout);
        assert_eq!(
            error,
            "previous worker for plugin local-example is still running after shutdown timeout"
        );
        assert_eq!(
            controller.status(id),
            PluginRuntimeStatusSnapshot {
                status: PluginRuntimeStatus::Failed,
                error: Some(error.clone()),
            }
        );
        let logs = controller.logs(id);
        assert!(
            logs.iter()
                .any(|entry| entry.stream == PluginLogStream::Stderr
                    && entry.message == format!("[paseo] Plugin failed to load: {error}"))
        );
        assert_eq!(
            logs.iter()
                .filter(|entry| entry.message == "worker started")
                .count(),
            1
        );
        assert!(logs.iter().any(|entry| entry.message == "cleanup started"));
        assert!(!logs.iter().any(|entry| entry.message == "cleanup finished"));
        assert!(controller.catalog().is_empty());

        drop(release);
        controller.start(id, plugin.path()).await.unwrap();
        assert_eq!(controller.status(id).status, PluginRuntimeStatus::Running);
        assert!(controller.draining.lock().unwrap().is_empty());
        let events = controller
            .logs(id)
            .into_iter()
            .map(|entry| entry.message)
            .filter(|message| !message.starts_with("[paseo]"))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                "worker started",
                "cleanup started",
                "cleanup finished",
                "worker started"
            ]
        );
        controller.stop_all().await;
    }

    #[tokio::test]
    async fn stop_all_waits_for_draining_workers_but_leaves_stuck_ones_tracked() {
        let controller = PluginRuntimeController {
            shutdown_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        let (finish, worker) = oneshot::channel::<()>();
        {
            let mut draining = controller.draining.lock().unwrap();
            draining.insert("finishing".to_owned(), worker.map(drop).boxed().shared());
            draining.insert("stuck".to_owned(), std::future::pending().boxed().shared());
        }

        let started = Instant::now();
        let stop = tokio::time::timeout(Duration::from_secs(2), controller.stop_all());
        let (result, ()) = tokio::join!(stop, async {
            tokio::task::yield_now().await;
            finish.send(()).unwrap();
        });
        result.expect("stop_all must be bounded");
        assert!(started.elapsed() >= controller.shutdown_timeout);
        let draining = controller.draining.lock().unwrap();
        assert!(!draining.contains_key("finishing"));
        assert!(draining.contains_key("stuck"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_exit_during_rpc_fails_plugin_and_reaches_plugin_log() {
        let controller = PluginRuntimeController {
            host: Host::InProcess,
            ..Default::default()
        };
        controller
            .start("local-example", &local_plugin_fixture())
            .await
            .expect("local plugin should start");
        let runtime = published_runtime(&controller, "local-example");
        // Take the worker away behind the controller's back, as a crashed
        // worker thread would, instead of going through `stop`.
        tokio::task::spawn_blocking(move || runtime.shutdown())
            .await
            .expect("shutdown task should finish")
            .expect("worker should shut down");

        let error = controller
            .invoke("local-example", "increment", Some(json!({ "value": 41 })))
            .await
            .expect_err("an RPC to an exited worker should fail");
        assert_eq!(error, "Plugin process exited: local-example");
        assert_eq!(
            controller.status("local-example"),
            PluginRuntimeStatusSnapshot {
                status: PluginRuntimeStatus::Failed,
                error: Some("Plugin process exited: local-example".to_owned()),
            }
        );
        let entries = controller
            .logs("local-example")
            .into_iter()
            .map(|entry| (entry.stream, entry.message))
            .collect::<Vec<_>>();
        assert_eq!(
            entries.last(),
            Some(&(
                PluginLogStream::Stderr,
                "[paseo] Plugin process exited: local-example".to_owned(),
            ))
        );
        assert!(
            entries.iter().all(|(_, message)| !message.contains("41")),
            "plugin log must not contain RPC input: {entries:?}"
        );
        assert!(controller.catalog().is_empty());

        controller.stop_all().await;
    }
}

#[cfg(all(test, unix))]
#[path = "supervision_tests.rs"]
mod supervision_tests;
