//! Oh My Pi (`omp --mode rpc`) JSONL RPC backend.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentModelDefinition, AgentPermissionResponse, AgentSelectOption,
    AgentSlashCommand, AgentStreamEvent, PermissionRequestKind, SlashCommandKind,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::ProviderImageStore;
use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::session::ClaudeProcessState;
use crate::translator::ObservedUsageWindow;

use super::common::{
    STOP_PROBE_TIMEOUT, default_provider_capabilities, drain_into_buffer, extract_prompt_parts,
    new_id, permission_event, permission_is_allow, permission_updated_input, timeline_event,
    turn_canceled, turn_started,
};
use super::extension_file::ExtensionFile;
use super::live_turn::{StopSender, Stopped, end_stopped, end_turn, now_ms, report_stats};
use super::manifest::OMP_MODES;
use super::session::{ProviderCatalogData, ProviderLaunchSpec, wrapped_command};
use super::stdio_rpc::{JsonlRpcIncoming, JsonlRpcProcess};
use super::stream::ReplyStream;
use super::turn_metrics::TurnMeter;

mod host_tools;

use host_tools::HostTools;

const READY_TIMEOUT: Duration = Duration::from_secs(20);
const RPC_TIMEOUT: Duration = Duration::from_secs(60);

struct OmpSharedState {
    process_state: ClaudeProcessState,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<String>,
    thinking_option_id: Option<String>,
    commands: Vec<AgentSlashCommand>,
    pending_ui: HashMap<String, String>,
    replies: ReplyStream,
    meter: TurnMeter,
    /// The last reply, for an end that does not repeat it.
    last_reply: Value,
    active_turn_id: Option<String>,
}

/// Live Oh My Pi RPC agent session.
pub struct OmpAgentSession {
    provider_id: String,
    rpc: Arc<JsonlRpcProcess>,
    shared: Arc<Mutex<OmpSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    bg_task: Option<tokio::task::JoinHandle<()>>,
    stops: StopSender,
    capabilities: AgentCapabilityFlags,
    host_tools: Option<Arc<HostTools>>,
    /// OMP can read it again when it reloads its extensions.
    _extension: Option<ExtensionFile>,
}

