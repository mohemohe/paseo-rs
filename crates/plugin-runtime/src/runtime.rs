use crate::host::{
    HostStateHandle, PluginHostState, create_handler_context, create_server_context,
    install_console,
};
use crate::jobs::PluginJobExecutor;
use crate::loader::PluginModuleLoader;
use crate::{
    PluginError, PluginHostEventSink, PluginLogEntry, PluginLogSink, PluginLogStore, PluginOutput,
    PluginSchemaShape, RpcMethodDescriptor, RuntimePluginBundle,
};
use boa_engine::builtins::promise::PromiseState;
use boa_engine::builtins::typed_array::TypedArray;
use boa_engine::error::{EngineError, RuntimeLimitError};
use boa_engine::job::JobExecutor;
use boa_engine::object::builtins::{JsFunction, JsPromise, JsUint8Array};
use boa_engine::string::CodePoint;
use boa_engine::{
    Context, JsBigInt, JsError, JsNativeError, JsObject, JsString, JsValue, js_string,
};
use paseo_plugin_compiler::CompiledPlugin;
use paseo_protocol::binary_frames::MAX_PLUGIN_PAYLOAD_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

mod lifecycle;
pub use lifecycle::LifecycleTarget;
mod subscriptions;
use crate::{LifecycleCapabilities, PluginHostEvent};
mod timers;

/// Maximum loop iterations that one Boa call frame in a plugin may execute.
///
/// Boa 0.22 enforces this budget from its `Opcode::IncrementLoopIteration`
/// instruction and raises the uncatchable
/// `RuntimeLimitError::LoopIteration` engine error when it is exceeded. The
/// separate promise-job pump remains bounded at `MAX_JOBS_PER_PUMP`; together
/// these finite budgets prevent synchronous `for`/`while` loops and endless
/// promise reaction chains from blocking module evaluation, RPC invocation,
/// cleanup, or host shutdown. One million iterations is deliberately generous
/// for ordinary control flow while keeping a stuck plugin responsive in tests
/// and process shutdown.
pub const PLUGIN_LOOP_ITERATION_LIMIT: u64 = 1_000_000;

/// Maximum JavaScript function recursion depth. This matches Boa 0.22's
/// default, but is configured explicitly so plugin execution does not depend
/// on upstream defaults remaining finite.
pub const PLUGIN_RECURSION_LIMIT: usize = 512;

/// Maximum Boa VM stack size. This matches Boa 0.22's default, but is
/// configured explicitly for the same reason as the recursion limit.
pub const PLUGIN_STACK_SIZE_LIMIT: usize = 1024 * 10;

/// Depth ticket budget used by serde_json's framed decoder. Each object or
/// array start consumes one ticket before its contents are parsed.
const FRAMED_JSON_DECODER_DEPTH_LIMIT: usize = 128;

/// serde_json reports `recursion limit exceeded` when the final depth ticket
/// is consumed, so a valid frame can contain at most one fewer nested
/// container than the decoder's configured ticket budget.
const FRAMED_JSON_CONTAINER_CAPACITY: usize = FRAMED_JSON_DECODER_DEPTH_LIMIT - 1;

/// The JSON-lines `PluginHostEvent` is itself one JSON object envelope around
/// the RPC output payload.
const PLUGIN_HOST_EVENT_ENVELOPE_DEPTH: usize = 1;

/// Maximum nested object/array containers in plugin RPC output. This leaves
/// enough serde_json recursion budget for the framed `PluginHostEvent`
/// envelope, so every accepted success remains decodable by the parent.
pub const PLUGIN_JSON_DEPTH_LIMIT: usize =
    FRAMED_JSON_CONTAINER_CAPACITY - PLUGIN_HOST_EVENT_ENVELOPE_DEPTH;

pub const PLUGIN_JSON_SERIALIZED_SIZE_LIMIT: usize = 8 * 1024 * 1024;

/// Result of a graceful runtime shutdown. `cleanup_error` is structured
/// evidence of failure; a completed process shutdown is not represented as a
/// successful cleanup when this field is set.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginShutdownReport {
    pub cleanup_invoked: bool,
    pub cleanup_error: Option<PluginError>,
}

type InvocationReply = Box<dyn FnOnce(Result<PluginOutput, PluginError>) + Send>;

struct PendingRpc {
    lifecycle: Option<u64>,
    method: String,
    promise: JsPromise,
    paseo: Option<JsObject>,
    respond: InvocationReply,
}

enum ControlMessage {
    DaemonSink(Arc<PluginHostEventSink>),
    ServerId(String),
    DaemonResult {
        request_id: u64,
        result: Result<Value, String>,
    },
    Announce(Arc<PluginHostEventSink>),
    TimelineSink(Arc<PluginHostEventSink>),
    TimelineAppendResult {
        request_id: u64,
        result: Result<Value, String>,
    },
    TimelineRefetchResult {
        request_id: u64,
        result: Result<Value, String>,
    },
    AgentSendResult {
        request_id: u64,
        result: Result<(), String>,
    },
    RespondPermissionResult {
        request_id: u64,
        result: Result<(), String>,
    },
    PaseoCallResult {
        request_id: u64,
        result: Result<Value, String>,
    },
    PaseoSubscribeResult {
        subscription_id: u64,
        result: Result<Value, String>,
    },
    PaseoEvent {
        subscription_id: u64,
        event: Value,
    },
    PaseoSubscriptionClosed {
        subscription_id: u64,
        error: Option<String>,
    },
    CancelLifecycle(u64),
    Caller(Value),
    Invoke {
        lifecycle: Option<u64>,
        method: String,
        input: Option<Value>,
        respond: InvocationReply,
    },
    Subscribe {
        subscription_id: u64,
        method: String,
        input: Option<Value>,
        sink: Arc<PluginHostEventSink>,
        ack: Box<dyn FnOnce() + Send>,
        respond: Sender<Result<(), PluginError>>,
    },
    Release {
        subscription_id: u64,
        respond: Option<Sender<Result<(), PluginError>>>,
    },
    Shutdown {
        respond: Sender<Result<PluginShutdownReport, PluginError>>,
    },
}

/// Owner-side handle for one server plugin runtime.
///
/// Every Boa `Context`, module, function, and value is created, used, and
/// dropped on the dedicated worker thread spawned by `start*`. This handle
/// carries only owned serializable values and synchronization primitives.
pub struct PluginRuntime {
    plugin_id: String,
    commands: Sender<ControlMessage>,
    lifecycle: Arc<Mutex<LifecycleCapabilities>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    log_store: PluginLogStore,
    methods: Arc<Mutex<Vec<RpcMethodDescriptor>>>,
    shutdown_report: Arc<Mutex<Option<PluginShutdownReport>>>,
    shutdown_lock: Mutex<()>,
    control_lock: Mutex<()>,
    accepting_control: AtomicBool,
}

impl PluginRuntime {
    /// Starts a compiled plugin server contribution on a dedicated Boa thread.
    pub fn start(compiled: &CompiledPlugin) -> Result<Self, PluginError> {
        let bundle = RuntimePluginBundle::from_compiled(compiled)?;
        Self::start_bundle(bundle)
    }

    /// Starts an owned serializable bundle with an in-memory bounded log tail.
    pub fn start_bundle(bundle: RuntimePluginBundle) -> Result<Self, PluginError> {
        let store = PluginLogStore::default();
        let sink = PluginLogSink::memory(store.clone());
        Self::start_bundle_with_log_sink(bundle, sink, store)
    }

    /// Starts a bundle with a custom owned log sink. Process hosts use this to
    /// forward logs as protocol events while tests and the daemon can use the
    /// memory sink.
    pub fn start_bundle_with_log_sink(
        bundle: RuntimePluginBundle,
        log_sink: PluginLogSink,
        log_store: PluginLogStore,
    ) -> Result<Self, PluginError> {
        Self::start_bundle_with_settings(bundle, log_sink, log_store, None)
    }

