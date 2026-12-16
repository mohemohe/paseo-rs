//! One supervisor task per enabled server contribution. It is the sole owner
//! of the child and reaps it before it can start another generation.
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use paseo_plugin_runtime::{
    LifecycleCapabilities, LifecycleReply, PluginError, PluginHostCommand, PluginHostEvent,
    PluginLogSink, PluginLogStream, PluginOutput, RpcMethodDescriptor, RuntimePluginBundle,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};

use super::SubscriptionRelease;
use super::runtime_controller::WorktreeCall;
use super::subscriptions::Events;
use crate::services::agent::AgentService;

const RESTART_WINDOW: Duration = Duration::from_secs(60);
const MAX_RESTARTS: usize = 3;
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

// Shared across fresh supervisors (reload/enable) and automatic child restarts.
pub(super) fn next_instance() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

enum Phase {
    Starting,
    Ready {
        generation: u64,
        methods: Vec<RpcMethodDescriptor>,
        lifecycle: LifecycleCapabilities,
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
}

struct Request {
    generation: u64,
    request_id: u64,
    method: String,
    command: Box<PluginHostCommand>,
    events: Option<Events>,
    deadline: Instant,
    reply: oneshot::Sender<Reply>,
}

enum Cancellation {
    AgentTool,
    Hook,
    Worktree,
}

struct Pending {
    cancellation: Option<Cancellation>,
    method: String,
    deadline: Instant,
    reply: oneshot::Sender<Reply>,
}

#[derive(Clone)]
pub(super) struct Process {
    phase: watch::Receiver<Phase>,
    // Never reuse a subscription id after a restart. A late release must not
    // address a subscription on the replacement child.
    next_id: Arc<AtomicU64>,
    calls: mpsc::UnboundedSender<Call>,
    stop: watch::Sender<Option<Instant>>,
    done: Shared<BoxFuture<'static, Result<(), String>>>,
}

impl Process {
    pub(super) async fn start(
        path: PathBuf,
        bundle: RuntimePluginBundle,
        log: PluginLogSink,
        shutting_down: watch::Receiver<bool>,
        agent: Option<AgentService>,
        backoff: Duration,
    ) -> Result<Self, String> {
        let (phase_tx, phase) = watch::channel(Phase::Starting);
        let (calls, requests) = mpsc::unbounded_channel();
        let (stop, desired) = watch::channel(None);
        let (ready, started) = oneshot::channel();
        let supervisor = Supervisor {
            agent,
            notifications: Default::default(),
            path,
            bundle,
            log,
            phase: phase_tx,
            stop: desired,
            shutting_down,
            calls: requests,
            ready: Some(ready),
            generation: 0,
        };
        let done = tokio::spawn(supervisor.run(backoff))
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

    /// Observe crash/restart transitions without keeping the process alive.
    /// Initial readiness is announced when the controller publishes the catalog.
    pub(super) fn phase_changes(&self) -> impl futures_util::Stream<Item = ()> + Send + 'static {
        let mut phase = self.phase.clone();
        phase.mark_unchanged();
        futures_util::stream::unfold(phase, |mut phase| async move {
            phase.changed().await.ok()?;
            Some(((), phase))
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
                events: None,
                deadline: Instant::now() + timeout,
                reply,
            }))
            .map_err(|_| unavailable())?;
        match response.await {
            Ok(Reply::Rpc(Ok(PluginOutput::Json(value)))) => Ok(value),
            Ok(Reply::Error(message)) => Err(message),
            Ok(Reply::Rpc(Err(PluginError::WorkerExited { .. })) | Reply::Stopped) | Err(_) => {
                Err(unavailable())
            }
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
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        {
            let phase = self.phase.borrow();
            let Phase::Ready { generation, .. } = &*phase else {
                return Err(format!("Plugin is not available: {id}"));
            };
            let command = match call {
                WorktreeCall::Hook(name) => PluginHostCommand::Hook {
                    request_id,
                    name: name.into(),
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
                    events: None,
                    deadline: Instant::now() + timeout,
                    reply,
                }))
                .map_err(|_| format!("Plugin is not available: {id}"))?;
        }
        match response.blocking_recv() {
            Ok(Reply::Rpc(Ok(PluginOutput::Json(value)))) => Ok(value),
            Ok(Reply::Rpc(Ok(PluginOutput::Binary(_)))) => {
                Err("expected JSON lifecycle result".into())
            }
            Ok(Reply::Rpc(Err(error))) => Err(error.to_string()),
            Ok(Reply::Error(message)) => Err(message),
            Ok(Reply::Stopped) | Err(_) => Err(format!("Plugin stopped: {id}")),
        }
    }