impl OmpAgentSession {
    pub async fn start(spec: ProviderLaunchSpec) -> Result<Self, String> {
        let executable = super::manifest::locate_executable(&spec.executable, &spec.env)?;
        let mut args = spec.args.clone();
        if !has_mode_flag(&args) {
            args.push("--mode".to_owned());
            args.push("rpc".to_owned());
        }
        if let Some(model) = spec.model.as_deref().filter(|m| !m.is_empty()) {
            args.push("--model".to_owned());
            args.push(model.to_owned());
        }
        if let Some(thinking) = spec.thinking_option_id.as_deref().filter(|t| !t.is_empty()) {
            args.push("--thinking".to_owned());
            args.push(thinking.to_owned());
        }
        let resume_file = spec
            .native_handle
            .as_ref()
            .and_then(|h| h.as_str().or_else(|| h["sessionFile"].as_str()))
            .map(str::to_owned)
            .or_else(|| spec.resume_session_id.clone());
        if let Some(session) = resume_file.as_deref().filter(|s| !s.is_empty()) {
            args.push("--session".to_owned());
            args.push(session.to_owned());
        }

        let prompt = spec.system_prompt.as_deref().map(str::trim);
        let extension = prompt
            .filter(|prompt| !prompt.is_empty())
            .map(prompt_extension)
            .transpose()?;
        if let Some(file) = &extension {
            args.extend(["--extension".to_owned(), file.path()]);
        }

        let (executable, args) = wrapped_command(&spec.launch_wrap, executable, &args);
        let (rpc, mut incoming_rx) =
            JsonlRpcProcess::spawn(&spec.provider_id, &executable, &args, &spec.cwd, &spec.env)?;
        let rpc = Arc::new(rpc);

        wait_ready_and_negotiate(&rpc, &mut incoming_rx).await?;

        let host_tools = if spec.mcp_servers.is_empty() {
            None
        } else {
            let host = Arc::new(HostTools::connect(&spec).await);
            let command = json!({"type": "set_host_tools", "tools": host.definitions()});
            if let Err(error) = rpc.request(command, RPC_TIMEOUT).await {
                host.close().await;
                return Err(format!("OMP did not accept Paseo's tools: {error}"));
            }
            Some(host)
        };

        let state_res = rpc
            .request(json!({ "type": "get_state" }), RPC_TIMEOUT)
            .await
            .map_err(|e| format!("OMP get_state failed: {e}"))?;
        let session_id = state_res
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| spec.resume_session_id.clone())
            .unwrap_or_else(new_id);
        let session_file = state_res
            .get("sessionFile")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let commands = match rpc
            .request(
                json!({ "type": "get_available_commands" }),
                Duration::from_secs(10),
            )
            .await
        {
            Ok(data) => parse_omp_commands(&data),
            Err(_) => Vec::new(),
        };

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(OmpSharedState {
            process_state: ClaudeProcessState::Ready {
                session_id: Some(session_id.clone()),
            },
            session_id: Some(session_id),
            session_file,
            model: spec.model.clone(),
            thinking_option_id: spec.thinking_option_id.clone(),
            commands,
            pending_ui: HashMap::new(),
            replies: ReplyStream::new(
                host_tools
                    .as_ref()
                    .map(|host| host.identities())
                    .unwrap_or_default(),
            ),
            meter: TurnMeter::new(true),
            last_reply: Value::Null,
            active_turn_id: None,
        }));

        let shared_bg = shared.clone();
        let tx_bg = events_tx.clone();
        let provider_bg = spec.provider_id.clone();
        let (host_bg, rpc_bg) = (host_tools.clone(), rpc.clone());
        let rpc_stats = Arc::downgrade(&rpc);
        let (stops, mut stops_rx): (StopSender, _) = mpsc::unbounded_channel();
        let bg_task = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    Some(msg) = incoming_rx.recv() => msg,
                    Some((turn_id, done)) = stops_rx.recv() => {
                        let mut st = lock(&shared_bg);
                        if st.active_turn_id.as_ref() == Some(&turn_id) {
                            st.active_turn_id = None;
                            st.process_state = ClaudeProcessState::Ready {
                                session_id: st.session_id.clone(),
                            };
                            let turn_id = Some(turn_id);
                            let _ = tx_bg.send(turn_canceled(&provider_bg, turn_id, "interrupted"));
                        }
                        let _ = done.send(());
                        continue;
                    }
                    else => break,
                };
                match msg {
                    JsonlRpcIncoming::Event(ev) => {
                        if let Some(host) = &host_bg
                            && host.handle(&ev, &rpc_bg)
                        {
                            continue;
                        }
                        if let Some(ended) = handle_omp_event(&provider_bg, &ev, &shared_bg, &tx_bg)
                        {
                            let last_reply = lock(&shared_bg).meter.last_reply();
                            report_stats(&provider_bg, ended, last_reply, &rpc_stats, &tx_bg);
                        }
                    }
                    JsonlRpcIncoming::Exited { exit_code, .. } => {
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
            event_buf: VecDeque::new(),
            bg_task: Some(bg_task),
            stops,
            capabilities: default_provider_capabilities(),
            host_tools,
            _extension: extension,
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

    pub fn native_handle(&self) -> Option<Value> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.session_file.clone().map(Value::String)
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
        let (text, images) = extract_prompt_parts(&input);
        let mut cmd = json!({
            "type": "prompt",
            "message": text,
        });
        if !images.is_empty() {
            cmd["images"] = Value::Array(
                images
                    .into_iter()
                    .map(|(mime_type, data)| {
                        json!({
                            "type": "image",
                            "mimeType": mime_type,
                            "data": data,
                        })
                    })
                    .collect(),
            );
        }
        let turn_id = new_id();
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = Some(turn_id.clone());
            st.replies.reset();
            st.meter.begin(now_ms());
            st.last_reply = Value::Null;
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
        }
        self.rpc
            .request(cmd, RPC_TIMEOUT)
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "prompt",
                reason: e.message,
            })?;
        Ok(turn_id)
    }

    pub async fn steer(&mut self, text: String) -> Result<(), ClaudeError> {
        self.rpc
            .request(json!({ "type": "steer", "message": text }), RPC_TIMEOUT)
            .await
            .map(|_| ())
            .map_err(|e| ClaudeError::Unsupported {
                feature: "steer",
                reason: e.message,
            })
    }

    pub fn set_image_store(&mut self, store: ProviderImageStore) {
        lock(&self.shared).replies.images = Some(store);
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let turn_id = lock(&self.shared).active_turn_id.clone();
        let aborted = self
            .rpc
            .request(json!({ "type": "abort" }), Duration::from_secs(10))
            .await;
        if aborted.is_ok()
            && let Some(turn_id) = turn_id
        {
            end_stopped(&self.stops, turn_id).await;
        }
        Ok(ClaudeInterruptReceipt::default())
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        let ui_id = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_ui
            .remove(request_id)
            .ok_or_else(|| ClaudeError::UnknownPermission {
                id: request_id.to_owned(),
            })?;
        let allow = permission_is_allow(&response);
        let frame = if allow {
            if let Some(val) = permission_updated_input(&response)
                .and_then(|m| m.get("value"))
                .and_then(Value::as_str)
            {
                json!({ "type": "extension_ui_response", "id": ui_id, "value": val })
            } else {
                json!({ "type": "extension_ui_response", "id": ui_id, "confirmed": true })
            }
        } else {
            json!({ "type": "extension_ui_response", "id": ui_id, "confirmed": false, "cancelled": true })
        };
        self.rpc
            .send_raw(&frame)
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "respond_permission",
                reason: e.message,
            })
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        let Some(model) = model.filter(|m| !m.is_empty()) else {
            return Ok(());
        };
        let (provider, model_id) = match model.split_once('/') {
            Some((p, id)) => (p, id),
            None => ("", model),
        };
        self.rpc
            .request(
                json!({
                    "type": "set_model",
                    "provider": provider,
                    "modelId": model_id,
                }),
                RPC_TIMEOUT,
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
        let Some(level) = thinking.filter(|t| !t.is_empty()) else {
            return Ok(());
        };
        self.rpc
            .request(
                json!({
                    "type": "set_thinking_level",
                    "level": level,
                }),
                RPC_TIMEOUT,
            )
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "set_thinking",
                reason: e.message,
            })?;
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .thinking_option_id = Some(level.to_owned());
        Ok(())
    }

    pub async fn apply_options(
        &mut self,
        patch: &BTreeMap<String, Value>,
    ) -> Result<(), ClaudeError> {
        if let Some(enabled) = patch.get("fast_mode").and_then(Value::as_bool) {
            let _ = self
                .rpc
                .request(
                    json!({ "type": "set_fast_mode", "enabled": enabled }),
                    RPC_TIMEOUT,
                )
                .await;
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
        !matches!(st.process_state, ClaudeProcessState::InTurn { .. }) && st.pending_ui.is_empty()
    }

    pub async fn confirm_can_stop_runtime(&self) -> bool {
        if !self.can_stop_runtime() {
            return false;
        }
        // A process that already ended cannot answer.
        if matches!(self.process_state(), ClaudeProcessState::Exited { .. }) {
            return true;
        }
        let state = self
            .rpc
            .request(json!({ "type": "get_state" }), STOP_PROBE_TIMEOUT)
            .await;
        state.is_ok_and(|state| {
            state["isSettled"] == true
                && state["hasPendingAsyncWork"] == false
                && state["isStreaming"] != true
                && state["isCompacting"] != true
                && state["queuedMessageCount"] == 0
        })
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
        if let Some(host) = self.host_tools.take() {
            host.close().await;
        }
        Ok(())
    }

    pub fn take_usage_observations(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<ObservedUsageWindow>> {
        None
    }
}

/// Discover available models from `omp --mode rpc --no-session`.
pub async fn discover_omp_catalog(
    provider_id: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
) -> Result<ProviderCatalogData, String> {
    let program = command
        .first()
        .ok_or_else(|| format!("Provider '{provider_id}' has empty command"))?;
    let mut args = command.get(1..).unwrap_or(&[]).to_vec();
    if !has_mode_flag(&args) {
        args.push("--mode".to_owned());
        args.push("rpc".to_owned());
    }
    if !args.iter().any(|a| a == "--no-session") {
        args.push("--no-session".to_owned());
    }
    let executable = super::manifest::locate_executable(&PathBuf::from(program), env)?;
    let cwd = std::env::temp_dir();

    let (rpc, mut incoming_rx) =
        JsonlRpcProcess::spawn(provider_id, &executable, &args, &cwd, env)?;
    let rpc = Arc::new(rpc);
    let result = async {
        wait_ready_and_negotiate(&rpc, &mut incoming_rx).await?;
        let drain = tokio::spawn(async move { while incoming_rx.recv().await.is_some() {} });
        let data = rpc
            .request(json!({ "type": "get_available_models" }), RPC_TIMEOUT)
            .await
            .map_err(|e| e.message);
        drain.abort();
        data
    }
    .await;

    rpc.close().await;

    let data = result?;
    Ok(ProviderCatalogData {
        models: parse_omp_models(provider_id, &data),
        modes: OMP_MODES.iter().map(|m| m.to_agent_mode()).collect(),
        default_mode_id: Some("full".to_owned()),
        error: None,
    })
}

/// Lets OMP find its own `APPEND_SYSTEM.md` before Paseo's instructions follow (upstream
/// `renderExtension`).
fn prompt_extension(prompt: &str) -> Result<ExtensionFile, String> {
    let prompt = Value::from(prompt);
    ExtensionFile::create(
        "paseo-integration.mjs",
        &format!(
            r#"export default function paseoIntegration(pi) {{
  pi.on("before_agent_start", (event) => {{
    const append = {prompt};
    return {{
      systemPrompt: Array.isArray(event.systemPrompt)
        ? [...event.systemPrompt, append]
        : event.systemPrompt + "\n\n" + append,
    }};
  }});
}}
"#
        ),
    )
}