    /// Like [`Self::start_bundle_with_log_sink`], with the plugin's host-scoped
    /// settings directory (`<paseo_home>/plugin-settings/<pluginId>`). Without
    /// one, `registerSettings` fails as it does upstream.
    pub fn start_bundle_with_settings(
        bundle: RuntimePluginBundle,
        log_sink: PluginLogSink,
        log_store: PluginLogStore,
        settings_directory: Option<std::path::PathBuf>,
    ) -> Result<Self, PluginError> {
        let plugin_id = bundle.plugin_id.clone();
        let (commands, command_rx) = channel::<ControlMessage>();
        let (initialize_tx, initialize_rx) =
            channel::<Result<Vec<RpcMethodDescriptor>, PluginError>>();
        let methods = Arc::new(Mutex::new(Vec::new()));

        let lifecycle = Arc::new(Mutex::new(LifecycleCapabilities::default()));
        let worker_lifecycle = lifecycle.clone();
        let worker = thread::Builder::new()
            .name(format!("paseo-plugin-{plugin_id}"))
            .spawn(move || {
                worker_main(
                    bundle,
                    command_rx,
                    initialize_tx,
                    log_sink,
                    worker_lifecycle,
                    settings_directory,
                )
            })
            .map_err(|error| {
                PluginError::transport(format!(
                    "failed to spawn dedicated plugin runtime thread: {error}"
                ))
            })?;

        let initialized = match initialize_rx.recv() {
            Ok(initialized) => initialized,
            Err(_) => {
                let _ = worker.join();
                return Err(PluginError::transport(
                    "plugin runtime thread exited before initialization",
                ));
            }
        };
        let descriptors = match initialized {
            Ok(descriptors) => descriptors,
            Err(error) => {
                let _ = worker.join();
                return Err(error);
            }
        };
        *methods
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = descriptors;

        Ok(Self {
            plugin_id,
            commands,
            lifecycle,
            worker: Mutex::new(Some(worker)),
            log_store,
            methods,
            shutdown_report: Arc::new(Mutex::new(None)),
            shutdown_lock: Mutex::new(()),
            control_lock: Mutex::new(()),
            accepting_control: AtomicBool::new(true),
        })
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// RPC method metadata captured at initialization. Output schemas are for
    /// caller-side validation; worker invocation returns handler output raw.
    pub fn methods(&self) -> Vec<RpcMethodDescriptor> {
        self.methods
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Bounded owned log tail for this runtime instance.
    pub fn logs(&self) -> Vec<PluginLogEntry> {
        self.log_store.snapshot()
    }

    /// Validates an output on the caller side using initialization metadata.
    /// This does not execute JavaScript and is not part of worker-side RPC
    /// input validation.
    pub fn validate_output(&self, method: &str, output: &Value) -> Result<Value, PluginError> {
        let methods = self.methods();
        let Some(descriptor) = methods.iter().find(|descriptor| descriptor.name == method) else {
            return Err(PluginError::RpcUnknownMethod {
                method: method.to_owned(),
            });
        };
        descriptor
            .output
            .validate(output)
            .map_err(|message| PluginError::RpcSchema {
                method: method.to_owned(),
                message: format!("plugin {:?}: {message}", self.plugin_id),
            })
    }

    /// Invokes a registered server RPC. The input is validated inside the
    /// plugin worker before the JavaScript handler is called. The returned
    /// output is raw handler output for caller-side validation.
    pub fn invoke(
        &self,
        method: &str,
        input: impl Into<Option<Value>>,
    ) -> Result<Option<Value>, PluginError> {
        match self.invoke_output(method, input.into())? {
            PluginOutput::Json(value) => Ok(value),
            PluginOutput::Binary(_) => Err(PluginError::rpc_transport(
                method,
                "use invoke_output to receive binary output",
            )),
        }
    }

    /// Invokes an RPC, preserving top-level Uint8Array views as bytes.
    pub fn invoke_output(
        &self,
        method: &str,
        input: Option<Value>,
    ) -> Result<PluginOutput, PluginError> {
        self.request(|respond| ControlMessage::Invoke {
            lifecycle: None,
            method: method.to_owned(),
            input,
            respond: Box::new(move |result| {
                let _ = respond.send(result);
            }),
        })
    }

    /// Relay worker-originated requests to the owning daemon.
    pub fn set_timeline_sink(&self, sink: Arc<PluginHostEventSink>) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::TimelineSink(sink))
    }

    /// Connect the worker to its daemon after successful initialization.
    pub fn set_daemon_sink(&self, sink: Arc<PluginHostEventSink>) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::DaemonSink(sink))
    }

    /// The id of the daemon, for the addresses of its agents.
    pub fn set_server_id(&self, server_id: String) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::ServerId(server_id))
    }

    pub fn timeline_append_result(
        &self,
        request_id: u64,
        result: Result<paseo_protocol::AgentTimelineCursor, String>,
    ) -> Result<(), PluginError> {
        let result =
            result.map(|cursor| serde_json::json!({"seq": cursor.seq, "epoch": cursor.epoch}));
        self.enqueue(ControlMessage::TimelineAppendResult { request_id, result })
    }

    pub fn timeline_refetch_result(
        &self,
        request_id: u64,
        result: Result<Value, String>,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::TimelineRefetchResult { request_id, result })
    }

    pub fn agent_send_result(
        &self,
        request_id: u64,
        result: Result<(), String>,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::AgentSendResult { request_id, result })
    }

    pub fn respond_to_permission_result(
        &self,
        request_id: u64,
        result: Result<(), String>,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::RespondPermissionResult { request_id, result })
    }

    pub fn notification_send_result(
        &self,
        request_id: u64,
        result: Result<Value, String>,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::DaemonResult { request_id, result })
    }

    pub fn paseo_call_result(
        &self,
        request_id: u64,
        result: Result<Value, String>,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::PaseoCallResult { request_id, result })
    }

    pub fn paseo_subscribe_result(
        &self,
        subscription_id: u64,
        result: Result<Value, String>,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::PaseoSubscribeResult {
            subscription_id,
            result,
        })
    }

    pub fn paseo_event(&self, subscription_id: u64, event: Value) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::PaseoEvent {
            subscription_id,
            event,
        })
    }

    pub fn paseo_subscription_closed(
        &self,
        subscription_id: u64,
        error: Option<String>,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::PaseoSubscriptionClosed {
            subscription_id,
            error,
        })
    }

    /// Names who causes the next call, as `{account, origin}`.
    pub fn set_caller(&self, caller: Value) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::Caller(caller))
    }

    /// Queue in wire order. The reply runs on the worker and must not wait on it.
    pub fn enqueue_invocation(
        &self,
        method: String,
        input: Option<Value>,
        respond: impl FnOnce(Result<PluginOutput, PluginError>) + Send + 'static,
    ) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::Invoke {
            lifecycle: None,
            method,
            input,
            respond: Box::new(respond),
        })
    }

    /// Start a subscription. The sink runs on the worker thread and can
    /// receive events before this call returns. It must not block on the worker.
    pub fn subscribe(
        &self,
        subscription_id: u64,
        method: &str,
        input: Option<Value>,
        sink: Arc<PluginHostEventSink>,
    ) -> Result<(), PluginError> {
        self.subscribe_with_ack(subscription_id, method, input, sink, || {})
    }

    /// Acknowledge successful synchronous setup on the worker before any push jobs run.
    pub fn subscribe_with_ack(
        &self,
        subscription_id: u64,
        method: &str,
        input: Option<Value>,
        sink: Arc<PluginHostEventSink>,
        ack: impl FnOnce() + Send + 'static,
    ) -> Result<(), PluginError> {
        self.request(|respond| ControlMessage::Subscribe {
            ack: Box::new(ack),
            subscription_id,
            method: method.to_owned(),
            input,
            sink,
            respond,
        })
    }

    /// Abort the subscription and run any registered cleanup.
    pub fn release(&self, subscription_id: u64) -> Result<(), PluginError> {
        self.request(|respond| ControlMessage::Release {
            subscription_id,
            respond: Some(respond),
        })
    }

    /// Enqueue release without waiting for JS, for use from a client's Drop.
    pub fn request_release(&self, subscription_id: u64) {
        let _ = self.enqueue(ControlMessage::Release {
            subscription_id,
            respond: None,
        });
    }

    fn request<T>(
        &self,
        command: impl FnOnce(Sender<Result<T, PluginError>>) -> ControlMessage,
    ) -> Result<T, PluginError> {
        let (respond, response) = channel();
        self.enqueue(command(respond))?;
        response
            .recv()
            .map_err(|_| PluginError::transport("plugin runtime stopped during request"))?
    }

    fn enqueue(&self, command: ControlMessage) -> Result<(), PluginError> {
        let _control = self
            .control_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.accepting_control.load(Ordering::SeqCst) {
            return Err(PluginError::transport("plugin runtime is stopping"));
        }
        self.commands
            .send(command)
            .map_err(|_| PluginError::transport("plugin runtime is stopped"))
    }

    /// Gracefully shuts the runtime down. Cleanup is invoked at most once;
    /// repeated calls return the first report.
    pub fn shutdown(&self) -> Result<PluginShutdownReport, PluginError> {
        let _guard = self
            .shutdown_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(report) = self
            .shutdown_report
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Ok(report);
        }

        let (respond, response) = channel();
        {
            let _control = self
                .control_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.accepting_control.store(false, Ordering::SeqCst);
            self.commands
                .send(ControlMessage::Shutdown { respond })
                .map_err(|_| PluginError::transport("plugin runtime is already stopped"))?;
        }
        let report = response
            .recv()
            .map_err(|_| PluginError::transport("plugin runtime stopped during shutdown"))??;

        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = worker.join();
        }
        *self
            .shutdown_report
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(report.clone());
        Ok(report)
    }
}

impl std::fmt::Debug for PluginRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginRuntime")
            .field("plugin_id", &self.plugin_id)
            .finish_non_exhaustive()
    }
}

impl Drop for PluginRuntime {
    fn drop(&mut self) {
        if self
            .shutdown_report
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none()
        {
            let (respond, response) = channel();
            let sent = {
                let _control = self
                    .control_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.accepting_control.store(false, Ordering::SeqCst);
                self.commands
                    .send(ControlMessage::Shutdown { respond })
                    .is_ok()
            };
            if sent {
                let _ = response.recv();
            }
        }
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = worker.join();
        }
    }
}

