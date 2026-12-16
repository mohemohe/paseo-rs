use crate::router::{OutboundSender, SessionContext};
use paseo_protocol::{
    BrowserAutomationCommand, BrowserAutomationErrorCode as Code, BrowserAutomationExecuteRequest,
    BrowserAutomationExecuteResponsePayload, BrowserDialogEvent, BrowserHostRegisterRequestPayload,
    BrowserHostRegisterResponsePayload, SessionOutboundMessage,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{Instant, timeout_at},
};

pub(crate) const BROWSER_HOST: &str = "browser-host";

#[derive(Default)]
pub struct BrowserExecutionContext {
    pub agent_id: Option<String>,
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
    /// Local routing hint. Legacy frames omit this tag.
    pub subscription_id: Option<String>,
    pub timeout: Option<Duration>,
}

struct Host {
    id: String,
    connection: u64,
    tag: Option<String>,
    outbound: OutboundSender,
    registration: BrowserHostRegisterRequestPayload,
}

#[derive(Debug)]
pub struct BrowserExecutionResult {
    pub result: Value,
    pub dialogs: Option<Vec<BrowserDialogEvent>>,
}

#[derive(Debug)]
pub struct BrowserExecutionError {
    pub code: Code,
    pub message: String,
    pub retryable: bool,
    pub dialogs: Option<Vec<BrowserDialogEvent>>,
}

type Outcome = Result<BrowserExecutionResult, BrowserExecutionError>;

fn execution_outcome(response: BrowserAutomationExecuteResponsePayload) -> Outcome {
    let dialogs = response.dialogs;
    match response.outcome {
        Ok(result) => Ok(BrowserExecutionResult { result, dialogs }),
        Err(error) => Err(BrowserExecutionError {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            dialogs,
        }),
    }
}

struct Pending {
    host_id: String,
    deadline: Instant,
    reply: oneshot::Sender<Outcome>,
}

#[derive(Default)]
struct State {
    hosts: Vec<Host>,
    pending: HashMap<String, Pending>,
}

fn failure(code: Code, message: &str, retryable: bool) -> BrowserExecutionError {
    BrowserExecutionError {
        dialogs: None,
        code,
        message: message.into(),
        retryable,
    }
}
fn disconnected() -> BrowserExecutionError {
    failure(
        Code::BrowserNoHost,
        "The browser automation host disconnected before responding.",
        true,
    )
}

impl State {
    fn unregister(&mut self, id: &str) {
        self.hosts.retain(|host| host.id != id);
        // Dropping the reply channel wakes execute with a retryable disconnect.
        self.pending.retain(|_, pending| pending.host_id != id);
    }
    fn register(&mut self, host: Host) {
        if let Some(instance) = &host.registration.instance_id
            && let Some(old) = self
                .hosts
                .iter()
                .find(|h| h.registration.instance_id.as_ref() == Some(instance))
                .map(|h| h.id.clone())
        {
            self.unregister(&old);
        }
        self.hosts.push(host);
    }
}

#[derive(Default, Clone)]
pub struct BrowserToolsBroker(Arc<Mutex<State>>);

// Also clean up if the caller cancels execute.
struct PendingGuard<'a>(&'a BrowserToolsBroker, String);
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.state().pending.remove(&self.1);
    }
}