async fn wait_ready_and_negotiate(
    rpc: &Arc<JsonlRpcProcess>,
    incoming_rx: &mut mpsc::UnboundedReceiver<JsonlRpcIncoming>,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    let ready = loop {
        match tokio::time::timeout_at(deadline, incoming_rx.recv()).await {
            Ok(Some(JsonlRpcIncoming::Event(ev))) => {
                if ev.get("type").and_then(Value::as_str) == Some("ready") {
                    break ev;
                }
            }
            Ok(Some(JsonlRpcIncoming::Exited { stderr, .. })) => {
                return Err(format!("OMP exited before becoming ready: {stderr}"));
            }
            Ok(None) => return Err("OMP closed before becoming ready".to_owned()),
            Err(_) => return Err("Timed out waiting for OMP to become ready".to_owned()),
        }
    };

    let supports_v2 = ready
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .is_some_and(|v| v >= 2)
        || ready
            .get("protocolVersions")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_u64() == Some(2)));
    if supports_v2 {
        let resp = rpc
            .request(
                json!({ "type": "negotiate_protocol", "protocolVersion": 2 }),
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| format!("OMP protocol v2 negotiation failed: {e}"))?;
        if resp.get("protocolVersion").and_then(Value::as_u64) != Some(2) {
            return Err("OMP did not accept RPC protocol v2".to_owned());
        }
    }
    Ok(())
}

