//! Codex app-server JSON-RPC 2.0 backend.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentModelDefinition, AgentPermissionResponse, AgentSelectOption,
    AgentSlashCommand, AgentStreamEvent, AgentTimelineItem, OptionalNullable,
    PermissionRequestKind, SearchToolCallDetail, ToolCallDetail, ToolCallStatus,
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::ProviderImageStore;
use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::session::ClaudeProcessState;

use super::common::{
    STOP_PROBE_TIMEOUT, assistant_message, compaction_item, default_provider_capabilities,
    drain_into_buffer, extract_prompt_parts, mode_changed, new_id, permission_event,
    permission_is_allow, permission_updated_input, reasoning_item, timeline_event, todo_item,
    tool_call_item, turn_canceled, turn_completed, turn_failed, turn_started,
};
use super::manifest::CODEX_MODES;
use super::session::{
    ObservedAccountUsage, ProviderCatalogData, ProviderLaunchSpec, wrapped_command,
};
use super::stdio_rpc::{JsonRpcIncoming, JsonRpcProcess};
use super::stream::{StreamedText, assistant_chunk};

pub(super) mod import;
mod rate_limit_usage;
mod rewind;

const INIT_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SQLITE_RETRIES: usize = 3;

#[derive(Clone, Debug)]
struct PendingCodexRequest {
    rpc_id: Value,
    method: String,
}

struct CodexSharedState {
    process_state: ClaudeProcessState,
    thread_id: Option<String>,
    active_turn_id: Option<String>,
    model: Option<String>,
    /// The model Codex opened the thread with, used while no model is chosen.
    thread_model: Option<String>,
    thinking_option_id: Option<String>,
    /// `None` leaves the permissions a resumed thread was saved with.
    mode_id: Option<String>,
    service_tier: Option<String>,
    /// `None` leaves the thread's own collaboration mode alone.
    plan_mode: Option<bool>,
    pending_permissions: HashMap<String, PendingCodexRequest>,
    texts: StreamedText,
    images: Option<ProviderImageStore>,
}

/// Live Codex app-server agent session.
pub struct CodexAgentSession {
    provider_id: String,
    rpc: Arc<JsonRpcProcess>,
    shared: Arc<Mutex<CodexSharedState>>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    events_tx: mpsc::UnboundedSender<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    account_usage: Option<mpsc::UnboundedReceiver<ObservedAccountUsage>>,
    bg_task: Option<tokio::task::JoinHandle<()>>,
    capabilities: AgentCapabilityFlags,
    /// What a fork of the thread is opened with.
    fork: Value,
    has_rollback: bool,
}

