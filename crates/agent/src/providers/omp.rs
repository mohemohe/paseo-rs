//! Oh My Pi (`omp --mode rpc`) JSONL RPC backend.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paseo_protocol::{
    AgentCapabilityFlags, AgentModelDefinition, AgentPermissionResponse, AgentSelectOption,
    AgentSlashCommand, AgentStreamEvent, AgentTimelineItem, ProviderBackgroundTask,
    SlashCommandKind,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome};
use crate::session::ClaudeProcessState;
use crate::translator::ObservedUsageWindow;
use crate::{ChildHistoryEntry, ProviderImageStore};

use super::common::{
    STOP_PROBE_TIMEOUT, assistant_message, default_provider_capabilities, drain_into_buffer,
    new_id, timeline_event, turn_canceled, turn_failed, turn_started,
};
use super::extension_file::ExtensionFile;
use super::extension_ui::{self, Dialog};
use super::import::{omp_blobs, omp_children};
use super::live_turn::{
    self, Prompt, STATS_INTERVAL, StatsReporter, StopSender, Stopped, TurnEnd, end_stopped,
    end_turn, now_ms, prompt_command,
};
use super::manifest::OMP_MODES;
use super::session::{ProviderCatalogData, ProviderLaunchSpec, StoredPrompt, wrapped_command};
use super::stdio_rpc::{JsonlRpcIncoming, JsonlRpcProcess};
use super::stream::ReplyStream;
use super::turn_metrics::TurnMeter;

mod approval;
pub(super) mod custom;
mod form;
mod host_tools;
mod html;
mod jobs;
pub(super) mod questions;
pub(super) mod subagents;
#[cfg(all(test, unix))]
mod tests;
mod watch;

use host_tools::HostTools;
use watch::Watcher;

const READY_TIMEOUT: Duration = Duration::from_secs(20);
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const ABORT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
struct Timing {
    /// How long OMP may say nothing during a turn.
    silence: Duration,
    stats: Duration,
    /// How long an extension can take to start a turn for a prompt that OMP called local.
    settle: Duration,
}

const TIMING: Timing = Timing {
    silence: Duration::from_secs(600),
    stats: STATS_INTERVAL,
    settle: Duration::from_secs(5),
};

/// A dialog that waits for the user.
struct PendingUi {
    id: String,
    reply: Reply,
}

enum Reply {
    Approval(approval::Choices),
    Ask(questions::Asked),
    Form(form::Form),
    Dialog(Dialog),
}

struct OmpSharedState {
    process_state: ClaudeProcessState,
    session_id: Option<String>,
    session_file: Option<String>,
    model: Option<String>,
    thinking_option_id: Option<String>,
    commands: Vec<AgentSlashCommand>,
    pending_ui: HashMap<String, PendingUi>,
    ask: questions::Ask,
    prompt: Prompt,
    jobs: Option<Vec<ProviderBackgroundTask>>,
    can_stop_jobs: bool,
    /// How many `/jobs kill` commands OMP is answering.
    stopping_jobs: usize,
    replies: ReplyStream,
    subagents: subagents::Subagents,
    meter: TurnMeter,
    /// The last reply, for an end that does not repeat it.
    last_reply: Value,
    active_turn_id: Option<String>,
    /// The turn that is already watched.
    watched: Option<String>,
    /// What the end of the turn brought, until OMP says that it is idle.
    ending: Option<Value>,
    last_activity: Instant,
    /// OMP says nothing while its tools run.
    awaiting_tools: bool,
    /// Background work holds the turn open.
    suspended: bool,
}

impl OmpSharedState {
    fn is_running(&self, turn_id: &str) -> bool {
        matches!(self.process_state, ClaudeProcessState::InTurn { .. })
            && self.active_turn_id.as_deref() == Some(turn_id)
    }

