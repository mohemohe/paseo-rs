//! Sessions of a provider that a plugin contributes (upstream `plugin-provider.ts`).
//!
//! The daemon connects to the provider inside the plugin's host process and hands the
//! connection over as a [`PluginConnection`]; this adapter speaks the provider protocol on it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentMetric, AgentMode, AgentOptionControl, AgentPermissionResponse,
    AgentRewindMode, AgentSlashCommand, AgentStreamEvent, AgentTimelineItem, ProviderSessionConfig,
    ProviderSubagentState, ProviderSubagentStatus, SlashCommandKind,
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::{ClaudePromptBlock, ClaudePromptInput};
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome};
use crate::session::ClaudeProcessState;
use crate::{ChildHistoryEntry, SessionHistoryEntry};

use super::common::{
    default_provider_capabilities, drain_into_buffer, mode_changed, new_id, turn_canceled,
    turn_completed, turn_failed, turn_started,
};
use super::import::{ImportListOptions, ImportableSession, ImportedSession};
use super::session::{ProviderLaunchSpec, launch_wrap_unsupported};

/// The provider protocol version Paseo speaks.
pub const PLUGIN_PROTOCOL_VERSION: u32 = 1;

/// What this adapter handles, offered to the provider when it connects.
pub const PLUGIN_CAPABILITIES: &[&str] = &[
    "prompt.message",
    "prompt.command",
    "prompt.image",
    "prompt.output_schema",
    "prompt.steer",
    "session.can_stop_runtime",
    "session.archive",
    "session.configure",
    "session.launch_wrap",
    "session.list",
    "session.metrics",
    "session.persistence",
    "session.revert.both",
    "session.revert.conversation",
    "session.revert.files",
    "session.subsession",
    "session.unarchive",
    "permission",
    "permission.tool_policy",
    "timeline.plugin",
];

const OPEN_TIMEOUT: Duration = Duration::from_secs(120);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);
const CAN_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Providers whose agents stored a bare session id: those that became plugins upstream, and
/// the others that paseo-rs also runs itself while their plugin is not there.
const FORMER_BUILTIN_PROVIDER_IDS: &[&str] = &[
    "antigravity",
    "fx",
    "goose",
    "hermes",
    "hoplite",
    "mistral-vibe",
    "muse",
];

/// One provider input, and where its acceptance is reported.
pub struct PluginInput {
    pub value: Value,
    pub accepted: oneshot::Sender<Result<(), String>>,
}

/// A live connection to a plugin provider. Dropping `inputs` closes it; `events` ends when the
/// provider or its plugin is gone.
pub struct PluginConnection {
    /// What the provider chose from [`PLUGIN_CAPABILITIES`].
    pub capabilities: Vec<String>,
    pub inputs: mpsc::UnboundedSender<PluginInput>,
    pub events: mpsc::UnboundedReceiver<Value>,
}

/// Gets the event that answered a request.
type Settled = oneshot::Sender<Result<Value, String>>;

/// The kind and text each streamed item had, because providers send the whole text every time.
type Texts = HashMap<String, (String, String)>;

/// A session the provider opened under the agent's own.
#[derive(Default)]
struct Child {
    texts: Texts,
    /// How its latest turn ended, so that closing it does not report it as completed.
    outcome: Option<ProviderSubagentStatus>,
}

/// The conversation a session replays while it opens.
#[derive(Default)]
struct Replay {
    items: Vec<(Value, Option<String>)>,
    positions: HashMap<String, usize>,
    /// The metrics of each turn, by the number of items at its end.
    metrics: Vec<(usize, Vec<AgentMetric>)>,
    children: Vec<ChildHistoryEntry>,
}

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
    config: Value,
    /// The options the daemon knows the session to have.
    known_options: BTreeMap<String, Value>,
    /// The options the provider reported last.
    reported_options: BTreeMap<String, Value>,
    children: HashMap<String, Child>,
    /// Set while the conversation of an imported session is read.
    replay: Option<Replay>,
    active_turns: BTreeSet<String>,
    current_turn: Option<String>,
    requests: HashMap<String, Settled>,
    close_request: Option<String>,
    prompts: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    /// Messages Paseo sent and already recorded, which the provider echoes.
    sent_messages: HashSet<String>,
    /// What the provider takes to go back to each message.
    revert_tokens: HashMap<String, Value>,
    /// The message ids the daemon recorded for sent messages, and the provider's own ids for
    /// the ones it can go back to.
    recorded_messages: HashMap<String, String>,
    echoed_messages: Vec<(String, String)>,
    /// Set while a rewound session is closed to be opened again.
    reopening: bool,
    texts: Texts,
    permission_responses: HashMap<String, AgentPermissionResponse>,
    pending_permissions: BTreeSet<String>,
}

