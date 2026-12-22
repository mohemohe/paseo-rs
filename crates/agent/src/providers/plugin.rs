//! Sessions of a provider that a plugin contributes (upstream `plugin-provider.ts`).
//!
//! The daemon connects to the provider inside the plugin's host process and hands the
//! connection over as a [`PluginConnection`]; this adapter speaks the provider protocol on it.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentMode, AgentPermissionResponse, AgentSlashCommand, AgentStreamEvent,
    AgentTimelineItem, SlashCommandKind,
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::{ClaudePromptBlock, ClaudePromptInput};
use crate::session::ClaudeProcessState;

use super::common::{
    default_provider_capabilities, drain_into_buffer, mode_changed, new_id, turn_canceled,
    turn_completed, turn_failed, turn_started,
};
use super::session::ProviderLaunchSpec;

/// The provider protocol version Paseo speaks.
pub const PLUGIN_PROTOCOL_VERSION: u32 = 1;

/// What this adapter handles, offered to the provider when it connects.
pub const PLUGIN_CAPABILITIES: &[&str] = &[
    "prompt.message",
    "prompt.command",
    "prompt.image",
    "prompt.steer",
    "session.configure",
    "session.persistence",
    "permission",
    "timeline.plugin",
];

const OPEN_TIMEOUT: Duration = Duration::from_secs(120);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);

/// ACP providers whose agents stored a bare session id: those that became plugins upstream, and
/// the others that paseo-rs also runs itself while their plugin is not there.
const FORMER_ACP_PROVIDER_IDS: &[&str] = &["fx", "goose", "hermes", "hoplite", "mistral-vibe"];

/// One provider input, and where its acceptance is reported.
pub struct PluginInput {
    pub value: Value,
    pub accepted: oneshot::Sender<Result<(), String>>,
}

/// A live connection to a plugin provider. Dropping `inputs` closes it; `events` ends when the
/// provider or its plugin is gone.
pub struct PluginConnection {
    pub inputs: mpsc::UnboundedSender<PluginInput>,
    pub events: mpsc::UnboundedReceiver<Value>,
}

type Settled = oneshot::Sender<Result<(), String>>;

struct Shared {
    provider: String,
    session_id: String,
    /// `None` once the session ended, so its reader sees the end of the events.
    events: Option<mpsc::UnboundedSender<AgentStreamEvent>>,
    command_updates: mpsc::UnboundedSender<Vec<AgentSlashCommand>>,
    ended: Option<ClaudeProcessState>,
    capabilities: Vec<String>,
    persistence: Option<String>,
    commands: Vec<AgentSlashCommand>,
    /// The provider still reads options from the deprecated `settings`.
    legacy_settings: bool,
    active_turns: BTreeSet<String>,
    current_turn: Option<String>,
    requests: HashMap<String, Settled>,
    close_request: Option<String>,
    prompts: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    /// Messages Paseo sent and already recorded, which the provider echoes.
    sent_messages: HashSet<String>,
    /// The text each streamed item had, because providers send the whole text every time.
    texts: HashMap<String, (String, String)>,
    permission_responses: HashMap<String, AgentPermissionResponse>,
}

impl Shared {
    fn emit(&self, event: AgentStreamEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }

    fn supports(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|known| known == capability)
    }

    fn accept(&mut self, event: Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        if let Some(id) = event["requestId"].as_str() {
            match kind {
                "session.opened" => {}
                "request.completed" | "session.ready" => {
                    if let Some(request) = self.requests.remove(id) {
                        let _ = request.send(Ok(()));
                    }
                    return;
                }
                "request.failed" => {
                    if let Some(request) = self.requests.remove(id) {
                        let _ = request.send(Err(error_message(&event["error"])));
                    }
                    return;
                }
                _ => return,
            }
        }
        if event["sessionId"].as_str() != Some(self.session_id.as_str()) {
            return;
        }
        match kind {
            "session.opened" => {
                self.capabilities =
                    serde_json::from_value(event["capabilities"].clone()).unwrap_or_default();
                self.persistence = encode_persistence(&event["persistence"]);
            }
            "session.persistence" => {
                self.persistence = encode_persistence(&event["persistence"]);
                if let Some(session_id) = self.persistence.clone() {
                    self.emit(AgentStreamEvent::ThreadStarted {
                        session_id,
                        provider: self.provider.clone(),
                    });
                }
            }
            "session.prompt_result" => {
                let result = event["result"].clone();
                if result["type"] == "turn"
                    && let Some(turn_id) = result["turnId"].as_str()
                {
                    self.active_turns.insert(turn_id.to_owned());
                }
                if let Some(prompt) = event["clientMessageId"]
                    .as_str()
                    .and_then(|id| self.prompts.remove(id))
                {
                    let _ = prompt.send(Ok(result));
                }
            }
            "session.turn" => self.accept_turn(&event),
            "session.usage" => match serde_json::from_value(event["usage"].clone()) {
                Ok(usage) => self.emit(AgentStreamEvent::UsageUpdated {
                    provider: self.provider.clone(),
                    usage,
                    turn_id: event["turnId"].as_str().map(str::to_owned),
                }),
                Err(error) => self.report_invalid(kind, &error),
            },
            "timeline.item" => match self.timeline_item(&event["item"]) {
                Ok(Some(item)) => self.emit_item(item),
                Ok(None) => {}
                Err(error) => self.report_invalid(kind, &error),
            },
            "session.permission" => {
                let mut request = event["request"].clone();
                request["provider"] = json!(self.provider);
                match serde_json::from_value(request) {
                    Ok(request) => self.emit(AgentStreamEvent::PermissionRequested {
                        provider: self.provider.clone(),
                        request: Box::new(request),
                    }),
                    Err(error) => self.report_invalid(kind, &error),
                }
            }
            "session.permission_resolved" => {
                let request_id = event["permissionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let resolution = self.permission_responses.remove(&request_id).unwrap_or(
                    AgentPermissionResponse::Deny {
                        selected_action_id: None,
                        message: Some("Resolved by provider".to_owned()),
                        interrupt: None,
                    },
                );
                self.emit(AgentStreamEvent::PermissionResolved {
                    provider: self.provider.clone(),
                    request_id,
                    resolution,
                });
            }
            "session.config" => {
                let config = &event["config"];
                self.legacy_settings = config["settings"].is_array();
                self.emit(mode_changed(
                    &self.provider,
                    config["mode"].as_str().map(str::to_owned),
                    list(&config["modes"]),
                ));
            }
            "session.commands" => {
                self.commands = event["commands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(slash_command)
                    .collect();
                let _ = self.command_updates.send(self.commands.clone());
            }
            "session.notice" => {
                let notice = &event["notice"];
                if notice["dismissed"] == true {
                    return;
                }
                let message = [&notice["title"], &notice["description"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                match serde_json::from_value(json!({
                    "type": "notification",
                    "level": notice["severity"],
                    "message": message,
                })) {
                    Ok(item) => self.emit_item(item),
                    Err(error) => self.report_invalid(kind, &error),
                }
            }
            "session.runtime_failed" => self.end(Some(&event["error"])),
            "session.closed" => {
                if let Some(request) = self
                    .close_request
                    .take()
                    .and_then(|id| self.requests.remove(&id))
                {
                    let _ = request.send(Ok(()));
                }
                self.end(event.get("error").filter(|error| !error.is_null()));
            }
            _ => {}
        }
    }

    fn report_invalid(&self, kind: &str, error: &dyn std::fmt::Display) {
        eprintln!(
            "Invalid {kind} event from provider {}: {error}",
            self.provider
        );
    }

    fn emit_item(&self, item: AgentTimelineItem) {
        self.emit(AgentStreamEvent::Timeline {
            provider: self.provider.clone(),
            item: Box::new(item),
            turn_id: self.current_turn.clone(),
            turn_metrics: None,
        });
    }

    fn accept_turn(&mut self, event: &Value) {
        let Some(turn_id) = event["turnId"].as_str().map(str::to_owned) else {
            return;
        };
        if event["state"] == "started" {
            self.active_turns.insert(turn_id.clone());
            self.current_turn = Some(turn_id.clone());
            self.emit(turn_started(&self.provider, Some(turn_id)));
            return;
        }
        self.active_turns.remove(&turn_id);
        if self.current_turn.as_ref() == Some(&turn_id) {
            self.current_turn = None;
        }
        let error = &event["error"];
        self.emit(match event["state"].as_str() {
            Some("completed") => AgentStreamEvent::TurnCompleted {
                provider: self.provider.clone(),
                turn_id: Some(turn_id),
                usage: None,
                metrics: serde_json::from_value(event["metrics"].clone())
                    .ok()
                    .flatten(),
            },
            Some("canceled") => turn_canceled(
                &self.provider,
                Some(turn_id),
                error["message"].as_str().unwrap_or("Canceled by provider"),
            ),
            _ => failed_turn(&self.provider, Some(turn_id), error, "Provider turn failed"),
        });
    }

    fn timeline_item(&mut self, item: &Value) -> Result<Option<AgentTimelineItem>, String> {
        let mut fields = item.as_object().cloned().ok_or("not an object")?;
        let kind = item["type"].as_str().unwrap_or_default();
        let id = item["id"].as_str().unwrap_or_default().to_owned();
        fields.remove("revertToken");
        if kind != "plugin" {
            fields.remove("id");
        }
        if matches!(kind, "assistant_message" | "reasoning" | "user_message") {
            let text = item["text"].as_str().unwrap_or_default();
            let previous = self
                .texts
                .insert(id.clone(), (kind.to_owned(), text.to_owned()))
                .filter(|(previous, _)| previous == kind)
                .map(|(_, text)| text);
            if kind == "user_message" {
                let sent = item["clientMessageId"]
                    .as_str()
                    .is_some_and(|id| self.sent_messages.contains(id));
                if sent || previous.as_deref() == Some(text) {
                    return Ok(None);
                }
            } else {
                let added = text
                    .strip_prefix(previous.as_deref().unwrap_or_default())
                    .unwrap_or(text);
                if added.is_empty() {
                    return Ok(None);
                }
                fields.insert("text".to_owned(), json!(added));
            }
            if kind != "reasoning" {
                fields.entry("messageId").or_insert_with(|| json!(id));
            }
        }
        serde_json::from_value(Value::Object(fields))
            .map(Some)
            .map_err(|error| error.to_string())
    }

    /// Ends the session: nothing it waits for will come any more.
    fn end(&mut self, error: Option<&Value>) {
        if self.ended.is_some() {
            return;
        }
        if let Some(error) = error {
            self.emit(failed_turn(
                &self.provider,
                self.current_turn.clone(),
                error,
                "Provider session failed",
            ));
        }
        let message = error.map(error_message);
        let reason = message
            .clone()
            .unwrap_or_else(|| format!("Provider '{}' closed the session", self.provider));
        self.ended = Some(match message {
            Some(error) => ClaudeProcessState::ProtocolFailed { error },
            None => ClaudeProcessState::Exited {
                code: Some(0),
                signal: None,
            },
        });
        self.active_turns.clear();
        self.current_turn = None;
        for (_, request) in self.requests.drain() {
            let _ = request.send(Err(reason.clone()));
        }
        for (_, prompt) in self.prompts.drain() {
            let _ = prompt.send(Err(reason.clone()));
        }
        self.events = None;
    }

    /// The plugin stopped. An idle session only goes away, and its next prompt opens it again.
    fn connection_closed(&mut self) {
        let error = json!({ "message": "Provider connection closed" });
        let interrupted = !self.active_turns.is_empty();
        self.end(interrupted.then_some(&error));
    }
}

/// Live session of a plugin provider.
pub struct PluginAgentSession {
    provider_id: String,
    session_id: String,
    inputs: Option<mpsc::UnboundedSender<PluginInput>>,
    shared: Arc<Mutex<Shared>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    command_updates: Option<mpsc::UnboundedReceiver<Vec<AgentSlashCommand>>>,
}

impl PluginAgentSession {
    /// Opens a session on `connection`. `spec.env` holds what the agent adds to the
    /// environment the connection was launched with.
    pub async fn start(
        spec: ProviderLaunchSpec,
        connection: PluginConnection,
    ) -> Result<Self, String> {
        let PluginConnection { inputs, mut events } = connection;
        let session_id = new_id();
        let persistence = spec
            .resume_session_id
            .as_deref()
            .map(|id| decode_persistence(&spec.provider_id, id))
            .transpose()?;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (commands_tx, command_updates) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(Shared {
            provider: spec.provider_id.clone(),
            session_id: session_id.clone(),
            events: Some(events_tx),
            command_updates: commands_tx,
            ended: None,
            capabilities: Vec::new(),
            persistence: None,
            commands: Vec::new(),
            legacy_settings: false,
            active_turns: BTreeSet::new(),
            current_turn: None,
            requests: HashMap::new(),
            close_request: None,
            prompts: HashMap::new(),
            sent_messages: HashSet::new(),
            texts: HashMap::new(),
            permission_responses: HashMap::new(),
        }));
        let reader = shared.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                lock(&reader).accept(event);
            }
            lock(&reader).connection_closed();
        });
        let session = Self {
            provider_id: spec.provider_id.clone(),
            session_id: session_id.clone(),
            inputs: Some(inputs),
            shared,
            events_rx,
            event_buf: VecDeque::new(),
            command_updates: Some(command_updates),
        };
        let mut open = json!({
            "type": "session.open",
            "sessionId": session_id,
            "config": session_config(&spec),
            "history": "skip",
        });
        if let Some(persistence) = persistence {
            open["persistence"] = persistence;
        }
        tokio::time::timeout(OPEN_TIMEOUT, session.request(open))
            .await
            .map_err(|_| {
                format!(
                    "Provider '{}' did not open its session within {} seconds",
                    spec.provider_id,
                    OPEN_TIMEOUT.as_secs()
                )
            })??;
        Ok(session)
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        lock(&self.shared)
    }

    async fn send(&self, value: Value) -> Result<(), String> {
        let closed = || format!("Provider '{}' is not connected", self.provider_id);
        let (accepted, acceptance) = oneshot::channel();
        self.inputs
            .as_ref()
            .ok_or_else(closed)?
            .send(PluginInput { value, accepted })
            .map_err(|_| closed())?;
        acceptance.await.map_err(|_| closed())?
    }

    /// Sends an input the provider answers by request id.
    async fn request(&self, mut input: Value) -> Result<(), String> {
        let request_id = new_id();
        input["requestId"] = json!(request_id);
        let (settled, response) = oneshot::channel();
        {
            let mut shared = self.shared();
            self.live(&shared)?;
            if input["type"] == "session.close" {
                shared.close_request = Some(request_id.clone());
            }
            shared.requests.insert(request_id.clone(), settled);
        }
        if let Err(error) = self.send(input).await {
            self.shared().requests.remove(&request_id);
            return Err(error);
        }
        response
            .await
            .unwrap_or_else(|_| Err(format!("Provider '{}' closed", self.provider_id)))
    }

    fn live(&self, shared: &Shared) -> Result<(), String> {
        match &shared.ended {
            None => Ok(()),
            Some(ClaudeProcessState::ProtocolFailed { error }) => Err(error.clone()),
            Some(_) => Err(format!(
                "Provider '{}' closed the session",
                self.provider_id
            )),
        }
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn process_state(&self) -> ClaudeProcessState {
        let shared = self.shared();
        let session_id = shared.persistence.clone();
        match &shared.ended {
            Some(state) => state.clone(),
            None if shared.active_turns.is_empty() => ClaudeProcessState::Ready { session_id },
            None => ClaudeProcessState::InTurn { session_id },
        }
    }

    /// The handle that opens this session again, when the provider saves its sessions.
    pub fn session_id(&self) -> Option<String> {
        self.shared().persistence.clone()
    }

    pub fn capabilities(&self) -> AgentCapabilityFlags {
        let shared = self.shared();
        AgentCapabilityFlags {
            supports_session_persistence: shared.supports("session.persistence"),
            supports_dynamic_modes: shared.supports("session.configure"),
            ..default_provider_capabilities()
        }
    }

    pub fn received_event_count(&mut self) -> usize {
        drain_into_buffer(&mut self.events_rx, &mut self.event_buf);
        self.event_buf.len()
    }

    pub fn try_next_event(&mut self) -> Option<AgentStreamEvent> {
        drain_into_buffer(&mut self.events_rx, &mut self.event_buf);
        self.event_buf.pop_front()
    }

    pub async fn next_event(&mut self) -> Option<AgentStreamEvent> {
        if let Some(event) = self.event_buf.pop_front() {
            return Some(event);
        }
        self.events_rx.recv().await
    }

    async fn prompt(&self, delivery: &str, input: Value) -> Result<(String, Value), String> {
        let message_id = new_id();
        let (settled, result) = oneshot::channel();
        {
            let mut shared = self.shared();
            self.live(&shared)?;
            shared.sent_messages.insert(message_id.clone());
            shared.prompts.insert(message_id.clone(), settled);
        }
        let sent = self
            .send(json!({
                "type": "session.prompt",
                "sessionId": self.session_id,
                "prompt": {
                    "clientMessageId": message_id,
                    "delivery": delivery,
                    "input": input,
                },
            }))
            .await;
        if let Err(error) = sent {
            self.shared().prompts.remove(&message_id);
            return Err(error);
        }
        let result = result
            .await
            .unwrap_or_else(|_| Err(format!("Provider '{}' closed", self.provider_id)))?;
        if result["type"] == "failed" {
            return Err(error_message(&result["error"]));
        }
        Ok((message_id, result))
    }

    pub async fn send_prompt(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        let input = {
            let shared = self.shared();
            command_input(&input, &shared.commands).unwrap_or_else(|| message_input(&input))
        };
        let (message_id, result) = self
            .prompt("auto", input)
            .await
            .map_err(|reason| unsupported("prompt", reason))?;
        if let Some(turn_id) = result["turnId"].as_str() {
            return Ok(turn_id.to_owned());
        }
        // The provider answered a command without a turn.
        let turn_id = format!("command-{message_id}");
        let shared = self.shared();
        shared.emit(turn_started(&self.provider_id, Some(turn_id.clone())));
        shared.emit(turn_completed(&self.provider_id, Some(turn_id.clone())));
        Ok(turn_id)
    }

    pub async fn steer(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        if !self.shared().supports("prompt.steer") {
            return Err(unsupported(
                "steer",
                format!("Provider '{}' does not support steering", self.provider_id),
            ));
        }
        self.prompt("steer", message_input(&input))
            .await
            .map(|(message_id, _)| message_id)
            .map_err(|reason| unsupported("steer", reason))
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        self.request(json!({
            "type": "session.interrupt",
            "sessionId": self.session_id,
        }))
        .await
        .map_err(|reason| unsupported("interrupt", reason))?;
        Ok(ClaudeInterruptReceipt::default())
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        let input = json!({
            "type": "session.permission",
            "sessionId": self.session_id,
            "permissionId": request_id,
            "response": response,
        });
        self.shared()
            .permission_responses
            .insert(request_id.to_owned(), response);
        if let Err(reason) = self.send(input).await {
            self.shared().permission_responses.remove(request_id);
            return Err(unsupported("respond_permission", reason));
        }
        Ok(())
    }

    async fn configure(&self, feature: &'static str, changes: Value) -> Result<(), ClaudeError> {
        if !self.shared().supports("session.configure") {
            return Err(unsupported(
                feature,
                format!(
                    "Provider '{}' cannot change a running session",
                    self.provider_id
                ),
            ));
        }
        self.request(json!({
            "type": "session.configure",
            "sessionId": self.session_id,
            "changes": changes,
        }))
        .await
        .map_err(|reason| unsupported(feature, reason))
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        self.configure("set_mode", json!({ "mode": mode_id })).await
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        self.configure("set_model", json!({ "model": model })).await
    }

    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        self.configure("set_thinking", json!({ "thinkingOption": thinking }))
            .await
    }

    pub async fn apply_options(
        &mut self,
        patch: &std::collections::BTreeMap<String, Value>,
    ) -> Result<(), ClaudeError> {
        if patch.is_empty() {
            return Ok(());
        }
        let mut changes = json!({ "providerOptions": patch });
        if self.shared().legacy_settings {
            changes["settings"] = json!(patch);
        }
        self.configure("apply_options", changes).await
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        self.shared().commands.clone()
    }

    /// The commands each time the provider replaces them.
    pub fn take_command_updates(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<Vec<AgentSlashCommand>>> {
        self.command_updates.take()
    }

    pub fn can_stop_runtime(&self) -> bool {
        false
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        if self.shared().ended.is_none() {
            let request = self.request(json!({
                "type": "session.close",
                "sessionId": self.session_id,
            }));
            match tokio::time::timeout(CLOSE_TIMEOUT, request).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    eprintln!("Provider '{}' failed to close: {error}", self.provider_id);
                }
                Err(_) => eprintln!("Provider '{}' did not close in time", self.provider_id),
            }
        }
        self.inputs = None;
        self.shared().end(None);
        Ok(())
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|error| error.into_inner())
}

