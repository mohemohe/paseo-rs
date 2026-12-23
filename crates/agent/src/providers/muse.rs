//! Muse Code (`muse serve`) Muse Session Protocol (MSP) JSON-RPC 2.0 backend.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentModelDefinition, AgentPermissionResponse, AgentSelectOption,
    AgentSlashCommand, AgentStreamEvent, AgentTimelineItem, PermissionRequestKind, ToolCallStatus,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::session::ClaudeProcessState;
use crate::translator::ObservedUsageWindow;

use super::common::{
    compaction_item, default_provider_capabilities, drain_into_buffer, extract_prompt_parts,
    map_tool_detail, mode_changed, new_id, permission_event, permission_is_allow,
    permission_updated_input, reasoning_item, timeline_event, todo_item, tool_call_item,
    turn_canceled, turn_completed, turn_failed, turn_started,
};
use super::manifest::MUSE_MODES;
use super::session::{ProviderCatalogData, ProviderLaunchSpec, wrapped_command};
use super::stdio_rpc::{JsonRpcIncoming, JsonRpcProcess};
use super::stream::{StreamedText, assistant_chunk};

const INIT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const MUSE_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Clone, Debug)]
struct PendingMuseRequest {
    rpc_id: Value,
    method: String,
    choices: Vec<Value>,
}

struct MuseSharedState {
    process_state: ClaudeProcessState,
    session_id: Option<String>,
    active_turn_id: Option<String>,
    model: Option<String>,
    thinking_option_id: Option<String>,
    mode_id: String,
    items: HashMap<String, Value>,
    texts: StreamedText,
    pending_requests: HashMap<String, PendingMuseRequest>,
    system_prompt_pending: bool,
    system_prompt: Option<String>,
}

/// Live Muse Code MSP agent session.
pub struct MuseAgentSession {
    provider_id: String,
    rpc: Arc<JsonRpcProcess>,
    shared: Arc<Mutex<MuseSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    events_tx: mpsc::UnboundedSender<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    bg_task: Option<tokio::task::JoinHandle<()>>,
    capabilities: AgentCapabilityFlags,
}