    fn end_turn(&mut self) -> Option<String> {
        self.ending = None;
        // A dialog of an ended turn has nobody left to answer to.
        self.pending_ui.clear();
        self.process_state = ClaudeProcessState::Ready {
            session_id: self.session_id.clone(),
        };
        self.active_turn_id.take()
    }

    /// Reports how a turn ended. Unless it was completed, nothing it started goes on.
    fn finish(
        &mut self,
        provider: &str,
        event: AgentStreamEvent,
        tx: &mpsc::UnboundedSender<AgentStreamEvent>,
    ) {
        if !matches!(event, AgentStreamEvent::TurnCompleted { .. }) {
            for event in self.subagents.cancel(provider) {
                let _ = tx.send(event);
            }
        }
        let _ = tx.send(event);
    }

    fn observe_activity(&mut self, event: &Value) {
        self.last_activity = Instant::now();
        match event["type"].as_str() {
            Some("message_end") if event["message"]["role"] == "assistant" => {
                self.awaiting_tools = event["message"]["stopReason"]
                    .as_str()
                    .is_some_and(|reason| reason.eq_ignore_ascii_case("toolUse"));
            }
            Some("agent_start" | "turn_start") => {
                self.awaiting_tools = false;
                self.suspended = false;
            }
            Some("agent_end") => {
                self.awaiting_tools = false;
                self.suspended = event["isTerminal"] == false;
            }
            _ => {}
        }
    }
}

/// Live Oh My Pi RPC agent session.
pub struct OmpAgentSession {
    provider_id: String,
    rpc: Arc<JsonlRpcProcess>,
    shared: Arc<Mutex<OmpSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    bg_task: Option<tokio::task::JoinHandle<()>>,
    /// What the subagents did before is still to be read.
    restores: bool,
    stops: StopSender,
    watcher: Watcher,
    /// Starts OMP again for a mode, which it only takes at its launch.
    spec: ProviderLaunchSpec,
    capabilities: AgentCapabilityFlags,
    host_tools: Option<Arc<HostTools>>,
    /// OMP can read it again when it reloads its extensions.
    _extension: ExtensionFile,
}

impl OmpAgentSession {
    pub async fn start(spec: ProviderLaunchSpec) -> Result<Self, String> {
        Self::start_with(spec, TIMING).await
    }

