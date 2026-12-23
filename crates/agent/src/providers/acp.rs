//! Agent Client Protocol (ACP) backend for Copilot, Antigravity, Generic ACP,
//! and opt-in bundled ACP providers (fx, goose, hermes, hoplite).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentMode, AgentModelDefinition, AgentPermissionResponse,
    AgentSelectOption, AgentSlashCommand, AgentStreamEvent, AgentTimelineItem,
    PermissionRequestKind, SlashCommandKind, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::session::ClaudeProcessState;
use crate::translator::ObservedUsageWindow;

use super::common::{
    assistant_message, default_provider_capabilities, drain_into_buffer, extract_prompt_parts,
    map_tool_detail, mode_changed, new_id, permission_event, permission_is_allow, reasoning_item,
    timeline_event, todo_item, tool_call_item, turn_canceled, turn_completed, turn_failed,
    turn_started,
};
use super::manifest::{
    ANTIGRAVITY_MODES, AUTO_ACCEPT, COPILOT_AGENT_MODE_ID, COPILOT_ALLOW_ALL_MODE_ID,
    COPILOT_AUTOPILOT_MODE_ID, COPILOT_MODES, auto_accept,
};
use super::session::{ProviderCatalogData, ProviderLaunchSpec, wrapped_command};
use super::stdio_rpc::{JsonRpcIncoming, JsonRpcProcess};
use super::stream::{assistant_chunk, merge_update};

pub(super) mod import;

const INIT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);

const ANTIGRAVITY_BUILTIN_COMMANDS: &[&str] = &[
    "goal", "compact", "schedule", "browser", "plan", "grill-me", "teamwork", "learn", "boost",
];

/// Provider-specific ACP behavior flavor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AcpFlavor {
    #[default]
    Generic,
    Copilot,
    Antigravity,
}

#[derive(Clone, Debug)]
struct PendingAcpPermission {
    rpc_id: Value,
    options: Vec<Value>,
}

struct AcpSharedState {
    process_state: ClaudeProcessState,
    session_id: Option<String>,
    current_mode_id: Option<String>,
    commands: Vec<AgentSlashCommand>,
    pending_permissions: HashMap<String, PendingAcpPermission>,
    config_options: Vec<Value>,
    /// The whole reply of the turn.
    assistant_text: String,
    /// Names the current message of an agent that does not.
    message_id: Option<String>,
    tool_calls: HashMap<String, Value>,
    auto_accept: bool,
}

/// Live ACP agent session.
pub struct AcpAgentSession {
    provider_id: String,
    flavor: AcpFlavor,
    rpc: Arc<JsonRpcProcess>,
    shared: Arc<Mutex<AcpSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    events_tx: mpsc::UnboundedSender<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    bg_task: Option<tokio::task::JoinHandle<()>>,
    turn_task: Option<tokio::task::JoinHandle<()>>,
    capabilities: AgentCapabilityFlags,
    /// Whether the agent can open its sessions again.
    resumable: bool,
}