fn has_mode_flag(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--mode" || a.starts_with("--mode="))
}

fn parse_omp_models(provider_id: &str, data: &Value) -> Vec<AgentModelDefinition> {
    let items = data
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|m| {
            let model_id = m.get("id").and_then(Value::as_str)?;
            let model_provider = m.get("provider").and_then(Value::as_str).unwrap_or("");
            let full_id = if model_provider.is_empty() || model_id.contains('/') {
                model_id.to_owned()
            } else {
                format!("{model_provider}/{model_id}")
            };
            let label = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(model_id)
                .to_owned();
            let efforts = m
                .pointer("/thinking/efforts")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .filter(|v| !v.is_empty());
            let default_effort = m
                .pointer("/thinking/defaultLevel")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let thinking_options = efforts.map(|list| {
                list.into_iter()
                    .map(|id| {
                        let is_default =
                            (default_effort.as_deref() == Some(id.as_str())).then_some(true);
                        AgentSelectOption {
                            label: id.clone(),
                            id,
                            description: None,
                            is_default,
                            metadata: None,
                        }
                    })
                    .collect()
            });
            Some(AgentModelDefinition {
                provider: provider_id.to_owned(),
                id: full_id,
                aliases: None,
                is_selectable: None,
                label,
                description: None,
                is_default: None,
                metadata: None,
                context_window_max_tokens: m.get("contextWindow").and_then(Value::as_u64),
                thinking_options,
                default_thinking_option_id: default_effort,
                legacy: None,
            })
        })
        .collect()
}

