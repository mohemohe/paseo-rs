//! Sessions of OpenCode 2, whose API differs from the one of OpenCode 1 (upstream `opencode/v2`).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paseo_protocol::{
    AgentCapabilityFlags, AgentMode, AgentModelDefinition, AgentPermissionRequest,
    AgentPermissionResponse, AgentSlashCommand, AgentStreamEvent, ProviderSessionConfig,
    SlashCommandKind,
};
use serde_json::{Value, json};
use tokio::process::Child;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use super::super::common::{
    STOP_PROBE_TIMEOUT, default_provider_capabilities, drain_into_buffer, is_paseo_mcp,
    mode_changed, new_id, turn_started,
};
use super::super::manifest::{AUTO_ACCEPT, auto_accept, opencode_option_controls};
use super::super::session::{ProviderLaunchSpec, StoredPrompt};
use super::options::permission_rules;
use super::{
    HTTP_TIMEOUT, HttpTarget, Server, opencode_mcp_config, parse_agents_as_modes, parse_v2_models,
    refuse_mcp_servers, stop, url_encode,
};
use crate::control::ClaudeInterruptReceipt;
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome};
use crate::session::ClaudeProcessState;
use crate::{ChildHistoryEntry, ProviderImageStore};

mod bridge;
mod children;
pub(super) mod history;
mod prompt;
mod requests;
pub(in super::super) mod service;
mod shells;
mod structured;
pub(super) mod timeline;
mod worker;

use bridge::Bridge;
use prompt::Prepared;
use requests::Requests;
pub(super) use timeline::detail as tool_detail;

/// What upstream calls it too, so that either daemon knows the prompts of the other.
const PROMPT_MARK: &str = "paseoClientMessageId";
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_NEEDS_BRIDGE: &str = "Remote OpenCode requires PASEO_OPENCODE_BRIDGE_URL pointing to a reachable Paseo bridge tunnel and the Paseo plugin installed on the server";
/// How long a stop waits for the turn to end.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// A request the server answered with an error.
struct Refusal {
    status: Option<u16>,
    /// The kind of the error.
    tag: Option<String>,
    message: String,
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        refusal.message
    }
}

#[derive(Clone)]
struct Api {
    target: HttpTarget,
    /// The query that names the directory of the session.
    location: String,
}

impl Api {
    fn new(target: HttpTarget, directory: &Path) -> Self {
        let directory = url_encode(&directory.to_string_lossy());
        let location = format!("location%5Bdirectory%5D={directory}");
        Self { target, location }
    }