impl AcpAgentSession {
    pub async fn start(spec: ProviderLaunchSpec, flavor: AcpFlavor) -> Result<Self, String> {
        let executable = super::manifest::locate_executable(&spec.executable, &spec.env)?;
        let (executable, args) = wrapped_command(&spec.launch_wrap, executable, &spec.args);
        let (rpc, mut incoming_rx) =
            JsonRpcProcess::spawn(&spec.provider_id, &executable, &args, &spec.cwd, &spec.env)?;
        let rpc = Arc::new(rpc);

        let init_result = rpc
            .request("initialize", initialize_params(), INIT_TIMEOUT)
            .await
            .map_err(|e| {
                let stderr = rpc.stderr_tail();
                if stderr.is_empty() {
                    format!("ACP initialize failed for {}: {e}", spec.provider_id)
                } else {
                    format!(
                        "ACP initialize failed for {}: {e}\n{stderr}",
                        spec.provider_id
                    )
                }
            })?;

        let agent_caps = init_result
            .get("agentCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        let supports_load = agent_caps
            .get("loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let supports_resume = agent_caps["sessionCapabilities"]["resume"].is_object();

        let mut mcp_servers = build_acp_mcp_servers(&spec);
        if spec.provider_options.get("supportsMcpServers") == Some(&Value::Bool(false)) {
            mcp_servers.clear();
        }
        if agent_caps.pointer("/mcpCapabilities/http") == Some(&Value::Bool(false)) {
            mcp_servers.retain(|server| server["type"] != "http");
        }
        let mut session_params = json!({
            "cwd": spec.cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        if flavor == AcpFlavor::Antigravity
            && let Some(sys_prompt) = spec.system_prompt.as_deref().filter(|s| !s.is_empty())
            && agent_caps
                .pointer("/_meta/antigravity/systemPrompt/append")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            session_params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": { "append": sys_prompt }
                }
            });
        }

        let open_result = if let Some(resume_id) = spec.resume_session_id.as_deref() {
            if !supports_load && !supports_resume {
                rpc.close().await;
                return Err(format!(
                    "Provider '{}' does not advertise ACP session/load support",
                    spec.provider_id
                ));
            }
            let method = if supports_load {
                "session/load"
            } else {
                "session/resume"
            };
            let mut params = session_params;
            params["sessionId"] = Value::String(resume_id.to_owned());
            match rpc.request(method, params, INIT_TIMEOUT).await {
                Ok(res) => {
                    let mut out = res;
                    if out.get("sessionId").is_none() {
                        out["sessionId"] = Value::String(resume_id.to_owned());
                    }
                    out
                }
                Err(e) => {
                    rpc.close().await;
                    return Err(format!("ACP {method} failed: {e}"));
                }
            }
        } else {
            match rpc
                .request("session/new", session_params, INIT_TIMEOUT)
                .await
            {
                Ok(res) => res,
                Err(e) => {
                    rpc.close().await;
                    return Err(format!("ACP session/new failed: {e}"));
                }
            }
        };

        let session_id = open_result
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| spec.resume_session_id.clone())
            .ok_or_else(|| "ACP session open did not return sessionId".to_owned())?;

        let config_options = open_result
            .get("configOptions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let initial_mode = open_result
            .pointer("/modes/currentModeId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| spec.mode_id.clone())
            .or_else(|| {
                if flavor == AcpFlavor::Antigravity {
                    Some("full-access".to_owned())
                } else {
                    None
                }
            });

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(AcpSharedState {
            process_state: ClaudeProcessState::Ready {
                session_id: Some(session_id.clone()),
            },
            session_id: Some(session_id.clone()),
            current_mode_id: initial_mode.clone(),
            commands: Vec::new(),
            pending_permissions: HashMap::new(),
            config_options,
            assistant_text: String::new(),
            message_id: None,
            tool_calls: HashMap::new(),
            auto_accept: auto_accept(&spec.provider_options),
        }));

        let rpc_bg = rpc.clone();
        let shared_bg = shared.clone();
        let events_tx_bg = events_tx.clone();
        let provider_bg = spec.provider_id.clone();
        // Loading a session replays the conversation the timeline already has.
        let mut queued = VecDeque::new();
        if spec.resume_session_id.is_some() {
            while let Ok(message) = incoming_rx.try_recv() {
                let replayed = matches!(
                    &message,
                    JsonRpcIncoming::Notification { method, params }
                        if method == "session/update" && is_conversation_update(params)
                );
                if !replayed {
                    queued.push_back(message);
                }
            }
        }
        let bg_task = tokio::spawn(async move {
            loop {
                let msg = match queued.pop_front() {
                    Some(message) => message,
                    None => match incoming_rx.recv().await {
                        Some(message) => message,
                        None => break,
                    },
                };
                match msg {
                    JsonRpcIncoming::Notification { method, params } => {
                        if method == "session/update" {
                            handle_session_update(
                                &provider_bg,
                                flavor,
                                &params,
                                &shared_bg,
                                &events_tx_bg,
                            );
                        }
                    }
                    JsonRpcIncoming::ServerRequest { id, method, params } => {
                        if method == "session/request_permission" {
                            handle_permission_request(
                                &provider_bg,
                                flavor,
                                id,
                                params,
                                &rpc_bg,
                                &shared_bg,
                                &events_tx_bg,
                            )
                            .await;
                        } else {
                            let _ = rpc_bg
                                .respond_error(id, -32601, "Unsupported client request")
                                .await;
                        }
                    }
                    JsonRpcIncoming::Exited { exit_code, stderr } => {
                        let mut st = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
                        if !matches!(st.process_state, ClaudeProcessState::Closing) {
                            st.process_state = if exit_code.unwrap_or(0) == 0 && stderr.is_empty() {
                                ClaudeProcessState::Exited {
                                    code: exit_code.or(Some(0)),
                                    signal: None,
                                }
                            } else {
                                ClaudeProcessState::Exited {
                                    code: exit_code,
                                    signal: None,
                                }
                            };
                        }
                        break;
                    }
                }
            }
        });

        let mut session = Self {
            provider_id: spec.provider_id,
            flavor,
            rpc,
            shared,
            events_rx,
            events_tx,
            event_buf: VecDeque::new(),
            bg_task: Some(bg_task),
            turn_task: None,
            capabilities: default_provider_capabilities(),
            resumable: supports_load || supports_resume,
        };

        // Apply initial model / mode / thinking selection when specified.
        if let Some(mode_id) = spec.mode_id.as_deref() {
            let _ = session.set_mode(mode_id).await;
        }
        if let Some(model) = spec.model.as_deref() {
            let _ = session.set_model(Some(model)).await;
        }
        if let Some(thinking) = spec.thinking_option_id.as_deref() {
            let _ = session.set_thinking(Some(thinking)).await;
        }

        Ok(session)
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn process_state(&self) -> ClaudeProcessState {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_state
            .clone()
    }

    pub fn session_id(&self) -> Option<String> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id
            .clone()
    }

