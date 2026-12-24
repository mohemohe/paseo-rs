//! Follows an OpenCode 2 session. The event stream says that something changed, and the stored
//! messages say what (upstream `opencode/v2/session.ts` and `turns.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use paseo_protocol::{
    AgentMetric, AgentStreamEvent, AgentUsage, PermissionRequestKind, ProviderBackgroundTask,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::super::super::common::{mode_changed, timeline_event, turn_canceled, turn_failed};
use super::super::super::import::user_message;
use super::super::super::turn_metrics::{
    Tokens, opencode_session_metrics, opencode_tokens, opencode_turns,
};
use super::super::subagents::{child_history, child_row};
use super::children::{self, Children, Found};
use super::history;
use super::requests::{allowed, denied, dropped};
use super::shells::Shells;
use super::timeline::Timeline;
use super::{End, PROMPT_MARK, Shared, Turn, chosen_variant, model_id, session_path, structured};
use crate::ChildHistoryEntry;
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

enum Input {
    Event(Value),
    /// The stream ended. It opens again.
    Lost,
    Exited(Option<i32>),
}

/// Starts the tasks that follow the session. `ready` fires when the stream runs.
pub(super) async fn spawn(
    shared: &Arc<Shared>,
    info: Value,
    servers: Vec<String>,
    ready: oneshot::Sender<()>,
    history: mpsc::UnboundedSender<Vec<ChildHistoryEntry>>,
) -> Result<Vec<JoinHandle<()>>, String> {
    let (restored, found) = oneshot::channel();
    let mut worker = Worker {
        shared: shared.clone(),
        timeline: Timeline::new(servers.clone()),
        children: Children::new(servers),
        children_at: None,
        shells: Shells::new(),
        restored: Some(restored),
        history,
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
        worker.shells.read(&message);
        worker.last_reply = opencode_tokens(&message["tokens"]).or(worker.last_reply);
    }
    let (inputs, received) = mpsc::unbounded_channel();
    Ok(vec![
        tokio::spawn(read_events(shared.clone(), inputs)),
        tokio::spawn(worker.run(received, found)),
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
            let _ = inputs.send(Input::Lost);
        }
        let exited = match shared.exited() {
            // Only a refused connection tells that a service of the user is gone.
            None if shared.service && shared.api.target.refuses().await => Some(None),
            exited => exited,
        };
        if let Some(code) = exited {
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
    children: Children,
    children_at: Option<Instant>,
    shells: Shells,
    /// Takes the subagents of an earlier run, which are read once.
    restored: Option<oneshot::Sender<Vec<Found>>>,
    history: mpsc::UnboundedSender<Vec<ChildHistoryEntry>>,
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
    async fn run(
        mut self,
        mut inputs: mpsc::UnboundedReceiver<Input>,
        mut found: oneshot::Receiver<Vec<Found>>,
    ) {
        let mut restoring = true;
        let shared = self.shared.clone();
        let mut recover_at = Instant::now() + RECOVERY;
        loop {
            let next = self.sync_at.map_or(recover_at, |at| at.min(recover_at));
            tokio::select! {
                input = inputs.recv() => match input {
                    Some(Input::Event(event)) => self.observe(&event).await,
                    Some(Input::Lost) => {
                        let shells = self.shells.lost();
                        self.show_shells(shells);
                    }
                    Some(Input::Exited(code)) => return self.exited(code),
                    None => return,
                },
                () = shared.wake.notified() => {
                    self.shells.touch();
                    self.check = true;
                    self.sync_at = Some(Instant::now());
                }
                found = &mut found, if restoring => {
                    restoring = false;
                    if let Ok(found) = found {
                        self.restore(found);
                    }
                }
                () = tokio::time::sleep_until(self.children_at.unwrap_or(next)),
                    if self.children_at.is_some() =>
                {
                    self.children_at = None;
                    self.sync_children().await;
                }
                () = tokio::time::sleep_until(next) => {
                    let recovering = self.sync_at.take().is_none_or(|at| at > next);
                    recover_at = Instant::now() + RECOVERY;
                    if recovering {
                        self.children.recover();
                        self.sync_children_soon();
                        self.shells.touch();
                        if shared.state().turn.is_none() {
                            self.sync_shells().await;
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

    fn exited(&mut self, code: Option<i32>) {
        for event in self.children.cancel(&self.shared.provider) {
            self.shared.emit(event);
        }
        let shells = self.shells.end();
        self.show_shells(shells);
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
                let parent = data["parentID"].as_str().unwrap_or_default();
                let known = self.shared.state().family.contains(parent);
                if known && session != self.shared.session {
                    self.shared.state().family.insert(session.to_owned());
                    self.children.add(session, parent);
                    self.sync_children_soon();
                }
                return;
            }
            "shell.created" | "shell.exited" | "shell.deleted" => {
                if self.shells.touch() {
                    self.sync_soon();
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
            if family {
                if let Some(item) = self.children.observe(session, kind, data) {
                    let provider = &self.shared.provider;
                    self.shared.emit(child_row(provider, session, item));
                }
                self.sync_children_soon();
            }
            return;
        }
        let ordinal = data["ordinal"].as_u64().unwrap_or_default();
        let message = data["assistantMessageID"].as_str().unwrap_or_default();
        match kind {
            // The answer of such a turn comes through a tool.
            "session.text.started" if self.asks_structured() => return,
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

    fn asks_structured(&self) -> bool {
        let state = self.shared.state();
        state
            .turn
            .as_ref()
            .is_some_and(|turn| turn.schema.is_some())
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
        self.sync_children_soon();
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

    /// Looks for the subagents, and tells what those of an earlier run did.
    async fn find_children(&mut self) -> Result<(), String> {
        let shared = &self.shared;
        let infos = children::tree(&shared.api, &shared.session).await?;
        let ids = infos.iter().filter_map(|info| info["id"].as_str());
        shared.state().family.extend(ids.map(str::to_owned));
        let Some(restored) = self.restored.take() else {
            self.children.reconnect(&infos);
            return Ok(());
        };
        let shared = shared.clone();
        let servers = self.children.servers().to_vec();
        // The session does not wait for this.
        tokio::spawn(async move {
            let images = || shared.state().images.clone();
            let found = children::read(&shared.api, &shared.session, &infos, &servers, images);
            match found.await {
                Ok(found) => {
                    let _ = restored.send(found);
                }
                Err(error) => eprintln!("OpenCode did not show the subagents: {error}"),
            }
        });
        Ok(())
    }

    fn restore(&mut self, found: Vec<Found>) {
        let shown = self.children.follow(found);
        let _ = self
            .history
            .send(child_history(&self.shared.provider, shown));
        self.sync_children_soon();
    }

    fn sync_children_soon(&mut self) {
        if self.children.is_changed() {
            self.children_at
                .get_or_insert_with(|| Instant::now() + SETTLE);
        }
    }

    async fn sync_children(&mut self) {
        let shared = &self.shared;
        let images = shared.state().images.clone();
        let emit = |event| shared.emit(event);
        let synced = self
            .children
            .sync(
                &shared.api,
                &shared.provider,
                &shared.session,
                images.as_ref(),
                emit,
            )
            .await;
        match synced {
            Ok(false) => {}
            Ok(true) => self.children_at = Some(Instant::now() + RETRY),
            Err(error) => eprintln!("OpenCode did not list the subagents: {error}"),
        }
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
        let servers = self.children.servers();
        let waiting = &mut state.requests;
        let (added, gone) = waiting.update(provider, session, permissions, forms, servers);
        for id in gone {
            self.shared.resolved(id, dropped());
        }
        for request in added {
            if state.auto_accept && request.kind == PermissionRequestKind::Tool {
                let shared = self.shared.clone();
                tokio::spawn(async move { shared.accept(request).await });
                continue;
            }
            self.shared.emit(AgentStreamEvent::PermissionRequested {
                provider: provider.clone(),
                request: Box::new(request),
            });
        }
    }

    async fn fetch(&self) -> Result<Snapshot, String> {
        let revision = self.shared.state().revision;
        let path = self.shared.path("");
        let (info, messages, (permissions, forms)) = tokio::try_join!(
            self.shared.api.data(&path),
            history::tail(&self.shared.api, &self.shared.session, &self.timeline),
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

    async fn sync_shells(&mut self) {
        if !self.shells.take_changed() {
            return;
        }
        match self.shared.api.listed("/shell").await {
            Ok(shells) => {
                let shown = self.shells.update(&self.shared.session, &shells);
                self.show_shells(shown);
            }
            // The next recovery asks again.
            Err(error) => eprintln!("OpenCode did not list the shells: {error}"),
        }
    }

    fn show_shells(&self, items: Option<Vec<ProviderBackgroundTask>>) {
        if let Some(items) = items {
            self.shared.emit(AgentStreamEvent::BackgroundWorkChanged {
                provider: self.shared.provider.clone(),
                items,
            });
        }
    }

    async fn sync(&mut self) -> bool {
        match self.fetch().await {
            Ok(snapshot) => {
                self.show(snapshot);
                self.sync_shells().await;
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
            self.shells.read(&message);
            let id = message["id"].as_str().unwrap_or_default();
            let known = self.timeline.settled.contains(id);
            if message["type"] == "user" && !known && !self.sent_by_paseo(&message) {
                let text = message["text"].as_str().unwrap_or_default();
                let row = user_message(text.to_owned(), Some(id.to_owned()));
                self.shared.emit(timeline_event(provider, row));
            }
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

    /// Others can prompt the session too.
    fn sent_by_paseo(&self, prompt: &Value) -> bool {
        let mut state = self.shared.state();
        let command = state.turn.as_mut().map(|turn| &mut turn.command);
        !prompt["metadata"][PROMPT_MARK].is_null() || command.is_some_and(std::mem::take)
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
        let end = match (end, &turn.schema) {
            (End::Completed, Some(schema)) => match structured::verify(schema, &messages) {
                Ok(()) => End::Completed,
                Err(error) => End::Failed { error, code: None },
            },
            (end, _) => end,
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

pub(super) fn part_kind(event: &str) -> &'static str {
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