    fn at(&self, directory: &str) -> Self {
        Self::new(self.target.clone(), Path::new(directory))
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, Refusal> {
        let path = format!("/api{path}");
        let sent = self.target.request_raw(method, &path, body, timeout).await;
        let (status, text) = sent.map_err(|message| Refusal {
            status: None,
            tag: None,
            message,
        })?;
        let answer: Option<Value> = serde_json::from_str(&text).ok();
        if status >= 400 {
            let message = answer.as_ref().and_then(|error| {
                let message = error["message"].as_str();
                message.or_else(|| error["data"]["message"].as_str())
            });
            return Err(Refusal {
                status: Some(status),
                tag: answer
                    .as_ref()
                    .and_then(|error| error["_tag"].as_str())
                    .map(str::to_owned),
                message: message.map_or_else(
                    || format!("OpenCode {method} {path} returned HTTP {status}: {text}"),
                    str::to_owned,
                ),
            });
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        answer.ok_or_else(|| Refusal {
            status: None,
            tag: None,
            message: format!("Invalid JSON from OpenCode {path}"),
        })
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        Ok(self.call("GET", path, None, HTTP_TIMEOUT).await?)
    }

    /// The `data` of an answer.
    async fn data(&self, path: &str) -> Result<Value, String> {
        Ok(self.get(path).await?["data"].take())
    }

    /// A list that belongs to the directory.
    async fn listed(&self, path: &str) -> Result<Vec<Value>, String> {
        match self.data(&format!("{path}?{}", self.location)).await? {
            Value::Array(rows) => Ok(rows),
            _ => Ok(Vec::new()),
        }
    }

    /// The sessions that this one started.
    async fn children(&self, parent: &str, timeout: Duration) -> Result<Vec<Value>, String> {
        let mut children = Vec::new();
        let mut query = format!("parentID={}", url_encode(parent));
        loop {
            let path = format!("/session?limit=100&{query}");
            let mut page = self.call("GET", &path, None, timeout).await?;
            if let Value::Array(rows) = page["data"].take() {
                children.extend(rows);
            }
            let Some(next) = page["cursor"]["next"].as_str() else {
                return Ok(children);
            };
            query = format!("cursor={}", url_encode(next));
        }
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let answer = self.call("POST", path, Some(&body), HTTP_TIMEOUT).await?;
        Ok(answer)
    }

    /// The plugins of a directory load after the first request for it, and commands, skills and
    /// providers with them. Until then the list is empty.
    async fn ready(&self) -> Result<(), String> {
        let deadline = Instant::now() + READY_TIMEOUT;
        while self.listed("/plugin").await?.is_empty() {
            if Instant::now() >= deadline {
                return Err("OpenCode did not load the workspace in time".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    async fn commands(&self) -> Result<Vec<AgentSlashCommand>, String> {
        let (commands, skills) = tokio::try_join!(self.listed("/command"), self.listed("/skill"))?;
        let command = |name: &str, description: &str, kind| AgentSlashCommand {
            name: name.to_owned(),
            description: description.to_owned(),
            argument_hint: String::new(),
            kind: Some(kind),
        };
        let mut all: Vec<AgentSlashCommand> = Vec::new();
        for name in ["compact", "summarize"] {
            let description = "Compact the current session";
            all.push(command(name, description, SlashCommandKind::Command));
        }
        let configured = commands
            .iter()
            .map(|row| (&row["name"], row, SlashCommandKind::Command));
        let skills = skills
            .iter()
            .map(|row| (&row["id"], row, SlashCommandKind::Skill));
        for (name, row, kind) in configured.chain(skills) {
            if let Some(name) = name.as_str()
                && !all.iter().any(|own| own.name == name)
            {
                let description = row["description"].as_str().unwrap_or_default();
                all.push(command(name, description, kind));
            }
        }
        Ok(all)
    }
}

/// The models and modes of OpenCode 2.
pub(super) async fn catalog(
    provider: &str,
    server: &Server,
    cwd: &Path,
) -> Result<(Vec<AgentModelDefinition>, Vec<AgentMode>), String> {
    let api = Api::new(server.target.clone(), cwd);
    api.ready().await?;
    if server.service {
        bridge::refresh(&api).await;
    }
    if api.listed("/provider").await?.is_empty() {
        return Err(
            "OpenCode has no connected providers. Authenticate using `opencode auth login`."
                .to_owned(),
        );
    }
    let (models, agents) = tokio::try_join!(api.listed("/model"), api.listed("/agent"))?;
    let models = parse_v2_models(provider, &json!(models));
    Ok((models, parse_agents_as_modes(&json!(agents))))
}

pub(super) async fn commands(
    server: &Server,
    cwd: &Path,
) -> Result<Vec<AgentSlashCommand>, String> {
    let api = Api::new(server.target.clone(), cwd);
    api.ready().await?;
    api.commands().await
}

/// How an execution ended.
#[derive(Clone, Debug, PartialEq)]
enum End {
    Completed,
    Interrupted,
    Failed { error: String, code: Option<String> },
}

struct Turn {
    id: String,
    /// The start of the turn was reported.
    announced: bool,
    /// OpenCode took the prompt.
    accepted: bool,
    /// OpenCode said that it works on the turn.
    executing: bool,
    /// The user stopped the turn or refused what it asked for.
    stopping: bool,
    /// OpenCode stores the text of a command as a prompt of its own making.
    command: bool,
    /// The JSON schema of its final answer.
    schema: Option<Value>,
    end: Option<End>,
    /// When the session last became idle before the turn.
    idle_before: Option<f64>,
}

impl Turn {
    fn new(idle_before: Option<f64>) -> Self {
        Self {
            id: new_id(),
            announced: false,
            accepted: false,
            executing: false,
            stopping: false,
            command: false,
            schema: None,
            end: None,
            idle_before,
        }
    }
}

/// Names the prompt as one of Paseo's, which shows it itself, with the schema of its answer.
fn marked(mut prompt: Value, schema: Option<&Value>) -> Value {
    prompt["metadata"] = json!({ PROMPT_MARK: new_id() });
    if let Some(schema) = schema {
        prompt["metadata"][structured::SCHEMA] = schema.clone();
    }
    prompt
}

struct State {
    /// The session closes or its server is gone.
    stopped: Option<ClaudeProcessState>,
    turn: Option<Turn>,
    /// The provider and the id of the model.
    model: Option<(String, String)>,
    variant: Option<String>,
    mode_id: Option<String>,
    /// Counts the changes of the model and the mode, so that an older read can not undo one.
    revision: u64,
    /// The session and its subagents.
    family: HashSet<String>,
    requests: Requests,
    auto_accept: bool,
    commands: Vec<AgentSlashCommand>,
    images: Option<ProviderImageStore>,
}

impl State {
    fn model_ref(&self) -> Option<Value> {
        let (provider, id) = self.model.as_ref()?;
        Some(model_ref(provider, id, self.variant.as_deref()))
    }
}

struct Shared {
    provider: String,
    session: String,
    api: Api,
    /// `None` for a server that Paseo did not start.
    child: Option<Mutex<Option<Child>>>,
    /// Whether it is the service of the user, which ends when OpenCode wants it to.
    service: bool,
    state: Mutex<State>,
    /// Asks the worker to look at the session now.
    wake: Notify,
    events: mpsc::UnboundedSender<AgentStreamEvent>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, event: AgentStreamEvent) {
        let _ = self.events.send(event);
    }

    /// The path of the session, with `rest` after it.
    fn path(&self, rest: &str) -> String {
        session_path(&self.session, rest)
    }

    fn announce(&self, turn: &mut Turn) {
        if !std::mem::replace(&mut turn.announced, true) {
            self.emit(turn_started(&self.provider, Some(turn.id.clone())));
        }
    }

    fn resolved(&self, request_id: String, resolution: AgentPermissionResponse) {
        self.emit(AgentStreamEvent::PermissionResolved {
            provider: self.provider.clone(),
            request_id,
            resolution,
        });
    }

    /// Answers a request, and returns the session that asked.
    async fn answer(&self, id: &str, response: AgentPermissionResponse) -> Result<String, String> {
        let reply = self.state().requests.reply(id, &response)?;
        let path = session_path(&reply.session, &reply.path);
        let body = reply.body.as_ref();
        let sent = self.api.call(reply.method, &path, body, HTTP_TIMEOUT).await;
        let resolution = match sent {
            Ok(_) => response,
            Err(refusal) if refusal.status == Some(404) => requests::dropped(),
            Err(refusal) => {
                self.state().requests.retry(id);
                return Err(refusal.message);
            }
        };
        if self.state().requests.settle(id) {
            self.resolved(id.to_owned(), resolution);
        }
        Ok(reply.session)
    }

    /// Allows what a tool asks for. The user is asked when that fails.
    async fn accept(&self, request: AgentPermissionRequest) {
        if let Err(error) = self.answer(&request.id, requests::allowed()).await {
            eprintln!("OpenCode did not take an automatic approval: {error}");
            self.emit(AgentStreamEvent::PermissionRequested {
                provider: self.provider.clone(),
                request: Box::new(request),
            });
        }
    }

    /// The exit code of the server, when it exited.
    fn exited(&self) -> Option<Option<i32>> {
        let mut child = self
            .child
            .as_ref()?
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let status = child.as_mut()?.try_wait().ok()??;
        Some(status.code())
    }
}

fn session_path(session: &str, rest: &str) -> String {
    format!("/session/{}{rest}", url_encode(session))
}

/// Without a variant OpenCode picks its own.
fn model_ref(provider: &str, id: &str, variant: Option<&str>) -> Value {
    let mut model = json!({"providerID": provider, "id": id});
    if let Some(variant) = variant {
        model["variant"] = json!(variant);
    }
    model
}

fn split_model(model: &str) -> Result<(String, String), String> {
    let (provider, id) = model
        .split_once('/')
        .filter(|(provider, id)| !provider.is_empty() && !id.is_empty())
        .ok_or("OpenCode model must be provider/model")?;
    Ok((provider.to_owned(), id.to_owned()))
}

/// The provider and the id in a model that OpenCode reports.
fn model_id(model: &Value) -> Option<(String, String)> {
    let field = |key: &str| model[key].as_str().map(str::to_owned);
    field("providerID").zip(field("id"))
}

async fn default_model(api: &Api) -> Result<Option<(String, String)>, String> {
    let model = api
        .data(&format!("/model/default?{}", api.location))
        .await?;
    Ok(model_id(&model))
}

fn chosen_variant(thinking: Option<&str>) -> Option<String> {
    thinking
        .filter(|variant| !variant.is_empty() && *variant != "default")
        .map(str::to_owned)
}

/// The MCP servers go to OpenCode itself, since only this session uses the server.
async fn add_mcp_servers(
    api: &Api,
    spec: &ProviderLaunchSpec,
    takes: impl Fn(&Value) -> bool,
) -> Result<(), String> {
    let servers = || spec.mcp_servers.iter().filter(|(_, config)| takes(config));
    for (name, config) in servers() {
        let mut config = opencode_mcp_config(config);
        if let Some(config) = config.as_object_mut() {
            config.remove("enabled");
        }
        let path = format!("/experimental/mcp/{}?{}", url_encode(name), api.location);
        let body = json!({"config": config});
        let added = api.call("PUT", &path, Some(&body), HTTP_TIMEOUT).await;
        refused_mcp(spec, name, added.err().map(String::from))?;
    }
    let deadline = Instant::now() + READY_TIMEOUT;
    while servers().next().is_some() {
        let listed = api.listed("/mcp").await?;
        let own = || {
            listed.iter().filter_map(|server| {
                let name = server["name"].as_str()?;
                let status = &server["status"];
                servers()
                    .any(|(own, _)| own == name)
                    .then_some((name, status))
            })
        };
        if own().any(|(_, status)| status["status"] == "pending") && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        for (name, status) in own().filter(|(_, status)| status["status"] == "failed") {
            let error = status["error"].as_str().unwrap_or("The server failed");
            refused_mcp(spec, name, Some(error.to_owned()))?;
        }
        break;
    }
    Ok(())
}

/// An agent still works without Paseo's own tools, but not without a server of the user.
fn refused_mcp(spec: &ProviderLaunchSpec, name: &str, error: Option<String>) -> Result<(), String> {
    match error {
        Some(error) if spec.mcp_servers.get(name).is_some_and(is_paseo_mcp) => {
            eprintln!("OpenCode did not accept Paseo's MCP server: {error}");
            Ok(())
        }
        Some(error) => Err(format!(
            "Failed to add OpenCode MCP server '{name}': {error}"
        )),
        None => Ok(()),
    }
}

/// Opens the session that the spec names, or a new one. Returns its state.
async fn open_session(api: &Api, spec: &ProviderLaunchSpec) -> Result<Value, String> {
    let model = spec.model.as_deref().filter(|model| !model.is_empty());
    let mut model = model.map(split_model).transpose()?;
    let variant = chosen_variant(spec.thinking_option_id.as_deref());
    let to_ref = |(provider, id): (String, String)| model_ref(&provider, &id, variant.as_deref());
    let agent = spec.mode_id.as_deref().filter(|mode| !mode.is_empty());
    let agent = agent.unwrap_or("build");
    let rules = permission_rules(spec, timeline::tool_name).into_iter();
    let rules = rules.map(|rule| {
        let action = match rule.permission.as_str() {
            "bash" => "shell",
            "task" => "subagent",
            own => own,
        };
        json!({"action": action, "resource": rule.pattern, "effect": rule.action})
    });
    let rules: Vec<Value> = rules.collect();
    let Some(id) = spec.resume_session_id.as_deref() else {
        let mut body = json!({
            "agent": agent,
            "location": {"directory": spec.cwd.to_string_lossy()},
        });
        if let Some(model) = model {
            body["model"] = to_ref(model);
        }
        if !rules.is_empty() {
            body["permissions"] = json!(rules);
        }
        let created = api.post("/session", body).await;
        return created
            .map(|mut created| created["data"].take())
            .map_err(|error| format!("OpenCode session create failed: {error}"));
    };
    let mut info = api
        .data(&session_path(id, ""))
        .await
        .map_err(|error| format!("OpenCode resume failed: {error}"))?;
    // The settings may have changed since, also back to the defaults.
    if info["permissions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        != rules
    {
        let body = json!({ "permissions": rules });
        api.call("PATCH", &session_path(id, ""), Some(&body), HTTP_TIMEOUT)
            .await?;
    }
    if info["agent"] != agent {
        let body = json!({"agent": agent});
        api.post(&session_path(id, "/agent"), body).await?;
        info["agent"] = json!(agent);
    }
    let differs = |model: &Value| {
        ["providerID", "id", "variant"]
            .into_iter()
            .any(|key| model[key] != info["model"][key])
    };
    let own = model_id(&info["model"]);
    if model.is_none() && own.is_some() {
        model = default_model(api).await?.or(own);
    }
    if let Some(model) = model.map(to_ref).filter(differs) {
        let body = json!({"model": model});
        api.post(&session_path(id, "/model"), body).await?;
        info["model"] = model;
    }
    Ok(info)
}

/// Gives the session its instructions, and takes back those of an earlier start.
async fn set_instructions(
    api: &Api,
    session: &str,
    spec: &ProviderLaunchSpec,
) -> Result<(), String> {
    let path = format!(
        "/experimental/session/{}/instructions/entries/paseo",
        url_encode(session)
    );
    let system = spec.system_prompt.as_deref().unwrap_or_default();
    if !system.trim().is_empty() {
        let body = json!({"value": system});
        api.call("PUT", &path, Some(&body), HTTP_TIMEOUT).await?;
    } else if spec.resume_session_id.is_some() {
        // There may be none.
        let _ = api.call("DELETE", &path, None, HTTP_TIMEOUT).await;
    }
    Ok(())
}

fn unsupported(feature: &'static str) -> impl Fn(String) -> ClaudeError {
    move |reason| ClaudeError::Unsupported { feature, reason }
}

pub struct OpenCodeV2Session {
    shared: Arc<Shared>,
    events_rx: mpsc::UnboundedReceiver<AgentStreamEvent>,
    event_buf: VecDeque<AgentStreamEvent>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// How the server uses the tools of the agent, unless it connects to them itself.
    bridge: Option<Bridge>,
    /// The server may load it again while it runs.
    _plugin: Option<service::Plugin>,
    child_history: Option<mpsc::UnboundedReceiver<Vec<ChildHistoryEntry>>>,
}

impl OpenCodeV2Session {
    pub(in super::super) async fn start(
        spec: ProviderLaunchSpec,
        server: Server,
    ) -> Result<Self, String> {
        let Server {
            target,
            child,
            service,
            plugin,
            ..
        } = server;
        let api = Api::new(target, &spec.cwd);
        api.ready().await?;
        let bridge = if child.is_some() {
            let bridge = if plugin.is_some() {
                let bridge = Bridge::start(&api, &spec, is_paseo_mcp, None, None).await;
                bridge.inspect_err(|error| eprintln!("{error}"))
            } else {
                Err(String::new())
            };
            add_mcp_servers(&api, &spec, |config| {
                bridge.is_err() || !is_paseo_mcp(config)
            })
            .await?;
            bridge.ok()
        } else {
            let advertised = bridge::advertised_url(&spec.env)?;
            let local = api.target.is_local();
            if service || advertised.is_some() || bridge::is_available(&api).await {
                // Another machine has an environment of its own.
                let environment =
                    local.then(|| json!(crate::login_shell::launch_env(spec.env.clone())));
                let bridge = Bridge::start(&api, &spec, |_| true, environment, advertised);
                Some(bridge.await?)
            } else if local {
                refuse_mcp_servers(&spec)?;
                None
            } else {
                refuse_mcp_servers(&spec).map_err(|_| REMOTE_NEEDS_BRIDGE)?;
                None
            }
        };
        let info = open_session(&api, &spec).await?;
        let session = info["id"]
            .as_str()
            .ok_or("OpenCode session create response missing id")?
            .to_owned();
        if let Some(bridge) = &bridge {
            let bound = async {
                bridge.bind(&session).await?;
                bridge.prepare(&session).await
            };
            if let Err(error) = bound.await {
                bridge.close(&session).await;
                if spec.resume_session_id.is_none() {
                    let path = session_path(&session, "");
                    let _ = api.call("DELETE", &path, None, HTTP_TIMEOUT).await;
                }
                return Err(error);
            }
        }
        set_instructions(&api, &session, &spec).await?;
        let commands = api.commands().await?;

        let (events, events_rx) = mpsc::unbounded_channel();
        let model = &info["model"];
        let field = |value: &Value| value.as_str().map(str::to_owned);
        let shared = Arc::new(Shared {
            provider: spec.provider_id,
            session: session.clone(),
            api,
            child: child.map(|child| Mutex::new(Some(child))),
            service,
            state: Mutex::new(State {
                stopped: None,
                turn: None,
                model: model_id(model),
                variant: chosen_variant(model["variant"].as_str()),
                mode_id: field(&info["agent"]),
                revision: 0,
                family: HashSet::from([session]),
                requests: Requests::default(),
                auto_accept: auto_accept(&spec.provider_options),
                commands,
                images: None,
            }),
            wake: Notify::new(),
            events,
        });
        let servers = spec.mcp_servers.into_keys().collect();
        let (ready, started) = oneshot::channel();
        let (history, child_history) = mpsc::unbounded_channel();
        let tasks = worker::spawn(&shared, info, servers, ready, history).await?;
        let session = Self {
            shared,
            events_rx,
            event_buf: VecDeque::new(),
            tasks,
            bridge,
            _plugin: plugin,
            child_history: Some(child_history),
        };
        // Until the stream runs, a prompt could end unseen.
        match tokio::time::timeout(READY_TIMEOUT, started).await {
            Ok(Ok(())) => Ok(session),
            _ => Err("OpenCode did not open its event stream".to_owned()),
        }
    }

    pub fn provider_id(&self) -> &str {
        &self.shared.provider
    }

    pub fn process_state(&self) -> ClaudeProcessState {
        let state = self.shared.state();
        let session_id = Some(self.shared.session.clone());
        match (&state.stopped, &state.turn) {
            (Some(stopped), _) => stopped.clone(),
            (None, Some(_)) => ClaudeProcessState::InTurn { session_id },
            (None, None) => ClaudeProcessState::Ready { session_id },
        }
    }

    pub fn session_id(&self) -> Option<String> {
        Some(self.shared.session.clone())
    }

    pub fn capabilities(&self) -> AgentCapabilityFlags {
        AgentCapabilityFlags {
            supports_rewind_both: true,
            supports_rewind_conversation: true,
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

    pub fn take_child_history(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<Vec<ChildHistoryEntry>>> {
        self.child_history.take()
    }

    pub fn set_image_store(&mut self, store: ProviderImageStore) {
        self.shared.state().images = Some(store);
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        self.shared.state().commands.clone()
    }

    async fn prepare(&self, input: &ClaudePromptInput) -> Prepared {
        if prompt::names_commands(input)
            && let Ok(commands) = self.shared.api.commands().await
        {
            self.shared.state().commands = commands;
        }
        prompt::prepare(input, &self.shared.state().commands)
    }

    pub async fn send_prompt(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        self.send_turn(input, None).await
    }

    /// `schema` is the JSON schema of the final answer. A server without the plugin takes none.
    pub(in super::super) async fn send_turn(
        &mut self,
        input: ClaudePromptInput,
        schema: Option<&Value>,
    ) -> Result<String, ClaudeError> {
        let shared = &self.shared;
        let refused = unsupported("send_prompt");
        let schema = schema.filter(|_| self.bridge.is_some());
        if let Some(schema) = schema {
            structured::check_schema(schema).map_err(&refused)?;
        }
        let prepared = self.prepare(&input).await;
        if let Some(bridge) = &self.bridge {
            bridge.bind(&shared.session).await.map_err(&refused)?;
        }
        let info = shared.api.data(&shared.path("")).await.map_err(&refused)?;
        let mut turn = Turn::new(info["time"]["idle"].as_f64());
        turn.command = matches!(prepared, Prepared::Command(_));
        // Commands and compactions answer in their own way.
        let schema = schema.filter(|_| matches!(prepared, Prepared::Prompt(_)));
        turn.schema = schema.cloned();
        let id = turn.id.clone();
        {
            let mut state = shared.state();
            if state.stopped.is_some() || state.turn.is_some() {
                return Err(ClaudeError::InvalidState {
                    expected: "idle OpenCode session",
                    actual: "active turn or stopped server".to_owned(),
                });
            }
            state.turn = Some(turn);
        }
        let (path, body) = match prepared {
            Prepared::Compact => ("/compact", json!({})),
            Prepared::Command(body) => ("/command", body),
            Prepared::Prompt(body) => ("/prompt", marked(body, schema)),
        };
        let sent = shared.api.post(&shared.path(path), body).await;
        {
            let mut state = shared.state();
            // The stream can report the turn before the answer arrives.
            match state.turn.as_mut().filter(|turn| turn.id == id) {
                Some(turn) if sent.is_ok() || turn.announced => {
                    turn.accepted = true;
                    shared.announce(turn);
                }
                Some(_) => {
                    state.turn = None;
                    sent.map_err(&refused)?;
                }
                None => {}
            }
        }
        shared.wake.notify_one();
        Ok(id)
    }

    /// Adds the prompt to the running turn. Commands and compaction are turns of their own.
    pub async fn steer(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        let prepared = self.prepare(&input).await;
        // The turn can end while the commands are read.
        let schema = self
            .shared
            .state()
            .turn
            .as_ref()
            .map(|turn| turn.schema.clone());
        let (Prepared::Prompt(mut body), Some(schema)) = (prepared, schema) else {
            return Err(ClaudeError::CannotSteer {
                reason: "OpenCode runs this in a turn of its own".to_owned(),
            });
        };
        body["delivery"] = json!("steer");
        // The plugin looks at the last prompt only.
        let body = marked(body, schema.as_ref());
        let path = self.shared.path("/prompt");
        let sent = self.shared.api.post(&path, body).await;
        sent.map_err(unsupported("steer"))?;
        Ok(new_id())
    }

    pub async fn interrupt(&mut self) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let shared = &self.shared;
        let turn = || shared.state().turn.as_ref().map(|turn| turn.id.clone());
        let Some(id) = turn() else {
            return Ok(ClaudeInterruptReceipt::default());
        };
        let path = shared.path("/interrupt");
        let stopped = shared.api.call("POST", &path, None, HTTP_TIMEOUT).await;
        stopped
            .map_err(String::from)
            .map_err(unsupported("interrupt"))?;
        self.refuse_turn(&id);
        let deadline = Instant::now() + STOP_TIMEOUT;
        while turn().as_ref() == Some(&id) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(ClaudeInterruptReceipt::default())
    }

    /// OpenCode ends a turn that was stopped or refused with the reason of a shutdown, after
    /// which it would go on. Only this tells the two apart.
    fn refuse_turn(&self, id: &str) {
        if let Some(turn) = &mut self.shared.state().turn
            && turn.id == id
        {
            turn.stopping = true;
        }
        self.shared.wake.notify_one();
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        let shared = &self.shared;
        let denied = matches!(response, AgentPermissionResponse::Deny { .. });
        let answered = shared.answer(request_id, response).await;
        let session = answered.map_err(unsupported("respond_permission"))?;
        let turn = shared.state().turn.as_ref().map(|turn| turn.id.clone());
        if denied
            && session == shared.session
            && let Some(turn) = turn
        {
            self.refuse_turn(&turn);
        }
        Ok(())
    }

    pub async fn apply_options(
        &mut self,
        patch: &BTreeMap<String, Value>,
    ) -> Result<(), ClaudeError> {
        if !patch.contains_key(AUTO_ACCEPT) {
            return Ok(());
        }
        let shared = &self.shared;
        let waiting = {
            let mut state = shared.state();
            state.auto_accept = auto_accept(patch);
            if !state.auto_accept {
                return Ok(());
            }
            state.requests.permissions()
        };
        for id in waiting {
            if let Err(error) = shared.answer(&id, requests::allowed()).await {
                shared.state().auto_accept = false;
                return Err(unsupported("apply_options")(error));
            }
        }
        Ok(())
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        let shared = &self.shared;
        let body = json!({"agent": mode_id});
        let sent = shared.api.post(&shared.path("/agent"), body).await;
        sent.map_err(unsupported("set_mode"))?;
        let mut state = shared.state();
        state.revision += 1;
        state.mode_id = Some(mode_id.to_owned());
        shared.emit(mode_changed(
            &shared.provider,
            Some(mode_id.to_owned()),
            Vec::new(),
        ));
        Ok(())
    }

    /// `None` picks the default model of OpenCode.
    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        let api = &self.shared.api;
        let refused = unsupported("set_model");
        let model = match model.filter(|model| !model.is_empty()) {
            Some(model) => split_model(model).map_err(&refused)?,
            None => {
                let default = default_model(api).await.map_err(&refused)?;
                default.ok_or_else(|| refused("OpenCode has no default model".to_owned()))?
            }
        };
        let models = api.listed("/model").await.map_err(&refused)?;
        let found = models.iter().find(|own| {
            own["providerID"] == *model.0 && own["id"] == *model.1 && own["enabled"] != false
        });
        let found = found.ok_or_else(|| {
            refused(format!(
                "OpenCode model unavailable: {}/{}",
                model.0, model.1
            ))
        })?;
        // Another model may not have the variant.
        let variant = self.shared.state().variant.clone().filter(|variant| {
            let mut variants = found["variants"].as_array().into_iter().flatten();
            variants.any(|own| own["id"] == **variant)
        });
        self.switch_model(model, variant).await.map_err(refused)
    }

    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        let refused = unsupported("set_thinking");
        let model = self.shared.state().model.clone();
        let model = model.ok_or_else(|| {
            refused("Select an OpenCode model before changing its variant".to_owned())
        })?;
        let variant = chosen_variant(thinking);
        self.switch_model(model, variant).await.map_err(refused)
    }

    async fn switch_model(
        &self,
        model: (String, String),
        variant: Option<String>,
    ) -> Result<(), String> {
        let shared = &self.shared;
        let body = json!({"model": model_ref(&model.0, &model.1, variant.as_deref())});
        shared.api.post(&shared.path("/model"), body).await?;
        let mut state = shared.state();
        state.revision += 1;
        state.model = Some(model);
        state.variant = variant.clone();
        // The daemon keeps the variant, which another model may not have.
        shared.emit(AgentStreamEvent::SessionConfigChanged {
            provider: shared.provider.clone(),
            config: Box::new(ProviderSessionConfig {
                thinking_option_id: variant,
                controls: opencode_option_controls(),
                ..ProviderSessionConfig::default()
            }),
        });
        Ok(())
    }

    pub fn can_stop_runtime(&self) -> bool {
        let state = self.shared.state();
        state.turn.is_none() && state.requests.is_empty()
    }

    /// Stops a shell that runs in the background.
    pub fn stop_task(&self, id: &str) -> impl Future<Output = Result<(), String>> + Send + use<> {
        let (shared, id) = (self.shared.clone(), id.to_owned());
        async move {
            let stopped = shells::stop(shared.api.clone(), id).await;
            shared.wake.notify_one();
            stopped
        }
    }

    /// Whether neither the session nor a subagent of it still works or keeps a shell open.
    pub async fn confirm_can_stop_runtime(&self) -> bool {
        if !self.can_stop_runtime() {
            return false;
        }
        if self.shared.state().stopped.is_some() {
            return true;
        }
        self.is_idle().await.unwrap_or(false) && self.can_stop_runtime()
    }

    async fn is_idle(&self) -> Result<bool, String> {
        let api = &self.shared.api;
        let get = async |path: &str| -> Result<Value, String> {
            let mut answer = api.call("GET", path, None, STOP_PROBE_TIMEOUT).await?;
            Ok(answer["data"].take())
        };
        let active = get("/session/active").await?;
        let active = active.as_object().ok_or("OpenCode lists no sessions")?;
        // The server of the agent stops with it, along with everything else that it runs.
        if self.shared.child.is_some() && !active.is_empty() {
            return Ok(false);
        }
        // A subagent can work in another directory than the session.
        let mut places = vec![api.clone()];
        let mut family = vec![self.shared.session.clone()];
        let mut seen = HashSet::new();
        while let Some(session) = family.pop() {
            if active.contains_key(&session) {
                return Ok(false);
            }
            let inbox = get(&session_path(&session, "/inbox")).await?;
            if inbox.as_array().is_none_or(|inbox| !inbox.is_empty()) {
                return Ok(false);
            }
            for child in api.children(&session, STOP_PROBE_TIMEOUT).await? {
                let Some(id) = child["id"].as_str() else {
                    continue;
                };
                if !seen.insert(id.to_owned()) {
                    continue;
                }
                family.push(id.to_owned());
                if let Some(directory) = child["location"]["directory"].as_str() {
                    let place = api.at(directory);
                    if places.iter().all(|known| known.location != place.location) {
                        places.push(place);
                    }
                }
            }
        }
        for place in places {
            let path = format!("/shell?{}", place.location);
            let shells = match api.call("GET", &path, None, STOP_PROBE_TIMEOUT).await {
                Ok(mut answer) => answer["data"].take(),
                // The directory is gone.
                Err(error) if error.tag.as_deref() == Some("LocationNotFoundError") => continue,
                Err(error) => return Err(error.into()),
            };
            let shells = shells.as_array().ok_or("OpenCode lists no shells")?;
            if shells.iter().any(|shell| shell["status"] == "running") {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The prompts of the session in order.
    pub async fn stored_prompts(&self) -> Result<Vec<StoredPrompt>, String> {
        let messages = history::messages(&self.shared.api, &self.shared.session).await?;
        let prompts = messages.iter().filter(|message| message["type"] == "user");
        Ok(prompts
            .filter_map(|message| {
                Some(StoredPrompt {
                    id: message["id"].as_str()?.to_owned(),
                    turn_id: None,
                    text: message["text"].as_str().unwrap_or_default().to_owned(),
                })
            })
            .collect())
    }

    /// Takes the conversation back to before the prompt, and the files too with `files`.
    pub async fn rewind(&mut self, message_id: &str, files: bool) -> ClaudeRewindOutcome {
        if let Err(error) = self.interrupt().await {
            return ClaudeRewindOutcome::NotApplied(error.to_string());
        }
        let shared = &self.shared;
        let body = json!({"messageID": message_id, "files": files});
        let revert = async {
            let staged = shared.path("/revert/stage");
            shared.api.post(&staged, body).await?;
            let commit = shared.path("/revert/commit");
            shared.api.call("POST", &commit, None, HTTP_TIMEOUT).await?;
            Ok::<_, String>(())
        };
        match revert.await {
            Ok(()) => ClaudeRewindOutcome::Applied {
                cut: ClaudeRewindCut::AtTarget,
                new_session_id: shared.session.clone(),
            },
            // A rejected call may still have moved the session.
            Err(error) => ClaudeRewindOutcome::Unknown(error),
        }
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        self.shared.state().stopped = Some(ClaudeProcessState::Closing);
        for task in self.tasks.drain(..) {
            task.abort();
        }
        if let Some(bridge) = self.bridge.take() {
            bridge.close(&self.shared.session).await;
        }
        if let Some(child) = &self.shared.child {
            let child = child.lock().unwrap_or_else(|e| e.into_inner()).take();
            stop(child).await;
        }
        Ok(())
    }
}

impl Drop for OpenCodeV2Session {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
