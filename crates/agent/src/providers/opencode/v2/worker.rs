//! Follows an OpenCode 2 session. The event stream says that something changed, and the stored
//! messages say what (upstream `opencode/v2/session.ts` and `turns.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use paseo_protocol::{AgentMetric, AgentStreamEvent, AgentUsage};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::super::super::common::{mode_changed, timeline_event, turn_canceled, turn_failed};
use super::super::super::turn_metrics::{
    Tokens, opencode_session_metrics, opencode_tokens, opencode_turns,
};
use super::super::url_encode;
use super::history;
use super::requests::{allowed, denied, dropped};
use super::timeline::Timeline;
use super::{End, Shared, Turn, chosen_variant, model_id, session_path};
use crate::session::ClaudeProcessState;

/// OpenCode sends something every 15 seconds, so a silent stream is dead.
const STREAM_IDLE: Duration = Duration::from_secs(45);
/// How long changes gather before they are read.
const SETTLE: Duration = Duration::from_millis(25);
/// How often a running turn is checked, in case the stream lost its end.
const RECOVERY: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(250);
/// How long the end of a stopped turn waits for its last rows.
const LAST_ROWS: Duration = Duration::from_millis(250);
const PAGE: usize = 25;
const MAX_PAGES: usize = 40;

enum Input {
    Event(Value),
    Exited(Option<i32>),
}

/// Starts the tasks that follow the session. `ready` fires when the stream runs.
pub(super) async fn spawn(
    shared: &Arc<Shared>,
    info: Value,
    servers: Vec<String>,
    ready: oneshot::Sender<()>,
) -> Result<Vec<JoinHandle<()>>, String> {
    let mut worker = Worker {
        shared: shared.clone(),
        timeline: Timeline::new(servers),
        info,
        limits: HashMap::new(),
        step_model: None,
        turn_messages: Vec::new(),
        last_reply: None,
        metrics: Vec::new(),
        sync_at: None,
        check: false,
        ended: false,
        ready: Some(ready),
    };
    // Paseo has the earlier rows already. A rewind can bring any of them back to the end.
    for message in history::messages(&shared.api, &shared.session).await? {
        worker.timeline.message(&message, None);
        worker.last_reply = opencode_tokens(&message["tokens"]).or(worker.last_reply);
    }
    let (inputs, received) = mpsc::unbounded_channel();
    Ok(vec![
        tokio::spawn(read_events(shared.clone(), inputs)),
        tokio::spawn(worker.run(received)),
    ])
}

