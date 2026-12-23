//! Pi coding agent (`pi --mode rpc`) JSONL RPC backend.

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
use super::live_turn::{
    STATS_INTERVAL, StatsReporter, StopSender, Stopped, end_stopped, end_turn, now_ms,
};
use super::session::{ProviderCatalogData, ProviderLaunchSpec, wrapped_command};
use super::stdio_rpc::{JsonlRpcIncoming, JsonlRpcProcess};
use super::stream::ReplyStream;
use super::turn_metrics::TurnMeter;

mod mcp;

const MAX_ADAPTER_HINTS: usize = 64;

const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const PI_THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

struct PiSharedState {
    process_state: ClaudeProcessState,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<String>,
    thinking_option_id: Option<String>,
    commands: Vec<AgentSlashCommand>,
    pending_ui: HashMap<String, String>,
    replies: ReplyStream,
    meter: TurnMeter,
    /// What `agent_end` brought, while Pi may still go on with the turn.
    ended: Value,
    /// The user stopped the running turn.
    interrupting: bool,
    active_turn_id: Option<String>,
    /// The turn whose usage is already followed.
    followed: Option<String>,
}

/// Live Pi RPC agent session.
pub struct PiAgentSession {
    provider_id: String,
    rpc: Arc<JsonlRpcProcess>,
    shared: Arc<Mutex<PiSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    bg_task: Option<tokio::task::JoinHandle<()>>,
    stops: StopSender,
    stats: StatsReporter,
    capabilities: AgentCapabilityFlags,
    /// Pi can read them again when it reloads its extensions.
    _files: Vec<ExtensionFile>,
}

/// A started Pi process with its answers to `get_state` and `get_commands`.
struct PiProcess {
    rpc: JsonlRpcProcess,
    incoming: mpsc::UnboundedReceiver<JsonlRpcIncoming>,
    state: Value,
    commands: Value,
}

impl PiProcess {
    async fn start(spec: &ProviderLaunchSpec, args: &[String]) -> Result<Self, String> {
        let executable = super::manifest::locate_executable(&spec.executable, &spec.env)?;
        let (executable, args) = wrapped_command(&spec.launch_wrap, executable, args);
        let (rpc, incoming) =
            JsonlRpcProcess::spawn(&spec.provider_id, &executable, &args, &spec.cwd, &spec.env)?;
        let state = rpc
            .request(json!({ "type": "get_state" }), RPC_TIMEOUT)
            .await
            .map_err(|e| {
                let stderr = rpc.stderr_tail();
                if stderr.is_empty() {
                    format!("Pi get_state failed: {e}")
                } else {
                    format!("Pi get_state failed: {e}\n{stderr}")
                }
            })?;
        let commands = rpc
            .request(json!({ "type": "get_commands" }), Duration::from_secs(10))
            .await
            .unwrap_or_default();
        Ok(Self {
            rpc,
            incoming,
            state,
            commands,
        })
    }

    /// Upstream `startSessionWithPreparedTools`.
    async fn start_with_files(
        spec: &ProviderLaunchSpec,
        args: &[String],
    ) -> Result<Started, String> {
        let prompt = spec.system_prompt.as_deref().map(str::trim);
        let prompt = prompt.filter(|prompt| !prompt.is_empty());
        if spec.mcp_servers.is_empty() {
            let extension = prompt
                .map(|prompt| mcp::extension(&json!({}), Some(prompt)))
                .transpose()?;
            let mut args = args.to_vec();
            if let Some(file) = &extension {
                args.extend(["--extension".to_owned(), file.path()]);
            }
            return Ok(Started {
                process: Self::start(spec, &args).await?,
                files: extension.into_iter().collect(),
                supports_mcp: false,
            });
        }
        let hint = adapter_hint(spec);
        if !adapter_hints().contains(&hint) {
            return Self::start_with_mcp(spec, args, prompt, Some(hint)).await;
        }
        match Self::start_with_adapter(spec, args, prompt).await {
            // The adapter is gone.
            Err(error)
                if error
                    .to_ascii_lowercase()
                    .contains("unknown option: --mcp-config") =>
            {
                adapter_hints().retain(|known| *known != hint);
                Self::start_with_mcp(spec, args, prompt, None).await
            }
            started => started,
        }
    }