    pub fn capabilities(&self) -> AgentCapabilityFlags {
        self.capabilities.clone()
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

    pub async fn send_prompt(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active ACP session",
            actual: "missing session_id".to_owned(),
        })?;
        let turn_id = new_id();
        let (text, images) = extract_prompt_parts(&input);
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(json!({ "type": "text", "text": text }));
        }
        for (mime_type, data) in images {
            content.push(json!({
                "type": "image",
                "mimeType": mime_type,
                "data": data,
            }));
        }
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.process_state = ClaudeProcessState::InTurn {
                session_id: Some(session_id.clone()),
            };
            st.assistant_text.clear();
            st.message_id = None;
        }
        let _ = self
            .events_tx
            .send(turn_started(&self.provider_id, Some(turn_id.clone())));

        let rpc = self.rpc.clone();
        let shared = self.shared.clone();
        let tx = self.events_tx.clone();
        let provider = self.provider_id.clone();
        let flavor = self.flavor;
        let turn_id_bg = turn_id.clone();
        self.turn_task = Some(tokio::spawn(async move {
            let result = rpc
                .request_unbounded(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": content,
                    }),
                )
                .await;

            let (last_assistant, sid) = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let last = st.assistant_text.clone();
                let sid = st.session_id.clone();
                if matches!(st.process_state, ClaudeProcessState::InTurn { .. }) {
                    st.process_state = ClaudeProcessState::Ready {
                        session_id: sid.clone(),
                    };
                }
                (last, sid)
            };
            let _ = sid;

            match result {
                Ok(res) => {
                    let stop_reason = res
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .unwrap_or("end_turn");
                    if stop_reason == "cancelled" {
                        let _ = tx.send(turn_canceled(&provider, Some(turn_id_bg), "interrupted"));
                    } else if flavor == AcpFlavor::Antigravity
                        && stop_reason == "end_turn"
                        && let Some(err_msg) = detect_antigravity_executor_error(&last_assistant)
                    {
                        let _ = tx.send(turn_failed(
                            &provider,
                            Some(turn_id_bg),
                            err_msg,
                            Some("executor_error".to_owned()),
                        ));
                    } else {
                        let _ = tx.send(turn_completed(&provider, Some(turn_id_bg)));
                    }
                }
                Err(err) => {
                    let _ = tx.send(turn_failed(
                        &provider,
                        Some(turn_id_bg),
                        err.message,
                        err.code.map(|c| c.to_string()),
                    ));
                }
            }
        }));

        Ok(turn_id)
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let Some(session_id) = self.session_id() else {
            return Ok(ClaudeInterruptReceipt::default());
        };
        let _ = self
            .rpc
            .notify("session/cancel", json!({ "sessionId": session_id }))
            .await;
        Ok(ClaudeInterruptReceipt::default())
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        let pending = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_permissions
            .remove(request_id)
            .ok_or_else(|| ClaudeError::UnknownPermission {
                id: request_id.to_owned(),
            })?;
        let allow = permission_is_allow(&response);
        let outcome = match select_permission_option(&pending.options, allow) {
            Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
            None => json!({ "outcome": "cancelled" }),
        };
        self.rpc
            .respond(pending.rpc_id, json!({ "outcome": outcome }))
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "respond_permission",
                reason: e.message,
            })
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active ACP session",
            actual: "missing session_id".to_owned(),
        })?;
        if self.flavor == AcpFlavor::Antigravity && mode_id == "full-access" {
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current_mode_id = Some(mode_id.to_owned());
            let _ = self.events_tx.send(mode_changed(
                &self.provider_id,
                Some(mode_id.to_owned()),
                Vec::new(),
            ));
            return Ok(());
        }
        if self.flavor == AcpFlavor::Copilot {
            let current = self
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current_mode_id
                .clone();
            if mode_id == COPILOT_ALLOW_ALL_MODE_ID || mode_id == COPILOT_AUTOPILOT_MODE_ID {
                let _ = self
                    .rpc
                    .request(
                        "session/set_mode",
                        json!({ "sessionId": session_id, "modeId": COPILOT_AGENT_MODE_ID }),
                        CONTROL_TIMEOUT,
                    )
                    .await;
                let _ = self
                    .rpc
                    .request(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": "allow_all", "value": "on" }),
                        CONTROL_TIMEOUT,
                    )
                    .await;
                self.shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .current_mode_id = Some(COPILOT_ALLOW_ALL_MODE_ID.to_owned());
                let _ = self.events_tx.send(mode_changed(
                    &self.provider_id,
                    Some(COPILOT_ALLOW_ALL_MODE_ID.to_owned()),
                    Vec::new(),
                ));
                return Ok(());
            } else if current.as_deref() == Some(COPILOT_ALLOW_ALL_MODE_ID) {
                let _ = self
                    .rpc
                    .request(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": "allow_all", "value": "off" }),
                        CONTROL_TIMEOUT,
                    )
                    .await;
            }
        }
        self.rpc
            .request(
                "session/set_mode",
                json!({ "sessionId": session_id, "modeId": mode_id }),
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "set_mode",
                reason: e.message,
            })?;
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_mode_id = Some(mode_id.to_owned());
        let _ = self.events_tx.send(mode_changed(
            &self.provider_id,
            Some(mode_id.to_owned()),
            Vec::new(),
        ));
        Ok(())
    }

    pub fn apply_options(&mut self, patch: &BTreeMap<String, Value>) {
        if patch.contains_key(AUTO_ACCEPT) {
            let mut state = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            state.auto_accept = auto_accept(patch);
        }
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        let Some(model) = model.filter(|m| !m.is_empty()) else {
            return Ok(());
        };
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active ACP session",
            actual: "missing session_id".to_owned(),
        })?;
        // Prefer session/set_config_option when a model config option exists.
        let model_cfg_id = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.config_options
                .iter()
                .find(|o| o.get("category").and_then(Value::as_str) == Some("model"))
                .and_then(|o| o.get("id").and_then(Value::as_str))
                .map(str::to_owned)
        };
        if let Some(config_id) = model_cfg_id {
            self.rpc
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": config_id,
                        "value": model,
                    }),
                    CONTROL_TIMEOUT,
                )
                .await
                .map_err(|e| ClaudeError::Unsupported {
                    feature: "set_model",
                    reason: e.message,
                })?;
        } else {
            self.rpc
                .request(
                    "session/set_model",
                    json!({
                        "sessionId": session_id,
                        "modelId": model,
                    }),
                    CONTROL_TIMEOUT,
                )
                .await
                .map_err(|e| ClaudeError::Unsupported {
                    feature: "set_model",
                    reason: e.message,
                })?;
        }
        Ok(())
    }

    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        let Some(thinking) = thinking.filter(|t| !t.is_empty()) else {
            return Ok(());
        };
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active ACP session",
            actual: "missing session_id".to_owned(),
        })?;
        let thinking_cfg_id = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.config_options
                .iter()
                .find(|o| {
                    matches!(
                        o.get("category").and_then(Value::as_str),
                        Some("thought_level" | "reasoning_effort")
                    )
                })
                .and_then(|o| o.get("id").and_then(Value::as_str))
                .map(str::to_owned)
        };
        if let Some(config_id) = thinking_cfg_id {
            self.rpc
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": config_id,
                        "value": thinking,
                    }),
                    CONTROL_TIMEOUT,
                )
                .await
                .map_err(|e| ClaudeError::Unsupported {
                    feature: "set_thinking",
                    reason: e.message,
                })?;
        }
        Ok(())
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .commands
            .clone()
    }

    pub fn can_stop_runtime(&self) -> bool {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        self.resumable
            && !matches!(st.process_state, ClaudeProcessState::InTurn { .. })
            && st.pending_permissions.is_empty()
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.process_state = ClaudeProcessState::Closing;
        }
        if let Some(task) = self.turn_task.take() {
            task.abort();
        }
        self.rpc.close().await;
        if let Some(task) = self.bg_task.take() {
            task.abort();
        }
        Ok(())
    }

    pub fn take_usage_observations(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<ObservedUsageWindow>> {
        None
    }
}