fn unsupported(feature: &'static str, reason: String) -> ClaudeError {
    ClaudeError::Unsupported { feature, reason }
}

fn error_message(error: &Value) -> String {
    error["message"]
        .as_str()
        .unwrap_or("Provider request failed")
        .to_owned()
}

fn failed_turn(
    provider: &str,
    turn_id: Option<String>,
    error: &Value,
    fallback: &str,
) -> AgentStreamEvent {
    let mut event = turn_failed(
        provider,
        turn_id,
        error["message"].as_str().unwrap_or(fallback).to_owned(),
        error["code"].as_str().map(str::to_owned),
    );
    if let AgentStreamEvent::TurnFailed { diagnostic, .. } = &mut event {
        *diagnostic = error["diagnostic"].as_str().map(str::to_owned);
    }
    event
}

fn list(value: &Value) -> Vec<AgentMode> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|mode| serde_json::from_value(mode.clone()).ok())
        .collect()
}

fn slash_command(value: &Value) -> Option<AgentSlashCommand> {
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    Some(AgentSlashCommand {
        name: value["name"].as_str()?.to_owned(),
        description: text("description"),
        argument_hint: text("argumentHint"),
        kind: Some(if value["kind"] == "skill" {
            SlashCommandKind::Skill
        } else {
            SlashCommandKind::Command
        }),
    })
}