impl CodexAgentSession {
    pub async fn start(spec: ProviderLaunchSpec) -> Result<Self, String> {
        let executable = super::manifest::locate_executable(&spec.executable, &spec.env)?;
        let (executable, args) = wrapped_command(&spec.launch_wrap, executable, &spec.args);
        let (rpc, mut incoming_rx, user_agent) =
            spawn_and_initialize(&spec.provider_id, &executable, &args, &spec.cwd, &spec.env)
                .await?;
        let rpc = Arc::new(rpc);

        let mode_id = spec.mode_id.clone().or_else(|| {
            spec.resume_session_id
                .is_none()
                .then(|| "auto-review".to_owned())
        });
        let service_tier = spec
            .provider_options
            .get("service_tier")
            .and_then(Value::as_str)
            .filter(|s| *s != "default")
            .map(str::to_owned);
        let plan_mode = spec
            .provider_options
            .get("plan_mode")
            .and_then(Value::as_bool);

        let custom = CustomModelProvider::new(&spec.provider_id, &spec.label, &spec.env);

        let instructions = developer_instructions(&rpc, &spec).await;

        let fork;
        let response = if let Some(thread_id) = spec.resume_session_id.as_deref() {
            let mut params = json!({
                "threadId": thread_id,
                "cwd": spec.cwd.to_string_lossy(),
                "persistExtendedHistory": true,
            });
            apply_mode(&mut params, mode_id.as_deref());
            if let Some(instructions) = instructions {
                params["developerInstructions"] = Value::String(instructions);
            }
            if let Some(model) = &spec.model {
                params["model"] = Value::String(model.clone());
            }
            if let Some(tier) = &service_tier {
                params["serviceTier"] = Value::String(tier.clone());
            }
            apply_mcp_servers(&mut params, &spec.mcp_servers);
            if let Some(mut custom) = custom {
                let saved = saved_model_provider(&rpc, thread_id).await;
                custom.select(saved);
                params["modelProvider"] = json!(custom.selected);
                custom.apply(&mut params);
            }
            fork = rewind::fork_params(&params);
            let mut resumed = rpc
                .request("thread/resume", params.clone(), INIT_TIMEOUT)
                .await;
            // The agent is in use, whatever Codex was told before.
            let archived = format!("session {thread_id} is archived.");
            if resumed
                .as_ref()
                .is_err_and(|error| error.message.contains(&archived))
                && import::unarchive(&rpc, thread_id).await.is_ok()
            {
                resumed = rpc.request("thread/resume", params, INIT_TIMEOUT).await;
            }
            match resumed {
                Ok(res) => res,
                Err(e) => {
                    rpc.close().await;
                    return Err(format!("Codex thread/resume failed: {e}"));
                }
            }
        } else {
            let mut params = json!({
                "cwd": spec.cwd.to_string_lossy(),
                "persistExtendedHistory": true,
            });
            apply_mode(&mut params, mode_id.as_deref());
            if let Some(model) = &spec.model {
                params["model"] = Value::String(model.clone());
            }
            if let Some(instructions) = instructions {
                params["developerInstructions"] = Value::String(instructions);
            }
            if let Some(tier) = &service_tier {
                params["serviceTier"] = Value::String(tier.clone());
            }
            apply_mcp_servers(&mut params, &spec.mcp_servers);
            if let Some(custom) = custom {
                custom.apply(&mut params);
            }
            fork = rewind::fork_params(&params);
            match rpc.request("thread/start", params, INIT_TIMEOUT).await {
                Ok(res) => res,
                Err(e) => {
                    rpc.close().await;
                    return Err(format!("Codex thread/start failed: {e}"));
                }
            }
        };

        let thread_id = response
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| spec.resume_session_id.clone())
            .ok_or_else(|| "Codex thread response missing thread.id".to_owned())?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(CodexSharedState {
            process_state: ClaudeProcessState::Ready {
                session_id: Some(thread_id.clone()),
            },
            thread_id: Some(thread_id),
            active_turn_id: None,
            model: spec.model.clone(),
            thread_model: response["model"].as_str().map(str::to_owned),
            thinking_option_id: spec.thinking_option_id.clone(),
            mode_id,
            service_tier,
            plan_mode,
            pending_permissions: HashMap::new(),
            texts: StreamedText::default(),
            images: None,
        }));

        let shared_bg = shared.clone();
        let tx_bg = events_tx.clone();
        let provider_bg = spec.provider_id.clone();
        let (usage_tx, usage_rx) = mpsc::unbounded_channel();
        let bg_task = tokio::spawn(async move {
            while let Some(msg) = incoming_rx.recv().await {
                match msg {
                    JsonRpcIncoming::Notification { method, params }
                        if method == "account/rateLimits/updated" =>
                    {
                        if let Some(usage) = rate_limit_usage::read(&params["rateLimits"]) {
                            let _ = usage_tx.send(usage);
                        }
                    }
                    JsonRpcIncoming::Notification { method, params } => {
                        handle_codex_notification(
                            &provider_bg,
                            &method,
                            &params,
                            &shared_bg,
                            &tx_bg,
                        );
                    }
                    JsonRpcIncoming::ServerRequest { id, method, params } => {
                        handle_codex_request(&provider_bg, id, method, params, &shared_bg, &tx_bg);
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
            account_usage: Some(usage_rx),
            bg_task: Some(bg_task),
            capabilities: AgentCapabilityFlags {
                supports_rewind_conversation: true,
                ..default_provider_capabilities()
            },
            fork,
            has_rollback: rewind::has_rollback(&user_agent),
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
            .thread_id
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
        let (thread_id, model, thread_model, effort, mode_id, service_tier, plan_mode) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let tid = st
                .thread_id
                .clone()
                .ok_or_else(|| ClaudeError::InvalidState {
                    expected: "active Codex thread",
                    actual: "missing thread_id".to_owned(),
                })?;
            (
                tid,
                st.model.clone(),
                st.thread_model.clone(),
                st.thinking_option_id.clone(),
                st.mode_id.clone(),
                st.service_tier.clone(),
                st.plan_mode,
            )
        };
        let (text, images) = extract_prompt_parts(&input);
        let mut items = Vec::new();
        if !text.is_empty() {
            items.push(json!({ "type": "text", "text": text }));
        }
        for (mime_type, data) in images {
            items.push(json!({
                "type": "image",
                "url": format!("data:{mime_type};base64,{data}"),
            }));
        }
        let mut params = json!({ "threadId": thread_id, "input": items });
        if let Some(mode_id) = &mode_id {
            let (approval_policy, sandbox_type, approvals_reviewer) = map_codex_mode(mode_id);
            params["approvalPolicy"] = json!(approval_policy);
            params["approvalsReviewer"] = json!(approvals_reviewer);
            params["sandboxPolicy"] = to_sandbox_policy(sandbox_type);
        }
        let effort = effort.filter(|e| !e.is_empty() && e != "auto");
        // Codex requires a model with the mode, and takes the turn's settings from it.
        if let Some(plan) = plan_mode
            && let Some(model) = model.as_ref().or(thread_model.as_ref())
        {
            let mut settings = json!({ "model": model, "developer_instructions": null });
            if let Some(effort) = &effort {
                settings["reasoning_effort"] = json!(effort);
            }
            params["collaborationMode"] =
                json!({ "mode": if plan { "plan" } else { "default" }, "settings": settings });
        }
        if let Some(model) = model {
            params["model"] = Value::String(model);
        }
        if let Some(effort) = effort {
            params["effort"] = Value::String(effort);
        }
        if let Some(tier) = service_tier.filter(|t| t != "default") {
            params["serviceTier"] = Value::String(tier);
        }

        let res = self
            .rpc
            .request("turn/start", params, Duration::from_secs(90))
            .await
            .map_err(|e| ClaudeError::Unsupported {
                feature: "turn/start",
                reason: e.message,
            })?;
        let turn_id = res
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(new_id);
        {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.active_turn_id = Some(turn_id.clone());
            st.process_state = ClaudeProcessState::InTurn {
                session_id: st.thread_id.clone(),
            };
        }
        Ok(turn_id)
    }

    pub fn set_image_store(&mut self, store: ProviderImageStore) {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.images = Some(store);
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let (thread_id, turn_id) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (st.thread_id.clone(), st.active_turn_id.clone())
        };
        let (Some(thread_id), Some(turn_id)) = (thread_id, turn_id) else {
            return Ok(ClaudeInterruptReceipt::default());
        };
        let _ = self
            .rpc
            .request(
                "turn/interrupt",
                json!({ "threadId": thread_id, "turnId": turn_id }),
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
            .pending_permissions
            .remove(request_id)
            .ok_or_else(|| ClaudeError::UnknownPermission {
                id: request_id.to_owned(),
            })?;
        let reply = if pending.method == "item/tool/requestUserInput" {
            let answers = permission_updated_input(&response)
                .and_then(|m| m.get("answers"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            json!({ "answers": answers })
        } else {
            let decision = if permission_is_allow(&response) {
                "accept"
            } else {
                "decline"
            };
            json!({ "decision": decision })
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
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode_id = Some(mode_id.to_owned());
        let _ = self.events_tx.send(mode_changed(
            &self.provider_id,
            Some(mode_id.to_owned()),
            Vec::new(),
        ));
        Ok(())
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).model = model.map(str::to_owned);
        Ok(())
    }

    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .thinking_option_id = thinking.map(str::to_owned);
        Ok(())
    }

    pub async fn apply_options(
        &mut self,
        patch: &BTreeMap<String, Value>,
    ) -> Result<(), ClaudeError> {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(val) = patch.get("service_tier") {
            st.service_tier = val.as_str().filter(|s| *s != "default").map(str::to_owned);
        }
        if let Some(val) = patch.get("plan_mode") {
            st.plan_mode = Some(val.as_bool().unwrap_or(false));
        }
        Ok(())
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        Vec::new()
    }

    pub fn can_stop_runtime(&self) -> bool {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        !matches!(st.process_state, ClaudeProcessState::InTurn { .. })
            && st.pending_permissions.is_empty()
    }

    /// A command can leave a terminal running after its turn, in any thread Codex has loaded.
    /// An app-server that cannot tell keeps running.
    pub async fn confirm_can_stop_runtime(&self) -> bool {
        if !self.can_stop_runtime() {
            return false;
        }
        if matches!(self.process_state(), ClaudeProcessState::Exited { .. }) {
            return true;
        }
        self.has_no_terminals().await.unwrap_or(false)
    }

    async fn has_no_terminals(&self) -> Option<bool> {
        let request = async |method: &str, params: Value| {
            self.rpc
                .request(method, params, STOP_PROBE_TIMEOUT)
                .await
                .ok()
        };
        let loaded = request("thread/loaded/list", json!({})).await?;
        let mut threads = BTreeSet::from([self.session_id()?]);
        for id in loaded["data"].as_array()? {
            threads.insert(id.as_str()?.to_owned());
        }
        for thread in threads {
            let params = json!({ "threadId": thread });
            let page = request("thread/backgroundTerminals/list", params).await?;
            if !page["data"].as_array()?.is_empty() || !page["nextCursor"].is_null() {
                return Some(false);
            }
        }
        Some(true)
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

    /// The account limits Codex reports while it works.
    pub fn take_account_usage(&mut self) -> Option<mpsc::UnboundedReceiver<ObservedAccountUsage>> {
        self.account_usage.take()
    }
}

/// Discover models and modes from `codex app-server`.
pub async fn discover_codex_catalog(
    provider_id: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
) -> Result<ProviderCatalogData, String> {
    let program = command
        .first()
        .ok_or_else(|| format!("Provider '{provider_id}' has empty command"))?;
    let args = command.get(1..).unwrap_or(&[]);
    let executable = super::manifest::locate_executable(&PathBuf::from(program), env)?;
    let cwd = std::env::temp_dir();

    let (rpc, mut incoming_rx, _) =
        spawn_and_initialize(provider_id, &executable, args, &cwd, env).await?;
    let drain = tokio::spawn(async move { while incoming_rx.recv().await.is_some() {} });

    let mut models = Vec::new();
    let mut cursor: Option<String> = None;
    let mut error = None;
    for _ in 0..20 {
        let mut params = json!({});
        if let Some(c) = &cursor {
            params["cursor"] = Value::String(c.clone());
        }
        match rpc.request("model/list", params, INIT_TIMEOUT).await {
            Ok(res) => {
                if let Some(data) = res.get("data").and_then(Value::as_array) {
                    for entry in data {
                        models.push(parse_codex_model(provider_id, entry));
                    }
                }
                cursor = res
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            Err(e) => {
                error = Some(e.message);
                break;
            }
        }
    }

    rpc.close().await;
    drain.abort();

    if models.is_empty()
        && let Some(err) = error
    {
        return Err(err);
    }

    Ok(ProviderCatalogData {
        models,
        modes: CODEX_MODES.iter().map(|m| m.to_agent_mode()).collect(),
        default_mode_id: Some("auto-review".to_owned()),
        error: None,
    })
}

/// Starts an app-server. Its user agent names its version.
async fn spawn_and_initialize(
    provider_id: &str,
    executable: &std::path::Path,
    args: &[String],
    cwd: &std::path::Path,
    env: &BTreeMap<String, String>,
) -> Result<
    (
        JsonRpcProcess,
        mpsc::UnboundedReceiver<JsonRpcIncoming>,
        String,
    ),
    String,
> {
    // A configured command names the CLI, with or without the subcommand.
    let mut args = args.to_vec();
    if args.last().is_none_or(|arg| arg != "app-server") {
        args.push("app-server".to_owned());
    }
    let mut last_err = String::new();
    for attempt in 1..=MAX_SQLITE_RETRIES {
        let (rpc, incoming_rx) = JsonRpcProcess::spawn(provider_id, executable, &args, cwd, env)?;
        let res = rpc
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "codex_app_server_daemon",
                        "title": "Codex App Server Daemon",
                        "version": "0.0.0",
                    },
                    "capabilities": {
                        "experimentalApi": true,
                    },
                }),
                INIT_TIMEOUT,
            )
            .await;
        match res {
            Ok(server) => {
                let _ = rpc.notify("initialized", json!({})).await;
                let user_agent = server["userAgent"].as_str().unwrap_or_default();
                return Ok((rpc, incoming_rx, user_agent.to_owned()));
            }
            Err(err) => {
                let stderr = rpc.stderr_tail();
                rpc.close().await;
                let is_sqlite_retry = stderr.contains("failed to initialize sqlite state runtime")
                    || err
                        .message
                        .contains("failed to initialize sqlite state runtime");
                last_err = if stderr.is_empty() {
                    format!("Codex initialize failed: {}", err.message)
                } else {
                    format!("Codex initialize failed: {}\n{stderr}", err.message)
                };
                if !is_sqlite_retry || attempt == MAX_SQLITE_RETRIES {
                    return Err(last_err);
                }
            }
        }
    }
    Err(last_err)
}

/// Upstream `toSandboxPolicy`: the app-server wire form of a sandbox mode.
fn to_sandbox_policy(sandbox: &str) -> Value {
    match sandbox {
        "read-only" => json!({ "type": "readOnly" }),
        "danger-full-access" => json!({ "type": "dangerFullAccess" }),
        _ => json!({
            "type": "workspaceWrite",
            "networkAccess": false,
            "writableRoots": [],
            "excludeSlashTmp": false,
            "excludeTmpdirEnvVar": false,
        }),
    }
}

/// Upstream `buildCodexInnerConfig`: one dotted override per server keeps `-c mcp_servers.*`
/// arguments of the command. Codex splits the path at dots, so a dotted name needs the table.
fn apply_mcp_servers(params: &mut Value, servers: &BTreeMap<String, Value>) {
    if servers.is_empty() {
        return;
    }
    let converted = servers.iter().map(|(name, config)| {
        let fields: &[(&str, &str)] = if config["type"] == "stdio" {
            &[("command", "command"), ("args", "args"), ("env", "env")]
        } else {
            &[("url", "url"), ("headers", "http_headers")]
        };
        let converted: Map<String, Value> = fields
            .iter()
            .filter_map(|(from, to)| Some(((*to).to_owned(), config.get(*from)?.clone())))
            .collect();
        (name, Value::Object(converted))
    });
    let config: Map<String, Value> = if servers.keys().any(|name| name.contains('.')) {
        let table: Map<String, Value> = converted
            .map(|(name, config)| (name.clone(), config))
            .collect();
        Map::from_iter([("mcp_servers".to_owned(), Value::Object(table))])
    } else {
        converted
            .map(|(name, config)| (format!("mcp_servers.{name}"), config))
            .collect()
    };
    params["config"] = Value::Object(config);
}

const BUILTIN_MODEL_PROVIDERS: &[&str] = &[
    "openai",
    "ollama",
    "lmstudio",
    "amazon-bedrock",
    "amazon-bedrock-runtime",
    "gcp",
];

/// The model provider of a derived provider with its own endpoint (upstream
/// `buildCodexCustomProviderConfig`).
struct CustomModelProvider {
    selected: String,
    /// The id for new threads, and the one that older versions gave theirs.
    providers: Map<String, Value>,
}

impl CustomModelProvider {
    fn new(id: &str, label: &str, env: &BTreeMap<String, String>) -> Option<Self> {
        if id == "codex" {
            return None;
        }
        let url = env.get("OPENAI_BASE_URL")?.trim();
        if url.is_empty() {
            return None;
        }
        let url = url.trim_end_matches('/');
        let suffix = if url.ends_with("/v1") { "" } else { "/v1" };
        let mut config = json!({
            "name": label,
            "base_url": format!("{url}{suffix}"),
            "wire_api": "responses",
        });
        if env
            .get("OPENAI_API_KEY")
            .is_some_and(|key| !key.trim().is_empty())
        {
            config["env_key"] = json!("OPENAI_API_KEY");
            config["requires_openai_auth"] = json!(false);
        }
        // Provider ids have no colon, so this one cannot be a built-in or older id.
        let selected = format!("paseo:{id}");
        let mut providers = Map::from_iter([(selected.clone(), config.clone())]);
        if !BUILTIN_MODEL_PROVIDERS.contains(&id) {
            providers.insert(id.to_owned(), config);
        }
        Some(Self {
            selected,
            providers,
        })
    }

    /// Keeps the provider of a saved thread when it is one of these.
    fn select(&mut self, saved: Option<String>) {
        if let Some(saved) = saved.filter(|saved| self.providers.contains_key(saved)) {
            self.selected = saved;
        }
    }

    fn apply(self, params: &mut Value) {
        params["config"]["model_provider"] = Value::String(self.selected);
        params["config"]["model_providers"] = Value::Object(self.providers);
    }
}

async fn saved_model_provider(rpc: &JsonRpcProcess, thread_id: &str) -> Option<String> {
    let params = json!({ "threadId": thread_id, "includeTurns": false });
    let response = rpc.request("thread/read", params, CONTROL_TIMEOUT).await;
    let provider = response.ok()?["thread"]["modelProvider"].take();
    provider.as_str().map(str::to_owned)
}

/// Upstream `threadDeveloperInstructions`. Codex uses a thread's instructions in place of the ones
/// in its config, so these carry the configured ones ahead of them.
async fn developer_instructions(rpc: &JsonRpcProcess, spec: &ProviderLaunchSpec) -> Option<String> {
    let own = spec.system_prompt.as_deref().map(str::trim);
    let own = own.filter(|prompt| !prompt.is_empty())?;
    let params = json!({ "cwd": spec.cwd.to_string_lossy() });
    let config = rpc.request("config/read", params, CONTROL_TIMEOUT).await;
    let config = config.unwrap_or_default();
    let configured = config
        .pointer("/config/developer_instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty());
    Some(match configured {
        Some(configured) => format!("{configured}\n\n{own}"),
        None => own.to_owned(),
    })
}

fn apply_mode(params: &mut Value, mode_id: Option<&str>) {
    let Some(mode_id) = mode_id else { return };
    let (approval_policy, sandbox, approvals_reviewer) = map_codex_mode(mode_id);
    params["approvalPolicy"] = json!(approval_policy);
    params["sandbox"] = json!(sandbox);
    params["approvalsReviewer"] = json!(approvals_reviewer);
}

fn map_codex_mode(mode_id: &str) -> (&'static str, &'static str, &'static str) {
    match mode_id {
        "auto" => ("on-request", "workspace-write", "user"),
        "full-access" => ("never", "danger-full-access", "user"),
        _ => ("on-request", "workspace-write", "auto_review"),
    }
}

fn parse_codex_model(provider_id: &str, entry: &Value) -> AgentModelDefinition {
    let id = entry
        .get("model")
        .or_else(|| entry.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let label = entry
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let default_effort = entry
        .get("defaultReasoningEffort")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let thinking_options = entry
        .get("supportedReasoningEfforts")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|e| {
                    let effort = e
                        .get("reasoningEffort")
                        .or_else(|| e.get("id"))
                        .and_then(Value::as_str)?;
                    Some(AgentSelectOption {
                        id: effort.to_owned(),
                        label: effort.to_owned(),
                        description: e
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        is_default: (default_effort.as_deref() == Some(effort)).then_some(true),
                        metadata: None,
                    })
                })
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());

    AgentModelDefinition {
        provider: provider_id.to_owned(),
        id,
        aliases: None,
        is_selectable: None,
        label,
        description: entry
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        is_default: entry.get("isDefault").and_then(Value::as_bool),
        metadata: None,
        context_window_max_tokens: entry.get("contextWindow").and_then(Value::as_u64),
        thinking_options,
        default_thinking_option_id: default_effort,
        legacy: None,
    }
}

fn handle_codex_notification(
    provider: &str,
    method: &str,
    params: &Value,
    shared: &Arc<Mutex<CodexSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    match method {
        "turn/started" => {
            let turn_id = params
                .pointer("/turn/id")
                .or_else(|| params.get("turnId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.active_turn_id.clone_from(&turn_id);
                st.process_state = ClaudeProcessState::InTurn {
                    session_id: st.thread_id.clone(),
                };
            }
            let _ = tx.send(turn_started(provider, turn_id));
        }
        "turn/completed" => {
            let turn = params.get("turn").unwrap_or(&Value::Null);
            let turn_id = turn
                .get("id")
                .or_else(|| params.get("turnId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let status = turn
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                st.active_turn_id = None;
                st.process_state = ClaudeProcessState::Ready {
                    session_id: st.thread_id.clone(),
                };
            }
            match status {
                "interrupted" => {
                    let _ = tx.send(turn_canceled(provider, turn_id, "interrupted"));
                }
                "failed" => {
                    let error = turn
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex turn failed")
                        .to_owned();
                    let _ = tx.send(turn_failed(provider, turn_id, error, None));
                }
                _ => {
                    let _ = tx.send(turn_completed(provider, turn_id));
                }
            }
        }
        "item/agentMessage/delta" => {
            let item_id = params
                .get("itemId")
                .and_then(Value::as_str)
                .unwrap_or("assistant");
            let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
            if delta.is_empty() {
                return;
            }
            let text = {
                let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
                let started = !st.texts.sent(item_id).trim().is_empty();
                st.texts.push(item_id, delta);
                if started {
                    Some(delta.to_owned())
                } else {
                    // Blank text cannot start a row, so it goes out with the first words.
                    Some(st.texts.sent(item_id).to_owned()).filter(|text| !text.trim().is_empty())
                }
            };
            if let Some(text) = text {
                let item = assistant_chunk(text, Some(item_id.to_owned()));
                let _ = tx.send(timeline_event(provider, item));
            }
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            let item_id = params
                .get("itemId")
                .and_then(Value::as_str)
                .unwrap_or("reasoning");
            let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
            if delta.is_empty() {
                return;
            }
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .texts
                .push(item_id, delta);
            let _ = tx.send(timeline_event(provider, reasoning_item(delta.to_owned())));
        }
        "item/started" | "item/completed" => {
            let completed = method == "item/completed";
            // Only a finished item has its images.
            if completed
                && let Some(item) = params.get("item")
                && matches!(
                    item["type"].as_str(),
                    Some("imageView" | "imageGeneration" | "mcpToolCall")
                )
            {
                let images = shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .images
                    .clone();
                for item in import::timeline_items(item, images.as_ref()) {
                    let _ = tx.send(timeline_event(provider, item));
                }
            } else if let Some(item) = params.get("item")
                && let Some(mapped) = map_codex_item(item, completed)
                && let Some(mapped) = unsent_part(item, mapped, completed, shared)
            {
                let _ = tx.send(timeline_event(provider, mapped));
            }
        }
        "turn/plan/updated" => {
            if let Some(steps) = params.get("plan").and_then(Value::as_array) {
                let items = steps
                    .iter()
                    .map(|s| {
                        let status = s.get("status").and_then(Value::as_str).unwrap_or("pending");
                        let text = s
                            .get("step")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        todo_item(text, status, None)
                    })
                    .collect();
                let _ = tx.send(timeline_event(provider, AgentTimelineItem::Todo { items }));
            }
        }
        _ => {}
    }
}

/// What a reported item adds to the timeline. Text arrives as deltas, so a finished item adds
/// only what they left out.
fn unsent_part(
    item: &Value,
    mut mapped: AgentTimelineItem,
    completed: bool,
    shared: &Mutex<CodexSharedState>,
) -> Option<AgentTimelineItem> {
    let is_reply = matches!(mapped, AgentTimelineItem::AssistantMessage { .. });
    if let AgentTimelineItem::AssistantMessage { text, .. }
    | AgentTimelineItem::Reasoning { text } = &mut mapped
    {
        if !completed {
            return None;
        }
        let id = item["id"].as_str().unwrap_or_default();
        let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
        if st.texts.sent(id).trim().is_empty() {
            st.texts.remove(id);
        }
        match st.texts.advance(id, text) {
            Some(rest) => *text = rest,
            // The finished thought joins its parts with line breaks that the deltas lack.
            None if !is_reply => text.clear(),
            None => {}
        }
        st.texts.remove(id);
        if text.is_empty() {
            return None;
        }
    }
    Some(mapped)
}

fn map_codex_item(item: &Value, completed: bool) -> Option<AgentTimelineItem> {
    let id = item.get("id").and_then(Value::as_str).map(str::to_owned);
    let kind = item.get("type").and_then(Value::as_str)?;
    let status = if completed {
        if item.get("status").and_then(Value::as_str) == Some("failed") {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        }
    } else {
        ToolCallStatus::Running
    };
    match kind {
        "agentMessage" => {
            let text = item.get("text").and_then(Value::as_str)?.to_owned();
            Some(assistant_chunk(text, id))
        }
        "reasoning" => {
            let text = ["summary", "content"].into_iter().find_map(|key| {
                let parts: Vec<&str> = item[key]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                Some(parts.join("\n")).filter(|text| !text.is_empty())
            })?;
            Some(reasoning_item(text))
        }
        "commandExecution" => {
            let command = item
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let output = item
                .get("aggregatedOutput")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let exit_code = match item.get("exitCode").and_then(Value::as_f64) {
                Some(c) => OptionalNullable::Value(c),
                None => OptionalNullable::Missing,
            };
            let call_id = id.unwrap_or_else(new_id);
            Some(tool_call_item(
                call_id,
                "shell".to_owned(),
                status,
                ToolCallDetail::Shell {
                    command,
                    cwd: None,
                    output,
                    exit_code,
                },
                None,
            ))
        }
        "fileChange" => {
            let changes = item.get("changes").cloned().unwrap_or_else(|| json!([]));
            let call_id = id.unwrap_or_else(new_id);
            Some(tool_call_item(
                call_id,
                "file_change".to_owned(),
                status,
                ToolCallDetail::Unknown {
                    input: changes,
                    output: Value::Null,
                },
                None,
            ))
        }
        "mcpToolCall" => {
            let name = item
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("mcp")
                .to_owned();
            let call_id = id.unwrap_or_else(new_id);
            let error = item
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(tool_call_item(
                call_id,
                name,
                status,
                ToolCallDetail::Unknown {
                    input: item.get("arguments").cloned().unwrap_or(Value::Null),
                    output: item.get("result").cloned().unwrap_or(Value::Null),
                },
                error,
            ))
        }
        "webSearch" => {
            let query = item
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let call_id = id.unwrap_or_else(new_id);
            Some(tool_call_item(
                call_id,
                "web_search".to_owned(),
                status,
                ToolCallDetail::Search(Box::new(SearchToolCallDetail {
                    query,
                    tool_name: None,
                    content: None,
                    file_paths: None,
                    web_results: None,
                    annotations: None,
                    num_files: None,
                    num_matches: None,
                    duration_ms: None,
                    duration_seconds: None,
                    truncated: None,
                    mode: None,
                })),
                None,
            ))
        }
        "contextCompaction" => Some(compaction_item(!completed, None)),
        _ => None,
    }
}

fn handle_codex_request(
    provider: &str,
    rpc_id: Value,
    method: String,
    params: Value,
    shared: &Arc<Mutex<CodexSharedState>>,
    tx: &mpsc::UnboundedSender<AgentStreamEvent>,
) {
    let request_id = new_id();
    let (name, kind, description) = match method.as_str() {
        "item/commandExecution/requestApproval" | "execCommandApproval" => (
            "shell".to_owned(),
            PermissionRequestKind::Tool,
            params
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
        "item/fileChange/requestApproval" | "applyPatchApproval" => (
            "file_change".to_owned(),
            PermissionRequestKind::Tool,
            params
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
        "item/tool/requestUserInput" => (
            "ask_user".to_owned(),
            PermissionRequestKind::Question,
            params
                .pointer("/questions/0/question")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
        _ => (method.clone(), PermissionRequestKind::Tool, None),
    };

    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending_permissions
        .insert(request_id.clone(), PendingCodexRequest { rpc_id, method });

    let _ = tx.send(permission_event(
        provider,
        request_id,
        name,
        kind,
        description,
        params,
    ));
}