/// Discover models and modes from an ACP provider binary.
pub async fn discover_acp_catalog(
    provider_id: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
    flavor: AcpFlavor,
    cwd: Option<&std::path::Path>,
) -> Result<ProviderCatalogData, String> {
    let program = command
        .first()
        .ok_or_else(|| format!("Provider '{provider_id}' has empty command"))?;
    let args = command.get(1..).unwrap_or(&[]);
    let executable = super::manifest::locate_executable(&PathBuf::from(program), env)?;
    let probe_dir = cwd
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);

    let (rpc, mut incoming_rx) =
        JsonRpcProcess::spawn(provider_id, &executable, args, &probe_dir, env)?;
    let drain = tokio::spawn(async move { while incoming_rx.recv().await.is_some() {} });

    let result = async {
        rpc.request("initialize", initialize_params(), CATALOG_TIMEOUT)
            .await
            .map_err(|e| e.message)?;

        let session = rpc
            .request(
                "session/new",
                json!({
                    "cwd": probe_dir.to_string_lossy(),
                    "mcpServers": [],
                }),
                CATALOG_TIMEOUT,
            )
            .await
            .map_err(|e| e.message)?;

        Ok::<Value, String>(session)
    }
    .await;

    rpc.close().await;
    drain.abort();

    let session = result?;
    Ok(parse_acp_catalog(provider_id, flavor, &session))
}