fn session_config(spec: &ProviderLaunchSpec) -> Value {
    let mut config = Map::from_iter([
        ("cwd".to_owned(), json!(spec.cwd)),
        ("env".to_owned(), json!(spec.env)),
        ("mcpServers".to_owned(), json!(spec.mcp_servers)),
        ("settings".to_owned(), json!(spec.provider_options)),
        ("providerOptions".to_owned(), json!(spec.provider_options)),
        ("persist".to_owned(), json!(true)),
    ]);
    // The protocol omits what is not set instead of sending null.
    for (key, value) in [
        ("systemPrompt", &spec.system_prompt),
        ("model", &spec.model),
        ("mode", &spec.mode_id),
        ("thinkingOption", &spec.thinking_option_id),
    ] {
        if let Some(value) = value {
            config.insert(key.to_owned(), json!(value));
        }
    }
    Value::Object(config)
}

/// A typed `/command` the provider lists. Upstream treats only a plain text prompt as one.
fn command_input(input: &ClaudePromptInput, commands: &[AgentSlashCommand]) -> Option<Value> {
    let text = match input {
        ClaudePromptInput::Text(text) => text,
        ClaudePromptInput::Blocks(blocks) => match blocks.as_slice() {
            [ClaudePromptBlock::Text(text)] => text,
            _ => return None,
        },
    };
    let command = text.strip_prefix('/')?;
    let (name, arguments) = command.split_once(' ').unwrap_or((command, ""));
    commands
        .iter()
        .any(|command| command.name == name)
        .then(|| json!({ "type": "command", "name": name, "arguments": arguments }))
}