fn parse_omp_commands(data: &Value) -> Vec<AgentSlashCommand> {
    let items = data
        .get("commands")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|c| {
            let name = c.get("name").and_then(Value::as_str)?;
            let source = c.get("source").and_then(Value::as_str).unwrap_or("command");
            Some(AgentSlashCommand {
                name: name.to_owned(),
                description: c
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or(source)
                    .to_owned(),
                argument_hint: c
                    .pointer("/input/hint")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                kind: Some(if source == "skill" {
                    SlashCommandKind::Skill
                } else {
                    SlashCommandKind::Command
                }),
            })
        })
        .collect()
}

fn lock(shared: &Mutex<OmpSharedState>) -> std::sync::MutexGuard<'_, OmpSharedState> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns the id of a turn that the event completed.
fn handle_omp_event(
    provider: &str,
    ev: &Value,
    shared: &Arc<Mutex<OmpSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) -> Option<Option<String>> {
    let event_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let items = {
        let mut st = lock(shared);
        st.meter.observe(ev, now_ms());
        st.replies.items(ev)
    };
    for item in items {
        let _ = tx.send(timeline_event(provider, item));
    }
    match event_type {
        "agent_start" | "turn_start" => {
            let turn_id = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let tid = st.active_turn_id.get_or_insert_with(new_id).clone();
                st.process_state = ClaudeProcessState::InTurn {
                    session_id: st.session_id.clone(),
                };
                tid
            };
            if event_type == "agent_start" {
                let _ = tx.send(turn_started(provider, Some(turn_id)));
            }
        }
        "extension_ui_request" => {
            let ui_id = ev
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if ui_id.is_empty() {
                return None;
            }
            let method = ev
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("confirm");
            let description = ev
                .get("message")
                .or_else(|| ev.get("title"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let request_id = new_id();
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending_ui
                .insert(request_id.clone(), ui_id);
            let kind = if matches!(method, "select" | "input") {
                PermissionRequestKind::Question
            } else {
                PermissionRequestKind::Tool
            };
            let _ = tx.send(permission_event(
                provider,
                request_id,
                method.to_owned(),
                kind,
                description,
                ev.clone(),
            ));
        }
        "message_end" if ev["message"]["role"] == "assistant" => {
            lock(shared).last_reply = ev["message"].clone();
        }
        "agent_end" | "agent_settled" => {
            // A queued continuation or background work still belongs to the turn.
            if ev["willRetry"] == true || ev["isTerminal"] == false {
                return None;
            }
            let mut st = lock(shared);
            if st.active_turn_id.is_none()
                && !matches!(st.process_state, ClaudeProcessState::InTurn { .. })
            {
                return None;
            }
            let last_reply = std::mem::take(&mut st.last_reply);
            let mut messages = ev["messages"].clone();
            let replied = messages.as_array().is_some_and(|messages| {
                messages
                    .iter()
                    .any(|message| message["role"] == "assistant")
            });
            if !replied {
                // OMP can end a cycle of extension notices before the prompt's own turn.
                if last_reply.is_null() {
                    return None;
                }
                messages = json!([last_reply]);
            }
            let turn_id = st.active_turn_id.take();
            st.process_state = ClaudeProcessState::Ready {
                session_id: st.session_id.clone(),
            };
            let event = end_turn(
                provider,
                turn_id.clone(),
                &messages,
                Stopped::Aborted,
                &mut st.meter,
            );
            drop(st);
            let completed = matches!(event, AgentStreamEvent::TurnCompleted { .. });
            let _ = tx.send(event);
            return completed.then_some(turn_id);
        }
        "thinking_level_changed" => {
            if let Some(level) = ev.get("level").and_then(Value::as_str) {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .thinking_option_id = Some(level.to_owned());
            }
        }
        _ => {}
    }
    None
}