fn parse_acp_catalog(provider_id: &str, flavor: AcpFlavor, session: &Value) -> ProviderCatalogData {
    let config_options = session
        .get("configOptions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let thinking_options: Option<Vec<AgentSelectOption>> = config_options
        .iter()
        .find(|o| {
            matches!(
                o.get("category").and_then(Value::as_str),
                Some("thought_level" | "reasoning_effort")
            )
        })
        .map(|o| parse_select_options(o.get("options")));
    let default_thinking_id = config_options
        .iter()
        .find(|o| {
            matches!(
                o.get("category").and_then(Value::as_str),
                Some("thought_level" | "reasoning_effort")
            )
        })
        .and_then(|o| o.get("currentValue").and_then(Value::as_str))
        .map(str::to_owned);

    let mut models = Vec::new();
    if let Some(available) = session
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
    {
        let current = session
            .pointer("/models/currentModelId")
            .and_then(Value::as_str);
        for m in available {
            let Some(id) = m
                .get("modelId")
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let label = m
                .get("name")
                .or_else(|| m.get("label"))
                .and_then(Value::as_str)
                .unwrap_or(id);
            models.push(AgentModelDefinition {
                provider: provider_id.to_owned(),
                id: id.to_owned(),
                aliases: None,
                is_selectable: None,
                label: label.to_owned(),
                description: m
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                is_default: (current == Some(id)).then_some(true),
                metadata: None,
                context_window_max_tokens: None,
                thinking_options: thinking_options.clone(),
                default_thinking_option_id: default_thinking_id.clone(),
                legacy: None,
            });
        }
    } else if let Some(model_opt) = config_options
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("model"))
    {
        let current = model_opt.get("currentValue").and_then(Value::as_str);
        for opt in parse_select_options(model_opt.get("options")) {
            let is_default = (current == Some(opt.id.as_str())).then_some(true);
            models.push(AgentModelDefinition {
                provider: provider_id.to_owned(),
                id: opt.id,
                aliases: None,
                is_selectable: None,
                label: opt.label,
                description: opt.description,
                is_default,
                metadata: None,
                context_window_max_tokens: None,
                thinking_options: thinking_options.clone(),
                default_thinking_option_id: default_thinking_id.clone(),
                legacy: None,
            });
        }
    }

    let mut modes = Vec::new();
    if let Some(available) = session
        .pointer("/modes/availableModes")
        .and_then(Value::as_array)
    {
        for m in available {
            let Some(id) = m.get("id").and_then(Value::as_str) else {
                continue;
            };
            if flavor == AcpFlavor::Copilot
                && (id == COPILOT_AUTOPILOT_MODE_ID || id == COPILOT_ALLOW_ALL_MODE_ID)
            {
                continue;
            }
            let label = m.get("name").and_then(Value::as_str).unwrap_or(id);
            let description = m
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned);
            modes.push(decorate_mode(flavor, id, label, description));
        }
    } else if let Some(mode_opt) = config_options
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("mode"))
    {
        for opt in parse_select_options(mode_opt.get("options")) {
            if flavor == AcpFlavor::Copilot
                && (opt.id == COPILOT_AUTOPILOT_MODE_ID || opt.id == COPILOT_ALLOW_ALL_MODE_ID)
            {
                continue;
            }
            modes.push(decorate_mode(flavor, &opt.id, &opt.label, opt.description));
        }
    }

    let mut default_mode_id = session
        .pointer("/modes/currentModeId")
        .and_then(Value::as_str)
        .map(str::to_owned);

    match flavor {
        AcpFlavor::Copilot => {
            if modes.is_empty() {
                modes = COPILOT_MODES.iter().map(|m| m.to_agent_mode()).collect();
            } else {
                modes.push(AgentMode {
                    id: COPILOT_ALLOW_ALL_MODE_ID.to_owned(),
                    label: "Allow All".to_owned(),
                    description: Some(
                        "Automatically approves all Copilot tool, path, and URL requests."
                            .to_owned(),
                    ),
                    icon: Some("ShieldOff".to_owned()),
                    color_tier: Some("dangerous".to_owned()),
                    is_unattended: Some(true),
                });
            }
            if default_mode_id.is_none() {
                default_mode_id = Some(COPILOT_AGENT_MODE_ID.to_owned());
            }
        }
        AcpFlavor::Antigravity => {
            if modes.is_empty() {
                modes = ANTIGRAVITY_MODES
                    .iter()
                    .map(|m| m.to_agent_mode())
                    .collect();
            } else if !modes.iter().any(|m| m.id == "full-access") {
                modes.push(AgentMode {
                    id: "full-access".to_owned(),
                    label: "Full access".to_owned(),
                    description: Some("Approve tool requests without asking.".to_owned()),
                    icon: Some("ShieldOff".to_owned()),
                    color_tier: Some("dangerous".to_owned()),
                    is_unattended: Some(true),
                });
            }
            default_mode_id = Some("full-access".to_owned());
        }
        AcpFlavor::Generic => {}
    }

    ProviderCatalogData {
        models,
        modes,
        default_mode_id,
        error: None,
    }
}