impl Shared {
    fn emit(&self, event: AgentStreamEvent) {
        // The timeline already holds what a session replays while it opens.
        if self.replay.is_some()
            && !matches!(
                event,
                AgentStreamEvent::ThreadStarted { .. }
                    | AgentStreamEvent::ModeChanged { .. }
                    | AgentStreamEvent::SessionConfigChanged { .. }
            )
        {
            return;
        }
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
                "request.completed" | "session.ready" | "session.can_stop_runtime" | "sessions" => {
                    if let Some(request) = self.requests.remove(id) {
                        let _ = request.send(Ok(event));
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
            self.accept_child(kind, &event);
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
            "session.metrics" => match serde_json::from_value(event["metrics"].clone()) {
                Ok(metrics) => self.emit(AgentStreamEvent::SessionMetricsUpdated {
                    provider: self.provider.clone(),
                    metrics,
                }),
                Err(error) => self.report_invalid(kind, &error),
            },
            "timeline.item" => {
                let item = &event["item"];
                self.remember_revert_token(item);
                if let Some(replay) = &mut self.replay {
                    replay.add(item, event["timestamp"].as_str());
                    return;
                }
                // Paseo already recorded what it sent.
                let sent = item["type"] == "user_message"
                    && item["clientMessageId"]
                        .as_str()
                        .is_some_and(|id| self.sent_messages.contains(id));
                match timeline_item(&mut self.texts, item) {
                    Ok(Some(item)) if !sent => self.emit_item(item),
                    Ok(_) => {}
                    Err(error) => self.report_invalid(kind, &error),
                }
            }
            "session.permission" => {
                let mut request = event["request"].clone();
                if let Some(id) = request["id"].as_str() {
                    self.pending_permissions.insert(id.to_owned());
                }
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
                self.pending_permissions.remove(&request_id);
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
                self.config = event["config"].clone();
                self.emit(mode_changed(
                    &self.provider,
                    text(&self.config["mode"]),
                    list(&self.config["modes"]),
                ));
                self.report_config();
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
                    let _ = request.send(Ok(Value::Null));
                }
                if self.reopening {
                    return;
                }
                self.end(event.get("error").filter(|error| !error.is_null()));
            }
            _ => {}
        }
    }