    /// Upstream `startOptimisticSession`: offer the servers to Pi's built-in MCP, and start again
    /// with a config file when pi-mcp-adapter turns out to be loaded. `hint` remembers that for
    /// the next session, and is `None` when Pi just refused that file.
    async fn start_with_mcp(
        spec: &ProviderLaunchSpec,
        args: &[String],
        prompt: Option<&str>,
        hint: Option<String>,
    ) -> Result<Started, String> {
        let builtin = mcp::builtin_servers(&spec.mcp_servers);
        let extension = mcp::extension(builtin.as_ref().unwrap_or(&json!({})), prompt)?;
        let args_with_file = [args, &["--extension".to_owned(), extension.path()]].concat();
        let process = Self::start(spec, &args_with_file).await?;
        if mcp::has_adapter(&process.commands) {
            process.rpc.close().await;
            let hint = hint.ok_or(
                "Pi reported pi-mcp-adapter after rejecting --mcp-config as an unknown option",
            )?;
            remember_adapter(hint);
            return Self::start_with_adapter(spec, args, prompt).await;
        }
        let supports_mcp = mcp::has_builtin(&process.commands);
        if supports_mcp && let Err(error) = builtin {
            process.rpc.close().await;
            return Err(error);
        }
        Ok(Started {
            process,
            files: vec![extension],
            supports_mcp,
        })
    }

    async fn start_with_adapter(
        spec: &ProviderLaunchSpec,
        args: &[String],
        prompt: Option<&str>,
    ) -> Result<Started, String> {
        let env = |key: &str| {
            spec.env
                .get(key)
                .cloned()
                .or_else(|| crate::login_shell::var(key)?.into_string().ok())
        };
        let config = mcp::adapter_config(&spec.mcp_servers, pi_agent_dir(&env).as_deref())?;
        let mut args = [args, &["--mcp-config".to_owned(), config.path()]].concat();
        let mut files = vec![config];
        if let Some(prompt) = prompt {
            let extension = mcp::extension(&json!({}), Some(prompt))?;
            args.extend(["--extension".to_owned(), extension.path()]);
            files.push(extension);
        }
        Ok(Started {
            process: Self::start(spec, &args).await?,
            files,
            supports_mcp: true,
        })
    }
}

struct Started {
    process: PiProcess,
    files: Vec<ExtensionFile>,
    supports_mcp: bool,
}

/// The launches that loaded pi-mcp-adapter, which then get its config file right away.
fn adapter_hints() -> std::sync::MutexGuard<'static, VecDeque<String>> {
    static HINTS: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
    HINTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn remember_adapter(hint: String) {
    let mut hints = adapter_hints();
    if hints.len() >= MAX_ADAPTER_HINTS {
        hints.pop_front();
    }
    hints.push_back(hint);
}

/// Upstream `buildPiMcpAdapterHintKey`: what decides which extensions Pi loads.
fn adapter_hint(spec: &ProviderLaunchSpec) -> String {
    let session = ["PASEO_AGENT_ID", "PASEO_AGENT_CWD", "PASEO_WORKSPACE_ID"];
    let env: BTreeMap<_, _> = spec
        .env
        .iter()
        .filter(|(key, _)| !session.contains(&key.as_str()))
        .collect();
    json!([spec.executable, spec.args, spec.cwd, env, spec.launch_wrap]).to_string()
}

/// Upstream `resolvePiAgentDir`.
pub fn pi_agent_dir(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let home = || {
        ["HOME", "USERPROFILE"]
            .into_iter()
            .find_map(|key| env(key).filter(|value| !value.is_empty()))
            .map(PathBuf::from)
    };
    let configured = env("PI_CODING_AGENT_DIR").unwrap_or_default();
    match configured.trim() {
        "" => Some(home()?.join(".pi").join("agent")),
        "~" => home(),
        value => match value.strip_prefix("~/") {
            Some(rest) => Some(home()?.join(rest)),
            None => std::path::absolute(value).ok(),
        },
    }
}

impl PiAgentSession {
    pub async fn start(spec: ProviderLaunchSpec) -> Result<Self, String> {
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

        let Started {
            process,
            files,
            supports_mcp,
        } = PiProcess::start_with_files(&spec, &args).await?;
        let PiProcess {
            rpc,
            incoming: mut incoming_rx,
            state: state_res,
            commands,
        } = process;
        let rpc = Arc::new(rpc);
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

        let commands = parse_pi_commands(&commands);

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(PiSharedState {
            process_state: ClaudeProcessState::Ready {
                session_id: Some(session_id.clone()),
            },
            session_id: Some(session_id),
            session_file,
            model: spec.model.clone(),
            thinking_option_id: spec.thinking_option_id.clone(),
            commands,
            pending_ui: HashMap::new(),
            replies: ReplyStream::default(),
            meter: TurnMeter::new(false),
            ended: Value::Null,
            interrupting: false,
            active_turn_id: None,
            followed: None,
        }));