fn decorate_mode(
    flavor: AcpFlavor,
    id: &str,
    label: &str,
    description: Option<String>,
) -> AgentMode {
    let manifest = match flavor {
        AcpFlavor::Copilot => COPILOT_MODES.iter().find(|m| m.id == id),
        AcpFlavor::Antigravity => ANTIGRAVITY_MODES.iter().find(|m| m.id == id),
        AcpFlavor::Generic => None,
    };
    AgentMode {
        id: id.to_owned(),
        label: label.to_owned(),
        description: description.or_else(|| manifest.map(|m| m.description.to_owned())),
        icon: manifest.map(|m| m.icon.to_owned()),
        color_tier: manifest.map(|m| m.color_tier.to_owned()),
        is_unattended: manifest.and_then(|m| m.is_unattended.then_some(true)),
    }
}

fn parse_select_options(value: Option<&Value>) -> Vec<AgentSelectOption> {
    let mut out = Vec::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        if let Some(group) = item.get("options").and_then(Value::as_array) {
            for sub in group {
                if let Some(id) = sub.get("value").and_then(Value::as_str) {
                    out.push(AgentSelectOption {
                        id: id.to_owned(),
                        label: sub
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(id)
                            .to_owned(),
                        description: sub
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        is_default: None,
                        metadata: None,
                    });
                }
            }
        } else if let Some(id) = item.get("value").and_then(Value::as_str) {
            out.push(AgentSelectOption {
                id: id.to_owned(),
                label: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_owned(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                is_default: None,
                metadata: None,
            });
        }
    }
    out
}