fn worker_main(
    bundle: RuntimePluginBundle,
    commands: Receiver<ControlMessage>,
    initialize: Sender<Result<Vec<RpcMethodDescriptor>, PluginError>>,
    log_sink: PluginLogSink,
    lifecycle: Arc<Mutex<LifecycleCapabilities>>,
    settings_directory: Option<std::path::PathBuf>,
) {
    let mut worker = match PluginWorker::new(bundle, log_sink, lifecycle, settings_directory) {
        Ok(worker) => worker,
        Err(error) => {
            let _ = initialize.send(Err(error));
            return;
        }
    };
    let descriptors = worker.method_descriptors();
    if initialize.send(Ok(descriptors)).is_err() {
        return;
    }

    let mut pending = Vec::new();
    loop {
        let command = match worker.next_timer_delay() {
            Some(delay) => match commands.recv_timeout(delay) {
                Ok(command) => command,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    worker.fire_due_timer();
                    worker.poll_pending(&mut pending);
                    continue;
                }
                Err(_) => break,
            },
            None => match commands.recv() {
                Ok(command) => command,
                Err(_) => break,
            },
        };
        match command {
            ControlMessage::ServerId(server_id) => {
                worker.state.0.borrow_mut().server_id = Some(server_id);
            }
            ControlMessage::DaemonSink(sink) => {
                let queued = {
                    let mut state = worker.state.0.borrow_mut();
                    state.daemon_sink = Some(sink.clone());
                    std::mem::take(&mut state.startup_notifications)
                };
                for event in queued {
                    sink(&event);
                }
            }
            ControlMessage::Announce(sink) => {
                let (plugin_id, methods, lifecycle, providers, tunnel_providers) = {
                    let mut state = worker.state.0.borrow_mut();
                    state.lifecycle_sink = Some(sink.clone());
                    let lifecycle = state
                        .lifecycle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    (
                        state.plugin_id.clone(),
                        state.method_descriptors(),
                        lifecycle,
                        state.provider_metadata.clone(),
                        state.tunnel_provider_metadata.clone(),
                    )
                };
                sink(&PluginHostEvent::Ready {
                    plugin_id,
                    methods,
                    lifecycle,
                    providers,
                    // This runtime cannot answer usage calls, so it must not offer the sources.
                    usage_sources: Vec::new(),
                    tunnel_providers,
                    authentication_sources: Vec::new(),
                });
            }
            ControlMessage::TimelineSink(sink) => {
                worker.state.0.borrow_mut().timeline_sink = Some(sink);
            }
            ControlMessage::DaemonResult { request_id, result } => {
                let pending = worker
                    .state
                    .0
                    .borrow_mut()
                    .daemon_pending
                    .remove(&request_id);
                worker.finish_daemon_request(pending, result);
            }
            ControlMessage::TimelineAppendResult { request_id, result } => {
                let pending = worker
                    .state
                    .0
                    .borrow_mut()
                    .timeline_pending
                    .remove(&request_id);
                worker.finish_daemon_request(pending, result);
            }
            ControlMessage::TimelineRefetchResult { request_id, result } => {
                let pending = worker
                    .state
                    .0
                    .borrow_mut()
                    .timeline_pending
                    .remove(&request_id);
                worker.finish_daemon_request(pending, result);
            }
            ControlMessage::AgentSendResult { request_id, result } => {
                let pending = worker
                    .state
                    .0
                    .borrow_mut()
                    .timeline_pending
                    .remove(&request_id);
                worker.finish_void_request(pending, result);
            }
            ControlMessage::RespondPermissionResult { request_id, result } => {
                let pending = worker
                    .state
                    .0
                    .borrow_mut()
                    .timeline_pending
                    .remove(&request_id);
                worker.finish_void_request(pending, result);
            }
            ControlMessage::PaseoCallResult { request_id, result } => {
                let pending = worker
                    .state
                    .0
                    .borrow_mut()
                    .timeline_pending
                    .remove(&request_id);
                worker.finish_daemon_request(pending, result);
            }
            ControlMessage::PaseoSubscribeResult {
                subscription_id,
                result,
            } => {
                worker.finish_paseo_subscribe(subscription_id, result);
            }
            ControlMessage::PaseoEvent {
                subscription_id,
                event,
            } => {
                worker.handle_paseo_event(subscription_id, event);
            }
            ControlMessage::PaseoSubscriptionClosed {
                subscription_id,
                error,
            } => {
                worker.close_paseo_subscription(subscription_id, error);
            }
            ControlMessage::CancelLifecycle(id) => {
                pending.retain(|rpc| rpc.lifecycle != Some(id));
                worker.abort_lifecycle(id, false);
                let sink = worker.state.0.borrow().lifecycle_sink.clone();
                if let Some(sink) = sink {
                    sink(&PluginHostEvent::LifecycleCanceled { request_id: id });
                }
            }
            ControlMessage::Caller(caller) => worker.caller = Some(caller),
            ControlMessage::Invoke {
                lifecycle,
                method,
                input,
                respond,
            } => {
                let mut paseo = None;
                match worker.start_rpc(&method, input, lifecycle, &mut paseo) {
                    Ok(HandlerReturn::Promise(promise)) => pending.push(PendingRpc {
                        lifecycle,
                        method,
                        promise,
                        paseo,
                        respond,
                    }),
                    Ok(HandlerReturn::Value(value)) => {
                        worker.finish_rpc(&method, Ok(value), paseo, respond);
                    }
                    Err(error) => worker.finish_rpc(&method, Err(error), paseo, respond),
                }
            }
            ControlMessage::Subscribe {
                subscription_id,
                method,
                input,
                sink,
                ack,
                respond,
            } => {
                worker.timers.borrow_mut().owner = Some(subscription_id);
                let result = worker.subscribe(subscription_id, &method, input, sink, ack);
                worker.timers.borrow_mut().owner = None;
                worker.cancel_inactive_timers(subscription_id);
                let _ = respond.send(result);
            }
            ControlMessage::Release {
                subscription_id,
                respond,
            } => {
                let result = worker.release(subscription_id, None);
                if let Some(respond) = respond {
                    let _ = respond.send(result);
                }
            }
            ControlMessage::Shutdown { respond } => {
                for rpc in pending.drain(..) {
                    if let Some(id) = rpc.lifecycle {
                        worker.abort_lifecycle(id, true);
                    }
                    (rpc.respond)(Err(PluginError::transport("plugin runtime is stopping")));
                }
                worker.timers.borrow_mut().clear();
                let _ = respond.send(worker.shutdown());
                break;
            }
        }
        // Snapshot settled results before a timer can mutate shared JS values.
        worker.poll_pending(&mut pending);
        // A continuously nonempty command channel must not starve timers.
        if worker
            .next_timer_delay()
            .is_some_and(|delay| delay.is_zero())
        {
            worker.fire_due_timer();
            worker.poll_pending(&mut pending);
        }
    }
}

fn install_abort_controller(context: &mut Context) -> Result<(), PluginError> {
    let factory = context
        .eval(boa_engine::Source::from_bytes(concat!(
            "(",
            include_str!("runtime/abort.js"),
            ")"
        )))
        .map_err(|error| {
            PluginError::invalid_bundle(format!("abort controller setup failed: {error}"))
        })?;
    let options = JsObject::with_object_proto(context.intrinsics());
    let controller = factory
        .as_callable()
        .ok_or_else(|| PluginError::invalid_bundle("abort controller factory is not callable"))?
        .call(&JsValue::undefined(), &[options.into()], context)
        .map_err(|error| {
            PluginError::invalid_bundle(format!("abort controller setup failed: {error}"))
        })?;
    let controller = controller.as_object().ok_or_else(|| {
        PluginError::invalid_bundle("abort controller factory did not return a function")
    })?;
    for name in ["AbortController", "AbortSignal"] {
        let value = controller
            .get(JsString::from(name), context)
            .map_err(|error| {
                PluginError::invalid_bundle(format!("abort controller setup failed: {error}"))
            })?;
        context
            .register_global_property(JsString::from(name), value, Default::default())
            .map_err(|error| {
                PluginError::invalid_bundle(format!("abort controller setup failed: {error}"))
            })?;
    }
    Ok(())
}

enum HandlerReturn {
    Promise(JsPromise),
    Value(JsValue),
}

struct PluginWorker {
    /// Who causes the next call.
    caller: Option<Value>,
    lifecycle_dispatch: JsFunction,
    context: Context,
    executor: Rc<PluginJobExecutor>,
    state: HostStateHandle,
    subscriptions: subscriptions::Subscriptions,
    timers: timers::Timers,
}

impl PluginWorker {
    fn finish_daemon_request(
        &mut self,
        pending: Option<boa_engine::builtins::promise::ResolvingFunctions>,
        result: Result<Value, String>,
    ) {
        if let Some(resolvers) = pending {
            let result = result.and_then(|value| {
                JsValue::from_json(&value, &mut self.context).map_err(|error| error.to_string())
            });
            let (callback, value) = match result {
                Ok(value) => (resolvers.resolve, value),
                Err(message) => {
                    let error = JsNativeError::error().with_message(message);
                    let value = error.into_opaque(&mut self.context);
                    (resolvers.reject, JsValue::from(value))
                }
            };
            let _ = callback.call(&JsValue::undefined(), &[value], &mut self.context);
            let _ = pump_jobs(&mut self.context, &self.executor, "daemon response");
        }
    }

