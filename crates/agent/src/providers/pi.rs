//! Pi coding agent (`pi --mode rpc`) JSONL RPC backend.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentModelDefinition, AgentPermissionResponse, AgentSelectOption,
    AgentSlashCommand, AgentStreamEvent, SlashCommandKind, ToolCallDetail, ToolCallStatus,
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
    STOP_PROBE_TIMEOUT, assistant_message, default_provider_capabilities, drain_into_buffer,
    extract_prompt_parts, new_id, timeline_event, tool_call_item, turn_canceled, turn_failed,
    turn_started,
};
use super::extension_file::ExtensionFile;
use super::extension_ui::{self, Dialog};
use super::live_turn::{
    EndSender, Prompt, STATS_INTERVAL, StatsReporter, StopSender, Stopped, TurnEnd, end_stopped,
    end_turn, is_slash_command, now_ms,
};
use super::session::{ProviderCatalogData, ProviderLaunchSpec, wrapped_command};
use super::stdio_rpc::{JsonRpcError, JsonlRpcIncoming, JsonlRpcProcess};
use super::stream::{ReplyStream, content_text};
use super::turn_metrics::TurnMeter;

mod mcp;
mod rewind;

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
    /// The id and the question of each dialog that waits for the user.
    pending_ui: HashMap<String, (String, Dialog)>,
    /// Who waits for the result of a command of Paseo's extension.
    commands_run: rewind::Pending,
    prompt: Prompt,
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
    ends: EndSender,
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
            let extension = mcp::extension(&json!({}), prompt)?;
            let args = [args, &["--extension".to_owned(), extension.path()]].concat();
            return Ok(Started {
                process: Self::start(spec, &args).await?,
                files: vec![extension],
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
        let extension = mcp::extension(&json!({}), prompt)?;
        let own = ["--mcp-config", "--extension"];
        let own = own.into_iter().zip([config.path(), extension.path()]);
        let mut args = args.to_vec();
        args.extend(own.flat_map(|(flag, path)| [flag.to_owned(), path]));
        Ok(Started {
            process: Self::start(spec, &args).await?,
            files: vec![config, extension],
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
            commands_run: HashMap::new(),
            prompt: Prompt::default(),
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
        let (ends, mut ends_rx): (EndSender, _) = mpsc::unbounded_channel();
        let ends_bg = ends.clone();
        let rpc_bg = Arc::downgrade(&rpc);
        let bg_task = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    Some(msg) = incoming_rx.recv() => msg,
                    Some((turn_id, done)) = stops_rx.recv() => {
                        let mut st = lock(&shared_bg);
                        if st.active_turn_id.as_ref() == Some(&turn_id) {
                            st.active_turn_id = None;
                            st.pending_ui.clear();
                            st.process_state = ClaudeProcessState::Ready {
                                session_id: st.session_id.clone(),
                            };
                            let turn_id = Some(turn_id);
                            let _ = tx_bg.send(turn_canceled(&provider_bg, turn_id, "interrupted"));
                        }
                        let _ = done.send(());
                        continue;
                    }
                    Some((turn_id, end)) = ends_rx.recv() => {
                        let mut st = lock(&shared_bg);
                        if st.active_turn_id.as_ref() != Some(&turn_id) {
                            continue;
                        }
                        let st = &mut *st;
                        let events = match end {
                            TurnEnd::Answered => {
                                if st.prompt.answered() {
                                    let (rpc, ends) = (rpc_bg.clone(), ends_bg.clone());
                                    tokio::spawn(async move {
                                        if let Some(end) = end_unless_running(&rpc).await {
                                            let _ = ends.send((turn_id, end));
                                        }
                                    });
                                }
                                None
                            }
                            TurnEnd::Refused(error) => {
                                Some(vec![turn_failed(&provider_bg, Some(turn_id), error, None)])
                            }
                            _ => st.prompt.end(&provider_bg, &turn_id, &mut st.meter),
                        };
                        let Some(events) = events else { continue };
                        st.active_turn_id = None;
                        st.process_state = ClaudeProcessState::Ready {
                            session_id: st.session_id.clone(),
                        };
                        for event in events {
                            let _ = tx_bg.send(event);
                        }
                        continue;
                    }
                    else => break,
                };
                match msg {
                    JsonlRpcIncoming::Event(ev) => {
                        if let Some(turn_id) = observe_prompt(&provider_bg, &ev, &shared_bg, &tx_bg)
                        {
                            let _ = ends_bg.send((turn_id, TurnEnd::Local));
                        }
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
            ends,
            capabilities: AgentCapabilityFlags {
                supports_mcp_servers: supports_mcp,
                supports_rewind_conversation: true,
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
        let request_id = self.rpc.next_request_id();
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = Some(turn_id.clone());
            st.replies.reset();
            st.meter.begin(now_ms());
            st.ended = Value::Null;
            st.interrupting = false;
            st.prompt = Prompt::new(request_id.clone());
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
        }
        follow_usage(&self.stats, &self.shared);
        let answer = match self.rpc.start_request(&request_id, cmd).await {
            Ok(answer) => answer,
            Err(error) => {
                let mut st = lock(&self.shared);
                st.active_turn_id = None;
                st.process_state = ClaudeProcessState::Ready {
                    session_id: st.session_id.clone(),
                };
                return Err(ClaudeError::Unsupported {
                    feature: "prompt",
                    reason: error.message,
                });
            }
        };
        let command = is_slash_command(&text);
        let rpc = Arc::downgrade(&self.rpc);
        let (ends, turn) = (self.ends.clone(), turn_id.clone());
        // An extension's command answers once it is done, and can ask the user meanwhile.
        tokio::spawn(async move {
            let Ok(answer) = answer.await else { return };
            if let Some(end) = prompt_end(answer, command, &rpc).await {
                let _ = ends.send((turn, end));
            }
        });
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
        let frame = {
            let mut st = lock(&self.shared);
            let (ui_id, dialog) =
                st.pending_ui
                    .get(request_id)
                    .ok_or_else(|| ClaudeError::UnknownPermission {
                        id: request_id.to_owned(),
                    })?;
            // An extension would tell the agent that a dialog without an answer was denied.
            let answer = dialog.answer(&response).ok_or(ClaudeError::Unsupported {
                feature: "respond_permission",
                reason: "an allow response must name the option it picks".to_owned(),
            })?;
            let frame = extension_ui::response(ui_id, answer);
            st.pending_ui.remove(request_id);
            frame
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
            if rewind::COMMANDS.contains(&name) {
                return None;
            }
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

/// Notes what became of the prompt. Returns its turn when no agent takes it.
fn observe_prompt(
    provider: &str,
    ev: &Value,
    shared: &Mutex<PiSharedState>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) -> Option<String> {
    let mut st = lock(shared);
    let turn_id = st.active_turn_id.clone()?;
    if let Some(text) = st.prompt.output(ev) {
        let _ = tx.send(timeline_event(provider, assistant_message(text)));
    }
    st.prompt.observe(ev).then_some(turn_id)
}

/// How the answer to a prompt ends its turn. A run that started ends by its own events.
async fn prompt_end(
    answer: Result<Value, JsonRpcError>,
    command: bool,
    rpc: &Weak<JsonlRpcProcess>,
) -> Option<TurnEnd> {
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => return Some(TurnEnd::Refused(error.message)),
    };
    if let Some(invoked) = answer["agentInvoked"].as_bool() {
        return (!invoked).then_some(TurnEnd::Local);
    }
    match answer["disposition"].as_str() {
        Some("started" | "queued") => None,
        disposition if command || disposition == Some("handled") => end_unless_running(rpc).await,
        _ => Some(TurnEnd::Answered),
    }
}

/// Ends the turn of a prompt that an extension handled, unless the extension started a run.
async fn end_unless_running(rpc: &Weak<JsonlRpcProcess>) -> Option<TurnEnd> {
    let rpc = rpc.upgrade()?;
    let state = rpc.request(json!({ "type": "get_state" }), RPC_TIMEOUT);
    match state.await {
        Ok(state) => (state["isStreaming"] != true).then_some(TurnEnd::Local),
        Err(error) => Some(TurnEnd::Refused(error.message)),
    }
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
        "message_end" if ev["message"]["role"] == "custom" && ev["message"]["display"] != false => {
            let message = &ev["message"];
            let text = content_text(&message["content"], "\n\n");
            if !text.is_empty() {
                let name = message["customType"].as_str().map(str::trim);
                let name = name.filter(|name| !name.is_empty());
                let detail = ToolCallDetail::PlainText {
                    label: None,
                    text: Some(text),
                    icon: None,
                };
                let item = tool_call_item(
                    format!("pi-custom-{}", new_id()),
                    name.unwrap_or("custom-message").to_owned(),
                    ToolCallStatus::Completed,
                    detail,
                    None,
                );
                let _ = tx.send(timeline_event(provider, item));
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
            if rewind::take_result(ev, &mut lock(shared).commands_run) {
                return None;
            }
            if let Some(item) = extension_ui::notification(ev) {
                let _ = tx.send(timeline_event(provider, item));
                return None;
            }
            let request_id = new_id();
            if let Some((request, dialog)) = extension_ui::read(ev, provider, "Pi", &request_id) {
                lock(shared).pending_ui.insert(request_id, (ui_id, dialog));
                let _ = tx.send(AgentStreamEvent::PermissionRequested {
                    provider: provider.to_owned(),
                    request: Box::new(request),
                });
            }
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