/// Upstream `normalizeMcpServers`: ACP lists maps as `{name, value}` pairs, and a stdio server
/// has no `type`.
fn build_acp_mcp_servers(spec: &ProviderLaunchSpec) -> Vec<Value> {
    let pairs = |map: &Value| -> Vec<Value> {
        map.as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect()
    };
    spec.mcp_servers
        .iter()
        .map(|(name, config)| {
            if config["type"] == "stdio" {
                return json!({
                    "name": name,
                    "command": config["command"],
                    "args": config.get("args").cloned().unwrap_or_else(|| json!([])),
                    "env": pairs(&config["env"]),
                });
            }
            json!({
                "type": config["type"],
                "name": name,
                "url": config["url"],
                "headers": pairs(&config["headers"]),
            })
        })
        .collect()
}

fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
        },
        "clientInfo": {
            "name": "paseo",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

fn tool_item(flavor: AcpFlavor, update: &Value) -> Option<AgentTimelineItem> {
    let call_id = update["toolCallId"].as_str().unwrap_or("tool");
    if flavor == AcpFlavor::Antigravity && is_relayed_subagent_tool_call(call_id) {
        return None;
    }
    let name = update
        .get("title")
        .or_else(|| update.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let status = match update["status"].as_str() {
        Some("completed") => ToolCallStatus::Completed,
        Some("failed") => ToolCallStatus::Failed,
        Some("canceled" | "cancelled") => ToolCallStatus::Canceled,
        _ => ToolCallStatus::Running,
    };
    let input = update.get("rawInput").cloned().unwrap_or_else(|| json!({}));
    let output = update.get("rawOutput").and_then(|value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    });
    let detail = map_tool_detail(name, &input, output.as_deref());
    let error = output.filter(|_| status == ToolCallStatus::Failed);
    Some(tool_call_item(
        call_id.to_owned(),
        name.to_owned(),
        status,
        detail,
        error,
    ))
}

fn plan_item(update: &Value) -> AgentTimelineItem {
    let items = update["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let status = entry["status"].as_str().unwrap_or("pending");
            let text = entry["content"].as_str().unwrap_or("").to_owned();
            todo_item(text, status, None)
        })
        .collect();
    AgentTimelineItem::Todo { items }
}

/// Whether an update belongs to the conversation that `session/load` replays.
fn is_conversation_update(params: &Value) -> bool {
    matches!(
        params["update"]["sessionUpdate"].as_str(),
        Some(
            "user_message_chunk"
                | "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "plan"
        )
    )
}

fn handle_session_update(
    provider: &str,
    flavor: AcpFlavor,
    params: &Value,
    shared: &Arc<Mutex<AcpSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    let Some(update) = params.get("update") else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(
        kind,
        "user_message_chunk" | "agent_thought_chunk" | "tool_call" | "plan"
    ) {
        shared.lock().unwrap_or_else(|e| e.into_inner()).message_id = None;
    }
    match kind {
        "agent_message_chunk" => {
            let chunk = update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            if chunk.is_empty() {
                return;
            }
            let message_id = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.assistant_text.push_str(chunk);
                match update["messageId"].as_str().filter(|id| !id.is_empty()) {
                    Some(id) => {
                        st.message_id = None;
                        id.to_owned()
                    }
                    None => st.message_id.get_or_insert_with(new_id).clone(),
                }
            };
            let item = assistant_chunk(chunk.to_owned(), Some(message_id));
            let _ = tx.send(timeline_event(provider, item));
        }
        "agent_thought_chunk" => {
            let chunk = update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            if chunk.is_empty() {
                return;
            }
            let _ = tx.send(timeline_event(provider, reasoning_item(chunk.to_owned())));
        }
        "tool_call" | "tool_call_update" => {
            let id = update["toolCallId"].as_str().unwrap_or("tool");
            // Updates carry only the fields that changed.
            let call = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let call = st
                    .tool_calls
                    .entry(id.to_owned())
                    .or_insert_with(|| json!({}));
                if kind == "tool_call" {
                    *call = json!({});
                }
                merge_update(call, update);
                call.clone()
            };
            if let Some(item) = tool_item(flavor, &call) {
                let _ = tx.send(timeline_event(provider, item));
            }
        }
        "plan" => {
            let _ = tx.send(timeline_event(provider, plan_item(update)));
        }
        "available_commands_update" => {
            let cmds = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let parsed: Vec<AgentSlashCommand> = cmds
                .iter()
                .filter_map(|c| {
                    let name = c.get("name").and_then(Value::as_str)?;
                    let kind = if flavor == AcpFlavor::Antigravity
                        && !ANTIGRAVITY_BUILTIN_COMMANDS.contains(&name)
                    {
                        SlashCommandKind::Skill
                    } else {
                        SlashCommandKind::Command
                    };
                    Some(AgentSlashCommand {
                        name: name.to_owned(),
                        description: c
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        argument_hint: c
                            .pointer("/input/hint")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        kind: Some(kind),
                    })
                })
                .collect();
            shared.lock().unwrap_or_else(|e| e.into_inner()).commands = parsed;
        }
        "current_mode_update" => {
            if let Some(mode_id) = update.get("currentModeId").and_then(Value::as_str) {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .current_mode_id = Some(mode_id.to_owned());
                let _ = tx.send(mode_changed(provider, Some(mode_id.to_owned()), Vec::new()));
            }
        }
        "config_option_update" => {
            if let Some(opts) = update.get("configOptions").and_then(Value::as_array) {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .config_options = opts.clone();
            }
        }
        _ => {}
    }
}