    fn finish_paseo_subscribe(&mut self, subscription_id: u64, result: Result<Value, String>) {
        let pending = self
            .state
            .0
            .borrow_mut()
            .paseo_pending
            .remove(&subscription_id);
        match (pending, result) {
            (Some(resolvers), Ok(value)) => {
                match JsValue::from_json(&value, &mut self.context) {
                    Ok(value) => {
                        let _ = resolvers.resolve.call(
                            &JsValue::undefined(),
                            &[value],
                            &mut self.context,
                        );
                    }
                    Err(error) => {
                        self.state
                            .0
                            .borrow_mut()
                            .paseo_subscriptions
                            .remove(&subscription_id);
                        let error = JsNativeError::error().with_message(error.to_string());
                        let value = error.into_opaque(&mut self.context);
                        let _ = resolvers.reject.call(
                            &JsValue::undefined(),
                            &[JsValue::from(value)],
                            &mut self.context,
                        );
                    }
                }
                let _ = pump_jobs(&mut self.context, &self.executor, "paseo subscription");
            }
            (Some(resolvers), Err(message)) => {
                self.state
                    .0
                    .borrow_mut()
                    .paseo_subscriptions
                    .remove(&subscription_id);
                let error = JsNativeError::error().with_message(message);
                let value = error.into_opaque(&mut self.context);
                let _ = resolvers.reject.call(
                    &JsValue::undefined(),
                    &[JsValue::from(value)],
                    &mut self.context,
                );
                let _ = pump_jobs(&mut self.context, &self.executor, "paseo subscription");
            }
            (None, Err(_)) => {
                self.state
                    .0
                    .borrow_mut()
                    .paseo_subscriptions
                    .remove(&subscription_id);
            }
            (None, Ok(_)) => {}
        }
    }

    fn handle_paseo_event(&mut self, subscription_id: u64, event: Value) {
        let emit = self
            .state
            .0
            .borrow()
            .paseo_subscriptions
            .get(&subscription_id)
            .map(|subscription| subscription.emit.clone());
        let Some(emit) = emit else {
            return;
        };
        let value = match JsValue::from_json(&event, &mut self.context) {
            Ok(value) => value,
            Err(error) => {
                self.log_runtime(format!(
                    "Paseo event could not be delivered to JavaScript: {error}"
                ));
                return;
            }
        };
        match emit.call(&JsValue::undefined(), &[value], &mut self.context) {
            Ok(_) => {
                if let Err(error) = pump_jobs(&mut self.context, &self.executor, "paseo event") {
                    self.log_runtime(format!("Paseo event job failed: {error}"));
                }
            }
            Err(error) => {
                self.log_runtime(format!(
                    "Paseo event handler failed: {}",
                    describe_js_error(&error)
                ));
            }
        }
    }

    fn close_paseo_subscription(&mut self, subscription_id: u64, error: Option<String>) {
        let callbacks = self
            .state
            .0
            .borrow_mut()
            .paseo_subscriptions
            .remove(&subscription_id);
        let pending = self
            .state
            .0
            .borrow_mut()
            .paseo_pending
            .remove(&subscription_id);
        if let Some(resolvers) = pending {
            let message = error.unwrap_or_else(|| "Subscription closed".to_owned());
            let error = JsNativeError::error().with_message(message);
            let value = error.into_opaque(&mut self.context);
            let _ = resolvers.reject.call(
                &JsValue::undefined(),
                &[JsValue::from(value)],
                &mut self.context,
            );
            let _ = pump_jobs(&mut self.context, &self.executor, "paseo subscription");
            return;
        }
        let Some(callbacks) = callbacks else {
            return;
        };
        let value = match error {
            Some(message) => {
                let error = JsNativeError::error().with_message(message);
                JsValue::from(error.into_opaque(&mut self.context))
            }
            None => JsValue::undefined(),
        };
        if let Err(error) =
            callbacks
                .closed
                .call(&JsValue::undefined(), &[value], &mut self.context)
        {
            self.log_runtime(format!(
                "Paseo subscription close handler failed: {}",
                describe_js_error(&error)
            ));
        } else if let Err(error) =
            pump_jobs(&mut self.context, &self.executor, "paseo subscription")
        {
            self.log_runtime(format!("Paseo subscription close job failed: {error}"));
        }
    }

    fn log_runtime(&self, message: String) {
        let (sink, plugin_id) = {
            let state = self.state.0.borrow();
            (state.log_sink.clone(), state.plugin_id.clone())
        };
        sink.emit(
            crate::PluginLogStream::Runtime,
            format!("plugin {plugin_id:?}: {message}"),
        );
    }

    fn finish_void_request(
        &mut self,
        pending: Option<boa_engine::builtins::promise::ResolvingFunctions>,
        result: Result<(), String>,
    ) {
        if let Some(resolvers) = pending {
            let (callback, value) = match result {
                Ok(()) => (resolvers.resolve, JsValue::undefined()),
                Err(message) => {
                    let error = JsNativeError::error().with_message(message);
                    let value = error.into_opaque(&mut self.context);
                    (resolvers.reject, JsValue::from(value))
                }
            };
            let _ = callback.call(&JsValue::undefined(), &[value], &mut self.context);
            let _ = pump_jobs(&mut self.context, &self.executor, "daemon response");
        }
    }

    fn new(
        bundle: RuntimePluginBundle,
        log_sink: PluginLogSink,
        lifecycle: Arc<Mutex<LifecycleCapabilities>>,
        settings_directory: Option<std::path::PathBuf>,
    ) -> Result<Self, PluginError> {
        let entry_key = bundle.server.entry.clone();
        let loader = Rc::new(PluginModuleLoader::new(bundle.server));
        let executor = Rc::new(PluginJobExecutor::new());
        let mut context = Context::builder()
            .module_loader(loader.clone())
            .job_executor(executor.clone())
            .build()
            .map_err(|error| {
                PluginError::invalid_bundle(format!("failed to initialize Boa context: {error}"))
            })?;
        {
            let limits = context.runtime_limits_mut();
            limits.set_loop_iteration_limit(PLUGIN_LOOP_ITERATION_LIMIT);
            limits.set_recursion_limit(PLUGIN_RECURSION_LIMIT);
            limits.set_stack_size_limit(PLUGIN_STACK_SIZE_LIMIT);
        }
        let json_traversal = capture_json_traversal_intrinsics(&mut context)?;
        context.insert_data(Rc::new(json_traversal));
        let timers = timers::install(&mut context)?;
        install_abort_controller(&mut context)?;
        let subscriptions = subscriptions::Subscriptions::new(&mut context)?;

        let state = HostStateHandle(Rc::new(std::cell::RefCell::new(PluginHostState::new(
            bundle.plugin_id,
            log_sink,
        ))));
        {
            let mut state = state.0.borrow_mut();
            state.lifecycle = lifecycle;
            state.settings_directory = settings_directory;
        }
        context.insert_data(state.clone());
        let server = create_server_context(&mut context);
        let lifecycle_dispatch = lifecycle::install(&mut context, &server)?;
        install_console(&mut context).map_err(|error| {
            PluginError::invalid_bundle(format!("failed to install plugin console: {error}"))
        })?;

        let module =
            loader
                .parse_entry(&mut context)
                .map_err(|error| PluginError::ModuleParse {
                    module: entry_key.clone(),
                    message: error.to_string(),
                })?;
        load_link_evaluate(&module, &entry_key, &mut context, &executor)?;
        initialize_contribution(&module, &entry_key, &mut context, &executor, &state, server)?;

        Ok(Self {
            lifecycle_dispatch,
            context,
            executor,
            state,
            timers,
            subscriptions,
            caller: None,
        })
    }

    fn method_descriptors(&self) -> Vec<RpcMethodDescriptor> {
        self.state.0.borrow().method_descriptors()
    }

    fn poll_pending(&mut self, pending: &mut Vec<PendingRpc>) {
        // Serializing a result can run JS and settle an earlier promise.
        loop {
            let before = pending.len();
            let mut i = 0;
            while i < pending.len() {
                let rpc = &pending[i];
                let result = match rpc.promise.state() {
                    PromiseState::Pending => {
                        i += 1;
                        continue;
                    }
                    PromiseState::Fulfilled(value) => Ok(value),
                    PromiseState::Rejected(reason) => Err(rpc_handler_error(
                        &rpc.method,
                        describe_js_value(&reason, &mut self.context),
                    )),
                };
                let rpc = pending.swap_remove(i);
                self.finish_rpc(&rpc.method, result, rpc.paseo, rpc.respond);
            }
            if pending.len() == before || pending.is_empty() {
                break;
            }
        }
    }

    fn finish_rpc(
        &mut self,
        method: &str,
        value: Result<JsValue, PluginError>,
        paseo: Option<JsObject>,
        respond: InvocationReply,
    ) {
        let result = value.and_then(|value| self.serialize_rpc(method, value));
        if result.is_err() {
            self.executor.clear();
        }
        self.dispose_api(paseo);
        if let Err(error) = &result
            && matches!(
                error,
                PluginError::RpcHandler { .. }
                    | PluginError::UnsupportedModule { .. }
                    | PluginError::ExecutionLimit { .. }
                    | PluginError::Job { .. }
            )
        {
            let (sink, plugin_id) = {
                let state = self.state.0.borrow();
                (state.log_sink.clone(), state.plugin_id.clone())
            };
            sink.emit(
                crate::PluginLogStream::Runtime,
                format!("plugin {plugin_id:?} RPC {method:?} failed: {error}"),
            );
        }
        respond(result);
    }

    /// Ends what a call opened and did not close.
    fn dispose_api(&mut self, paseo: Option<JsObject>) {
        let Some(paseo) = paseo else { return };
        let disposed = paseo
            .get(js_string!("dispose"), &mut self.context)
            .ok()
            .and_then(|dispose| dispose.as_callable())
            .map(|dispose| dispose.call(&paseo.into(), &[], &mut self.context));
        if let Some(Err(error)) = disposed {
            self.log_runtime(format!(
                "Paseo API cleanup failed: {}",
                describe_js_error(&error)
            ));
        }
        let _ = pump_jobs(&mut self.context, &self.executor, "paseo API cleanup");
    }

