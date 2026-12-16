use crate::router::{OutboundSender, SessionContext};
use futures_util::future::join_all;
use paseo_protocol::{
    BrowserAutomationCommand, BrowserAutomationCommandName as Command,
    BrowserAutomationErrorCode as Code, BrowserAutomationExecuteRequest,
    BrowserAutomationExecuteResponsePayload, BrowserDialogEvent, BrowserHostRegisterRequestPayload,
    BrowserHostRegisterResponsePayload, SessionOutboundMessage,
};
use serde::Serialize;
use serde_json::{Value, json};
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
    /// Discovery ID for new_tab. Never forwarded to the host.
    pub browser_host_id: Option<String>,
    pub timeout: Option<Duration>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserHostTarget {
    pub browser_host_id: String,
    pub label: String,
    pub can_open_tabs: bool,
}

struct Host {
    target: BrowserHostTarget,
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

/// Host ambiguity exists only at the broker boundary, never on the host wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum BrowserExecutionErrorCode {
    #[serde(rename = "browser_host_ambiguous")]
    HostAmbiguous,
    #[serde(untagged)]
    Automation(Code),
}

impl PartialEq<Code> for BrowserExecutionErrorCode {
    fn eq(&self, other: &Code) -> bool {
        *self == Self::Automation(*other)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserExecutionError {
    pub code: BrowserExecutionErrorCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_hosts: Option<Vec<BrowserHostTarget>>,
    pub message: String,
    pub retryable: bool,
    #[serde(skip)]
    pub dialogs: Option<Vec<BrowserDialogEvent>>,
}

type Outcome = Result<BrowserExecutionResult, BrowserExecutionError>;

fn execution_outcome(response: BrowserAutomationExecuteResponsePayload) -> Outcome {
    let dialogs = response.dialogs;
    match response.outcome {
        Ok(result) => Ok(BrowserExecutionResult { result, dialogs }),
        Err(error) => Err(BrowserExecutionError {
            code: BrowserExecutionErrorCode::Automation(error.code),
            browser_hosts: None,
            message: error.message,
            retryable: error.retryable,
            dialogs,
        }),
    }
}

struct Pending {
    remember: bool,
    host_id: String,
    deadline: Instant,
    reply: oneshot::Sender<Outcome>,
}

#[derive(Default)]
struct State {
    hosts: Vec<Arc<Host>>,
    registration_sequence: u64,
    discovery_key: Option<[u8; 32]>,
    affinity: HashMap<String, String>,
    pending: HashMap<String, Pending>,
}

fn failure(code: Code, message: &str, retryable: bool) -> BrowserExecutionError {
    BrowserExecutionError {
        dialogs: None,
        code: BrowserExecutionErrorCode::Automation(code),
        browser_hosts: None,
        message: message.into(),
        retryable,
    }
}
fn no_host() -> BrowserExecutionError {
    failure(
        Code::BrowserNoHost,
        "No browser automation host is connected.",
        true,
    )
}

fn disconnected() -> BrowserExecutionError {
    failure(
        Code::BrowserNoHost,
        "The browser automation host disconnected before responding.",
        true,
    )
}

// Upstream uses HMAC-SHA256 with a fixed 32-byte per-broker key.
// The key fits in one SHA-256 block, so it only needs zero padding.
fn discovery_id(key: &[u8; 32], identity: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(key);
    let inner = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x36))
        .chain_update(identity)
        .finalize();
    let digest = Sha256::new()
        .chain_update(block.map(|b| b ^ 0x5c))
        .chain_update(inner)
        .finalize();
    format!("{digest:x}")
}