impl BrowserToolsBroker {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().expect("browser broker mutex poisoned")
    }

    pub(crate) async fn register(
        &self,
        ctx: &SessionContext,
        registration: BrowserHostRegisterRequestPayload,
        respond: bool,
    ) {
        let request_id = registration.request_id.clone();
        let ids = match ctx.begin_subscription(&request_id, None) {
            Ok(ids) => ids,
            Err(error) => {
                ctx.send_handler_error(request_id, "browser.host.register.request", error)
                    .await;
                return;
            }
        };
        let subscription_id = ids.response_id.clone();
        let host = Host {
            connection: ctx.connection_id(),
            tag: ctx.owned_frame_tag(&subscription_id),
            outbound: ctx.subscription_outbound(&ids.id),
            id: ids.id.clone(),
            registration,
        };
        let broker = self.clone();
        let id = ids.id.clone();
        let displaced = ctx.register_subscription_with_publish(
            BROWSER_HOST,
            ids,
            Box::new(move || {
                Box::pin(async move {
                    broker.state().unregister(&id);
                })
            }),
            || self.state().register(host),
        );
        for release in displaced {
            release().await;
        }
        if respond {
            ctx.send_session(SessionOutboundMessage::BrowserHostRegisterResponse {
                payload: Box::new(BrowserHostRegisterResponsePayload {
                    request_id,
                    subscription_id,
                }),
            })
            .await;
        }
    }

    pub(crate) fn receive(
        &self,
        ctx: &SessionContext,
        response: BrowserAutomationExecuteResponsePayload,
    ) {
        // Match the registry -> broker lock order of registration.
        let ids = ctx.browser_host_ids();
        let mut state = self.state();
        let Some(pending) = state.pending.get(&response.request_id) else {
            return;
        };
        if Instant::now() >= pending.deadline
            || !ids.contains(&pending.host_id)
            || !state
                .hosts
                .iter()
                .any(|h| h.id == pending.host_id && h.connection == ctx.connection_id())
        {
            return;
        }
        if let Some(pending) = state.pending.remove(&response.request_id) {
            let _ = pending.reply.send(execution_outcome(response));
        }
    }

    /// Dispatch one RPC to the selected registration or first capable host.
    pub async fn execute(
        &self,
        command: BrowserAutomationCommand,
        context: BrowserExecutionContext,
    ) -> Outcome {
        let deadline = Instant::now() + context.timeout.unwrap_or(Duration::from_secs(15));
        let request_id = format!("browser_{}", uuid::Uuid::new_v4());
        let (reply, result) = oneshot::channel();
        let (outbound, subscription_id) = {
            let mut state = self.state();
            let mut candidates = state
                .hosts
                .iter()
                .filter(|h| {
                    context
                        .subscription_id
                        .as_ref()
                        .is_none_or(|id| id == &h.id)
                })
                .peekable();
            let Some(first) = candidates.peek().copied() else {
                return Err(failure(
                    Code::BrowserNoHost,
                    "No browser automation host is connected.",
                    true,
                ));
            };
            let Some(host) =
                candidates.find(|h| h.registration.supported_commands.contains(&command.command))
            else {
                let name = first
                    .registration
                    .label
                    .as_ref()
                    .unwrap_or(&first.registration.host_kind);
                return Err(failure(
                    Code::BrowserUnsupported,
                    &format!("Browser command is unsupported by {name}."),
                    false,
                ));
            };
            let target = (host.outbound.clone(), host.tag.clone());
            let pending = Pending {
                host_id: host.id.clone(),
                deadline,
                reply,
            };
            state.pending.insert(request_id.clone(), pending);
            target
        };
        let _guard = PendingGuard(self, request_id.clone());
        let request = BrowserAutomationExecuteRequest {
            subscription_id,
            request_id,
            agent_id: context.agent_id,
            cwd: context.cwd,
            workspace_id: context.workspace_id,
            command,
        };
        timeout_at(deadline, async {
            if !outbound
                .send_session(SessionOutboundMessage::BrowserAutomationExecuteRequest(
                    Box::new(request),
                ))
                .await
            {
                return Err(disconnected());
            }
            result.await.unwrap_or_else(|_| Err(disconnected()))
        })
        .await
        .unwrap_or_else(|_| {
            Err(failure(
                Code::BrowserTimeout,
                "Browser automation request timed out.",
                true,
            ))
        })
    }
}

#[cfg(test)]
mod browser_host_tests {
    use super::*;
    use crate::router::outbound_channel;
    use serde_json::json;
    use tokio::sync::watch;

    fn registration() -> BrowserHostRegisterRequestPayload {
        serde_json::from_value(json!({
            "requestId":"register", "hostKind":"desktop",
            "instanceId":"985e80e1-8469-4f1e-90c8-13e02202b542",
            "supportedCommands":["list_tabs"]
        }))
        .unwrap()
    }

    fn command() -> BrowserAutomationCommand {
        serde_json::from_value(json!({"command":"list_tabs", "args":{}})).unwrap()
    }

    #[test]
    fn failed_execution_preserves_dialogs() {
        let dialogs = json!([{
            "type":"confirm", "message":"Continue?", "action":"dismissed", "timestamp":42.0
        }]);
        let response = serde_json::from_value(json!({
            "requestId":"request", "ok":false, "dialogs":dialogs,
            "error":{"code":"browser_denied", "message":"Denied", "retryable":false}
        }))
        .unwrap();
        let error = execution_outcome(response).unwrap_err();
        assert_eq!(error.code, Code::BrowserDenied);
        assert_eq!(error.message, "Denied");
        assert!(!error.retryable);
        assert_eq!(json!(error.dialogs), dialogs);
    }

    #[tokio::test]
    async fn replacement_cancels_pending_and_survives_old_release() {
        let broker = BrowserToolsBroker::default();
        let (_tx, rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(4, rx.clone());
        let old = SessionContext::new(1, outbound.clone(), rx.clone());
        let new = SessionContext::new(2, outbound, rx);
        broker.register(&old, registration(), false).await;
        let (outcome, ()) = tokio::join!(broker.execute(command(), Default::default()), async {
            frames.recv().await.unwrap();
            broker.register(&new, registration(), false).await;
            old.release_browser_hosts().await;
        });
        assert_eq!(outcome.unwrap_err().code, Code::BrowserNoHost);
        let state = broker.state();
        assert_eq!(state.hosts.len(), 1);
        assert_eq!(state.hosts[0].connection, 2);
        assert!(state.pending.is_empty());
    }

    #[tokio::test]
    async fn timeout_removes_pending_request() {
        let broker = BrowserToolsBroker::default();
        let (_tx, rx) = watch::channel(false);
        let (outbound, _frames) = outbound_channel(4, rx.clone());
        let ctx = SessionContext::new(1, outbound, rx);
        broker.register(&ctx, registration(), false).await;
        let context = BrowserExecutionContext {
            timeout: Some(Duration::from_millis(5)),
            ..Default::default()
        };
        let error = broker.execute(command(), context).await.unwrap_err();
        assert_eq!(error.code, Code::BrowserTimeout);
        assert!(broker.state().pending.is_empty());
    }
}