    fn prepare_handler(
        &mut self,
        method: &str,
        input: Option<Value>,
        subscription: bool,
    ) -> Result<(JsFunction, JsValue, PluginSchemaShape), PluginError> {
        let (input_shape, handler, output) = {
            let state = self.state.0.borrow();
            let Some(registration) = state
                .registrations
                .get(method)
                .filter(|r| r.subscription == subscription)
            else {
                return Err(PluginError::RpcUnknownMethod {
                    method: method.to_owned(),
                });
            };
            (
                registration.input.clone(),
                registration.handler.clone(),
                registration.output.clone(),
            )
        };

        let normalized = input_shape
            .validate_input(input.as_ref())
            .map_err(|message| PluginError::RpcInputValidation {
                method: method.to_owned(),
                message,
            })?;
        let input_js = match normalized {
            None => JsValue::undefined(),
            Some(Value::Null) => JsValue::null(),
            Some(value) => JsValue::from_json(&value, &mut self.context).map_err(|error| {
                PluginError::RpcSchema {
                    method: method.to_owned(),
                    message: format!("failed to convert validated input to JavaScript: {error}"),
                }
            })?,
        };
        Ok((handler, input_js, output))
    }

    fn start_rpc(
        &mut self,
        method: &str,
        input: Option<Value>,
        lifecycle: Option<u64>,
        paseo: &mut Option<JsObject>,
    ) -> Result<HandlerReturn, PluginError> {
        let caller = self.caller.take();
        let (handler, input_js) = if lifecycle.is_some() {
            let payload = JsValue::from_json(&input.unwrap_or_default(), &mut self.context)
                .map_err(|e| rpc_handler_error(method, e.to_string()))?;
            (self.lifecycle_dispatch.clone(), payload)
        } else {
            let (handler, input, _) = self.prepare_handler(method, input, false)?;
            (handler, input)
        };
        let (handler_context, scoped) = create_handler_context(&mut self.context, caller)?;
        *paseo = scoped;
        let args = [
            input_js,
            handler_context.into(),
            JsString::from(method).into(),
            lifecycle.map_or_else(JsValue::undefined, |id| {
                JsString::from(id.to_string()).into()
            }),
        ];
        let result = handler
            .call(
                &JsValue::undefined(),
                if lifecycle.is_some() {
                    &args
                } else {
                    &args[..2]
                },
                &mut self.context,
            )
            .map_err(|error| {
                js_error_as_plugin("rpc invocation", &error, |message| {
                    rpc_handler_error(method, message)
                })
            })?;

        pump_jobs(&mut self.context, &self.executor, "rpc invocation")?;
        Ok(
            match result
                .as_object()
                .and_then(|obj| JsPromise::from_object(obj).ok())
            {
                Some(promise) => HandlerReturn::Promise(promise),
                None => HandlerReturn::Value(result),
            },
        )
    }

    fn serialize_rpc(
        &mut self,
        method: &str,
        settled: JsValue,
    ) -> Result<PluginOutput, PluginError> {
        let serialization_result = serialize_transport(settled, "output", &mut self.context)
            .map_err(|error| serialization_error_as_plugin(method, error));
        let drain_result = drain_serialization_jobs(&mut self.context, &self.executor);

        match (serialization_result, drain_result) {
            (Err(serialization_error), Err(_)) => Err(serialization_error),
            (_, Err(job_error)) => Err(job_error),
            (Err(serialization_error), Ok(())) => Err(serialization_error),
            (Ok(output), Ok(())) => Ok(output),
        }
    }

    fn settle_maybe_promise(
        &mut self,
        value: JsValue,
        phase: &str,
        rejection_error: impl FnOnce(String) -> PluginError,
    ) -> Result<JsValue, PluginError> {
        pump_jobs(&mut self.context, &self.executor, phase)?;
        let Some(promise) = value
            .as_object()
            .and_then(|obj| JsPromise::from_object(obj).ok())
        else {
            return Ok(value);
        };
        loop {
            match promise.state() {
                PromiseState::Fulfilled(value) => return Ok(value),
                PromiseState::Rejected(reason) => {
                    return Err(rejection_error(describe_js_value(
                        &reason,
                        &mut self.context,
                    )));
                }
                PromiseState::Pending => {
                    // Each callback also drains its microtasks. The supervisor enforces
                    // the deadline even if the plugin keeps scheduling more timers.
                    let Some(delay) = self.next_timer_delay() else {
                        return Err(PluginError::job(
                            phase,
                            "promise remained pending after the explicit job queue became idle",
                        ));
                    };
                    thread::sleep(delay);
                    self.fire_due_timer();
                }
            }
        }
    }

    fn shutdown(&mut self) -> Result<PluginShutdownReport, PluginError> {
        self.release_all();
        let cleanup = {
            let mut state = self.state.0.borrow_mut();
            if state.cleanup_invoked {
                return Ok(PluginShutdownReport {
                    cleanup_invoked: false,
                    cleanup_error: None,
                });
            }
            state.cleanup_invoked = true;
            state.cleanup.take()
        };

        let Some(cleanup) = cleanup else {
            return Ok(PluginShutdownReport {
                cleanup_invoked: false,
                cleanup_error: Some(PluginError::Cleanup {
                    message: "plugin cleanup function was not registered".to_owned(),
                }),
            });
        };

        let result = cleanup
            .call(&JsValue::undefined(), &[], &mut self.context)
            .map_err(|error| {
                runtime_limit_error("cleanup", &error).unwrap_or_else(|| PluginError::Cleanup {
                    message: format!("plugin cleanup threw: {}", describe_js_error(&error)),
                })
            });
        let cleanup_error = match result {
            Err(error) => Some(error),
            Ok(value) => self
                .settle_maybe_promise(value, "cleanup", |message| PluginError::Cleanup { message })
                .err(),
        };

        if let Some(error) = &cleanup_error {
            let (sink, plugin_id) = {
                let state = self.state.0.borrow();
                (state.log_sink.clone(), state.plugin_id.clone())
            };
            sink.emit(
                crate::PluginLogStream::Runtime,
                format!("plugin {plugin_id:?} cleanup failed: {error}"),
            );
        }

        Ok(PluginShutdownReport {
            cleanup_invoked: true,
            cleanup_error,
        })
    }
}

struct JsonTraversalIntrinsics {
    object_keys: JsFunction,
    array_is_array: JsFunction,
    json_is_raw_json: JsFunction,
    reflect_get: JsFunction,
}

#[derive(Debug)]
enum JsonSerializationError {
    Js(JsError),
    DepthLimit,
    SizeLimit,
}

impl From<JsError> for JsonSerializationError {
    fn from(error: JsError) -> Self {
        Self::Js(error)
    }
}

fn json_type_error(message: impl Into<String>) -> JsonSerializationError {
    JsonSerializationError::Js(JsError::from_native(
        JsNativeError::typ().with_message(message.into()),
    ))
}

fn capture_json_traversal_intrinsics(
    context: &mut Context,
) -> Result<JsonTraversalIntrinsics, PluginError> {
    let object = capture_global_object(context, "Object")?;
    let array = capture_global_object(context, "Array")?;
    let json = context.intrinsics().objects().json();
    let reflect = context.intrinsics().objects().reflect();
    Ok(JsonTraversalIntrinsics {
        object_keys: capture_intrinsic_function(&object, "keys", context)?,
        array_is_array: capture_intrinsic_function(&array, "isArray", context)?,
        json_is_raw_json: capture_intrinsic_function(&json, "isRawJSON", context)?,
        reflect_get: capture_intrinsic_function(&reflect, "get", context)?,
    })
}

fn capture_global_object(
    context: &mut Context,
    name: &'static str,
) -> Result<JsObject, PluginError> {
    let value = context
        .global_object()
        .get(JsString::from(name), context)
        .map_err(|error| {
            PluginError::invalid_bundle(format!("failed to read Boa {name} intrinsic: {error}"))
        })?;
    value.as_object().ok_or_else(|| {
        PluginError::invalid_bundle(format!("Boa {name} intrinsic is not an object"))
    })
}

fn capture_intrinsic_function(
    object: &JsObject,
    name: &'static str,
    context: &mut Context,
) -> Result<JsFunction, PluginError> {
    let value = object.get(JsString::from(name), context).map_err(|error| {
        PluginError::invalid_bundle(format!("failed to read Boa {name} intrinsic: {error}"))
    })?;
    let Some(function) = value.as_object() else {
        return Err(PluginError::invalid_bundle(format!(
            "Boa {name} intrinsic is not an object"
        )));
    };
    JsFunction::from_object(function)
        .ok_or_else(|| PluginError::invalid_bundle(format!("Boa {name} intrinsic is not callable")))
}

enum ResolvedJsonValue {
    Undefined,
    Leaf { value: Value, serialized_len: usize },
    Container(JsObject),
}

enum ContainerFrame {
    Object {
        holder: JsObject,
        keys: Vec<JsString>,
        next_key: usize,
        pending_key: Option<JsString>,
        members: serde_json::Map<String, Value>,
        items_started: usize,
    },
    Array {
        holder: JsObject,
        len: u64,
        next_index: u64,
        items: Vec<Value>,
        items_started: usize,
    },
}

impl ContainerFrame {
    fn object(&self) -> &JsObject {
        match self {
            Self::Object { holder, .. } | Self::Array { holder, .. } => holder,
        }
    }

    fn next_item(&mut self) -> Option<(JsObject, JsString)> {
        match self {
            Self::Object {
                holder,
                keys,
                next_key,
                pending_key,
                ..
            } => {
                let key = keys.get(*next_key)?.clone();
                *next_key += 1;
                *pending_key = Some(key.clone());
                Some((holder.clone(), key))
            }
            Self::Array {
                holder,
                len,
                next_index,
                ..
            } => {
                if *next_index >= *len {
                    return None;
                }
                let index = *next_index;
                *next_index += 1;
                Some((holder.clone(), JsString::from(index.to_string())))
            }
        }
    }