    async fn start_with(spec: ProviderLaunchSpec, timing: Timing) -> Result<Self, String> {
        let executable = super::manifest::locate_executable(&spec.executable, &spec.env)?;
        let mut args = spec.args.clone();
        if !has_mode_flag(&args) {
            args.push("--mode".to_owned());
            args.push("rpc".to_owned());
        }
        args.extend(mode_args(&spec)?);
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
        let extension = jobs::extension(prompt.filter(|prompt| !prompt.is_empty()))?;
        args.extend(["--extension".to_owned(), extension.path()]);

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

        let mut can_stop_jobs = false;
        let commands = match rpc
            .request(
                json!({ "type": "get_available_commands" }),
                Duration::from_secs(10),
            )
            .await
        {
            Ok(data) => {
                can_stop_jobs = jobs::can_stop(&data);
                parse_omp_commands(&data)
            }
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
            ask: questions::Ask::default(),
            prompt: Prompt::default(),
            jobs: None,
            can_stop_jobs,
            stopping_jobs: 0,
            replies: ReplyStream::omp(
                host_tools
                    .as_ref()
                    .map(|host| host.identities())
                    .unwrap_or_default(),
            ),
            subagents: subagents::Subagents::default(),
            meter: TurnMeter::new(true),
            last_reply: Value::Null,
            active_turn_id: None,
            watched: None,
            ending: None,
            last_activity: Instant::now(),
            awaiting_tools: false,
            suspended: false,
        }));

        let shared_bg = shared.clone();
        let tx_bg = events_tx.clone();
        let provider_bg = spec.provider_id.clone();
        let (host_bg, rpc_bg) = (host_tools.clone(), rpc.clone());
        let stats = StatsReporter::new(&spec.provider_id, &rpc, &events_tx);
        let (watcher, mut ends_rx) = Watcher::new(&rpc, &shared, stats, timing);
        let watcher_bg = watcher.clone();
        let (stops, mut stops_rx): (StopSender, _) = mpsc::unbounded_channel();
        let bg_task = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    Some(msg) = incoming_rx.recv() => msg,
                    Some((turn_id, done)) = stops_rx.recv() => {
                        let mut st = lock(&shared_bg);
                        if st.active_turn_id.as_ref() == Some(&turn_id) {
                            let turn_id = st.end_turn();
                            let event = turn_canceled(&provider_bg, turn_id, "interrupted");
                            st.finish(&provider_bg, event, &tx_bg);
                        }
                        let _ = done.send(());
                        continue;
                    }
                    Some((turn_id, end)) = ends_rx.recv() => {
                        let mut st = lock(&shared_bg);
                        if !st.is_running(&turn_id) {
                            continue;
                        }
                        match end {
                            TurnEnd::Idle => {
                                let messages = st.ending.take().unwrap_or_default();
                                let turn_id = st.end_turn();
                                let event = end_turn(
                                    &provider_bg,
                                    turn_id.clone(),
                                    &messages,
                                    Stopped::Aborted,
                                    &mut st.meter,
                                );
                                if matches!(event, AgentStreamEvent::TurnCompleted { .. }) {
                                    watcher_bg.stats.completed(turn_id, st.meter.last_reply());
                                }
                                st.finish(&provider_bg, event, &tx_bg);
                            }
                            TurnEnd::Silent { aborted } => {
                                let turn_id = st.end_turn();
                                if !aborted {
                                    // It still owns the turn, so the next prompt needs a new one.
                                    st.process_state = ClaudeProcessState::Exited {
                                        code: None,
                                        signal: None,
                                    };
                                }
                                let error = "OMP provider idle deadline exceeded".to_owned();
                                let event = turn_failed(&provider_bg, turn_id, error, None);
                                st.finish(&provider_bg, event, &tx_bg);
                                if !aborted {
                                    break;
                                }
                            }
                            TurnEnd::Refused(error) => {
                                let turn_id = st.end_turn();
                                let event = turn_failed(&provider_bg, turn_id, error, None);
                                st.finish(&provider_bg, event, &tx_bg);
                            }
                            TurnEnd::Answered => {}
                            TurnEnd::Local => {
                                let st = &mut *st;
                                let ended = st.prompt.end(&provider_bg, &turn_id, &mut st.meter);
                                if let Some(events) = ended {
                                    st.end_turn();
                                    for event in events {
                                        let _ = tx_bg.send(event);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    else => break,
                };
                match msg {
                    JsonlRpcIncoming::Event(ev) => {
                        lock(&shared_bg).observe_activity(&ev);
                        if let Some(host) = &host_bg
                            && host.handle(&ev, &rpc_bg)
                        {
                            continue;
                        }
                        match handle_omp_event(&provider_bg, &ev, &shared_bg, &tx_bg) {
                            Handled::Ending => watcher_bg.end_when_idle(),
                            Handled::Local => watcher_bg.end_when_settled(),
                            Handled::Answer(frame) => {
                                let _ = rpc_bg.send_raw(&frame).await;
                            }
                            Handled::Done => {}
                        }
                        watcher_bg.watch();
                    }
                    JsonlRpcIncoming::Exited { exit_code, .. } => {
                        let mut st = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
                        if !matches!(st.process_state, ClaudeProcessState::Closing) {
                            st.process_state = ClaudeProcessState::Exited {
                                code: exit_code,
                                signal: None,
                            };
                        }
                        for event in st.subagents.cancel(&provider_bg) {
                            let _ = tx_bg.send(event);
                        }
                        break;
                    }
                }
            }
        });

        // An older OMP reports less, or nothing.
        let follower = Arc::downgrade(&rpc);
        tokio::spawn(async move {
            for level in ["events", "progress"] {
                let Some(rpc) = follower.upgrade() else {
                    return;
                };
                let command = json!({ "type": "set_subagent_subscription", "level": level });
                if rpc.request(command, RPC_TIMEOUT).await.is_ok() {
                    return;
                }
            }
        });

        Ok(Self {
            provider_id: spec.provider_id.clone(),
            rpc,
            shared,
            events_rx,
            event_buf: VecDeque::new(),
            bg_task: Some(bg_task),
            restores: resume_file.is_some(),
            stops,
            watcher,
            spec,
            capabilities: AgentCapabilityFlags {
                supports_rewind_conversation: true,
                ..default_provider_capabilities()
            },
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
        let (cmd, _) = prompt_command("prompt", &input);
        let turn_id = new_id();
        let request_id = self.rpc.next_request_id();
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = Some(turn_id.clone());
            st.replies.reset();
            st.meter.begin(now_ms());
            st.last_reply = Value::Null;
            st.ending = None;
            st.prompt = Prompt::new(request_id.clone());
            st.last_activity = Instant::now();
            st.awaiting_tools = false;
            st.suspended = false;
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.session_id.clone(),
            };
        }
        self.watcher.watch();
        let answer = match self.rpc.start_request(&request_id, cmd).await {
            Ok(answer) => answer,
            Err(error) => {
                lock(&self.shared).end_turn();
                return Err(ClaudeError::Unsupported {
                    feature: "prompt",
                    reason: error.message,
                });
            }
        };
        let (ends, turn) = (self.watcher.ends.clone(), turn_id.clone());
        // A command answers once it is done, and can ask the user meanwhile.
        tokio::spawn(async move {
            let end = match answer.await {
                Ok(Ok(answer)) if answer["agentInvoked"] == false => TurnEnd::Local,
                Ok(Err(error)) => TurnEnd::Refused(error.message),
                _ => return,
            };
            let _ = ends.send((turn, end));
        });
        Ok(turn_id)
    }

    pub async fn steer(&mut self, input: &ClaudePromptInput) -> Result<String, ClaudeError> {
        lock(&self.shared).last_activity = Instant::now();
        live_turn::steer(&self.rpc, input, RPC_TIMEOUT).await
    }

    pub fn set_image_store(&mut self, store: ProviderImageStore) {
        lock(&self.shared).replies.images = Some(store);
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let turn_id = lock(&self.shared).active_turn_id.clone();
        let aborted = self
            .rpc
            .request(json!({ "type": "abort" }), ABORT_TIMEOUT)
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
        let frame = {
            let mut st = lock(&self.shared);
            st.last_activity = Instant::now();
            let PendingUi { id, reply } =
                st.pending_ui
                    .remove(request_id)
                    .ok_or_else(|| ClaudeError::UnknownPermission {
                        id: request_id.to_owned(),
                    })?;
            let answer = match reply {
                Reply::Approval(choices) => json!({"value": choices.answer(&response)}),
                Reply::Ask(asked) => st.ask.answer(asked, &response),
                Reply::Form(form) => form.answer(&response),
                Reply::Dialog(dialog) => dialog
                    .answer(&response)
                    .unwrap_or_else(|| json!({"cancelled": true})),
            };
            extension_ui::response(&id, answer)
        };
        self.rpc
            .send_raw(&frame)
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "respond_permission",
                reason: e.message,
            })
    }

    /// OMP takes its approval mode only at its launch, so a new one goes on with the conversation.
    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        let refused = |reason: String| ClaudeError::Unsupported {
            feature: "set_mode",
            reason,
        };
        let mut spec = self.spec.clone();
        spec.mode_id = Some(mode_id.to_owned());
        if mode_args(&spec).map_err(refused)? == mode_args(&self.spec).map_err(refused)? {
            self.spec = spec;
            return Ok(());
        }
        let images = {
            let st = lock(&self.shared);
            if matches!(st.process_state, ClaudeProcessState::InTurn { .. }) {
                let reason = "Change approval mode once the current turn ends";
                return Err(refused(reason.to_owned()));
            }
            if let Some(file) = &st.session_file {
                spec.native_handle = Some(Value::String(file.clone()));
            }
            spec.resume_session_id = st.session_id.clone();
            spec.model = st.model.clone();
            spec.thinking_option_id = st.thinking_option_id.clone();
            st.replies.images.clone()
        };
        let next = Self::start_with(spec, self.watcher.timing).await;
        let mut old = std::mem::replace(self, next.map_err(refused)?);
        lock(&self.shared).replies.images = images;
        drain_into_buffer(&mut old.events_rx, &mut old.event_buf);
        self.event_buf = std::mem::take(&mut old.event_buf);
        if lock(&old.shared).jobs.is_some() {
            // The jobs of the old process end with it.
            self.event_buf
                .push_back(AgentStreamEvent::BackgroundWorkChanged {
                    provider: self.provider_id.clone(),
                    items: Vec::new(),
                });
        }
        old.close().await
    }

    /// Stops a background job, without holding the session until OMP has done so.
    pub fn stop_task(
        &self,
        task_id: &str,
    ) -> impl Future<Output = Result<(), String>> + Send + use<> {
        self.watcher.clone().stop_job(task_id.to_owned())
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
            self.rpc
                .request(
                    json!({ "type": "set_fast_mode", "enabled": enabled }),
                    RPC_TIMEOUT,
                )
                .await
                .map_err(|e| ClaudeError::Unsupported {
                    feature: "fast_mode",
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

    pub fn take_child_history(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<Vec<ChildHistoryEntry>>> {
        if !std::mem::take(&mut self.restores) {
            return None;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let (file, images) = {
            let st = lock(&self.shared);
            (st.session_file.clone(), st.replies.images.clone())
        };
        let (args, env) = (self.spec.args.clone(), self.spec.env.clone());
        let (provider, cwd) = (self.spec.provider_id.clone(), self.spec.cwd.clone());
        tokio::task::spawn_blocking(move || {
            if let Some(file) = file {
                let blobs = omp_blobs(&args, &env, &cwd.to_string_lossy()).ok();
                let _ = tx.send(omp_children(&provider, file.as_ref(), images, blobs));
            }
        });
        Some(rx)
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
        state.is_ok_and(|state| is_settled(&state))
    }

    /// The prompts of the session in order.
    pub async fn stored_prompts(&self) -> Result<Vec<StoredPrompt>, String> {
        let command = json!({ "type": "get_branch_messages" });
        let answer = self.rpc.request(command, RPC_TIMEOUT).await;
        let answer = answer.map_err(|error| error.message)?;
        let messages = answer["messages"].as_array().into_iter().flatten();
        let prompts = messages.filter_map(|message| {
            Some(StoredPrompt {
                id: message["entryId"].as_str()?.to_owned(),
                turn_id: None,
                text: message["text"].as_str().unwrap_or_default().to_owned(),
            })
        });
        Ok(prompts.collect())
    }

    /// Continues in a branch that ends before the prompt.
    pub async fn rewind(&mut self, message_id: &str) -> ClaudeRewindOutcome {
        let command = json!({ "type": "branch", "entryId": message_id });
        match self.rpc.request(command, RPC_TIMEOUT).await {
            // A failed branch may still have moved the session.
            Err(error) => return ClaudeRewindOutcome::Unknown(error.message),
            Ok(answer) if answer["cancelled"] == true => {
                return ClaudeRewindOutcome::NotApplied("OMP branch was cancelled".to_owned());
            }
            Ok(_) => {}
        }
        let command = json!({ "type": "get_state" });
        let state = self.rpc.request(command, RPC_TIMEOUT).await;
        let state = state.unwrap_or_default();
        let mut st = lock(&self.shared);
        let text = |key: &str| state[key].as_str().map(str::to_owned);
        if let Some(id) = text("sessionId") {
            st.session_id = Some(id);
            st.session_file = text("sessionFile");
        }
        st.process_state = ClaudeProcessState::Ready {
            session_id: st.session_id.clone(),
        };
        ClaudeRewindOutcome::Applied {
            cut: ClaudeRewindCut::AtTarget,
            new_session_id: st.session_id.clone().unwrap_or_default(),
        }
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
    cwd: Option<&std::path::Path>,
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
    let cwd = super::catalog_directory(cwd);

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

/// Whether nothing runs, waits, or can resume the session.
fn is_settled(state: &Value) -> bool {
    state["isSettled"] == true
        && state["hasPendingAsyncWork"] == false
        && state["isStreaming"] != true
        && state["isCompacting"] != true
        && state["queuedMessageCount"] == 0
}

/// The approval mode, and the models OMP uses for special work (upstream `resolveOmpLaunchMode`).
fn mode_args(spec: &ProviderLaunchSpec) -> Result<Vec<String>, String> {
    let mode = match spec.mode_id.as_deref().unwrap_or("full") {
        "full" => "yolo",
        "write" => "write",
        "ask" => "always-ask",
        mode => return Err(format!("Unsupported OMP mode '{mode}'")),
    };
    let mut args = vec!["--approval-mode".to_owned(), mode.to_owned()];
    for (option, flag) in [
        ("smolModel", "--smol"),
        ("slowModel", "--slow"),
        ("planModel", "--plan"),
    ] {
        let model = spec.provider_options.get(option).and_then(Value::as_str);
        if let Some(model) = model.filter(|model| !model.is_empty()) {
            args.extend([flag.to_owned(), model.to_owned()]);
        }
    }
    Ok(args)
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

/// What the event loop is to do after an event.
enum Handled {
    Done,
    /// The turn ends once OMP is idle.
    Ending,
    /// OMP runs no agent for the prompt.
    Local,
    /// OMP waits for this frame.
    Answer(Value),
}

/// Shows what an extension asks or tells. Returns an answer that needs no user.
fn handle_ui(
    provider: &str,
    ev: &Value,
    st: &mut OmpSharedState,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) -> Option<Value> {
    let ui_id = extension_ui::text(ev, "id")?;
    if let Some(item) = extension_ui::notification(ev) {
        let _ = tx.send(timeline_event(provider, item));
        return None;
    }
    match ev["method"].as_str() {
        Some("setStatus") => {
            if ev["statusKey"] == jobs::STATUS_KEY
                && let Some(items) = jobs::read(&ev["statusText"], st.can_stop_jobs)
                && st.jobs.as_ref() != Some(&items)
            {
                st.jobs = Some(items.clone());
                let _ = tx.send(AgentStreamEvent::BackgroundWorkChanged {
                    provider: provider.to_owned(),
                    items,
                });
            }
            return None;
        }
        // OMP gave up on a dialog.
        Some("cancel") => {
            let target = ev["targetId"].as_str()?;
            let found = st.pending_ui.iter().find(|(_, ui)| ui.id == target);
            let request_id = found.map(|(request_id, _)| request_id.clone())?;
            st.pending_ui.remove(&request_id);
            let _ = tx.send(AgentStreamEvent::PermissionResolved {
                provider: provider.to_owned(),
                request_id,
                resolution: AgentPermissionResponse::Deny {
                    selected_action_id: None,
                    message: Some("OMP closed the question.".to_owned()),
                    interrupt: None,
                },
            });
            return None;
        }
        Some("notify") => return None,
        Some("open_url") => {
            let url = ev["url"].as_str()?;
            let mut lines = vec![format!("[Open URL]({url})"), format!("URL: {url}")];
            if let Some(launch) = ev["launchUrl"].as_str() {
                lines.push(format!("Launch URL: {launch}"));
            }
            if let Some(instructions) = ev["instructions"].as_str() {
                lines.extend([String::new(), instructions.to_owned()]);
            }
            let item = assistant_message(lines.join("\n"));
            let _ = tx.send(timeline_event(provider, item));
            return None;
        }
        _ => {}
    }
    let request_id = new_id();
    let bridged = |name: &str| st.replies.bridged(name);
    let (request, reply) = if let Some((request, choices)) =
        approval::read(ev, provider, &request_id, bridged)
    {
        (request, Reply::Approval(choices))
    } else if let Some(answer) = st.ask.follow_up(ev) {
        return Some(answer);
    } else if let Some((request, asked)) = st.ask.read(ev, provider, &request_id) {
        (request, Reply::Ask(asked))
    } else if let Some((request, form)) = form::read(ev, provider, &request_id) {
        (request, Reply::Form(form))
    } else if let Some((request, dialog)) = extension_ui::read(ev, provider, "OMP", &request_id) {
        (request, Reply::Dialog(dialog))
    } else {
        // OMP would wait for an answer to a dialog nobody sees.
        return Some(json!({"cancelled": true}));
    };
    let id = ui_id.to_owned();
    st.pending_ui.insert(request_id, PendingUi { id, reply });
    let _ = tx.send(AgentStreamEvent::PermissionRequested {
        provider: provider.to_owned(),
        request: Box::new(request),
    });
    None
}

fn handle_omp_event(
    provider: &str,
    ev: &Value,
    shared: &Arc<Mutex<OmpSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) -> Handled {
    let event_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let items = {
        let mut st = lock(shared);
        st.meter.observe(ev, now_ms());
        st.ask.observe(ev);
        if st.active_turn_id.is_some() {
            // What OMP prints for a stopped job answers Paseo, not the user.
            let answers_paseo = st.stopping_jobs > 0 && jobs::is_kill_output(ev);
            if !answers_paseo && let Some(text) = st.prompt.output(ev) {
                let _ = tx.send(timeline_event(provider, assistant_message(text)));
            }
            if st.prompt.observe(ev) {
                return Handled::Local;
            }
        }
        let images = st.replies.images.clone();
        for event in st.subagents.observe(provider, ev, images.as_ref()) {
            let _ = tx.send(event);
        }
        let mut items = st.replies.items(ev);
        for item in &mut items {
            st.subagents.complete(item);
        }
        items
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
            let mut st = lock(shared);
            if let Some(answer) = handle_ui(provider, ev, &mut st, tx) {
                let ui_id = ev["id"].as_str().unwrap_or_default();
                return Handled::Answer(extension_ui::response(ui_id, answer));
            }
        }
        "message_end" if ev["message"]["role"] == "custom" => {
            let id = format!("omp-custom-{}", new_id());
            // Paseo shows the prompt of the user itself.
            if let Some(item) = custom::read(&ev["message"], id)
                && !matches!(item, AgentTimelineItem::UserMessage { .. })
            {
                let _ = tx.send(timeline_event(provider, item));
            }
        }
        "message_end" if ev["message"]["role"] == "assistant" => {
            lock(shared).last_reply = ev["message"].clone();
        }
        "agent_end" | "agent_settled" => {
            // A queued continuation or background work still belongs to the turn.
            if ev["willRetry"] == true || ev["isTerminal"] == false {
                return Handled::Done;
            }
            let mut st = lock(shared);
            if st.active_turn_id.is_none()
                && !matches!(st.process_state, ClaudeProcessState::InTurn { .. })
            {
                return Handled::Done;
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
                    return Handled::Done;
                }
                messages = json!([last_reply]);
            }
            // The end that comes last is the one that counts, and one check waits for it.
            if st.ending.replace(messages).is_none() {
                return Handled::Ending;
            }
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
    Handled::Done
}