    pub(super) async fn invoke(
        &self,
        id: &str,
        method: &str,
        input: Option<Value>,
        timeout: Duration,
    ) -> Result<PluginOutput, String> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.request(id, method, input, timeout, request_id, None)
            .await
    }

    pub(super) async fn subscribe(
        &self,
        id: &str,
        method: &str,
        input: Option<Value>,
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
        self.request(id, method, input, timeout, request_id, Some(events))
            .await?;
        Ok(release)
    }

    async fn request(
        &self,
        id: &str,
        method: &str,
        input: Option<Value>,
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
                    events,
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

impl Supervisor {
    fn desired(&self) -> bool {
        self.stop.borrow().is_none() && !*self.shutting_down.borrow() && !self.calls.is_closed()
    }

    async fn run(mut self, backoff: Duration) -> Result<(), String> {
        let mut attempts = VecDeque::<Instant>::new();
        while self.desired() {
            self.generation = next_instance();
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
            self.reject(pending, Some(error));

            let now = Instant::now();
            attempts.retain(|at| now.duration_since(*at) < RESTART_WINDOW);
            if attempts.len() >= MAX_RESTARTS {
                self.log.emit(
                    PluginLogStream::Stderr,
                    "[paseo] Plugin restart limit reached (3 in 60s)",
                );
                break;
            }
            let delay = backoff * (1 << attempts.len());
            tokio::select! {
                _ = self.stop.changed() => break,
                _ = self.shutting_down.changed() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            attempts.push_back(Instant::now());
        }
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

    async fn run_child(&mut self, pending: &mut BTreeMap<u64, Pending>) -> Result<(), String> {
        let mut command = Command::new(&self.path);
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
        let _ = commands.send(PluginHostCommand::initialize(
            &self.bundle.plugin_id,
            self.bundle.clone(),
        ));
        let mut writer = tokio::spawn(write_commands(stdin, rx));
        let mut initialized = false;
        let mut stopping = None;
        let mut shutdown_complete = false;
        let mut exited = None;
        // Scoped to this generation. EOF on each event stream also notifies
        // the session when the child dies without a subscription.closed.
        // A slow database or subscriber must not stall the child watchdog.
        // Dropping the set cancels outstanding work on a worker restart.
        let mut host_calls = tokio::task::JoinSet::new();
        let mut subscriptions = BTreeMap::<u64, Events>::new();
        // Only a blocked worker needs escalation. The caller never waits for this ack.
        let mut cancel_deadlines = BTreeMap::<u64, Instant>::new();
        let init_deadline = Instant::now() + INITIALIZE_TIMEOUT;
        let mut reason = None;
        loop {
            let first = pending
                .iter()
                .min_by_key(|(_, p)| p.deadline)
                .map(|(&id, p)| (id, p.deadline));
            let deadline = stopping
                .or_else(|| (!initialized).then_some(init_deadline))
                .or_else(|| first.map(|(_, at)| at));
            let cancel_deadline = cancel_deadlines.values().min().copied();
            tokio::select! {
                biased;
                changed = self.stop.changed() => {
                    if changed.is_err() { break; }
                    if stopping.is_none() {
                        let _ = commands.send(PluginHostCommand::Shutdown { request_id: 0 });
                        self.reject(std::mem::take(pending), None);
                    }
                    stopping = *self.stop.borrow_and_update();
                }
                _ = self.shutting_down.changed(), if !initialized && stopping.is_none() => break,
                _ = sleep_until(cancel_deadline.unwrap_or(init_deadline)), if cancel_deadline.is_some() && stopping.is_none() => {
                    reason = Some("plugin lifecycle cancellation timed out".into());
                    break;
                }
                _ = sleep_until(deadline.unwrap_or(init_deadline)), if deadline.is_some() => {
                    if stopping.is_some() {
                        reason = Some("plugin shutdown timed out".to_string());
                    } else if let Some((id, _)) = first {
                        let call = pending.remove(&id).unwrap();
                        let message = format!("Plugin RPC timed out: {}.{}", self.bundle.plugin_id, call.method);
                        self.log.emit(PluginLogStream::Stderr, format!("[paseo] {message}"));
                        let _ = call.reply.send(Reply::Error(message));
                        if let Some(kind) = call.cancellation {
                            let _ = commands.send(match kind {
                                Cancellation::AgentTool => {
                                    // An expired tool must not take down the worker, even
                                    // if its JS handler cannot acknowledge cancellation.
                                    let _ = commands.send(PluginHostCommand::HookCancel { request_id: id });
                                    continue;
                                }
                                Cancellation::Hook => PluginHostCommand::HookCancel { request_id: id },
                                Cancellation::Worktree => PluginHostCommand::WorktreeCancel { request_id: id },
                            });
                            cancel_deadlines.insert(id, Instant::now() + Duration::from_millis(250));
                            continue;
                        }
                        reason = Some("RPC deadline exceeded".into());
                    } else {
                        reason = Some("plugin host initialization timed out".into());
                    }
                    break;
                }
                Some(reply) = host_calls.join_next(), if !host_calls.is_empty() => {
                    match reply {
                        Ok(command) => { let _ = commands.send(command); }
                        Err(error) => {
                            reason = Some(format!("plugin host call failed: {error}"));
                            break;
                        }
                    }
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
                    match event {
                        Some(PluginHostEvent::Ready { plugin_id, methods, lifecycle })
                            if !initialized && plugin_id == self.bundle.plugin_id => {
                            if !self.desired() { break; }
                            initialized = true;
                            self.phase.send_replace(Phase::Ready {
                                generation: self.generation, methods, lifecycle,
                                #[cfg(test)]
                                pid,
                            });
                            if let Some(ready) = self.ready.take() {
                                let _ = ready.send(Ok(()));
                            } else {
                                self.log.emit(PluginLogStream::Stdout, "[paseo] Plugin restarted");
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
                        Some(PluginHostEvent::LifecycleCanceled { request_id }) => {
                            cancel_deadlines.remove(&request_id);
                        }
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
                        Some(PluginHostEvent::Log { entry }) => self.log.emit(entry.stream, entry.message),
                        Some(PluginHostEvent::Result { request_id, output }) => {
                            if let Some(call) = pending.remove(&request_id) {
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
                            if let Some(call) = pending.remove(&id) {
                                let _ = call.reply.send(Reply::Rpc(Err(error)));
                            }
                        }
                        Some(PluginHostEvent::Error { error, .. }) => {
                            reason = Some(error.to_string());
                            break;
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
                        None => break,
                    };
                    if call.generation != self.generation {
                        let _ = call.reply.send(Reply::Rpc(Err(PluginError::WorkerExited {
                            plugin_id: self.bundle.plugin_id.clone(),
                        })));
                        continue;
                    }
                    let Request { request_id, method, command, events, deadline, reply, .. } = call;
                    let cancellation = match &*command {
                        PluginHostCommand::AgentToolCall { .. } => Some(Cancellation::AgentTool),
                        PluginHostCommand::AgentOpen { .. } | PluginHostCommand::AgentToolDetach { .. } |
                        PluginHostCommand::Hook { .. } => Some(Cancellation::Hook),
                        PluginHostCommand::WorktreeCreate { .. }
                        | PluginHostCommand::WorktreeRemove { .. }
                        | PluginHostCommand::WorktreeRestore { .. } => Some(Cancellation::Worktree),
                        _ => None,
                    };
                    pending.insert(request_id, Pending {
                        cancellation,
                        method, deadline, reply,
                    });
                    if let Some(events) = events {
                        // Install the route before sending. The session drains
                        // this channel only after responding to the subscriber.
                        subscriptions.insert(request_id, events);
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