    fn begin_item(&mut self, serialized_size: &mut usize) -> Result<(), JsonSerializationError> {
        let (items_started, key) = match self {
            Self::Object {
                pending_key,
                items_started,
                ..
            } => (items_started, pending_key.as_ref()),
            Self::Array { items_started, .. } => (items_started, None),
        };
        if *items_started > 0 {
            add_json_size(serialized_size, 1)?;
        }
        if let Some(key) = key {
            add_json_size(serialized_size, json_string_literal_len(key)?)?;
            add_json_size(serialized_size, 1)?;
        }
        *items_started += 1;
        Ok(())
    }

    fn finish_item(&mut self, value: Value) -> Result<(), JsonSerializationError> {
        match self {
            Self::Object {
                pending_key,
                members,
                ..
            } => {
                let Some(key) = pending_key.take() else {
                    return Err(json_type_error(
                        "internal JSON serializer state is missing an object key",
                    ));
                };
                let key = key.to_std_string().map_err(|error| {
                    json_type_error(format!("object key is not valid UTF-16: {error}"))
                })?;
                members.insert(key, value);
            }
            Self::Array { items, .. } => items.push(value),
        }
        Ok(())
    }

    fn discard_pending_key(&mut self) {
        if let Self::Object { pending_key, .. } = self {
            *pending_key = None;
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::Object { members, .. } => Value::Object(members),
            Self::Array { items, .. } => Value::Array(items),
        }
    }
}

struct BoundedJsonSerializer<'a> {
    label: &'static str,
    intrinsics: &'a JsonTraversalIntrinsics,
    active_objects: HashSet<JsObject>,
    frames: Vec<ContainerFrame>,
    serialized_size: usize,
}

impl<'a> BoundedJsonSerializer<'a> {
    fn new(label: &'static str, intrinsics: &'a JsonTraversalIntrinsics) -> Self {
        Self {
            label,
            intrinsics,
            active_objects: HashSet::new(),
            frames: Vec::new(),
            serialized_size: 0,
        }
    }

    fn serialize(
        mut self,
        value: JsValue,
        context: &mut Context,
    ) -> Result<Option<Value>, JsonSerializationError> {
        let root_key = js_string!();
        match self.resolve_value(value, &root_key, context)? {
            ResolvedJsonValue::Undefined => Ok(None),
            ResolvedJsonValue::Leaf {
                value,
                serialized_len,
            } => {
                self.add_size(serialized_len)?;
                Ok(Some(value))
            }
            ResolvedJsonValue::Container(object) => {
                self.push_container(object, context)?;
                self.finish_containers(context).map(Some)
            }
        }
    }

    fn finish_containers(
        &mut self,
        context: &mut Context,
    ) -> Result<Value, JsonSerializationError> {
        loop {
            let next = self
                .frames
                .last_mut()
                .ok_or_else(|| json_type_error("internal JSON serializer frame stack is empty"))?
                .next_item();
            if let Some((holder, key)) = next {
                match self.resolve_value(holder.get(key.clone(), context)?, &key, context)? {
                    ResolvedJsonValue::Undefined => self.finish_undefined_item()?,
                    ResolvedJsonValue::Leaf {
                        value,
                        serialized_len,
                    } => self.finish_leaf_item(value, serialized_len)?,
                    ResolvedJsonValue::Container(object) => {
                        self.push_container(object, context)?;
                    }
                }
                continue;
            }

            self.add_size(1)?;
            let Some(frame) = self.frames.pop() else {
                return Err(json_type_error(
                    "internal JSON serializer frame stack is empty",
                ));
            };
            let object = frame.object().clone();
            self.active_objects.remove(&object);
            let completed = frame.into_value();
            if self.frames.is_empty() {
                return Ok(completed);
            }
            self.finish_completed_container(completed)?;
        }
    }

    fn finish_undefined_item(&mut self) -> Result<(), JsonSerializationError> {
        let is_array = matches!(self.frames.last(), Some(ContainerFrame::Array { .. }));
        if is_array {
            return self.finish_leaf_item(Value::Null, 4);
        }
        if let Some(frame) = self.frames.last_mut() {
            frame.discard_pending_key();
        }
        Ok(())
    }

    fn finish_leaf_item(
        &mut self,
        value: Value,
        serialized_len: usize,
    ) -> Result<(), JsonSerializationError> {
        if let Some(frame) = self.frames.last_mut() {
            frame.begin_item(&mut self.serialized_size)?;
        }
        self.add_size(serialized_len)?;
        self.finish_completed_container(value)
    }

    fn finish_completed_container(&mut self, value: Value) -> Result<(), JsonSerializationError> {
        let Some(frame) = self.frames.last_mut() else {
            return Err(json_type_error(
                "internal JSON serializer frame stack is empty",
            ));
        };
        frame.finish_item(value)
    }

    fn push_container(
        &mut self,
        object: JsObject,
        context: &mut Context,
    ) -> Result<(), JsonSerializationError> {
        if self.frames.len() >= PLUGIN_JSON_DEPTH_LIMIT {
            return Err(JsonSerializationError::DepthLimit);
        }
        if !self.active_objects.insert(object.clone()) {
            return Err(json_type_error("cyclic object value"));
        }
        let frame = match self.create_container_frame(&object, context) {
            Ok(frame) => frame,
            Err(error) => {
                self.active_objects.remove(&object);
                return Err(error);
            }
        };
        if let Some(parent) = self.frames.last_mut() {
            parent.begin_item(&mut self.serialized_size)?;
        }
        self.add_size(1)?;
        self.frames.push(frame);
        Ok(())
    }

    fn create_container_frame(
        &self,
        object: &JsObject,
        context: &mut Context,
    ) -> Result<ContainerFrame, JsonSerializationError> {
        if self.is_array(object, context)? {
            let len = object
                .get(js_string!("length"), context)?
                .to_length(context)?;
            Ok(ContainerFrame::Array {
                holder: object.clone(),
                len,
                next_index: 0,
                items: Vec::new(),
                items_started: 0,
            })
        } else {
            Ok(ContainerFrame::Object {
                holder: object.clone(),
                keys: self.object_keys(object, context)?,
                next_key: 0,
                pending_key: None,
                members: serde_json::Map::new(),
                items_started: 0,
            })
        }
    }

    fn is_array(
        &self,
        object: &JsObject,
        context: &mut Context,
    ) -> Result<bool, JsonSerializationError> {
        let result = self.intrinsics.array_is_array.call(
            &JsValue::undefined(),
            &[object.clone().into()],
            context,
        )?;
        result.as_boolean().ok_or_else(|| {
            json_type_error("Array.isArray returned a non-boolean serialization helper result")
        })
    }

    fn is_raw_json(
        &self,
        object: &JsObject,
        context: &mut Context,
    ) -> Result<bool, JsonSerializationError> {
        let result = self.intrinsics.json_is_raw_json.call(
            &JsValue::undefined(),
            &[object.clone().into()],
            context,
        )?;
        result.as_boolean().ok_or_else(|| {
            json_type_error("JSON.isRawJSON returned a non-boolean serialization helper result")
        })
    }

    fn object_keys(
        &self,
        object: &JsObject,
        context: &mut Context,
    ) -> Result<Vec<JsString>, JsonSerializationError> {
        let keys = self.intrinsics.object_keys.call(
            &JsValue::undefined(),
            &[object.clone().into()],
            context,
        )?;
        let Some(keys) = keys.as_object() else {
            return Err(json_type_error(
                "Object.keys returned a non-object serialization helper result",
            ));
        };
        let len = keys
            .get(js_string!("length"), context)?
            .to_length(context)?;
        let mut result = Vec::new();
        for index in 0..len {
            let key = keys.get(index, context)?;
            let Some(key) = key.as_string() else {
                return Err(json_type_error(
                    "Object.keys returned a non-string property key",
                ));
            };
            result.push(key);
        }
        Ok(result)
    }

    fn reject_typed_array(&self, value: &JsValue) -> Result<(), JsonSerializationError> {
        let Some(object) = value.as_object().filter(|object| object.is::<TypedArray>()) else {
            return Ok(());
        };
        let mut path = self.label.to_owned();
        for frame in &self.frames {
            match frame {
                ContainerFrame::Array { next_index, .. } => {
                    path.push_str(&format!("[{}]", next_index - 1))
                }
                ContainerFrame::Object {
                    pending_key: Some(key),
                    ..
                } => {
                    path.push('.');
                    path.push_str(&key.to_std_string_escaped());
                }
                _ => {}
            }
        }
        let kind = if JsUint8Array::from_object(object).is_ok() {
            "Uint8Array"
        } else {
            "typed array"
        };
        Err(json_type_error(format!(
            "{path} is a {kind}. Bytes cross the wire only as the whole value: send the Uint8Array itself, or encode it into the value."
        )))
    }

