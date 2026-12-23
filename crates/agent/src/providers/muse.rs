//! Muse Code (`muse serve`) Muse Session Protocol (MSP) JSON-RPC 2.0 backend (upstream
//! `plugins/muse-provider`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentModelDefinition, AgentPermissionResponse, AgentSelectOption,
    AgentSlashCommand, AgentStreamEvent, AgentTimelineItem, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::session::ClaudeProcessState;

use super::common::{
    compaction_item, default_provider_capabilities, drain_into_buffer, extract_prompt_parts,
    map_tool_detail, mode_changed, new_id, reasoning_item, timeline_event, todo_item,
    tool_call_item, turn_canceled, turn_completed, turn_failed, turn_started,
};
use super::import::text;
use super::manifest::MUSE_MODES;
use super::session::{ProviderCatalogData, ProviderLaunchSpec, wrapped_command};
use super::stdio_rpc::{JsonRpcError, JsonRpcIncoming, JsonRpcProcess};
use super::stream::{StreamedText, assistant_chunk};

mod children;
pub(crate) mod import;
mod requests;
mod timeline;
mod worker;

const INIT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MODE: &str = "onRequest";
const MUSE_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// What the session and the task that reads its notifications share.
struct Link {
    provider: String,
    session_id: String,
    rpc: JsonRpcProcess,
    events: mpsc::UnboundedSender<AgentStreamEvent>,
    command_updates: mpsc::UnboundedSender<Vec<AgentSlashCommand>>,
    state: Mutex<State>,
    /// A turn began, so silence counts from now on.
    started: Notify,
}

#[derive(Default)]
struct State {
    /// Set when the process left or the session is closing.
    ended: Option<ClaudeProcessState>,
    /// Who offers the model. Muse asks for it along with the model.
    model_provider: Option<String>,
    thinking: Option<String>,
    mode: String,
    /// The instructions that the next prompt takes along.
    system_prompt: Option<String>,
    /// The commands that sent a prompt. Muse can run other turns by itself.
    sent: HashSet<String>,
    /// The turns of those prompts, and whether each one still runs.
    turns: HashMap<String, bool>,
    active: Vec<String>,
    pending: HashMap<String, requests::Pending>,
    commands: Vec<AgentSlashCommand>,
}

impl State {
    fn start_turn(&mut self, id: &str) -> bool {
        if self.turns.contains_key(id) {
            return false;
        }
        self.turns.insert(id.to_owned(), true);
        self.active.push(id.to_owned());
        true
    }

    /// Whether the turn was running.
    fn end_turn(&mut self, id: &str) -> bool {
        self.active.retain(|active| active != id);
        self.turns.insert(id.to_owned(), false) == Some(true)
    }
}

impl Link {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, event: AgentStreamEvent) {
        let _ = self.events.send(event);
    }

    async fn command(&self, method: &str, mut params: Value) -> Result<Value, String> {
        params["sessionId"] = json!(self.session_id);
        command(&self.rpc, method, params, CONTROL_TIMEOUT).await
    }

    async fn request(&self, method: &str, mut params: Value) -> Result<Value, String> {
        params["sessionId"] = json!(self.session_id);
        let result = self.rpc.request(method, params, CONTROL_TIMEOUT).await;
        result.map_err(|error| describe(&error))
    }

    async fn set_model(&self, model: &str) -> Result<(), String> {
        let provider = self.state().model_provider.clone();
        let mut selected = json!({ "modelId": model });
        if let Some(provider) = provider {
            selected["providerId"] = json!(provider);
        }
        let params = json!({ "model": selected });
        self.command("session/setModel", params).await.map(drop)
    }

    async fn set_mode(&self, mode: &str) -> Result<(), String> {
        let params = json!({ "mode": mode });
        self.command("session/setApprovalMode", params).await?;
        self.state().mode = mode.to_owned();
        Ok(())
    }

    async fn refresh_commands(&self) {
        let listed = match self.request("skill/list", json!({})).await {
            Ok(listed) => listed,
            Err(error) => {
                eprintln!("Muse skill/list failed: {error}");
                return;
            }
        };
        let command = |name: String, skill: &Value| AgentSlashCommand {
            name,
            description: text(&skill["description"]).unwrap_or_default(),
            argument_hint: text(&skill["argumentHint"]).unwrap_or_default(),
            kind: None,
        };
        let compact = json!({ "description": "Compact conversation context" });
        let mut commands = vec![command("compact".to_owned(), &compact)];
        commands.extend(
            listed["skills"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|skill| Some(command(text(&skill["selector"])?, skill)))
                .filter(|skill| skill.name != "compact"),
        );
        self.state().commands.clone_from(&commands);
        let _ = self.command_updates.send(commands);
    }
}

