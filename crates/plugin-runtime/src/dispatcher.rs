use crate::{PluginError, PluginHostEvent, PluginOutput, PluginRuntime};
use serde_json::Value;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

pub const MAX_CONCURRENT_INVOCATIONS: usize = 4;

pub trait PluginInvocationExecutor: Send + Sync + 'static {
    fn invoke_output(
        &self,
        method: &str,
        input: Option<Value>,
    ) -> Result<PluginOutput, PluginError>;
}

impl PluginInvocationExecutor for PluginRuntime {
    fn invoke_output(
        &self,
        method: &str,
        input: Option<Value>,
    ) -> Result<PluginOutput, PluginError> {
        PluginRuntime::invoke_output(self, method, input)
    }
}

pub type PluginHostEventSink = dyn Fn(&PluginHostEvent) + Send + Sync + 'static;

struct PendingInvocation {
    request_id: u64,
    handle: JoinHandle<()>,
}

pub struct InvocationDispatcher {
    invoker: Arc<dyn PluginInvocationExecutor>,
    event_sink: Arc<PluginHostEventSink>,
    pending: Vec<PendingInvocation>,
}

impl InvocationDispatcher {
    pub fn new(
        invoker: Arc<dyn PluginInvocationExecutor>,
        event_sink: Arc<PluginHostEventSink>,
    ) -> Self {
        Self {
            invoker,
            event_sink,
            pending: Vec::new(),
        }
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn has_finished_pending(&self) -> bool {
        self.pending
            .iter()
            .any(|pending| pending.handle.is_finished())
    }

    pub fn submit(&mut self, request_id: u64, method: String, input: Option<Value>) {
        self.reap_finished();
        if self.pending.len() >= MAX_CONCURRENT_INVOCATIONS {
            self.wait_for_oldest();
            self.reap_finished();
        }

        let invoker = Arc::clone(&self.invoker);
        let event_sink = Arc::clone(&self.event_sink);
        let spawned = thread::Builder::new()
            .name(format!("paseo-plugin-rpc-{request_id}"))
            .spawn(move || {
                let result = invoker.invoke_output(&method, input);
                emit_event(
                    &event_sink,
                    &PluginHostEvent::invocation(request_id, result),
                );
            });
        match spawned {
            Ok(handle) => self.pending.push(PendingInvocation { request_id, handle }),
            Err(error) => emit_event(
                &self.event_sink,
                &PluginHostEvent::Error {
                    request_id: Some(request_id),
                    error: PluginError::transport(format!(
                        "failed to spawn RPC request task: {error}"
                    )),
                },
            ),
        }
    }

    fn reap_finished(&mut self) {
        let mut index = 0;
        while index < self.pending.len() {
            if self.pending[index].handle.is_finished() {
                let pending = self.pending.remove(index);
                Self::join_pending(pending, &self.event_sink);
            } else {
                index += 1;
            }
        }
    }

    fn wait_for_oldest(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let pending = self.pending.remove(0);
        Self::join_pending(pending, &self.event_sink);
    }

    pub fn drain(&mut self) {
        for pending in self.pending.drain(..) {
            Self::join_pending(pending, &self.event_sink);
        }
    }

    fn join_pending(pending: PendingInvocation, event_sink: &Arc<PluginHostEventSink>) {
        if pending.handle.join().is_err() {
            emit_event(
                event_sink,
                &PluginHostEvent::Error {
                    request_id: Some(pending.request_id),
                    error: PluginError::transport(
                        "RPC request task failed before producing a result",
                    ),
                },
            );
        }
    }
}

fn emit_event(event_sink: &Arc<PluginHostEventSink>, event: &PluginHostEvent) {
    (event_sink.as_ref())(event);
}

impl PluginHostEvent {
    pub fn invocation(request_id: u64, result: Result<PluginOutput, PluginError>) -> Self {
        match result {
            Ok(PluginOutput::Json(output)) => Self::Result { request_id, output },
            Ok(PluginOutput::Binary(output)) => Self::BinaryResult { request_id, output },
            Err(error) => Self::Error {
                request_id: Some(request_id),
                error,
            },
        }
    }
}