    fn resolve_value(
        &self,
        initial: JsValue,
        key: &JsString,
        context: &mut Context,
    ) -> Result<ResolvedJsonValue, JsonSerializationError> {
        let mut value = initial;
        if value.is_object() || value.is_bigint() {
            self.reject_typed_array(&value)?;
            let to_json = self.get_to_json_property(&value, context)?;
            if let Some(callable) = to_json.as_callable() {
                value = callable.call(&value, &[key.clone().into()], context)?;
                self.reject_typed_array(&value)?;
            }
        }

        if let Some(object) = value.as_object() {
            if object.is::<f64>() {
                value = value.to_number(context)?.into();
            } else if object.is::<JsString>() {
                value = value.to_string(context)?.into();
            } else if let Some(boolean) = object.downcast_ref::<bool>() {
                value = (*boolean).into();
            } else if let Some(bigint) = object.downcast_ref::<JsBigInt>() {
                value = bigint.clone().into();
            } else if self.is_raw_json(&object, context)? {
                return raw_json_leaf(&object, self.serialized_size, self.frames.len(), context);
            }
        }

        if value.is_null() {
            return Ok(ResolvedJsonValue::Leaf {
                value: Value::Null,
                serialized_len: 4,
            });
        }
        if let Some(boolean) = value.as_boolean() {
            return Ok(ResolvedJsonValue::Leaf {
                value: Value::Bool(boolean),
                serialized_len: if boolean { 4 } else { 5 },
            });
        }
        if let Some(string) = value.as_string() {
            return string_leaf(&string, self.serialized_size);
        }
        if let Some(number) = value.as_number() {
            if number.is_finite() {
                let rendered = value.to_string(context)?.to_std_string_escaped();
                return json_text_leaf(&rendered);
            }
            return Ok(ResolvedJsonValue::Leaf {
                value: Value::Null,
                serialized_len: 4,
            });
        }
        if value.is_bigint() {
            return Err(json_type_error("cannot serialize bigint to JSON"));
        }
        if let Some(object) = value.as_object()
            && !object.is_callable()
        {
            return Ok(ResolvedJsonValue::Container(object));
        }
        Ok(ResolvedJsonValue::Undefined)
    }

    fn get_to_json_property(
        &self,
        value: &JsValue,
        context: &mut Context,
    ) -> Result<JsValue, JsonSerializationError> {
        let target = if let Some(object) = value.as_object() {
            object.clone()
        } else {
            value.to_object(context)?
        };
        Ok(self.intrinsics.reflect_get.call(
            &JsValue::undefined(),
            &[target.into(), js_string!("toJSON").into(), value.clone()],
            context,
        )?)
    }

    fn add_size(&mut self, bytes: usize) -> Result<(), JsonSerializationError> {
        add_json_size(&mut self.serialized_size, bytes)
    }
}

fn string_leaf(
    string: &JsString,
    serialized_size: usize,
) -> Result<ResolvedJsonValue, JsonSerializationError> {
    let serialized_len = json_string_literal_len(string)?;
    reject_oversized_leaf(serialized_len, serialized_size)?;
    let value = string
        .to_std_string()
        .map_err(|error| json_type_error(format!("string output is not valid UTF-16: {error}")))?;
    Ok(ResolvedJsonValue::Leaf {
        value: Value::String(value),
        serialized_len,
    })
}

fn raw_json_leaf(
    object: &JsObject,
    serialized_size: usize,
    container_depth: usize,
    context: &mut Context,
) -> Result<ResolvedJsonValue, JsonSerializationError> {
    let raw = object.get(js_string!("rawJSON"), context)?;
    let Some(raw) = raw.as_string() else {
        return Err(json_type_error(
            "rawJSON object did not contain a string payload",
        ));
    };
    reject_oversized_leaf(js_string_utf8_len(&raw)?, serialized_size)?;
    let raw = raw
        .to_std_string()
        .map_err(|error| json_type_error(format!("rawJSON output is not valid UTF-16: {error}")))?;
    let nested_depth = json_text_container_depth(&raw);
    if container_depth
        .checked_add(nested_depth)
        .ok_or(JsonSerializationError::DepthLimit)?
        > PLUGIN_JSON_DEPTH_LIMIT
    {
        return Err(JsonSerializationError::DepthLimit);
    }
    json_text_leaf(&raw)
}

fn json_text_container_depth(text: &str) -> usize {
    let mut depth = 0_usize;
    let mut maximum = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                maximum = maximum.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    maximum
}

fn js_string_utf8_len(string: &JsString) -> Result<usize, JsonSerializationError> {
    let mut len = 0_usize;
    for code_point in string.code_points() {
        let bytes = match code_point {
            CodePoint::Unicode(c) => c.len_utf8(),
            CodePoint::UnpairedSurrogate(_) => 6,
        };
        len = len
            .checked_add(bytes)
            .ok_or(JsonSerializationError::SizeLimit)?;
    }
    Ok(len)
}

fn reject_oversized_leaf(
    serialized_len: usize,
    serialized_size: usize,
) -> Result<(), JsonSerializationError> {
    if serialized_len > PLUGIN_JSON_SERIALIZED_SIZE_LIMIT.saturating_sub(serialized_size) {
        return Err(JsonSerializationError::SizeLimit);
    }
    Ok(())
}

fn json_text_leaf(text: &str) -> Result<ResolvedJsonValue, JsonSerializationError> {
    let value = serde_json::from_str::<Value>(text).map_err(|error| {
        json_type_error(format!(
            "serialized primitive could not be decoded as transport JSON: {error}"
        ))
    })?;
    Ok(ResolvedJsonValue::Leaf {
        value,
        serialized_len: text.len(),
    })
}

fn json_string_literal_len(string: &JsString) -> Result<usize, JsonSerializationError> {
    let mut len = 2_usize;
    for code_point in string.code_points() {
        let bytes = match code_point {
            CodePoint::Unicode(
                '\u{0008}' | '\u{0009}' | '\u{000a}' | '\u{000c}' | '\u{000d}' | '"' | '\\',
            ) => 2,
            CodePoint::Unicode(c) if c < '\u{0020}' => 6,
            CodePoint::Unicode(c) => c.len_utf8(),
            CodePoint::UnpairedSurrogate(_) => 6,
        };
        len = len
            .checked_add(bytes)
            .ok_or(JsonSerializationError::SizeLimit)?;
    }
    Ok(len)
}

fn add_json_size(used: &mut usize, bytes: usize) -> Result<(), JsonSerializationError> {
    let next = used
        .checked_add(bytes)
        .ok_or(JsonSerializationError::SizeLimit)?;
    if next > PLUGIN_JSON_SERIALIZED_SIZE_LIMIT {
        return Err(JsonSerializationError::SizeLimit);
    }
    *used = next;
    Ok(())
}

pub(crate) fn notification_input(value: JsValue, context: &mut Context) -> Result<Value, JsError> {
    // Like plugin-process.ts, transport the JSON snapshot before daemon validation.
    match serialize_transport(value, "plugin notification", context) {
        Ok(PluginOutput::Json(Some(input))) => Ok(input),
        Ok(_) => Err(JsNativeError::error()
            .with_message("Provider value is not JSON-serializable")
            .into()),
        Err(JsonSerializationError::Js(error)) => Err(error),
        Err(error) => Err(JsNativeError::error()
            .with_message(serialization_error_as_plugin("notifications.send", error).to_string())
            .into()),
    }
}

pub(crate) fn timeline_item(
    value: JsValue,
    context: &mut Context,
) -> Result<paseo_protocol::AgentTimelineAppendItem, JsError> {
    let output = serialize_transport(value, "timeline item", context).map_err(|error| {
        JsNativeError::typ()
            .with_message(serialization_error_as_plugin("timeline.append", error).to_string())
    })?;
    let PluginOutput::Json(Some(item)) = output else {
        return Err(JsNativeError::typ()
            .with_message("Expected a plugin timeline item")
            .into());
    };
    serde_json::from_value(item)
        .map_err(|error| JsNativeError::typ().with_message(error.to_string()).into())
}

pub(crate) fn json_object_argument(
    value: JsValue,
    label: &'static str,
    method: &'static str,
    context: &mut Context,
) -> Result<Value, JsError> {
    let output = serialize_transport(value, label, context).map_err(|error| {
        JsNativeError::typ().with_message(serialization_error_as_plugin(method, error).to_string())
    })?;
    let PluginOutput::Json(Some(value)) = output else {
        return Err(JsNativeError::typ()
            .with_message(format!("Expected {label}"))
            .into());
    };
    if !value.is_object() {
        return Err(JsNativeError::typ()
            .with_message(format!("Expected {label}"))
            .into());
    }
    Ok(value)
}

pub(crate) fn timeline_refetch_options(
    value: JsValue,
    context: &mut Context,
) -> Result<Value, JsError> {
    if value.is_undefined() {
        return Ok(serde_json::json!({}));
    }
    let options = json_object_argument(
        value,
        "timeline refetch options",
        "timeline.refetch",
        context,
    )?;
    if let Some(request_id) = options.get("requestId")
        && !request_id.is_null()
        && !request_id.is_string()
    {
        return Err(JsNativeError::typ()
            .with_message("timeline refetch requestId must be a string")
            .into());
    }
    Ok(options)
}

pub(crate) fn send_message_options(
    value: JsValue,
    context: &mut Context,
) -> Result<Option<Value>, JsError> {
    if value.is_undefined() {
        return Ok(None);
    }
    json_object_argument(value, "send options", "agent.send", context).map(Some)
}

pub(crate) fn respond_to_permission_input(
    value: JsValue,
    context: &mut Context,
) -> Result<(String, paseo_protocol::AgentPermissionResponse), JsError> {
    let input = json_object_argument(
        value,
        "permission response options",
        "agent.respondToPermission",
        context,
    )?;
    let Some(request_id) = input.get("requestId").and_then(Value::as_str) else {
        return Err(JsNativeError::typ()
            .with_message("permission response requires a string requestId")
            .into());
    };
    let Some(response) = input.get("response").cloned() else {
        return Err(JsNativeError::typ()
            .with_message("permission response requires a response object")
            .into());
    };
    let response = serde_json::from_value(response).map_err(|error| {
        JsNativeError::typ().with_message(format!("invalid permission response: {error}"))
    })?;
    Ok((request_id.to_owned(), response))
}