impl State {
    fn unregister(&mut self, id: &str) {
        self.hosts.retain(|host| host.id != id);
        // Dropping the reply channel wakes execute with a retryable disconnect.
        self.pending.retain(|_, pending| pending.host_id != id);
    }
    fn register(
        &mut self,
        id: String,
        tag: Option<String>,
        connection: u64,
        outbound: OutboundSender,
        registration: BrowserHostRegisterRequestPayload,
    ) {
        if let Some(instance) = &registration.instance_id
            && let Some(old) = self
                .hosts
                .iter()
                .find(|h| h.registration.instance_id.as_ref() == Some(instance))
                .map(|h| h.id.clone())
        {
            self.unregister(&old);
        }
        self.registration_sequence += 1;
        let label = registration
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "{} · Connection {}",
                    registration.host_kind, self.registration_sequence
                )
            });
        // Keep discovery IDs stable across reconnects without exposing either
        // the private instance UUID or the subscription used to route frames.
        let key = self.discovery_key.get_or_insert_with(|| {
            let mut key = [0; 32];
            for chunk in key.as_chunks_mut::<16>().0 {
                chunk.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            }
            key
        });
        let identity = match &registration.instance_id {
            Some(instance) => format!("instance:{instance}"),
            None => format!("connection:{id}"),
        };
        let target = BrowserHostTarget {
            browser_host_id: discovery_id(key, &identity),
            label,
            can_open_tabs: registration.supported_commands.contains(&Command::NewTab),
        };
        self.hosts.push(Arc::new(Host {
            target,
            id,
            connection,
            tag,
            outbound,
            registration,
        }));
    }

    fn select(
        &self,
        command: &BrowserAutomationCommand,
        context: &BrowserExecutionContext,
    ) -> Result<Vec<Arc<Host>>, BrowserExecutionError> {
        let hosts = if let Some(id) = &context.subscription_id {
            vec![
                self.hosts
                    .iter()
                    .find(|h| h.id == *id)
                    .ok_or_else(no_host)?
                    .clone(),
            ]
        } else {
            match command.command {
                Command::ListTabs => self.hosts.clone(),
                Command::NewTab => vec![
                    self.for_new_tab(context.browser_host_id.as_deref())?
                        .clone(),
                ],
                _ => vec![
                    self.for_tab(command.args["browserId"].as_str().unwrap_or_default())?
                        .clone(),
                ],
            }
        };
        if hosts.is_empty() {
            return Err(no_host());
        }
        for host in &hosts {
            if !host
                .registration
                .supported_commands
                .contains(&command.command)
            {
                let kind = host.registration.host_kind.trim();
                let kind = if kind.is_empty() {
                    "browser host"
                } else {
                    kind
                };
                return Err(failure(
                    Code::BrowserUnsupported,
                    &format!(
                        "Browser automation command {} is not supported by the {kind}.",
                        json!(command.command)
                    ),
                    false,
                ));
            }
        }
        Ok(hosts)
    }

    fn by_discovery_id(&self, id: &str) -> Option<&Arc<Host>> {
        self.hosts.iter().find(|h| h.target.browser_host_id == id)
    }

    fn for_new_tab(&self, selected: Option<&str>) -> Result<&Arc<Host>, BrowserExecutionError> {
        if let Some(id) = selected {
            return self.by_discovery_id(id).ok_or_else(|| failure(
                Code::BrowserNoHost,
                "The selected browser host is not connected. Call browser_list_hosts to choose a connected host.",
                false,
            ));
        }
        let eligible: Vec<_> = self
            .hosts
            .iter()
            .filter(|h| h.target.can_open_tabs)
            .collect();
        match eligible.as_slice() {
            [] if self.hosts.is_empty() => Err(no_host()),
            [] => Err(failure(
                Code::BrowserUnsupported,
                "None of the connected browser hosts support opening tabs.",
                false,
            )),
            [host] => Ok(*host),
            _ => Err(BrowserExecutionError {
                code: BrowserExecutionErrorCode::HostAmbiguous,
                message: "Choose a browser host and retry with its browserHostId.".into(),
                browser_hosts: Some(eligible.iter().map(|h| h.target.clone()).collect()),
                retryable: false,
                dialogs: None,
            }),
        }
    }

    fn for_tab(&self, browser_id: &str) -> Result<&Arc<Host>, BrowserExecutionError> {
        if let Some(id) = self.affinity.get(browser_id) {
            return self.by_discovery_id(id).ok_or_else(|| {
                failure(
                    Code::BrowserNoHost,
                    &format!("The app hosting browser tab {browser_id} disconnected."),
                    true,
                )
            });
        }
        match self.hosts.as_slice() {
            [] => Err(no_host()),
            [host] => Ok(host),
            _ => Err(failure(
                Code::BrowserTabNotFound,
                &format!(
                    "Browser tab {browser_id} is not associated with a connected browser automation host. Call browser_list_tabs and use one of the returned browserId values."
                ),
                false,
            )),
        }
    }

    fn remember(&mut self, host: &Host, result: &Value) {
        let mut remember_tab = |tab: &Value| {
            if let Some(id) = tab["browserId"].as_str() {
                self.affinity
                    .insert(id.to_owned(), host.target.browser_host_id.clone());
            }
        };
        match result["command"].as_str() {
            Some("list_tabs") => {
                if let Some(tabs) = result["tabs"].as_array() {
                    tabs.iter().for_each(remember_tab);
                }
            }
            Some("close_tab") => {
                if let Some(id) = result["browserId"].as_str() {
                    self.affinity.remove(id);
                }
            }
            _ => remember_tab(result),
        }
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
        let tag = ctx.owned_frame_tag(&subscription_id);
        let outbound = ctx.subscription_outbound(&ids.id);
        let host_id = ids.id.clone();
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
            || {
                self.state()
                    .register(host_id, tag, ctx.connection_id(), outbound, registration)
            },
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
        if Instant::now() >= pending.deadline || !ids.contains(&pending.host_id) {
            return;
        }
        let Some(host) = state
            .hosts
            .iter()
            .find(|h| h.id == pending.host_id && h.connection == ctx.connection_id())
            .cloned()
        else {
            return;
        };
        if let Some(pending) = state.pending.remove(&response.request_id) {
            let mut outcome = execution_outcome(response);
            if let Ok(reply) = &mut outcome {
                if pending.remember {
                    state.remember(&host, &reply.result);
                }
                let result = &mut reply.result;
                match result["command"].as_str() {
                    Some("new_tab") => result["browserHost"] = json!(host.target),
                    Some("list_tabs") => {
                        if let Some(tabs) = result["tabs"].as_array_mut() {
                            for tab in tabs.iter_mut().filter(|tab| tab.is_object()) {
                                tab["browserHost"] = json!(host.target);
                            }
                        }
                    }
                    _ => {}
                }
            }
            let _ = pending.reply.send(outcome);
        }
    }

    pub fn list_hosts(&self) -> Vec<BrowserHostTarget> {
        self.state()
            .hosts
            .iter()
            .map(|host| host.target.clone())
            .collect()
    }

    pub async fn execute(
        &self,
        command: BrowserAutomationCommand,
        context: BrowserExecutionContext,
    ) -> Outcome {
        let hosts = self.state().select(&command, &context)?;
        let timeout = context
            .timeout
            .or_else(|| {
                if command.command == Command::Wait {
                    command.args["timeoutMs"]
                        .as_u64()
                        .map(|ms| Duration::from_millis(ms.saturating_add(1000)))
                } else {
                    None
                }
            })
            .unwrap_or(Duration::from_secs(15));
        if let [host] = hosts.as_slice() {
            return self.send(host, &command, &context, timeout, true).await;
        }

        // Fan out concurrently but preserve registration order. A partial list
        // must never change routing for subsequent commands.
        let replies = join_all(
            hosts
                .iter()
                .map(|host| self.send(host, &command, &context, timeout, false)),
        )
        .await;
        let replies = replies.into_iter().collect::<Result<Vec<_>, _>>()?;
        let mut state = self.state();
        let mut tabs = Vec::new();
        for (host, mut reply) in hosts.iter().zip(replies) {
            if state.hosts.iter().any(|current| Arc::ptr_eq(current, host)) {
                state.remember(host, &reply.result);
            }
            if let Some(host_tabs) = reply.result.get_mut("tabs").and_then(Value::as_array_mut) {
                tabs.append(host_tabs);
            }
        }
        Ok(BrowserExecutionResult {
            result: json!({"command":"list_tabs","tabs":tabs}),
            dialogs: None,
        })
    }

    async fn send(
        &self,
        host: &Arc<Host>,
        command: &BrowserAutomationCommand,
        context: &BrowserExecutionContext,
        timeout: Duration,
        remember: bool,
    ) -> Outcome {
        let deadline = Instant::now() + timeout;
        let request_id = format!("browser_{}", uuid::Uuid::new_v4());
        let (reply, result) = oneshot::channel();
        {
            let mut state = self.state();
            if !state.hosts.iter().any(|current| Arc::ptr_eq(current, host)) {
                return Err(disconnected());
            }
            state.pending.insert(
                request_id.clone(),
                Pending {
                    host_id: host.id.clone(),
                    deadline,
                    reply,
                    remember,
                },
            );
        }
        let _guard = PendingGuard(self, request_id.clone());
        let request = BrowserAutomationExecuteRequest {
            subscription_id: host.tag.clone(),
            request_id,
            agent_id: context.agent_id.clone(),
            cwd: context.cwd.clone(),
            workspace_id: context.workspace_id.clone(),
            command: command.clone(),
        };
        timeout_at(deadline, async {
            if !host.outbound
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
                &format!("The browser host did not respond within {}ms. Try again or check the browser host.", timeout.as_millis()),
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

    #[test]
    fn discovery_id_matches_rfc4231_case_one() {
        let mut key = [0; 32];
        key[..20].fill(0x0b);
        assert_eq!(
            discovery_id(&key, "Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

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
        let target = broker.list_hosts().remove(0);
        assert_eq!(target.label, "desktop · Connection 1");
        let (outcome, ()) = tokio::join!(broker.execute(command(), Default::default()), async {
            frames.recv().await.unwrap();
            broker.register(&new, registration(), false).await;
            old.release_browser_hosts().await;
        });
        assert_eq!(outcome.unwrap_err().code, Code::BrowserNoHost);
        assert_eq!(
            broker.list_hosts()[0].browser_host_id,
            target.browser_host_id
        );
        let state = broker.state();
        assert_eq!(state.hosts.len(), 1);
        assert_eq!(state.hosts[0].connection, 2);
        assert!(state.pending.is_empty());
    }

    #[tokio::test]
    async fn wait_extends_deadline_for_host_response() {
        let broker = BrowserToolsBroker::default();
        let (_tx, rx) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(4, rx.clone());
        let ctx = SessionContext::new(1, outbound, rx);
        let mut host = registration();
        host.supported_commands.push(Command::Wait);
        broker.register(&ctx, host, false).await;
        let wait = BrowserAutomationCommand {
            command: Command::Wait,
            args: json!({"browserId":uuid::Uuid::new_v4(), "text":"ready", "timeoutMs":30000}),
        };
        let before = Instant::now();
        let (result, ()) = tokio::join!(broker.execute(wait, Default::default()), async {
            frames.recv().await.unwrap();
            let deadline = broker.state().pending.values().next().unwrap().deadline;
            assert!(deadline >= before + Duration::from_secs(31));
            assert!(deadline <= Instant::now() + Duration::from_secs(31));
            ctx.release_browser_hosts().await;
        });
        assert_eq!(result.unwrap_err().code, Code::BrowserNoHost);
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