async fn handle_permission_request(
    provider: &str,
    flavor: AcpFlavor,
    rpc_id: Value,
    params: Value,
    rpc: &Arc<JsonRpcProcess>,
    shared: &Arc<Mutex<AcpSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let accept = {
        let state = shared.lock().unwrap_or_else(|e| e.into_inner());
        let full = flavor == AcpFlavor::Antigravity
            && state.current_mode_id.as_deref() == Some("full-access");
        full || (state.auto_accept && !is_choice(&options))
    };
    if accept {
        let outcome = match select_permission_option(&options, true) {
            Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
            None => json!({ "outcome": "cancelled" }),
        };
        let _ = rpc.respond(rpc_id, json!({ "outcome": outcome })).await;
        return;
    }

    let request_id = new_id();
    let tool_call = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let name = tool_call
        .get("title")
        .or_else(|| tool_call.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("Tool")
        .to_owned();
    let description = tool_call
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let input = tool_call.get("rawInput").cloned().unwrap_or(Value::Null);

    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending_permissions
        .insert(request_id.clone(), PendingAcpPermission { rpc_id, options });

    let _ = tx.send(permission_event(
        provider,
        request_id,
        name,
        PermissionRequestKind::Tool,
        description,
        input,
    ));
}

/// Whether the user picks one of several things to allow, which nothing can do for them.
fn is_choice(options: &[Value]) -> bool {
    let mut kinds = HashSet::new();
    options
        .iter()
        .filter_map(|option| option["kind"].as_str())
        .any(|kind| kind.starts_with("allow") && !kinds.insert(kind))
}

fn select_permission_option(options: &[Value], allow: bool) -> Option<String> {
    let preferred: &[&str] = if allow {
        &["allow_once", "allow_always"]
    } else {
        &["reject_once", "reject_always"]
    };
    for kind in preferred {
        if let Some(opt) = options
            .iter()
            .find(|o| o.get("kind").and_then(Value::as_str) == Some(*kind))
            && let Some(id) = opt.get("optionId").and_then(Value::as_str)
        {
            return Some(id.to_owned());
        }
    }
    if allow {
        options
            .first()
            .and_then(|o| o.get("optionId").and_then(Value::as_str))
            .map(str::to_owned)
    } else {
        None
    }
}

fn is_relayed_subagent_tool_call(id: &str) -> bool {
    let Some((prefix, _)) = id.split_once(':') else {
        return false;
    };
    prefix.len() == 36 && prefix.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn detect_antigravity_executor_error(text: &str) -> Option<String> {
    let trimmed = text.trim_end_matches('\n');
    if let Some(idx) = text.rfind("\n⚠ ") {
        let rest = &text[idx + "\n⚠ ".len()..];
        let line = rest.lines().next().unwrap_or("").trim();
        if line.starts_with("agent executor error:")
            || line.starts_with("failed to construct executor:")
        {
            return Some(line.to_owned());
        }
    }
    let candidate = trimmed
        .strip_prefix("⚠\u{fe0f}")
        .or_else(|| trimmed.strip_prefix('⚠'))
        .unwrap_or(trimmed)
        .trim();
    if candidate.starts_with("agent executor error:")
        || candidate.starts_with("failed to construct executor:")
    {
        return Some(candidate.lines().next().unwrap_or(candidate).to_owned());
    }
    None
}