fn serialize_transport(
    value: JsValue,
    label: &'static str,
    context: &mut Context,
) -> Result<PluginOutput, JsonSerializationError> {
    if let Some(object) = value.as_object()
        && object.is::<TypedArray>()
        && let Ok(bytes) = JsUint8Array::from_object(object)
    {
        let len = bytes.byte_length(context)?;
        if len > MAX_PLUGIN_PAYLOAD_BYTES {
            return Err(json_type_error(format!(
                "{label} is {len} bytes; one value carries at most {MAX_PLUGIN_PAYLOAD_BYTES} bytes"
            )));
        }
        return Ok(PluginOutput::Binary(bytes.to_vec(context)?));
    }
    let intrinsics = context
        .get_data::<Rc<JsonTraversalIntrinsics>>()
        .cloned()
        .ok_or_else(|| json_type_error("missing JSON intrinsics"))?;
    BoundedJsonSerializer::new(label, &intrinsics)
        .serialize(value, context)
        .map(PluginOutput::Json)
}

fn serialization_error_as_plugin(method: &str, error: JsonSerializationError) -> PluginError {
    match error {
        JsonSerializationError::DepthLimit => PluginError::execution_limit(
            "rpc output serialization",
            "jsonDepth",
            format!(
                "nested object/array output exceeded the configured depth budget of {PLUGIN_JSON_DEPTH_LIMIT} containers"
            ),
        ),
        JsonSerializationError::SizeLimit => PluginError::execution_limit(
            "rpc output serialization",
            "jsonSerializedSize",
            format!(
                "output exceeded the configured serialized size budget of {PLUGIN_JSON_SERIALIZED_SIZE_LIMIT} bytes"
            ),
        ),
        JsonSerializationError::Js(error) => {
            js_error_as_plugin("rpc output serialization", &error, |message| {
                PluginError::rpc_transport(
                    method,
                    format!("RPC output is not JSON-transportable: {message}"),
                )
            })
        }
    }
}

fn drain_serialization_jobs(
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
) -> Result<(), PluginError> {
    let result = pump_jobs(context, executor, "rpc output serialization");
    if result.is_err() {
        executor.clear();
    }
    result
}

fn runtime_limit_error(phase: impl Into<String>, error: &JsError) -> Option<PluginError> {
    let Some(EngineError::RuntimeLimit(limit)) = error.as_engine() else {
        return None;
    };
    let (limit_name, budget) = match *limit {
        RuntimeLimitError::LoopIteration => (
            "loopIteration",
            format!(
                "loop iteration budget of {PLUGIN_LOOP_ITERATION_LIMIT} iterations per Boa call frame"
            ),
        ),
        RuntimeLimitError::Recursion => (
            "recursion",
            format!("recursion budget of {PLUGIN_RECURSION_LIMIT} calls"),
        ),
        RuntimeLimitError::StackSize => (
            "stackSize",
            format!("stack size budget of {PLUGIN_STACK_SIZE_LIMIT} values"),
        ),
    };
    Some(PluginError::execution_limit(
        phase,
        limit_name,
        format!("{limit}; configured {budget}"),
    ))
}

fn js_error_as_plugin(
    phase: impl Into<String>,
    error: &JsError,
    fallback: impl FnOnce(String) -> PluginError,
) -> PluginError {
    runtime_limit_error(phase, error).unwrap_or_else(|| fallback(describe_js_error(error)))
}

fn unsupported_module_error(message: &str) -> Option<PluginError> {
    extract_quoted_after(message, "unsupported module ").map(|specifier| {
        PluginError::UnsupportedModule {
            specifier,
            message: message.to_owned(),
        }
    })
}

fn classify_module_load_error(entry_key: &str, message: String) -> PluginError {
    if let Some(error) = unsupported_module_error(&message) {
        return error;
    }
    if let Some(specifier) = extract_quoted_after(&message, "module resolution failed for ") {
        return PluginError::ModuleResolution {
            specifier,
            importer: Some(entry_key.to_owned()),
            message,
        };
    }
    PluginError::ModuleLoad {
        module: entry_key.to_owned(),
        message,
    }
}

fn extract_quoted_after(message: &str, prefix: &str) -> Option<String> {
    let rest = message.split_once(prefix)?.1;
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn module_evaluation_error(entry_key: &str, message: String) -> PluginError {
    unsupported_module_error(&message).unwrap_or_else(|| PluginError::ModuleEvaluation {
        module: entry_key.to_owned(),
        message,
    })
}

fn contribution_validation_error(message: String) -> PluginError {
    unsupported_module_error(&message).unwrap_or(PluginError::ContributionValidation { message })
}

fn rpc_handler_error(method: &str, message: String) -> PluginError {
    unsupported_module_error(&message).unwrap_or_else(|| PluginError::RpcHandler {
        method: method.to_owned(),
        message,
    })
}

fn initialize_contribution(
    module: &boa_engine::Module,
    entry_key: &str,
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
    state: &HostStateHandle,
    server_context: JsObject,
) -> Result<(), PluginError> {
    let namespace = module.namespace(context);
    let default = namespace
        .get(js_string!("default"), context)
        .map_err(|error| PluginError::ModuleEvaluation {
            module: entry_key.to_owned(),
            message: format!("failed to read default export: {error}"),
        })?;
    if default.is_undefined() {
        return Err(PluginError::MissingDefaultExport {
            module: entry_key.to_owned(),
        });
    }
    let Some(default_object) = default.as_object() else {
        return Err(PluginError::InvalidDefaultExport {
            module: entry_key.to_owned(),
            message: "default export is not callable".to_owned(),
        });
    };
    let Some(contribution) = JsFunction::from_object(default_object) else {
        return Err(PluginError::InvalidDefaultExport {
            module: entry_key.to_owned(),
            message: "default export is not callable".to_owned(),
        });
    };

    let cleanup_value = contribution
        .call(&JsValue::undefined(), &[server_context.into()], context)
        .map_err(|error| {
            js_error_as_plugin("server contribution", &error, |message| {
                contribution_validation_error(format!("server contribution threw: {message}"))
            })
        })?;
    pump_jobs(context, executor, "server contribution")?;

    if cleanup_value.is_undefined() || cleanup_value.is_null() {
        return Err(PluginError::MissingCleanup);
    }
    let Some(cleanup_object) = cleanup_value.as_object() else {
        return Err(PluginError::InvalidCleanup {
            message: "server contribution did not return a function".to_owned(),
        });
    };
    let Some(cleanup) = JsFunction::from_object(cleanup_object) else {
        return Err(PluginError::InvalidCleanup {
            message: "server contribution did not return a function".to_owned(),
        });
    };
    state.0.borrow_mut().cleanup = Some(cleanup);
    Ok(())
}

fn load_link_evaluate(
    module: &boa_engine::Module,
    entry_key: &str,
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
) -> Result<(), PluginError> {
    let load_promise = module.load(context);
    pump_jobs(context, executor, "module load")?;
    match load_promise.state() {
        PromiseState::Fulfilled(_) => {}
        PromiseState::Rejected(reason) => {
            return Err(classify_module_load_error(
                entry_key,
                describe_js_value(&reason, context),
            ));
        }
        PromiseState::Pending => {
            return Err(PluginError::ModuleLoad {
                module: entry_key.to_owned(),
                message: "module load promise remained pending after the job queue became idle"
                    .to_owned(),
            });
        }
    }

    module.link(context).map_err(|error| {
        js_error_as_plugin("module link", &error, |message| PluginError::ModuleLink {
            module: entry_key.to_owned(),
            message,
        })
    })?;

    let evaluation = module.evaluate(context).map_err(|error| {
        js_error_as_plugin("module evaluation", &error, |message| {
            module_evaluation_error(entry_key, message)
        })
    })?;
    pump_jobs(context, executor, "module evaluation")?;
    match evaluation.state() {
        PromiseState::Fulfilled(_) => Ok(()),
        PromiseState::Rejected(reason) => Err(module_evaluation_error(
            entry_key,
            describe_js_value(&reason, context),
        )),
        PromiseState::Pending => Err(PluginError::ModuleEvaluation {
            module: entry_key.to_owned(),
            message: "module evaluation promise remained pending after the job queue became idle"
                .to_owned(),
        }),
    }
}

fn pump_jobs(
    context: &mut Context,
    executor: &Rc<PluginJobExecutor>,
    phase: &str,
) -> Result<(), PluginError> {
    let result = executor.clone().run_jobs(context);
    if matches!(&result, Err(error) if error.as_engine().is_some()) {
        executor.clear();
    }
    result.map_err(|error| {
        js_error_as_plugin(phase, &error, |message| PluginError::job(phase, message))
    })
}

fn describe_js_error(error: &JsError) -> String {
    error.to_string()
}

fn describe_js_value(value: &JsValue, context: &mut Context) -> String {
    if let Some(object) = value.as_object()
        && let Ok(message) = object.get(js_string!("message"), context)
        && let Some(message) = message.as_string()
    {
        return message.to_std_string_escaped();
    }
    value
        .to_string(context)
        .map(|string| string.to_std_string_escaped())
        .unwrap_or_else(|_| format!("{value:?}"))
}