impl MuseAgentSession {
    pub async fn start(spec: ProviderLaunchSpec) -> Result<Self, String> {
        let executable = super::manifest::locate_executable(&spec.executable, &spec.env)?;
        let mut args = spec.args.clone();
        if !args.iter().any(|a| a == "serve") {
            args.push("serve".to_owned());
        }
        let (executable, args) = wrapped_command(&spec.launch_wrap, executable, &args);
        let (rpc, mut incoming_rx) =
            JsonRpcProcess::spawn(&spec.provider_id, &executable, &args, &spec.cwd, &spec.env)?;
        let rpc = Arc::new(rpc);

        initialize_muse(&rpc).await.map_err(|e| {
            let stderr = rpc.stderr_tail();
            if stderr.is_empty() {
                format!("Muse initialize failed: {e}")
            } else {
                format!("Muse initialize failed: {e}\n{stderr}")
            }
        })?;

        let mode_id = spec
            .mode_id
            .clone()
            .unwrap_or_else(|| "onRequest".to_owned());
        let response = if let Some(resume_id) = spec.resume_session_id.as_deref() {
            rpc.request(
                "session/resume",
                json!({
                    "commandId": command_id(),
                    "sessionId": resume_id,
                    "config": { "mcpServers": {} },
                }),
                INIT_TIMEOUT,
            )
            .await
            .map_err(|e| format!("Muse session/resume failed: {e}"))?
        } else {
            let mut params = json!({
                "commandId": command_id(),
                "workspaceRoot": spec.cwd.to_string_lossy(),
                "approvalMode": mode_id,
                "config": { "mcpServers": {} },
            });
            if let Some(model) = &spec.model {
                params["modelId"] = Value::String(model.clone());
            }
            rpc.request("session/start", params, INIT_TIMEOUT)
                .await
                .map_err(|e| format!("Muse session/start failed: {e}"))?
        };

        let session_id = response
            .pointer("/session/sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| spec.resume_session_id.clone())
            .ok_or_else(|| "Muse session response missing session.sessionId".to_owned())?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(MuseSharedState {
            process_state: ClaudeProcessState::Ready {
                session_id: Some(session_id.clone()),
            },
            session_id: Some(session_id),
            active_turn_id: None,
            model: spec.model.clone(),
            thinking_option_id: spec.thinking_option_id.clone(),
            mode_id,
            items: HashMap::new(),
            texts: StreamedText::default(),
            pending_requests: HashMap::new(),
            system_prompt_pending: spec.resume_session_id.is_none()
                && spec.system_prompt.as_deref().is_some_and(|s| !s.is_empty()),
            system_prompt: spec.system_prompt.clone(),
        }));

        let rpc_bg = rpc.clone();
        let shared_bg = shared.clone();
        let tx_bg = events_tx.clone();
        let provider_bg = spec.provider_id.clone();
        let bg_task = tokio::spawn(async move {
            while let Some(msg) = incoming_rx.recv().await {
                match msg {
                    JsonRpcIncoming::Notification { method, params } => {
                        handle_muse_notification(
                            &provider_bg,
                            &method,
                            &params,
                            &shared_bg,
                            &tx_bg,
                        );
                    }
                    JsonRpcIncoming::ServerRequest { id, method, params } => {
                        if method == "approval/request" || method == "userInput/request" {
                            handle_muse_request(
                                &provider_bg,
                                id,
                                method,
                                params,
                                &shared_bg,
                                &tx_bg,
                            );
                        } else {
                            let _ = rpc_bg
                                .respond_error(id, -32601, "Unsupported server request")
                                .await;
                        }
                    }
                    JsonRpcIncoming::Exited { exit_code, .. } => {
                        let mut st = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
                        if !matches!(st.process_state, ClaudeProcessState::Closing) {
                            st.process_state = ClaudeProcessState::Exited {
                                code: exit_code,
                                signal: None,
                            };
                        }
                        break;
                    }
                }
            }
        });

        Ok(Self {
            provider_id: spec.provider_id,
            rpc,
            shared,
            events_rx,
            events_tx,
            event_buf: VecDeque::new(),
            bg_task: Some(bg_task),
            capabilities: default_provider_capabilities(),
        })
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
        let (session_id, thinking, sys_prompt) = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let sid = st
                .session_id
                .clone()
                .ok_or_else(|| ClaudeError::InvalidState {
                    expected: "active Muse session",
                    actual: "missing session_id".to_owned(),
                })?;
            let sys = if st.system_prompt_pending {
                st.system_prompt_pending = false;
                st.system_prompt.clone()
            } else {
                None
            };
            (sid, st.thinking_option_id.clone(), sys)
        };
        let (text, images) = extract_prompt_parts(&input);
        let mut turn_input = Vec::new();
        if let Some(sys) = sys_prompt.filter(|s| !s.is_empty()) {
            turn_input.push(json!({
                "type": "text",
                "text": format!("<system_instructions>\n{sys}\n</system_instructions>"),
            }));
        }
        if !text.is_empty() {
            turn_input.push(json!({ "type": "text", "text": text }));
        }
        for (media_type, data) in images {
            turn_input.push(json!({
                "type": "image",
                "base64Data": data,
                "mediaType": media_type,
            }));
        }
        let mut params = json!({
            "commandId": command_id(),
            "sessionId": session_id,
            "input": turn_input,
            "displayText": text,
            "ifBusy": "queue",
        });
        if let Some(effort) = thinking.filter(|e| !e.is_empty()) {
            params["reasoningEffort"] = Value::String(effort);
        }
        let res = self
            .rpc
            .request("turn/start", params, CONTROL_TIMEOUT)
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "turn/start",
                reason: e.message,
            })?;
        let turn_id = res
            .get("turnId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(new_id);
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = Some(turn_id.clone());
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
        }
        Ok(turn_id)
    }

    pub async fn steer(&mut self, text: String) -> Result<(), ClaudeError> {
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active Muse session",
            actual: "missing session_id".to_owned(),
        })?;
        self.rpc
            .request(
                "turn/start",
                json!({
                    "commandId": command_id(),
                    "sessionId": session_id,
                    "input": [{ "type": "text", "text": text }],
                    "displayText": text,
                    "ifBusy": "steer",
                }),
                CONTROL_TIMEOUT,
            )
            .await
            .map(|_| ())
            .map_err(|e| ClaudeError::Unsupported {
                feature: "steer",
                reason: e.message,
            })
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let (session_id, turn_id) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (st.session_id.clone(), st.active_turn_id.clone())
        };
        let (Some(session_id), Some(turn_id)) = (session_id, turn_id) else {
            return Ok(ClaudeInterruptReceipt::default());
        };
        let _ = self
            .rpc
            .request(
                "turn/interrupt",
                json!({
                    "commandId": command_id(),
                    "sessionId": session_id,
                    "turnId": turn_id,
                }),
                CONTROL_TIMEOUT,
            )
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
            .pending_requests
            .remove(request_id)
            .ok_or_else(|| ClaudeError::UnknownPermission {
                id: request_id.to_owned(),
            })?;
        let reply = if pending.method == "userInput/request" {
            let answers = permission_updated_input(&response)
                .and_then(|m| m.get("answers"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            json!({ "answers": answers })
        } else {
            let allow = permission_is_allow(&response);
            let choice_id = pending
                .choices
                .iter()
                .find(|c| {
                    let decision = c
                        .get("decision")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if allow {
                        decision.contains("allow") || decision.contains("accept")
                    } else {
                        decision.contains("deny") || decision.contains("reject")
                    }
                })
                .and_then(|c| c.get("choiceId").and_then(Value::as_str))
                .map(str::to_owned);
            match choice_id {
                Some(id) => json!({ "choiceId": id }),
                None => json!({}),
            }
        };
        self.rpc
            .respond(pending.rpc_id, reply)
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "respond_permission",
                reason: e.message,
            })
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active Muse session",
            actual: "missing session_id".to_owned(),
        })?;
        self.rpc
            .request(
                "session/setApprovalMode",
                json!({
                    "commandId": command_id(),
                    "sessionId": session_id,
                    "approvalMode": mode_id,
                }),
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
            .mode_id = mode_id.to_owned();
        let _ = self.events_tx.send(mode_changed(
            &self.provider_id,
            Some(mode_id.to_owned()),
            Vec::new(),
        ));
        Ok(())
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        let Some(model) = model.filter(|m| !m.is_empty()) else {
            return Ok(());
        };
        let session_id = self.session_id().ok_or_else(|| ClaudeError::InvalidState {
            expected: "active Muse session",
            actual: "missing session_id".to_owned(),
        })?;
        self.rpc
            .request(
                "session/setModel",
                json!({
                    "commandId": command_id(),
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
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).model = Some(model.to_owned());
        Ok(())
    }

    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .thinking_option_id = thinking.map(str::to_owned);
        Ok(())
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        Vec::new()
    }

    pub fn can_stop_runtime(&self) -> bool {
        !matches!(self.process_state(), ClaudeProcessState::InTurn { .. })
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_state = ClaudeProcessState::Closing;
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

/// Discover models and modes from `muse serve`.
pub async fn discover_muse_catalog(
    provider_id: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
) -> Result<ProviderCatalogData, String> {
    let program = command
        .first()
        .ok_or_else(|| format!("Provider '{provider_id}' has empty command"))?;
    let mut args = command.get(1..).unwrap_or(&[]).to_vec();
    if !args.iter().any(|a| a == "serve") {
        args.push("serve".to_owned());
    }
    let executable = super::manifest::locate_executable(&PathBuf::from(program), env)?;
    let cwd = std::env::temp_dir();

    let (rpc, mut incoming_rx) = JsonRpcProcess::spawn(provider_id, &executable, &args, &cwd, env)?;
    let drain = tokio::spawn(async move { while incoming_rx.recv().await.is_some() {} });

    let result = async {
        initialize_muse(&rpc).await?;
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

    rpc.close().await;
    drain.abort();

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

fn handle_muse_notification(
    provider: &str,
    method: &str,
    params: &Value,
    shared: &Arc<Mutex<MuseSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    match method {
        "turn/started" => {
            let turn_id = params
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.active_turn_id.clone_from(&turn_id);
                st.process_state = ClaudeProcessState::InTurn {
                    session_id: st.session_id.clone(),
                };
            }
            let _ = tx.send(turn_started(provider, turn_id));
        }
        "turn/completed" | "turn/failed" | "turn/cancelled" => {
            let turn_id = params
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.active_turn_id = None;
                st.process_state = ClaudeProcessState::Ready {
                    session_id: st.session_id.clone(),
                };
            }
            match method {
                "turn/failed" => {
                    let error = params
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Muse turn failed")
                        .to_owned();
                    let _ = tx.send(turn_failed(provider, turn_id, error, None));
                }
                "turn/cancelled" => {
                    let _ = tx.send(turn_canceled(provider, turn_id, "interrupted"));
                }
                _ => {
                    let _ = tx.send(turn_completed(provider, turn_id));
                }
            }
        }
        "item/updated" => {
            let item = params.get("item").unwrap_or(params);
            let Some(item_id) = item.get("itemId").and_then(Value::as_str) else {
                return;
            };
            if item.get("kind").and_then(Value::as_str) == Some("reminderChild") {
                return;
            }
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .items
                .insert(item_id.to_owned(), item.clone());
            send_muse_item(provider, item, shared, tx);
        }
        "item/delta" => {
            let Some(item_id) = params.get("itemId").and_then(Value::as_str) else {
                return;
            };
            let field = params
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("text");
            let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
            if delta.is_empty() {
                return;
            }
            let updated = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let Some(item) = st.items.get_mut(item_id) else {
                    return;
                };
                if field == "text" {
                    let next = format!(
                        "{}{delta}",
                        item.get("text").and_then(Value::as_str).unwrap_or("")
                    );
                    item["text"] = Value::String(next);
                } else if field == "output" {
                    let next = format!(
                        "{}{delta}",
                        item.get("visibleOutput")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    );
                    item["visibleOutput"] = Value::String(next);
                } else if let Some(idx_str) = field.strip_prefix("summary.")
                    && let Ok(idx) = idx_str.parse::<usize>()
                {
                    let arr = item
                        .as_object_mut()
                        .unwrap()
                        .entry("summary")
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(vec) = arr.as_array_mut() {
                        while vec.len() <= idx {
                            vec.push(Value::String(String::new()));
                        }
                        let next = format!("{}{delta}", vec[idx].as_str().unwrap_or(""));
                        vec[idx] = Value::String(next);
                    }
                }
                item.clone()
            };
            send_muse_item(provider, &updated, shared, tx);
        }
        "todo/updated" => {
            if let Some(items) = params.get("items").and_then(Value::as_array) {
                let mapped = items
                    .iter()
                    .map(|i| {
                        let status = i.get("status").and_then(Value::as_str).unwrap_or("pending");
                        let text = i
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let active_form = i
                            .get("activeForm")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        todo_item(text, status, active_form)
                    })
                    .collect();
                let _ = tx.send(timeline_event(
                    provider,
                    AgentTimelineItem::Todo { items: mapped },
                ));
            }
        }
        _ => {}
    }
}

/// Muse reports whole items, and the timeline takes only the text that is new.
fn send_muse_item(
    provider: &str,
    item: &Value,
    shared: &Mutex<MuseSharedState>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    let Some(mut mapped) = map_muse_item(item) else {
        return;
    };
    if let AgentTimelineItem::AssistantMessage { text, .. }
    | AgentTimelineItem::Reasoning { text } = &mut mapped
    {
        let id = item["itemId"].as_str().unwrap_or_default();
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        *text = st.texts.advance(id, text).unwrap_or_default();
        if text.is_empty() {
            return;
        }
    }
    let _ = tx.send(timeline_event(provider, mapped));
}

fn map_muse_item(item: &Value) -> Option<AgentTimelineItem> {
    let id = item
        .get("itemId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let kind = item.get("kind").and_then(Value::as_str)?;
    match kind {
        "agentMessage" => {
            let text = item["text"].as_str().unwrap_or_default();
            Some(assistant_chunk(text.to_owned(), id))
        }
        "reasoning" => {
            let text = item
                .get("summary")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            Some(reasoning_item(text))
        }
        "compaction" => Some(compaction_item(
            item.get("status").and_then(Value::as_str) == Some("inProgress"),
            item.get("tokensBefore").and_then(Value::as_f64),
        )),
        "toolCall" | "workflow" | "subagent" => {
            let name = item
                .get("tool")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(kind)
                .to_owned();
            let call_id = item
                .get("callId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(id)
                .unwrap_or_else(new_id);
            let status = match item.get("status").and_then(Value::as_str) {
                Some("inProgress") => ToolCallStatus::Running,
                Some("cancelled") => ToolCallStatus::Canceled,
                Some("completed") => ToolCallStatus::Completed,
                _ => ToolCallStatus::Failed,
            };
            let args: Value = item
                .get("args")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            let output = item
                .get("visibleOutput")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let detail = map_tool_detail(&name, &args, output);
            let error = item
                .get("failureReason")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(tool_call_item(call_id, name, status, detail, error))
        }
        _ => None,
    }
}

fn handle_muse_request(
    provider: &str,
    rpc_id: Value,
    method: String,
    params: Value,
    shared: &Arc<Mutex<MuseSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    let request_id = new_id();
    let choices = params
        .get("availableChoices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let name = params
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("Tool")
        .to_owned();
    let description = params
        .pointer("/subject/command")
        .or_else(|| params.pointer("/subject/path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let kind = if method == "userInput/request" {
        PermissionRequestKind::Question
    } else {
        PermissionRequestKind::Tool
    };

    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending_requests
        .insert(
            request_id.clone(),
            PendingMuseRequest {
                rpc_id,
                method,
                choices,
            },
        );

    let _ = tx.send(permission_event(
        provider,
        request_id,
        name,
        kind,
        description,
        params,
    ));
}