    /// Upstream `rememberRevertToken`.
    fn remember_revert_token(&mut self, item: &Value) {
        let (Some(id), Some(token)) = (item["id"].as_str(), item.get("revertToken")) else {
            return;
        };
        self.revert_tokens.insert(id.to_owned(), token.clone());
        if !matches!(
            item["type"].as_str(),
            Some("user_message" | "assistant_message")
        ) {
            return;
        }
        let message_id = item["messageId"].as_str().unwrap_or(id);
        self.revert_tokens
            .insert(message_id.to_owned(), token.clone());
        if let Some(sent) = item["clientMessageId"].as_str()
            && self.sent_messages.contains(sent)
        {
            self.echoed_messages
                .push((sent.to_owned(), message_id.to_owned()));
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
        let metrics: Option<Vec<AgentMetric>> = serde_json::from_value(event["metrics"].clone())
            .ok()
            .flatten();
        if let Some((replay, metrics)) = self.replay.as_mut().zip(metrics.clone()) {
            replay.metrics.push((replay.items.len(), metrics));
        }
        self.emit(match event["state"].as_str() {
            Some("completed") => AgentStreamEvent::TurnCompleted {
                provider: self.provider.clone(),
                turn_id: Some(turn_id),
                usage: None,
                metrics,
            },
            Some("canceled") => turn_canceled(
                &self.provider,
                Some(turn_id),
                error["message"].as_str().unwrap_or("Canceled by provider"),
            ),
            _ => failed_turn(&self.provider, Some(turn_id), error, "Provider turn failed"),
        });
    }

    /// Reports what the session runs with, and the options that differ from what the daemon
    /// knows.
    fn report_config(&mut self) {
        let (controls, current) = option_state(&self.config);
        let mut patch = BTreeMap::new();
        for (key, value) in &current {
            if self.known_options.get(key) != Some(value) {
                patch.insert(key.clone(), value.clone());
            }
        }
        // An option the provider no longer reports went back to its default.
        for key in self.reported_options.keys() {
            if !current.contains_key(key) && self.known_options.remove(key).is_some() {
                patch.insert(key.clone(), Value::Null);
            }
        }
        self.known_options.extend(current.clone());
        self.reported_options = current;
        self.emit(AgentStreamEvent::SessionConfigChanged {
            provider: self.provider.clone(),
            config: Box::new(ProviderSessionConfig {
                model: text(&self.config["model"]),
                mode_id: text(&self.config["mode"]),
                thinking_option_id: text(&self.config["thinkingOption"]),
                options: patch.into_iter().collect(),
                controls,
            }),
        });
    }

    /// Upstream `attachChild` and `acceptChildEvent`.
    fn accept_child(&mut self, kind: &str, event: &Value) {
        let Some(id) = event["sessionId"].as_str() else {
            return;
        };
        let state = |status| ProviderSubagentState {
            id: id.to_owned(),
            parent_subagent_id: None,
            title: None,
            description: None,
            status,
            tool_call_id: None,
            subtitle: None,
            cwd: None,
        };
        if kind == "session.opened" {
            let Some(parent) = event["parentSessionId"].as_str() else {
                return;
            };
            let nested = self.children.contains_key(parent);
            if self.children.contains_key(id) || !(nested || parent == self.session_id) {
                return;
            }
            self.children.insert(id.to_owned(), Child::default());
            let opened = ProviderSubagentState {
                parent_subagent_id: nested.then(|| parent.to_owned()),
                title: text(&event["title"]),
                description: text(&event["description"]),
                tool_call_id: text(&event["toolCallId"]),
                cwd: text(&event["cwd"]),
                ..state(ProviderSubagentStatus::Running)
            };
            self.emit_child(opened, event);
            return;
        }
        let Some(child) = self.children.get_mut(id) else {
            return;
        };
        let status = match kind {
            "timeline.item" => {
                match timeline_item(&mut child.texts, &event["item"]) {
                    Ok(Some(item)) => {
                        let row = AgentStreamEvent::ProviderSubagentTimeline {
                            provider: self.provider.clone(),
                            subagent_id: id.to_owned(),
                            item,
                        };
                        self.emit_about_child(row, event);
                    }
                    Ok(None) => {}
                    Err(error) => self.report_invalid(kind, &error),
                }
                return;
            }
            "session.turn" => {
                child.outcome = match event["state"].as_str() {
                    Some("started") => None,
                    Some("completed") => Some(ProviderSubagentStatus::Completed),
                    Some("canceled") => Some(ProviderSubagentStatus::Canceled),
                    _ => Some(ProviderSubagentStatus::Failed),
                };
                child.outcome.unwrap_or(ProviderSubagentStatus::Running)
            }
            "session.closed" if event["error"].is_null() => {
                child.outcome.unwrap_or(ProviderSubagentStatus::Completed)
            }
            "session.runtime_failed" | "session.closed" => ProviderSubagentStatus::Failed,
            _ => return,
        };
        self.emit_child(state(status), event);
    }

    fn emit_child(&mut self, subagent: ProviderSubagentState, source: &Value) {
        let upsert = AgentStreamEvent::ProviderSubagentUpserted {
            provider: self.provider.clone(),
            subagent,
        };
        self.emit_about_child(upsert, source);
    }

    fn emit_about_child(&mut self, event: AgentStreamEvent, source: &Value) {
        match &mut self.replay {
            Some(replay) => replay.children.push(ChildHistoryEntry {
                timestamp: text(&source["timestamp"]),
                event,
            }),
            None => self.emit(event),
        }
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
    /// The config the session was opened with, which a rewind opens it again with.
    config: Value,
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
        // The tokens a rewind needs come with the replayed messages.
        let replay = spec.resume_session_id.is_some()
            && connection
                .capabilities
                .iter()
                .any(|capability| capability.starts_with("session.revert."));
        let session = Self::open(spec, connection, replay, true).await?;
        session.shared().replay = None;
        Ok(session)
    }

    async fn open(
        spec: ProviderLaunchSpec,
        connection: PluginConnection,
        replay: bool,
        persist: bool,
    ) -> Result<Self, String> {
        let persistence = spec
            .resume_session_id
            .as_deref()
            .map(|id| decode_persistence(&spec.provider_id, id))
            .transpose()?;
        let mut config = session_config(&spec, persist);
        if !spec.launch_wrap.is_empty() {
            if !connection
                .capabilities
                .iter()
                .any(|capability| capability == "session.launch_wrap")
            {
                return Err(launch_wrap_unsupported(&spec.provider_id));
            }
            config["wrap"] = json!(spec.launch_wrap);
        }
        // Only a hint: the daemon enforces the policy itself.
        let approved = spec.tool_policy.as_ref();
        let approved = approved.map(|policy| &policy["preapproved"]);
        if let Some(approved @ Value::Array(tools)) = approved
            && !tools.is_empty()
            && connection
                .capabilities
                .iter()
                .any(|capability| capability == "permission.tool_policy")
        {
            config["toolPolicy"] = json!({"preapproved": approved});
        }
        let mut session = Self::attach(&spec.provider_id, connection, spec.provider_options);
        session.config = config;
        session.request_open(persistence, replay).await?;
        Ok(session)
    }

    /// Opens the session. With `replay` its conversation is left in [`Shared::replay`].
    async fn request_open(&self, persistence: Option<Value>, replay: bool) -> Result<(), String> {
        self.shared().replay = replay.then(Replay::default);
        let mut open = json!({
            "type": "session.open",
            "sessionId": self.session_id,
            "config": self.config,
            "history": if replay { "replay" } else { "skip" },
        });
        if let Some(persistence) = persistence {
            open["persistence"] = persistence;
        }
        tokio::time::timeout(OPEN_TIMEOUT, self.request(open))
            .await
            .map_err(|_| {
                format!(
                    "Provider '{}' did not open its session within {} seconds",
                    self.provider_id,
                    OPEN_TIMEOUT.as_secs()
                )
            })??;
        Ok(())
    }

    /// Reads the events of `connection` for a session that is not open yet.
    fn attach(
        provider: &str,
        connection: PluginConnection,
        options: BTreeMap<String, Value>,
    ) -> Self {
        let PluginConnection {
            inputs, mut events, ..
        } = connection;
        let session_id = new_id();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (commands_tx, command_updates) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(Shared {
            provider: provider.to_owned(),
            session_id: session_id.clone(),
            events: Some(events_tx),
            command_updates: commands_tx,
            ended: None,
            capabilities: Vec::new(),
            persistence: None,
            commands: Vec::new(),
            config: Value::Null,
            known_options: options,
            reported_options: BTreeMap::new(),
            children: HashMap::new(),
            replay: None,
            active_turns: BTreeSet::new(),
            current_turn: None,
            requests: HashMap::new(),
            close_request: None,
            prompts: HashMap::new(),
            sent_messages: HashSet::new(),
            revert_tokens: HashMap::new(),
            recorded_messages: HashMap::new(),
            echoed_messages: Vec::new(),
            reopening: false,
            texts: Texts::new(),
            permission_responses: HashMap::new(),
            pending_permissions: BTreeSet::new(),
        }));
        let reader = shared.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                lock(&reader).accept(event);
            }
            lock(&reader).connection_closed();
        });
        Self {
            provider_id: provider.to_owned(),
            config: Value::Null,
            session_id,
            inputs: Some(inputs),
            shared,
            events_rx,
            event_buf: VecDeque::new(),
            command_updates: Some(command_updates),
        }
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
    async fn request(&self, mut input: Value) -> Result<Value, String> {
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
        let persistent = shared.supports("session.persistence");
        // A cut conversation is opened again from its handle.
        let resumable = persistent && shared.persistence.is_some();
        AgentCapabilityFlags {
            supports_rewind_conversation: resumable
                && shared.supports("session.revert.conversation"),
            supports_rewind_files: shared.supports("session.revert.files"),
            supports_rewind_both: resumable && shared.supports("session.revert.both"),
            supports_session_persistence: persistent,
            supports_dynamic_modes: shared.supports("session.configure"),
            supports_session_listing: Some(shared.supports("session.list")),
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

    async fn prompt(
        &self,
        delivery: &str,
        input: Value,
        schema: Option<&Value>,
    ) -> Result<(String, Value), String> {
        let mut prompt = json!({ "delivery": delivery, "input": input });
        let message_id = new_id();
        let (settled, result) = oneshot::channel();
        {
            let mut shared = self.shared();
            self.live(&shared)?;
            if let Some(schema) = schema.filter(|_| shared.supports("prompt.output_schema")) {
                prompt["outputSchema"] = schema.clone();
            }
            prompt["clientMessageId"] = json!(message_id);
            shared.sent_messages.insert(message_id.clone());
            shared.prompts.insert(message_id.clone(), settled);
        }
        let sent = self
            .send(json!({
                "type": "session.prompt",
                "sessionId": self.session_id,
                "prompt": prompt,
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
        self.send_turn(input, None).await
    }

    /// `schema` is the JSON schema of the final answer.
    pub(super) async fn send_turn(
        &mut self,
        input: ClaudePromptInput,
        schema: Option<&Value>,
    ) -> Result<String, ClaudeError> {
        let input = {
            let shared = self.shared();
            command_input(&input, &shared.commands).unwrap_or_else(|| message_input(&input))
        };
        let (message_id, result) = self
            .prompt("auto", input, schema)
            .await
            .map_err(|reason| unsupported("prompt", reason))?;
        if let Some(turn_id) = result["turnId"].as_str() {
            self.shared()
                .recorded_messages
                .insert(message_id, turn_id.to_owned());
            return Ok(turn_id.to_owned());
        }
        // The provider answered a command without a turn.
        let turn_id = format!("command-{message_id}");
        let shared = self.shared();
        shared.emit(turn_started(&self.provider_id, Some(turn_id.clone())));
        shared.emit(turn_completed(&self.provider_id, Some(turn_id.clone())));
        Ok(turn_id)
    }

    pub fn can_steer(&self) -> bool {
        self.shared().supports("prompt.steer")
    }

    pub async fn steer(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        if !self.can_steer() {
            return Err(ClaudeError::CannotSteer {
                reason: format!("Provider '{}' does not support steering", self.provider_id),
            });
        }
        let (message_id, _) = self
            .prompt("steer", message_input(&input), None)
            .await
            .map_err(|reason| unsupported("steer", reason))?;
        self.shared()
            .recorded_messages
            .insert(message_id.clone(), message_id.clone());
        Ok(message_id)
    }

    /// The ids [`Self::send_prompt`] and [`Self::steer`] returned, each with the provider's own
    /// id of the message, for the messages a rewind can go back to. Each is returned once.
    pub fn take_message_ids(&mut self) -> Vec<(String, String)> {
        let mut shared = self.shared();
        std::mem::take(&mut shared.echoed_messages)
            .into_iter()
            .filter_map(|(sent, id)| Some((shared.recorded_messages.remove(&sent)?, id)))
            .collect()
    }

    /// Goes back to before the message with the provider's id `message_id` (upstream `revert`).
    pub async fn rewind(&mut self, message_id: &str, mode: AgentRewindMode) -> ClaudeRewindOutcome {
        use ClaudeRewindOutcome::{Applied, NotApplied, Unknown};

        let capabilities = self.capabilities();
        let (scope, supported) = match mode {
            AgentRewindMode::Conversation => {
                ("conversation", capabilities.supports_rewind_conversation)
            }
            AgentRewindMode::Files => ("files", capabilities.supports_rewind_files),
            AgentRewindMode::Both => ("both", capabilities.supports_rewind_both),
        };
        if !supported {
            return NotApplied(format!(
                "Provider '{}' does not support rewinding {scope}",
                self.provider_id
            ));
        }
        let Some(token) = self.shared().revert_tokens.get(message_id).cloned() else {
            return NotApplied(format!("No provider revert token for message {message_id}"));
        };
        let reverted = self
            .request(json!({
                "type": "session.revert",
                "sessionId": self.session_id,
                "token": token,
                "scope": scope,
            }))
            .await;
        if let Err(error) = reverted {
            return Unknown(error);
        }
        let session_id = match self.session_id() {
            Some(session_id) => session_id,
            // Going back to earlier files does not need a session that is saved.
            None if mode == AgentRewindMode::Files => String::new(),
            None => return Unknown("Plugin rewind removed session persistence".to_owned()),
        };
        // The conversation is cut now. A session that does not open again ends, and the next
        // prompt opens a new one from the same handle.
        if mode != AgentRewindMode::Files
            && let Err(error) = self.reopen(&session_id).await
        {
            eprintln!(
                "Provider '{}' did not reopen its session after a rewind: {error}",
                self.provider_id
            );
            self.shared().end(Some(&json!({ "message": error })));
        }
        Applied {
            cut: ClaudeRewindCut::AtTarget,
            new_session_id: self.session_id().unwrap_or(session_id),
        }
    }

    /// Replaces the session on its connection with a new one that replays the conversation as
    /// it is now (upstream `replayBinding`).
    async fn reopen(&mut self, handle: &str) -> Result<(), String> {
        let persistence = decode_persistence(&self.provider_id, handle)?;
        // The new session does not know the requests of the old one.
        let pending = std::mem::take(&mut self.shared().pending_permissions);
        for request_id in pending {
            let resolution = AgentPermissionResponse::Deny {
                selected_action_id: None,
                message: Some("Session replaced after rewind".to_owned()),
                interrupt: None,
            };
            self.send(json!({
                "type": "session.permission",
                "sessionId": self.session_id,
                "permissionId": request_id,
                "response": resolution,
            }))
            .await?;
            self.shared().emit(AgentStreamEvent::PermissionResolved {
                provider: self.provider_id.clone(),
                request_id,
                resolution,
            });
        }
        self.shared().reopening = true;
        let closed = self.request_close().await;
        self.session_id = new_id();
        {
            // Borrows only this field, so the config can change along with it.
            let mut shared = lock(&self.shared);
            shared.reopening = false;
            // What the provider reported last replaces what the session was opened with, also
            // where it went back to its default.
            if shared.config.is_object()
                && let Some(config) = self.config.as_object_mut()
            {
                for key in ["model", "mode", "thinkingOption"] {
                    match shared.config[key].as_str() {
                        Some(value) => config.insert(key.to_owned(), json!(value)),
                        None => config.remove(key),
                    };
                }
            }
            self.config["settings"] = json!(shared.known_options);
            self.config["providerOptions"] = json!(shared.known_options);
            shared.session_id.clone_from(&self.session_id);
            shared.children.clear();
            shared.texts.clear();
            shared.sent_messages.clear();
            shared.revert_tokens.clear();
            shared.recorded_messages.clear();
            shared.echoed_messages.clear();
            shared.permission_responses.clear();
            shared.active_turns.clear();
            shared.current_turn = None;
        }
        closed?;
        self.request_open(Some(persistence), true).await?;
        self.shared().replay = None;
        Ok(())
    }

    async fn request_close(&self) -> Result<(), String> {
        let request = self.request(json!({
            "type": "session.close",
            "sessionId": self.session_id,
        }));
        match tokio::time::timeout(CLOSE_TIMEOUT, request).await {
            Ok(closed) => closed.map(|_| ()),
            Err(_) => Err("it did not close in time".to_owned()),
        }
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
        .map(|_| ())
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
        let before = {
            let mut shared = self.shared();
            if legacy_settings(&shared.config) {
                changes["settings"] = json!(patch);
            }
            // What the provider then reports is a change only where it differs from the request.
            let before = shared.known_options.clone();
            for (key, value) in patch {
                if value.is_null() {
                    shared.known_options.remove(key);
                } else {
                    shared.known_options.insert(key.clone(), value.clone());
                }
            }
            before
        };
        let result = self.configure("apply_options", changes).await;
        if result.is_err() {
            let mut shared = self.shared();
            shared.known_options = before;
            shared.report_config();
        }
        result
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
        let shared = self.shared();
        // Without persistence the next prompt could not open the session again.
        shared.supports("session.persistence")
            && shared.ended.is_none()
            && shared.active_turns.is_empty()
            && shared.prompts.is_empty()
    }

    /// Asks a provider that tracks work outside its turns whether it can stop now.
    pub async fn confirm_can_stop_runtime(&self) -> bool {
        if !self.can_stop_runtime() {
            return false;
        }
        if !self.shared().supports("session.can_stop_runtime") {
            return true;
        }
        let request = self.request(json!({
            "type": "session.can_stop_runtime",
            "sessionId": self.session_id,
        }));
        matches!(
            tokio::time::timeout(CAN_STOP_TIMEOUT, request).await,
            Ok(Ok(answer)) if answer["canStop"] == true
        )
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        if self.shared().ended.is_none()
            && let Err(error) = self.request_close().await
        {
            eprintln!("Provider '{}' failed to close: {error}", self.provider_id);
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

impl Replay {
    /// Providers send an item again, whole, each time it changes.
    fn add(&mut self, item: &Value, timestamp: Option<&str>) {
        let id = item["id"].as_str().unwrap_or_default();
        if let Some(position) = self.positions.get(id) {
            self.items[*position].0 = item.clone();
            return;
        }
        self.positions.insert(id.to_owned(), self.items.len());
        self.items
            .push((item.clone(), timestamp.map(str::to_owned)));
    }

    fn history(self) -> Vec<SessionHistoryEntry> {
        let mut texts = Texts::new();
        let mut metrics = self.metrics.into_iter().peekable();
        let mut rows = Vec::new();
        for (index, (item, timestamp)) in self.items.into_iter().enumerate() {
            if let Ok(Some(item)) = timeline_item(&mut texts, &item) {
                rows.push(SessionHistoryEntry::new(timestamp, item));
            }
            while let Some((_, metrics)) = metrics.next_if(|(end, _)| *end <= index + 1) {
                if let Some(row) = rows.last_mut() {
                    row.turn_metrics = metrics;
                }
            }
        }
        rows
    }
}

/// The item as the timeline keeps it, or `None` when it adds nothing to what was sent before.
fn timeline_item(texts: &mut Texts, item: &Value) -> Result<Option<AgentTimelineItem>, String> {
    let mut fields = item.as_object().cloned().ok_or("not an object")?;
    let kind = item["type"].as_str().unwrap_or_default();
    let id = item["id"].as_str().unwrap_or_default().to_owned();
    fields.remove("revertToken");
    if kind != "plugin" {
        fields.remove("id");
    }
    if matches!(kind, "assistant_message" | "reasoning" | "user_message") {
        let text = item["text"].as_str().unwrap_or_default();
        let previous = texts
            .insert(id.clone(), (kind.to_owned(), text.to_owned()))
            .filter(|(previous, _)| previous == kind)
            .map(|(_, text)| text);
        if kind == "user_message" {
            if previous.as_deref() == Some(text) {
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

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// Upstream `readPluginOptionState`: the composer controls and the values the provider reports.
/// One that still reports `settings` has each of them read as an option.
fn option_state(config: &Value) -> (Vec<AgentOptionControl>, BTreeMap<String, Value>) {
    let items = |value: &Value| value.as_array().cloned().unwrap_or_default();
    if !legacy_settings(config) {
        let controls = items(&config["controls"])
            .into_iter()
            .filter_map(|control| serde_json::from_value(control).ok())
            .collect();
        let options = config["providerOptions"].as_object().cloned();
        return (controls, options.unwrap_or_default().into_iter().collect());
    }
    let settings = items(&config["settings"]);
    let controls = settings
        .iter()
        .filter_map(|setting| {
            let mut control = json!({
                "type": setting["type"],
                "key": setting["id"],
                "label": setting["label"],
            });
            if let Some(description) = setting["description"].as_str() {
                control["description"] = json!(description);
            }
            if setting["type"] == "select" {
                control["choices"] = json!(
                    items(&setting["options"])
                        .iter()
                        .map(|option| json!({ "value": option["value"], "label": option["label"] }))
                        .collect::<Vec<_>>()
                );
            }
            serde_json::from_value(control).ok()
        })
        .collect();
    let options = settings
        .iter()
        .filter_map(|setting| Some((text(&setting["id"])?, setting["value"].clone())))
        .collect();
    (controls, options)
}

/// The provider still reports options as the deprecated `settings`, and reads them from there.
fn legacy_settings(config: &Value) -> bool {
    config["settings"].is_array()
        && config["controls"].is_null()
        && config["providerOptions"].is_null()
}

/// The sessions the provider saved (upstream `listImportableSessions`).
pub async fn list_plugin_sessions(
    provider: &str,
    connection: PluginConnection,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    if !connection.capabilities.iter().any(|c| c == "session.list") {
        return Ok(Vec::new());
    }
    let mut request = json!({
        "type": "sessions",
        "limit": options.scan_limit.unwrap_or(options.limit),
    });
    if let Some(cwd) = &options.cwd {
        request["cwd"] = json!(cwd);
    }
    let mut session = PluginAgentSession::attach(provider, connection, BTreeMap::new());
    let listed = session.request(request).await;
    session.inputs = None;
    Ok(listed?["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|session| {
            Some(ImportableSession {
                handle: encode_persistence(&session["persistence"])?,
                cwd: text(&session["cwd"])?,
                title: text(&session["title"]),
                first_prompt_preview: None,
                last_prompt_preview: text(&session["description"]),
                last_activity_at: text(&session["updatedAt"]),
            })
        })
        .collect())
}

/// Tells the provider that the session with this handle was archived or restored, when it keeps
/// track of that.
pub async fn archive_plugin_session(
    provider: &str,
    connection: PluginConnection,
    handle: &str,
    archived: bool,
) -> Result<(), String> {
    let kind = if archived {
        "session.archive"
    } else {
        "session.unarchive"
    };
    if !connection.capabilities.iter().any(|c| c == kind) {
        return Ok(());
    }
    let persistence = decode_persistence(provider, handle)?;
    let mut session = PluginAgentSession::attach(provider, connection, BTreeMap::new());
    let request = session.request(json!({ "type": kind, "persistence": persistence }));
    let result = tokio::time::timeout(CLOSE_TIMEOUT, request)
        .await
        .map_err(|_| format!("Provider '{provider}' did not answer {kind} in time"));
    session.inputs = None;
    result?.map(|_| ())
}

/// The commands of a session that is not created yet, from one that is opened for them.
pub async fn list_plugin_commands(
    spec: ProviderLaunchSpec,
    connection: PluginConnection,
) -> Result<Vec<AgentSlashCommand>, String> {
    let mut session = PluginAgentSession::open(spec, connection, false, false).await?;
    let commands = session.list_commands();
    let _ = session.close().await;
    Ok(commands)
}

/// Opens a saved session to read its conversation and settings, and closes it again.
pub async fn read_plugin_session(
    spec: ProviderLaunchSpec,
    connection: PluginConnection,
) -> Result<ImportedSession, String> {
    let provider = spec.provider_id.clone();
    let handle = spec.resume_session_id.clone().unwrap_or_default();
    let mut session = PluginAgentSession::open(spec, connection, true, true).await?;
    let imported = {
        let mut shared = session.shared();
        let replay = shared.replay.take().unwrap_or_default();
        let children = replay.children.clone();
        shared
            .persistence
            .clone()
            .map(|session_id| ImportedSession {
                session_id,
                native_handle: handle,
                title: None,
                model: text(&shared.config["model"]),
                mode_id: text(&shared.config["mode"]),
                thinking_option_id: text(&shared.config["thinkingOption"]),
                provider_options: option_state(&shared.config).1.into_iter().collect(),
                history: replay.history(),
                children,
            })
    };
    let _ = session.close().await;
    imported.ok_or_else(|| format!("Plugin provider '{provider}' did not persist import"))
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

fn session_config(spec: &ProviderLaunchSpec, persist: bool) -> Value {
    let mut config = Map::from_iter([
        ("cwd".to_owned(), json!(spec.cwd)),
        ("env".to_owned(), json!(spec.env)),
        ("mcpServers".to_owned(), json!(spec.mcp_servers)),
        ("settings".to_owned(), json!(spec.provider_options)),
        ("providerOptions".to_owned(), json!(spec.provider_options)),
        ("persist".to_owned(), json!(persist)),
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

/// The session id a provider that is not a plugin resumes with, from the handle its plugin
/// stored.
pub fn bare_session_id(id: String) -> String {
    let data = id
        .strip_prefix("plugin:")
        .and_then(|encoded| serde_json::from_str::<Value>(encoded).ok());
    data.and_then(|persistence| text(&persistence["data"]["sessionId"]))
        .unwrap_or(id)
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
        None if FORMER_BUILTIN_PROVIDER_IDS.contains(&provider) => {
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
        assert_eq!(bare_session_id("bare".into()), "bare");
        assert_eq!(
            bare_session_id(r#"plugin:{"version":1,"data":{"sessionId":"bare"}}"#.into()),
            "bare"
        );
    }
}