/// Sends a request that changes something. Muse asks to repeat it while it is too busy.
async fn command(
    rpc: &JsonRpcProcess,
    method: &str,
    mut params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    if params["commandId"].is_null() {
        params["commandId"] = json!(command_id());
    }
    let mut attempt = 0;
    loop {
        let error = match rpc.request(method, params.clone(), timeout).await {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        let busy = matches!(error_kind(&error), Some("overloaded" | "backpressured"));
        if !busy || attempt == 2 {
            return Err(describe(&error));
        }
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(100 * attempt)).await;
    }
}

fn error_kind(error: &JsonRpcError) -> Option<&str> {
    error.data.as_ref()?["kind"].as_str()
}

/// Upstream `actionableError`.
fn describe(error: &JsonRpcError) -> String {
    let reason = error.data.as_ref().and_then(|data| data["reason"].as_str());
    if reason == Some("compaction_unavailable") {
        return "Muse cannot compact this session with its current model configuration. Ensure \
                Muse has a context limit for the selected model \
                (context_compaction.provider_context_limit_tokens)."
            .to_owned();
    }
    if error.code == Some(-32020) || error_kind(error) == Some("sessionNotFound") {
        return "This Muse session no longer exists. Create a new agent.".to_owned();
    }
    if error_kind(error) == Some("authRequired") {
        return "Run `muse login` or set META_API_KEY.".to_owned();
    }
    error.message.clone()
}

/// Upstream `serveArgs`.
fn serve_args(options: &BTreeMap<String, Value>) -> Vec<String> {
    let sandbox = options.get("sandbox").unwrap_or(&Value::Null);
    let network = sandbox["network"].as_str().unwrap_or("proxy-only");
    let mut args = vec!["--sandbox-network".to_owned(), network.to_owned()];
    if sandbox["enabled"] != true {
        args.push("--disable-sandbox".to_owned());
    }
    if options.get("trustWorkspace") != Some(&Value::Bool(false)) {
        args.push("--trust-workspace".to_owned());
    }
    args
}

