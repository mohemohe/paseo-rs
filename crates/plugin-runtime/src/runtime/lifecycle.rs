use super::{ControlMessage, HostStateHandle, PluginRuntime, PluginWorker, pump_jobs};
use crate::{
    LifecycleCapabilities, PluginError, PluginHostEvent, PluginHostEventSink, PluginOutput,
    WorktreeManagerCapabilities, WorktreeManagerMethod,
};
use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, NativeFunction, Source,
    object::builtins::JsFunction,
};
use serde_json::Value;
use std::sync::{Arc, mpsc};
use std::time::Duration;

pub(super) fn install(context: &mut Context, server: &JsObject) -> Result<JsFunction, PluginError> {
    let mut setup = || -> JsResult<JsValue> {
        let factory = context.eval(Source::from_bytes(concat!(
            include_str!("lifecycle.js"),
            "((",
            include_str!("abort.js"),
            ")({}))"
        )))?;
        let publish = NativeFunction::from_copy_closure(changed).to_js_function(context.realm());
        let unsupported = NativeFunction::from_copy_closure(crate::host::unsupported_server_method)
            .to_js_function(context.realm());
        factory.as_callable().expect("lifecycle factory").call(
            &JsValue::undefined(),
            &[server.clone().into(), publish.into(), unsupported.into()],
            context,
        )
    };
    setup()
        .map_err(|e| PluginError::invalid_bundle(format!("lifecycle setup failed: {e}")))?
        .as_object()
        .and_then(JsFunction::from_object)
        .ok_or_else(|| PluginError::invalid_bundle("missing lifecycle dispatcher"))
}

fn changed(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state = HostStateHandle::get(context)?;
    let state = state.0.borrow();
    let mut strings = |list: Option<&JsValue>| -> JsResult<Vec<String>> {
        let mut strings = Vec::new();
        if let Some(list) = list.and_then(JsValue::as_object) {
            let length = list
                .get(boa_engine::js_string!("length"), context)?
                .to_length(context)?;
            for index in 0..length {
                if let Some(name) = list.get(index, context)?.as_string() {
                    strings.push(name.to_std_string_escaped());
                }
            }
        }
        Ok(strings)
    };
    let lifecycle = LifecycleCapabilities {
        hooks: strings(args.first())?,
        access_authenticators: strings(args.get(4))?,
        worktree_manager: args[1].to_boolean().then(|| WorktreeManagerCapabilities {
            create: true,
            remove: args[2].to_boolean(),
            restore: args[3].to_boolean(),
        }),
    };
    let mut latest = state.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
    if *latest != lifecycle {
        *latest = lifecycle.clone();
        drop(latest);
        if let Some(sink) = &state.lifecycle_sink {
            sink(&PluginHostEvent::LifecycleChanged { lifecycle });
        }
    }
    Ok(JsValue::undefined())
}

#[doc(hidden)]
pub enum LifecycleTarget {
    Hook(String),
    Manager(WorktreeManagerMethod),
    AgentOpen,
    AgentToolCall,
    AgentToolDetach,
}

type StartedLifecycle = (u64, mpsc::Receiver<Result<Option<Value>, PluginError>>);