        let shared_bg = shared.clone();
        let tx_bg = events_tx.clone();
        let provider_bg = spec.provider_id.clone();
        let stats = StatsReporter::new(&spec.provider_id, &rpc, &events_tx);
        let stats_bg = stats.clone();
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
                        if let Some(ended) = handle_pi_event(&provider_bg, &ev, &shared_bg, &tx_bg)
                        {
                            let last_reply = lock(&shared_bg).meter.last_reply();
                            stats_bg.completed(ended, last_reply);
                        }
                        follow_usage(&stats_bg, &shared_bg);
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
            stats,
            capabilities: AgentCapabilityFlags {
                supports_mcp_servers: supports_mcp,
                ..default_provider_capabilities()
            },
            _files: files,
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
            st.ended = Value::Null;
            st.interrupting = false;
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
        }
        follow_usage(&self.stats, &self.shared);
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
            .request(
                json!({
                    "type": "steer",
                    "message": text,
                }),
                RPC_TIMEOUT,
            )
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
        let turn_id = {
            let mut st = lock(&self.shared);
            st.interrupting = matches!(st.process_state, ClaudeProcessState::InTurn { .. });
            st.active_turn_id.clone()
        };
        let aborted = self
            .rpc
            .request(json!({ "type": "abort" }), Duration::from_secs(10))
            .await;
        if aborted.is_ok()
            && let Some(turn_id) = turn_id
        {
            end_stopped(&self.stops, turn_id).await;
        }
        lock(&self.shared).interrupting = false;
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
            state["isStreaming"] != true
                && state["isCompacting"] != true
                && state["pendingMessageCount"] == 0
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
        Ok(())
    }

    pub fn take_usage_observations(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<ObservedUsageWindow>> {
        None
    }
}

/// Discover available models from `pi --mode rpc --no-session`.
pub async fn discover_pi_catalog(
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
    let drain = tokio::spawn(async move { while incoming_rx.recv().await.is_some() {} });

    let res = rpc
        .request(json!({ "type": "get_available_models" }), RPC_TIMEOUT)
        .await
        .map_err(|e| e.message);

    rpc.close().await;
    drain.abort();

    let data = res?;
    let models = parse_pi_models(provider_id, &data);
    Ok(ProviderCatalogData {
        models,
        modes: Vec::new(),
        default_mode_id: None,
        error: None,
    })
}

fn has_mode_flag(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--mode" || a.starts_with("--mode="))
}

fn parse_pi_models(provider_id: &str, data: &Value) -> Vec<AgentModelDefinition> {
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
            let reasoning = m.get("reasoning").and_then(Value::as_bool).unwrap_or(false);
            let thinking_options = reasoning.then(|| {
                PI_THINKING_LEVELS
                    .iter()
                    .map(|lvl| AgentSelectOption {
                        id: (*lvl).to_owned(),
                        label: (*lvl).to_owned(),
                        description: None,
                        is_default: (*lvl == "medium").then_some(true),
                        metadata: None,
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
                default_thinking_option_id: reasoning.then(|| "medium".to_owned()),
                legacy: None,
            })
        })
        .collect()
}

fn parse_pi_commands(data: &Value) -> Vec<AgentSlashCommand> {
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
            let kind = if source == "skill" {
                SlashCommandKind::Skill
            } else {
                SlashCommandKind::Command
            };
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
                kind: Some(kind),
            })
        })
        .collect()
}

fn lock(shared: &Mutex<PiSharedState>) -> std::sync::MutexGuard<'_, PiSharedState> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// Follows the usage of the running turn, once per turn.
fn follow_usage(stats: &StatsReporter, shared: &Arc<Mutex<PiSharedState>>) {
    let mut st = lock(shared);
    if st.active_turn_id.is_none() || st.active_turn_id == st.followed {
        return;
    }
    st.followed = st.active_turn_id.clone();
    let (turn_id, shared) = (st.followed.clone(), shared.clone());
    stats.follow(STATS_INTERVAL, move || {
        let st = lock(&shared);
        let running = matches!(st.process_state, ClaudeProcessState::InTurn { .. });
        (running && st.active_turn_id == turn_id).then(|| st.meter.last_reply())
    });
}

/// Returns the id of a turn that the event completed.
fn handle_pi_event(
    provider: &str,
    ev: &Value,
    shared: &Arc<Mutex<PiSharedState>>,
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
        "agent_end" | "agent_settled" => {
            let mut st = lock(shared);
            if st.active_turn_id.is_none()
                && !matches!(st.process_state, ClaudeProcessState::InTurn { .. })
            {
                return None;
            }
            if event_type == "agent_end" {
                st.ended = ev["messages"].clone();
                // A Pi that says whether it retries also says when it settled.
                if ev["willRetry"].is_boolean() {
                    return None;
                }
            }
            let messages = std::mem::take(&mut st.ended);
            let turn_id = st.active_turn_id.take();
            st.process_state = ClaudeProcessState::Ready {
                session_id: st.session_id.clone(),
            };
            let stopped = Stopped::Requested(std::mem::take(&mut st.interrupting));
            let event = end_turn(provider, turn_id.clone(), &messages, stopped, &mut st.meter);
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