fn mcp_servers(servers: &BTreeMap<String, Value>) -> Value {
    let field = |server: &Value, key: &str, default: Value| match &server[key] {
        Value::Null => default,
        value => value.clone(),
    };
    servers
        .iter()
        .map(|(name, server)| {
            let config = if server["type"] == "stdio" {
                json!({
                    "transport": "stdio",
                    "command": server["command"],
                    "args": field(server, "args", json!([])),
                    "env": field(server, "env", json!({})),
                    "framing": "lineDelimitedJson",
                })
            } else {
                json!({
                    "transport": "streamableHttp",
                    "url": server["url"],
                    "headers": field(server, "headers", json!({})),
                })
            };
            (name.clone(), config)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

pub struct MuseAgentSession {
    link: Arc<Link>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    command_updates: Option<mpsc::UnboundedReceiver<Vec<AgentSlashCommand>>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl MuseAgentSession {
    pub async fn start(spec: ProviderLaunchSpec) -> Result<Self, String> {
        let executable = super::manifest::locate_executable(&spec.executable, &spec.env)?;
        let mut args = spec.args.clone();
        if !args.iter().any(|a| a == "serve") {
            args.push("serve".to_owned());
        }
        args.extend(serve_args(&spec.provider_options));
        let (executable, args) = wrapped_command(&spec.launch_wrap, executable, &args);
        let (rpc, incoming) =
            JsonRpcProcess::spawn(&spec.provider_id, &executable, &args, &spec.cwd, &spec.env)?;
        initialize_muse(&rpc).await.map_err(|e| {
            let stderr = rpc.stderr_tail();
            if stderr.is_empty() {
                format!("Muse initialize failed: {e}")
            } else {
                format!("Muse initialize failed: {e}\n{stderr}")
            }
        })?;

        let resumed = spec.resume_session_id.as_deref();
        let config = json!({ "mcpServers": mcp_servers(&spec.mcp_servers) });
        let (method, params) = if let Some(id) = resumed {
            (
                "session/resume",
                json!({ "sessionId": id, "config": config }),
            )
        } else {
            let mut params = json!({
                "workspaceRoot": spec.cwd.to_string_lossy(),
                "approvalMode": spec.mode_id.as_deref().unwrap_or(DEFAULT_MODE),
                "config": config,
            });
            if let Some(model) = &spec.model {
                params["modelId"] = json!(model);
            }
            ("session/start", params)
        };
        let response = command(&rpc, method, params, INIT_TIMEOUT)
            .await
            .map_err(|e| format!("Muse {method} failed: {e}"))?;
        let session = &response["session"];
        let session_id = text(&session["sessionId"])
            .or_else(|| spec.resume_session_id.clone())
            .ok_or("Muse session response missing session.sessionId")?;
        let mode = text(&session["approvalMode"]["mode"]);

        let (events, events_rx) = mpsc::unbounded_channel();
        let (command_updates, updates_rx) = mpsc::unbounded_channel();
        let link = Arc::new(Link {
            provider: spec.provider_id,
            session_id,
            rpc,
            events,
            command_updates,
            started: Notify::new(),
            state: Mutex::new(State {
                model_provider: text(&session["providerId"]),
                thinking: spec.thinking_option_id,
                mode: mode
                    .clone()
                    .or_else(|| spec.mode_id.clone())
                    .unwrap_or_else(|| DEFAULT_MODE.to_owned()),
                system_prompt: spec.system_prompt.filter(|prompt| !prompt.is_empty()),
                ..State::default()
            }),
        });
        if resumed.is_some() {
            // Muse can reload a session on its defaults.
            if let Some(model) = spec.model.filter(|model| session["modelId"] != **model) {
                link.set_model(&model)
                    .await
                    .map_err(|e| format!("Muse session/setModel failed: {e}"))?;
            }
            if let Some(wanted) = spec.mode_id.filter(|wanted| mode.as_ref() != Some(wanted)) {
                link.set_mode(&wanted)
                    .await
                    .map_err(|e| format!("Muse session/setApprovalMode failed: {e}"))?;
            }
        }
        let waiting = response["pendingRequests"].as_array().into_iter().flatten();
        if waiting
            .filter_map(|pending| pending["kind"].as_str())
            .any(|kind| matches!(kind, "approval" | "userInput"))
        {
            link.restore_requests().await;
        }
        link.refresh_commands().await;
        let worker = worker::Worker::new(link.clone(), text(&response["viewCursor"]));
        Ok(Self {
            link,
            events_rx,
            event_buf: VecDeque::new(),
            command_updates: Some(updates_rx),
            worker: Some(tokio::spawn(worker.run(incoming))),
        })
    }

    pub fn provider_id(&self) -> &str {
        &self.link.provider
    }

    pub fn process_state(&self) -> ClaudeProcessState {
        let state = self.link.state();
        let session_id = Some(self.link.session_id.clone());
        match &state.ended {
            Some(ended) => ended.clone(),
            None if state.active.is_empty() => ClaudeProcessState::Ready { session_id },
            None => ClaudeProcessState::InTurn { session_id },
        }
    }

    pub fn session_id(&self) -> Option<String> {
        Some(self.link.session_id.clone())
    }

    pub fn capabilities(&self) -> AgentCapabilityFlags {
        default_provider_capabilities()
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
        if let Some(ev) = self.event_buf.pop_front() {
            return Some(ev);
        }
        self.events_rx.recv().await
    }

    /// The command that a prompt names, with its arguments.
    fn named_command(&self, prompt: &str) -> Option<(String, String)> {
        let line = prompt.trim().strip_prefix('/')?;
        let (name, arguments) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let state = self.link.state();
        let known = name == "compact" || state.commands.iter().any(|command| command.name == name);
        known.then(|| (name.to_owned(), arguments.trim().to_owned()))
    }

    pub async fn send_prompt(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        let (text, images) = extract_prompt_parts(&input);
        let mut parts = Vec::new();
        let command = self.named_command(&text).filter(|_| images.is_empty());
        match command {
            Some((name, _)) if name == "compact" => {
                let sent = self.link.command("session/compact", json!({})).await;
                sent.map_err(|reason| ClaudeError::Unsupported {
                    feature: "session/compact",
                    reason,
                })?;
                // Muse compacts outside of a turn. The timeline shows when it is done.
                let turn = new_id();
                let provider = &self.link.provider;
                self.link.emit(turn_started(provider, Some(turn.clone())));
                self.link.emit(turn_completed(provider, Some(turn.clone())));
                return Ok(turn);
            }
            Some((name, arguments)) => {
                let mut skill = json!({ "type": "skill", "selector": name });
                if !arguments.is_empty() {
                    skill["arguments"] = json!(arguments);
                }
                parts.push(skill);
            }
            None if !text.is_empty() => parts.push(json!({ "type": "text", "text": text })),
            None => {}
        }
        self.start_turn("queue", parts, &text, images).await
    }

    pub async fn steer(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        if self.link.state().active.is_empty() {
            return Err(ClaudeError::CannotSteer {
                reason: "Muse has no active turn".to_owned(),
            });
        }
        let (text, images) = extract_prompt_parts(&input);
        let mut parts = Vec::new();
        if !text.is_empty() {
            parts.push(json!({ "type": "text", "text": text }));
        }
        self.start_turn("steer", parts, &text, images).await?;
        Ok(new_id())
    }

    async fn start_turn(
        &self,
        if_busy: &str,
        parts: Vec<Value>,
        shown: &str,
        images: Vec<(String, String)>,
    ) -> Result<String, ClaudeError> {
        let id = command_id();
        let mut params = json!({
            "commandId": id,
            "displayText": shown,
            "ifBusy": if_busy,
        });
        let mut input = Vec::new();
        let instructions = {
            let mut state = self.link.state();
            state.sent.insert(id.clone());
            if let Some(effort) = state.thinking.as_ref().filter(|effort| !effort.is_empty()) {
                params["reasoningEffort"] = json!(effort);
            }
            state.system_prompt.clone()
        };
        if let Some(prompt) = &instructions {
            input.push(json!({
                "type": "text",
                "text": format!("<system_instructions>\n{prompt}\n</system_instructions>"),
            }));
        }
        input.extend(parts);
        input.extend(images.into_iter().map(
            |(media_type, data)| json!({ "type": "image", "base64Data": data, "mediaType": media_type }),
        ));
        params["input"] = json!(input);
        let result = self.link.command("turn/start", params).await;
        let mut state = self.link.state();
        let response = result.map_err(|reason| {
            state.sent.remove(&id);
            ClaudeError::Unsupported {
                feature: "turn/start",
                reason,
            }
        })?;
        state.system_prompt = None;
        let turn = text(&response["turnId"]).unwrap_or_else(new_id);
        // A short turn can be over by now.
        if response["disposition"] == "started" && state.start_turn(&turn) {
            self.link
                .emit(turn_started(&self.link.provider, Some(turn.clone())));
            self.link.started.notify_one();
        }
        Ok(turn)
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let turn = self.link.state().active.last().cloned();
        if let Some(turn) = turn {
            let params = json!({ "turnId": turn });
            let sent = self.link.command("turn/interrupt", params).await;
            sent.map_err(|reason| ClaudeError::Unsupported {
                feature: "turn/interrupt",
                reason,
            })?;
        }
        Ok(ClaudeInterruptReceipt::default())
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        self.link.answer(request_id, &response).await
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        let set = self.link.set_mode(mode_id).await;
        set.map_err(|reason| ClaudeError::Unsupported {
            feature: "set_mode",
            reason,
        })?;
        self.link.emit(mode_changed(
            &self.link.provider,
            Some(mode_id.to_owned()),
            Vec::new(),
        ));
        Ok(())
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        let Some(model) = model.filter(|m| !m.is_empty()) else {
            return Ok(());
        };
        let set = self.link.set_model(model).await;
        set.map_err(|reason| ClaudeError::Unsupported {
            feature: "set_model",
            reason,
        })
    }

    /// Muse takes the effort with each prompt.
    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        self.link.state().thinking = thinking.map(str::to_owned);
        Ok(())
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        self.link.state().commands.clone()
    }

    pub fn take_command_updates(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<Vec<AgentSlashCommand>>> {
        self.command_updates.take()
    }

    pub fn can_stop_runtime(&self) -> bool {
        !matches!(self.process_state(), ClaudeProcessState::InTurn { .. })
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        self.link.state().ended = Some(ClaudeProcessState::Closing);
        self.link.rpc.close().await;
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
        Ok(())
    }
}

/// A `muse serve` that answers requests and runs no session's turns.
struct Host {
    rpc: JsonRpcProcess,
    drain: tokio::task::JoinHandle<()>,
}

impl Host {
    async fn open(
        provider_id: &str,
        command: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
    ) -> Result<Self, String> {
        let program = command
            .first()
            .ok_or_else(|| format!("Provider '{provider_id}' has empty command"))?;
        let mut args = command.get(1..).unwrap_or(&[]).to_vec();
        if !args.iter().any(|a| a == "serve") {
            args.push("serve".to_owned());
        }
        let executable = super::manifest::locate_executable(&PathBuf::from(program), env)?;
        let (rpc, mut incoming_rx) =
            JsonRpcProcess::spawn(provider_id, &executable, &args, cwd, env)?;
        let drain = tokio::spawn(async move { while incoming_rx.recv().await.is_some() {} });
        let host = Self { rpc, drain };
        if let Err(error) = initialize_muse(&host.rpc).await {
            host.close().await;
            return Err(error);
        }
        Ok(host)
    }

    async fn close(self) {
        self.rpc.close().await;
        self.drain.abort();
    }
}

/// Discover models and modes from `muse serve`.
pub async fn discover_muse_catalog(
    provider_id: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
) -> Result<ProviderCatalogData, String> {
    let host = Host::open(provider_id, command, env, &std::env::temp_dir()).await?;
    let result = async {
        let rpc = &host.rpc;
        let account = rpc
            .request("account/read", json!({}), Duration::from_secs(5))
            .await
            .ok();
        if account
            .as_ref()
            .and_then(|a| a.get("state").and_then(Value::as_str))
            == Some("loggedOut")
        {
            return Err("Run `muse login` or set META_API_KEY".to_owned());
        }
        rpc.request("model/list", json!({}), Duration::from_secs(10))
            .await
            .map_err(|e| e.message)
    }
    .await;
    host.close().await;

    let response = result?;
    let models = parse_muse_models(provider_id, &response);
    Ok(ProviderCatalogData {
        models,
        modes: MUSE_MODES.iter().map(|m| m.to_agent_mode()).collect(),
        default_mode_id: Some("onRequest".to_owned()),
        error: None,
    })
}

async fn initialize_muse(rpc: &JsonRpcProcess) -> Result<(), String> {
    rpc.request(
        "initialize",
        json!({
            "clientInfo": { "name": "paseo", "version": "1" },
            "capabilities": {
                "experimentalApi": true,
                "requestedCapabilities": ["sessionMcp", "sessionListStream"],
            },
        }),
        INIT_TIMEOUT,
    )
    .await
    .map_err(|e| e.message)?;
    let _ = rpc.notify("initialized", json!({})).await;
    Ok(())
}

fn command_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn parse_muse_models(provider_id: &str, response: &Value) -> Vec<AgentModelDefinition> {
    let Some(items) = response.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|m| {
            let id = m.get("modelId").and_then(Value::as_str)?.to_owned();
            let label = m
                .get("displayLabel")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            let default_effort = m
                .get("defaultReasoningEffort")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let variants: Vec<String> = match m.get("variants") {
                Some(Value::Array(arr)) if !arr.is_empty() => arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                _ => MUSE_EFFORTS.iter().map(|e| (*e).to_owned()).collect(),
            };
            let thinking_options: Vec<AgentSelectOption> = variants
                .into_iter()
                .map(|effort| {
                    let is_default =
                        (default_effort.as_deref() == Some(effort.as_str())).then_some(true);
                    AgentSelectOption {
                        label: effort.clone(),
                        id: effort,
                        description: None,
                        is_default,
                        metadata: None,
                    }
                })
                .collect();
            Some(AgentModelDefinition {
                provider: provider_id.to_owned(),
                id,
                aliases: None,
                is_selectable: None,
                label,
                description: None,
                is_default: m.get("isDefault").and_then(Value::as_bool),
                metadata: None,
                context_window_max_tokens: m.get("contextLimit").and_then(Value::as_u64),
                thinking_options: (!thinking_options.is_empty()).then_some(thinking_options),
                default_thinking_option_id: default_effort,
                legacy: None,
            })
        })
        .collect()
}