impl PluginRuntime {
    pub fn lifecycle_capabilities(&self) -> LifecycleCapabilities {
        self.lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Before hooks take a raw request. After hooks take the {worktree} event.
    pub fn invoke_hook(
        &self,
        name: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, PluginError> {
        self.wait_lifecycle(LifecycleTarget::Hook(name.into()), payload, timeout)
    }

    /// Queue a hook behind the earlier ones. Call the result to wait for it.
    pub fn start_hook(
        self: &Arc<Self>,
        name: &str,
        payload: Value,
    ) -> Result<
        impl FnOnce(Duration) -> Result<Option<Value>, PluginError> + Send + 'static + use<>,
        PluginError,
    > {
        let started = self.start_lifecycle(LifecycleTarget::Hook(name.into()), payload)?;
        let runtime = Arc::clone(self);
        Ok(move |timeout| runtime.finish_lifecycle(started, timeout))
    }

    pub fn invoke_worktree_manager(
        &self,
        method: WorktreeManagerMethod,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, PluginError> {
        self.wait_lifecycle(LifecycleTarget::Manager(method), payload, timeout)
    }

    /// Run the open hooks and return tool descriptors. Definitions stay in Boa.
    pub fn open_agent_tools(
        &self,
        request: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, PluginError> {
        self.wait_lifecycle(LifecycleTarget::AgentOpen, request, timeout)
    }

    /// The payload contains {agent, name, input}.
    pub fn call_agent_tool(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, PluginError> {
        self.wait_lifecycle(LifecycleTarget::AgentToolCall, payload, timeout)
    }

    /// Drop definitions and abort pending calls for {agentId}.
    pub fn detach_agent_tools(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, PluginError> {
        self.wait_lifecycle(LifecycleTarget::AgentToolDetach, payload, timeout)
    }

    fn wait_lifecycle(
        &self,
        target: LifecycleTarget,
        payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, PluginError> {
        self.finish_lifecycle(self.start_lifecycle(target, payload)?, timeout)
    }

    fn start_lifecycle(
        &self,
        target: LifecycleTarget,
        payload: Value,
    ) -> Result<StartedLifecycle, PluginError> {
        let (tx, rx) = mpsc::channel();
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.enqueue_lifecycle(id, target, payload, move |result| {
            let _ = tx.send(result);
        })?;
        Ok((id, rx))
    }

    fn finish_lifecycle(
        &self,
        (id, rx): StartedLifecycle,
        timeout: Duration,
    ) -> Result<Option<Value>, PluginError> {
        rx.recv_timeout(timeout).map_err(|e| {
            PluginError::transport(match e {
                mpsc::RecvTimeoutError::Timeout => {
                    let _ = self.cancel_lifecycle(id);
                    "plugin lifecycle invocation timed out"
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    "plugin runtime stopped during lifecycle invocation"
                }
            })
        })?
    }

    /// Queue Ready and subsequent capability changes in worker order.
    #[doc(hidden)]
    pub fn announce_lifecycle(&self, sink: Arc<PluginHostEventSink>) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::Announce(sink))
    }

    #[doc(hidden)]
    pub fn cancel_lifecycle(&self, id: u64) -> Result<(), PluginError> {
        self.enqueue(ControlMessage::CancelLifecycle(id))
    }

    #[doc(hidden)]
    pub fn enqueue_lifecycle(
        &self,
        id: u64,
        target: LifecycleTarget,
        payload: Value,
        respond: impl FnOnce(Result<Option<Value>, PluginError>) + Send + 'static,
    ) -> Result<(), PluginError> {
        let method = match target {
            LifecycleTarget::Hook(ref name) => name.as_str(),
            LifecycleTarget::Manager(WorktreeManagerMethod::Create) => "worktree.create",
            LifecycleTarget::Manager(WorktreeManagerMethod::Remove) => "worktree.remove",
            LifecycleTarget::Manager(WorktreeManagerMethod::Restore) => "worktree.restore",
            LifecycleTarget::AgentOpen => "agent.open.before",
            LifecycleTarget::AgentToolCall => "tool.call",
            LifecycleTarget::AgentToolDetach => "tools.detach",
        };
        self.enqueue(ControlMessage::Invoke {
            lifecycle: Some(id),
            method: method.into(),
            input: Some(payload),
            respond: Box::new(move |result| {
                respond(result.and_then(|output| match output {
                    PluginOutput::Json(value) => Ok(value.filter(|v| !v.is_null())),
                    PluginOutput::Binary(_) => {
                        Err(PluginError::transport("expected JSON lifecycle result"))
                    }
                }))
            }),
        })
    }
}

impl PluginWorker {
    pub(super) fn abort_lifecycle(&mut self, id: u64, stopping: bool) {
        let _ = self.lifecycle_dispatch.call(
            &JsValue::undefined(),
            &[
                stopping.into(),
                JsValue::undefined(),
                JsValue::undefined(),
                JsString::from(id.to_string()).into(),
            ],
            &mut self.context,
        );
        let _ = pump_jobs(&mut self.context, &self.executor, "lifecycle cancellation");
    }
}