async fn read_events(shared: Arc<Shared>, inputs: mpsc::UnboundedSender<Input>) {
    loop {
        if let Ok(mut events) = shared.api.target.connect_sse("/api/event").await {
            while let Some(event) = events.next(STREAM_IDLE).await {
                if inputs.send(Input::Event(event)).is_err() {
                    return;
                }
            }
        }
        if let Some(code) = shared.exited() {
            let _ = inputs.send(Input::Exited(code));
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// What the server has stored for the session.
struct Snapshot {
    /// The changes of the model and the mode that Paseo had made before the read.
    revision: u64,
    info: Value,
    messages: Vec<Value>,
    permissions: Vec<Value>,
    forms: Vec<Value>,
}

struct Worker {
    shared: Arc<Shared>,
    timeline: Timeline,
    info: Value,
    /// The context window of each model.
    limits: HashMap<String, f64>,
    step_model: Option<Value>,
    /// The messages of the running turn, for its metrics.
    turn_messages: Vec<Value>,
    last_reply: Option<Tokens>,
    /// The session metrics reported last.
    metrics: Vec<AgentMetric>,
    sync_at: Option<Instant>,
    /// Whether to ask the server for the end of the turn at the next read.
    check: bool,
    /// The session recorded an end that the stream has not reported yet.
    ended: bool,
    ready: Option<oneshot::Sender<()>>,
}

impl Worker {
    async fn run(mut self, mut inputs: mpsc::UnboundedReceiver<Input>) {
        let shared = self.shared.clone();
        let mut recover_at = Instant::now() + RECOVERY;
        loop {
            let next = self.sync_at.map_or(recover_at, |at| at.min(recover_at));
            tokio::select! {
                input = inputs.recv() => match input {
                    Some(Input::Event(event)) => self.observe(&event).await,
                    Some(Input::Exited(code)) => return self.exited(code),
                    None => return,
                },
                () = shared.wake.notified() => {
                    self.check = true;
                    self.sync_at = Some(Instant::now());
                }
                () = tokio::time::sleep_until(next) => {
                    let recovering = self.sync_at.take().is_none_or(|at| at > next);
                    recover_at = Instant::now() + RECOVERY;
                    if recovering {
                        if shared.state().turn.is_none() {
                            continue;
                        }
                        self.check = true;
                    }
                    self.sync().await;
                    self.check_turn().await;
                }
            }
        }
    }

    fn exited(&self, code: Option<i32>) {
        let turn = {
            let mut state = self.shared.state();
            state
                .stopped
                .get_or_insert(ClaudeProcessState::Exited { code, signal: None });
            state.turn.take()
        };
        if let Some(turn) = turn {
            let error = "OpenCode server exited".to_owned();
            let provider = &self.shared.provider;
            self.shared
                .emit(turn_failed(provider, Some(turn.id), error, None));
        }
    }

    fn sync_soon(&mut self) {
        self.sync_at.get_or_insert_with(|| Instant::now() + SETTLE);
    }

    async fn observe(&mut self, event: &Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        let data = &event["data"];
        let session = data["sessionID"]
            .as_str()
            .or_else(|| data["form"]["sessionID"].as_str())
            .unwrap_or_default();
        match kind {
            "server.connected" => return self.connected().await,
            "session.created" => {
                let mut state = self.shared.state();
                let parent = data["parentID"].as_str();
                if parent.is_some_and(|parent| state.family.contains(parent)) {
                    state.family.insert(session.to_owned());
                }
                return;
            }
            "permission.replied" => {
                self.settle(&data["requestID"], data["reply"] == "reject");
            }
            "form.replied" | "form.cancelled" => {
                self.settle(&data["id"], kind == "form.cancelled");
            }
            _ => {}
        }
        if session != self.shared.session {
            let asks = matches!(kind, "permission.asked" | "form.created");
            // A call that stops drops what it asked for.
            let ended = kind.starts_with("session.execution.") && {
                let state = self.shared.state();
                state.requests.has(session)
            };
            let family = self.shared.state().family.contains(session);
            if family && (asks || ended) {
                self.sync_requests(session).await;
            }
            return;
        }
        let ordinal = data["ordinal"].as_u64().unwrap_or_default();
        let message = data["assistantMessageID"].as_str().unwrap_or_default();
        match kind {
            "session.text.started" | "session.reasoning.started" => {
                // A tool that ended before the text has to show before it.
                if self.sync_at.take().is_some() {
                    self.sync().await;
                    self.check_turn().await;
                }
                self.timeline.start_part(message, part_kind(kind), ordinal);
                return;
            }
            "session.text.delta" | "session.reasoning.delta" => {
                let delta = data["delta"].as_str().unwrap_or_default();
                let part = part_kind(kind);
                if let Some(item) = self.timeline.delta(message, part, ordinal, delta) {
                    self.shared
                        .emit(timeline_event(&self.shared.provider, item));
                }
                return;
            }
            "session.step.started" => {
                self.step_model = Some(data["model"].clone()).filter(Value::is_object);
            }
            "session.step.ended" | "session.step.failed" => self.report_usage(data).await,
            "session.execution.started" => {
                self.begin_turn();
            }
            "session.execution.succeeded" => self.end_execution(Some(End::Completed)),
            "session.execution.failed" => {
                let end = failure(&data["error"]).unwrap_or_else(unknown_failure);
                self.end_execution(Some(end));
            }
            "session.execution.interrupted" => {
                // OpenCode goes on with the turn after a shutdown, unless the user stopped it.
                let stopped = data["reason"] != "shutdown";
                self.end_execution(stopped.then_some(End::Interrupted));
            }
            // Only the finished input shows.
            _ if kind.ends_with(".delta") => return,
            _ => {}
        }
        self.sync_soon();
    }

    /// The execution belongs to the prompt that waits for one, or to none of Paseo.
    fn begin_turn(&mut self) {
        let mut state = self.shared.state();
        let idle_before = self.info["time"]["idle"].as_f64();
        let turn = state.turn.get_or_insert_with(|| {
            let mut turn = Turn::new(idle_before);
            turn.accepted = true;
            turn
        });
        turn.executing = true;
        turn.end = None;
        self.shared.announce(turn);
    }

    fn end_execution(&mut self, end: Option<End>) {
        // An end that comes before the start belongs to an earlier turn.
        if let Some(turn) = &mut self.shared.state().turn
            && std::mem::take(&mut turn.executing)
        {
            turn.end = end;
        }
        self.check = true;
    }

    /// The stream runs, for the first time or again, so earlier events may be missing.
    async fn connected(&mut self) {
        self.timeline.reset_streams();
        if let Err(error) = self.find_children().await {
            eprintln!("OpenCode did not list the subagents: {error}");
        }
        let family = self.shared.state().family.clone();
        for session in family {
            if session != self.shared.session {
                self.sync_requests(&session).await;
            }
        }
        if let Ok(active) = self.shared.api.data("/session/active").await
            && !active[&self.shared.session].is_null()
        {
            self.begin_turn();
        }
        self.sync().await;
        self.check = true;
        self.check_turn().await;
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
    }

    async fn find_children(&mut self) -> Result<(), String> {
        let mut parents: Vec<String> = self.shared.state().family.iter().cloned().collect();
        let mut asked = HashSet::new();
        while let Some(parent) = parents.pop() {
            if !asked.insert(parent.clone()) {
                continue;
            }
            let children = self
                .shared
                .api
                .children(&parent, super::HTTP_TIMEOUT)
                .await?;
            let ids = children.iter().filter_map(|child| child["id"].as_str());
            let ids: Vec<String> = ids.map(str::to_owned).collect();
            self.shared.state().family.extend(ids.iter().cloned());
            parents.extend(ids);
        }
        Ok(())
    }

    fn settle(&self, id: &Value, refused: bool) {
        let id = id.as_str().unwrap_or_default();
        if self.shared.state().requests.settle(id) {
            let resolution = if refused { denied(None) } else { allowed() };
            self.shared.resolved(id.to_owned(), resolution);
        }
    }

    /// The permissions and questions a session waits for.
    async fn requests(&self, session: &str) -> Result<(Vec<Value>, Vec<Value>), String> {
        let list = async |rest: &str| -> Result<Vec<Value>, String> {
            match self.shared.api.data(&session_path(session, rest)).await? {
                Value::Array(rows) => Ok(rows),
                _ => Ok(Vec::new()),
            }
        };
        tokio::try_join!(list("/permission"), list("/form"))
    }

    async fn sync_requests(&self, session: &str) {
        match self.requests(session).await {
            Ok((permissions, forms)) => self.show_requests(session, &permissions, &forms),
            Err(error) => eprintln!("OpenCode did not list the permissions: {error}"),
        }
    }

    fn show_requests(&self, session: &str, permissions: &[Value], forms: &[Value]) {
        let provider = &self.shared.provider;
        let mut state = self.shared.state();
        let (added, gone) = state.requests.update(provider, session, permissions, forms);
        for id in gone {
            self.shared.resolved(id, dropped());
        }
        for request in added {
            self.shared.emit(AgentStreamEvent::PermissionRequested {
                provider: provider.clone(),
                request: Box::new(request),
            });
        }
    }

    /// The messages since the last one that can not change any more.
    async fn tail(&self) -> Result<Vec<Value>, String> {
        let path = self.shared.path("/message");
        let mut open = self.timeline.open.clone();
        let mut newest_first = Vec::new();
        let mut query = "order=desc".to_owned();
        for _ in 0..MAX_PAGES {
            let path = format!("{path}?limit={PAGE}&{query}");
            let mut page = self.shared.api.get(&path).await?;
            let mut reached = self.timeline.settled.is_empty();
            if let Value::Array(rows) = page["data"].take() {
                for row in rows {
                    let id = row["id"].as_str().unwrap_or_default();
                    reached |= self.timeline.settled.contains(id);
                    open.remove(id);
                    newest_first.push(row);
                }
            }
            let next = page["cursor"]["next"].as_str();
            let Some(next) = next.filter(|_| !(reached && open.is_empty())) else {
                break;
            };
            query = format!("cursor={}", url_encode(next));
        }
        newest_first.reverse();
        Ok(newest_first)
    }

    async fn fetch(&self) -> Result<Snapshot, String> {
        let revision = self.shared.state().revision;
        let path = self.shared.path("");
        let (info, messages, (permissions, forms)) = tokio::try_join!(
            self.shared.api.data(&path),
            self.tail(),
            self.requests(&self.shared.session)
        )?;
        Ok(Snapshot {
            revision,
            info,
            messages,
            permissions,
            forms,
        })
    }

    async fn sync(&mut self) -> bool {
        match self.fetch().await {
            Ok(snapshot) => {
                self.show(snapshot);
                true
            }
            Err(error) => {
                if self.shared.state().stopped.is_none() {
                    eprintln!("OpenCode did not answer: {error}");
                }
                false
            }
        }
    }

    fn show(&mut self, snapshot: Snapshot) {
        let provider = &self.shared.provider;
        let (images, in_turn) = {
            let mut state = self.shared.state();
            if state.revision == snapshot.revision {
                let model = &snapshot.info["model"];
                let field = |value: &Value| value.as_str().map(str::to_owned);
                if let Some(id) = model_id(model) {
                    state.model = Some(id);
                    state.variant = chosen_variant(model["variant"].as_str());
                }
                let mode = field(&snapshot.info["agent"]);
                if mode.is_some() && mode != state.mode_id {
                    state.mode_id.clone_from(&mode);
                    self.shared.emit(mode_changed(provider, mode, Vec::new()));
                }
            }
            (state.images.clone(), state.turn.is_some())
        };
        self.info = snapshot.info;
        let stored: HashSet<&str> = snapshot
            .messages
            .iter()
            .filter_map(|message| message["id"].as_str())
            .collect();
        // A rewind takes messages away.
        let gone: Vec<String> = self
            .timeline
            .open
            .iter()
            .filter(|id| !stored.contains(id.as_str()))
            .cloned()
            .collect();
        for id in gone {
            self.timeline.forget(&id);
        }
        for message in snapshot.messages {
            let id = message["id"].as_str().unwrap_or_default();
            let known = self.timeline.settled.contains(id);
            for item in self.timeline.message(&message, images.as_ref()) {
                self.shared.emit(timeline_event(provider, item));
            }
            if message["type"] == "assistant" && !message["time"]["completed"].is_null() {
                self.last_reply = opencode_tokens(&message["tokens"]).or(self.last_reply);
            }
            let own = self
                .turn_messages
                .iter()
                .position(|own| own["id"] == message["id"]);
            match own {
                Some(index) => self.turn_messages[index] = message,
                None if in_turn && !known => self.turn_messages.push(message),
                None => {}
            }
        }
        let metrics = opencode_session_metrics(&self.info, self.last_reply);
        if metrics != self.metrics {
            self.metrics.clone_from(&metrics);
            self.shared.emit(AgentStreamEvent::SessionMetricsUpdated {
                provider: provider.clone(),
                metrics,
            });
        }
        let session = &self.shared.session;
        self.show_requests(session, &snapshot.permissions, &snapshot.forms);
    }

    /// Ends the turn when OpenCode has finished it.
    async fn check_turn(&mut self) {
        let turn = {
            let state = self.shared.state();
            let turn = state.turn.as_ref().filter(|turn| turn.accepted);
            turn.map(|turn| (turn.end.clone(), turn.stopping, turn.idle_before))
        };
        let Some((end, stopping, idle_before)) = turn else {
            return;
        };
        if !std::mem::take(&mut self.check) && end.is_none() {
            return;
        }
        let Ok(active) = self.shared.api.data("/session/active").await else {
            // The next recovery asks again.
            self.check = true;
            return;
        };
        if !active[&self.shared.session].is_null() {
            // The end is ahead of the list, or a prompt that waited goes on in the turn.
            if end.is_some() || stopping {
                self.check_again();
            }
            return;
        }
        let end = match end {
            Some(end) => end,
            None => match self.stored_end(idle_before).await {
                // The event tells more, so it gets the time to arrive.
                Ok(Some(_)) if !std::mem::replace(&mut self.ended, true) => {
                    return self.check_again();
                }
                Ok(Some(end)) => end,
                Ok(None) if stopping => End::Interrupted,
                Ok(None) => return,
                Err(_) => {
                    self.check = true;
                    return;
                }
            },
        };
        self.finish(end).await;
    }

    fn check_again(&mut self) {
        self.check = true;
        self.sync_at = Some(Instant::now() + RETRY);
    }

    /// The end of the turn that the session recorded, for when the stream lost it.
    async fn stored_end(&self, idle_before: Option<f64>) -> Result<Option<End>, String> {
        let info = self.shared.api.data(&self.shared.path("")).await?;
        let time = &info["time"];
        let Some(idle) = time["idle"].as_f64() else {
            return Ok(None);
        };
        if idle_before.is_some_and(|before| idle <= before)
            || time["busy"].as_f64().is_some_and(|busy| idle < busy)
        {
            return Ok(None);
        }
        Ok(match info["outcome"].as_str() {
            Some("failed") => {
                let path = self.shared.path("/message?order=desc&limit=5");
                let newest = self.shared.api.data(&path).await?;
                let rows = newest.as_array().into_iter().flatten();
                let errors = rows
                    .take_while(|row| row["type"] != "user")
                    .find_map(|row| failure(&row["error"]));
                Some(errors.unwrap_or_else(unknown_failure))
            }
            Some("interrupted") => Some(End::Interrupted),
            Some(_) => Some(End::Completed),
            None => None,
        })
    }

    async fn finish(&mut self, end: End) {
        if end == End::Completed {
            // The last rows belong before the end.
            if !self.sync().await {
                self.check = true;
                return;
            }
        } else if let Ok(Ok(snapshot)) = tokio::time::timeout(LAST_ROWS, self.fetch()).await {
            self.show(snapshot);
        } else {
            self.sync_soon();
        }
        self.ended = false;
        let messages = std::mem::take(&mut self.turn_messages);
        let Some(turn) = self.shared.state().turn.take() else {
            return;
        };
        let provider = &self.shared.provider;
        let turn_id = Some(turn.id);
        self.shared.emit(match end {
            End::Completed => AgentStreamEvent::TurnCompleted {
                provider: provider.clone(),
                turn_id,
                usage: Some(self.usage()),
                metrics: Some(opencode_turns(&messages, false))
                    .and_then(|turns| turns.into_values().next())
                    .filter(|metrics| !metrics.is_empty()),
            },
            End::Interrupted => turn_canceled(provider, turn_id, "OpenCode interrupted execution"),
            End::Failed { error, code } => turn_failed(provider, turn_id, error, code),
        });
    }

    fn usage(&self) -> AgentUsage {
        let tokens = &self.info["tokens"];
        AgentUsage {
            input_tokens: tokens["input"].as_f64(),
            cached_input_tokens: tokens["cache"]["read"].as_f64(),
            output_tokens: tokens["output"].as_f64(),
            total_cost_usd: self.info["cost"].as_f64(),
            context_window_max_tokens: None,
            context_window_used_tokens: None,
        }
    }

    /// A step is one request, so its tokens are what fills the context.
    async fn report_usage(&mut self, step: &Value) {
        let model = self
            .step_model
            .take()
            .or_else(|| self.shared.state().model_ref());
        let Some(tokens) = opencode_tokens(&step["tokens"]) else {
            return;
        };
        let mut usage = self.usage();
        usage.context_window_used_tokens = Some(tokens.iter().sum());
        if let Some(model) = model {
            usage.context_window_max_tokens = self.context_limit(&model).await;
        }
        self.shared.emit(AgentStreamEvent::UsageUpdated {
            provider: self.shared.provider.clone(),
            usage,
            turn_id: None,
        });
    }

    async fn context_limit(&mut self, model: &Value) -> Option<f64> {
        let key = |model: &Value| {
            let provider = model["providerID"].as_str()?;
            Some(format!("{provider}/{}", model["id"].as_str()?))
        };
        let wanted = key(model)?;
        if !self.limits.contains_key(&wanted) {
            let models = self.shared.api.listed("/model").await.ok()?;
            self.limits = models
                .iter()
                .filter_map(|model| Some((key(model)?, model["limit"]["context"].as_f64()?)))
                .collect();
        }
        self.limits.get(&wanted).copied()
    }
}

fn part_kind(event: &str) -> &'static str {
    if event.starts_with("session.text.") {
        "text"
    } else {
        "reasoning"
    }
}

fn unknown_failure() -> End {
    End::Failed {
        error: "OpenCode execution failed".to_owned(),
        code: None,
    }
}

fn failure(error: &Value) -> Option<End> {
    let message = error["message"].as_str().filter(|text| !text.is_empty())?;
    let status = error["status"]
        .as_u64()
        .filter(|status| (400..600).contains(status));
    let kind = || error["type"].as_str().filter(|kind| !kind.is_empty());
    Some(End::Failed {
        error: message.to_owned(),
        code: status
            .map(|status| status.to_string())
            .or_else(|| kind().map(str::to_owned)),
    })
}