fn message_input(input: &ClaudePromptInput) -> Value {
    let text = |text: &str| json!({ "type": "text", "text": text });
    let content = match input {
        ClaudePromptInput::Text(value) => vec![text(value)],
        ClaudePromptInput::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                ClaudePromptBlock::Text(value) | ClaudePromptBlock::Attachment(value) => {
                    text(value)
                }
                ClaudePromptBlock::Image { data, mime_type } => {
                    json!({ "type": "image", "data": data, "mimeType": mime_type })
                }
            })
            .collect(),
    };
    json!({ "type": "message", "content": content })
}

fn encode_persistence(persistence: &Value) -> Option<String> {
    persistence
        .is_object()
        .then(|| format!("plugin:{persistence}"))
}

fn decode_persistence(provider: &str, id: &str) -> Result<Value, String> {
    match id.strip_prefix("plugin:") {
        Some(encoded) => serde_json::from_str(encoded)
            .map_err(|error| format!("Invalid plugin provider session: {error}")),
        None if FORMER_ACP_PROVIDER_IDS.contains(&provider) => {
            Ok(json!({ "version": 1, "data": { "sessionId": id } }))
        }
        None => Err("Invalid plugin provider session".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_handles_agents_stored() {
        assert_eq!(
            decode_persistence("any", r#"plugin:{"version":2,"data":"abc"}"#),
            Ok(json!({ "version": 2, "data": "abc" }))
        );
        assert_eq!(
            decode_persistence("hoplite", "bare"),
            Ok(json!({ "version": 1, "data": { "sessionId": "bare" } }))
        );
        assert!(decode_persistence("any", "bare").is_err());
    }
}
