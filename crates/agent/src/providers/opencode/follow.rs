//! Follows the event stream of OpenCode 1, and repairs what a gap in it lost (upstream
//! `opencode/event-consumer.ts` and `reconcileAfterGap`).

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use paseo_protocol::AgentStreamEvent;
use serde_json::{Value, json};
use tokio::process::Child;
use tokio::sync::mpsc;

use super::super::common::turn_failed;
use super::requests::permission_path;
use super::{
    EventStream, HTTP_TIMEOUT, HttpTarget, OpenCodeSharedState, handle_opencode_event, import,
    url_encode,
};
use crate::session::ClaudeProcessState;

/// OpenCode sends a heartbeat at least every 30 seconds, so a silent stream is dead.
const STREAM_IDLE: Duration = Duration::from_secs(45);
const FIRST_DELAY: Duration = Duration::from_millis(100);
const MAX_DELAY: Duration = Duration::from_secs(5);
/// How often the end of a turn is looked for after a gap.
const REPAIR_ATTEMPTS: u32 = 10;
const REPAIR_DELAY: Duration = Duration::from_secs(1);

pub(super) struct Follower {
    pub(super) target: HttpTarget,
    pub(super) provider: String,
    pub(super) session: String,
    pub(super) cwd: String,
    /// `None` inside for a server that Paseo did not start.
    pub(super) child: Arc<Mutex<Option<Child>>>,
    pub(super) shared: Arc<Mutex<OpenCodeSharedState>>,
    pub(super) events: mpsc::UnboundedSender<AgentStreamEvent>,
}

impl Follower {
    /// The events of the whole server: a subagent can work in another directory.
    pub(super) async fn connect(target: &HttpTarget) -> Result<EventStream, String> {
        tokio::time::timeout(HTTP_TIMEOUT, target.connect_sse("/global/event"))
            .await
            .map_err(|_| "OpenCode event stream timed out".to_owned())?
    }

    pub(super) async fn run(self, mut stream: EventStream) {
        let mut delay = FIRST_DELAY;
        loop {
            while let Some(event) = stream.next(STREAM_IDLE).await {
                delay = FIRST_DELAY;
                let inner = Some(&event["payload"]).filter(|payload| payload["type"].is_string());
                self.handle(inner.unwrap_or(&event));
            }
            stream = loop {
                tokio::time::sleep(delay).await;
                if let Some(code) = self.exited() {
                    return self.end(code);
                }
                delay = (delay * 2).min(MAX_DELAY);
                if let Ok(stream) = Self::connect(&self.target).await {
                    break stream;
                }
            };
            // The requests of a subagent are only taken when it is known.
            let directories = self.repair_subagents().await;
            self.repair_requests(&directories).await;
            self.repair_turn().await;
        }
    }

    fn state(&self) -> MutexGuard<'_, OpenCodeSharedState> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn handle(&self, event: &Value) {
        let (provider, session) = (&self.provider, &self.session);
        let request = handle_opencode_event(provider, session, event, &self.shared, &self.events);
        if let Some(props) = request {
            self.accept(props);
        }
    }

    /// Allows what a tool asks for. The user is asked when that fails.
    fn accept(&self, props: Value) {
        let asked_by = props["sessionID"].as_str().unwrap_or(&self.session);
        let asked_by = asked_by.to_owned();
        let id = props["id"].as_str().unwrap_or_default().to_owned();
        let path = {
            let state = self.state();
            let cwd = state.subagents.cwd(&asked_by).unwrap_or(&self.cwd);
            permission_path(&asked_by, &id, cwd)
        };
        let (target, shared) = (self.target.clone(), self.shared.clone());
        let (events, provider) = (self.events.clone(), self.provider.clone());
        tokio::spawn(async move {
            let body = json!({"response": "once"});
            let sent = target.request_json("POST", &path, Some(&body), HTTP_TIMEOUT);
            let Err(error) = sent.await else {
                return;
            };
            eprintln!("OpenCode did not take an automatic approval: {error}");
            let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
            let kind = "permission.asked";
            if let Some(event) = state.requests.ask(&provider, &asked_by, kind, &props) {
                let _ = events.send(event);
            }
        });
    }

    /// The exit code of the server, when it exited.
    fn exited(&self) -> Option<Option<i32>> {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let status = child.as_mut()?.try_wait().ok()??;
        Some(status.code())
    }

    fn end(&self, code: Option<i32>) {
        let mut state = self.state();
        state.process_state = ClaudeProcessState::Exited { code, signal: None };
        for event in state.subagents.cancel(&self.provider) {
            let _ = self.events.send(event);
        }
        if let Some(turn) = state.active_turn_id.take() {
            let code = code.map_or_else(String::new, |code| format!(" with code {code}"));
            let error = format!("OpenCode server exited{code}");
            let failed = turn_failed(&self.provider, Some(turn), error, None);
            let _ = self.events.send(failed);
        }
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.get_in(path, &self.cwd).await
    }

    async fn get_in(&self, path: &str, directory: &str) -> Result<Value, String> {
        let path = format!("{path}?directory={}", url_encode(directory));
        self.target
            .request_json("GET", &path, None, HTTP_TIMEOUT)
            .await
    }

    /// Finds the subagents that started during the gap, and ends the ones that are done.
    /// Returns where the session and its subagents work.
    async fn repair_subagents(&self) -> BTreeSet<String> {
        let mut directories = BTreeSet::from([self.cwd.clone()]);
        let mut seen = HashSet::from([self.session.clone()]);
        let mut queue = VecDeque::from([(self.session.clone(), self.cwd.clone())]);
        while let Some((parent, directory)) = queue.pop_front() {
            let path = format!("/session/{}/children", url_encode(&parent));
            let Ok(Value::Array(children)) = self.get_in(&path, &directory).await else {
                continue;
            };
            for info in children {
                let Some(id) = info["id"].as_str().map(str::to_owned) else {
                    continue;
                };
                if !seen.insert(id.clone()) {
                    continue;
                }
                let own = info["directory"].as_str().unwrap_or(&directory).to_owned();
                let done = self.state().subagents.is_done(&id, &info);
                self.handle(&json!({"type": "session.updated", "properties": {"info": info}}));
                let statuses = self.get_in("/session/status", &own).await;
                let idle = statuses.ok().map(|statuses| is_idle(&statuses, &id));
                if idle != Some(true) || !done {
                    self.repair_subagent(&info, &id, &own, idle).await;
                }
                directories.insert(own.clone());
                queue.push_back((id, own));
            }
        }
        directories
    }

    /// Shows what a subagent did during the gap, and ends it when it is over. Without an answer
    /// whether it is `idle`, its last reply tells.
    async fn repair_subagent(&self, info: &Value, id: &str, directory: &str, idle: Option<bool>) {
        let path = format!("/session/{}/message", url_encode(id));
        let stored = self.get_in(&path, directory).await.unwrap_or_default();
        let messages = import::active_messages(info, &stored);
        for message in &messages {
            self.show(message);
        }
        let mut messages = messages.iter();
        let reply = messages.rfind(|row| row["info"]["role"] == "assistant");
        let reply = reply.map_or(&Value::Null, |reply| &reply["info"]);
        let error = &reply["error"];
        if idle.unwrap_or(!error.is_null() || !reply["time"]["completed"].is_null()) {
            // An earlier end can be another one.
            let busy = json!({"sessionID": id, "status": {"type": "busy"}});
            self.handle(&json!({"type": "session.status", "properties": busy}));
            self.end_session(id, error);
        }
    }

    fn end_session(&self, id: &str, error: &Value) {
        let mut props = json!({"sessionID": id});
        let kind = if error.is_null() {
            "session.idle"
        } else {
            props["error"] = error.clone();
            "session.error"
        };
        self.handle(&json!({"type": kind, "properties": props}));
    }

    /// Shows the requests that came during the gap, and takes back the answered ones.
    async fn repair_requests(&self, directories: &BTreeSet<String>) {
        for (path, kind) in [
            ("/permission", "permission.asked"),
            ("/question", "question.asked"),
        ] {
            let mut waiting = Vec::new();
            let mut complete = true;
            for directory in directories {
                match self.get_in(path, directory).await {
                    Ok(Value::Array(found)) => waiting.extend(found),
                    _ => complete = false,
                }
            }
            let gone = if complete {
                self.state().requests.missing(kind, &waiting)
            } else {
                Vec::new()
            };
            for id in gone {
                self.handle(&json!({
                    "type": "permission.replied",
                    "properties": {"sessionID": self.session, "requestID": id, "reply": "once"},
                }));
            }
            for request in waiting {
                let id = request["id"].as_str().unwrap_or_default();
                if !self.state().requests.has(id) {
                    self.handle(&json!({"type": kind, "properties": request}));
                }
            }
        }
    }

    /// Shows what the turn did during the gap, and ends it when it is over.
    async fn repair_turn(&self) {
        for attempt in 1..=REPAIR_ATTEMPTS {
            let (turn, prompt) = {
                let state = self.state();
                (state.active_turn_id.clone(), state.prompt_id.clone())
            };
            let Some(turn) = turn else {
                // OpenCode can have gone on by itself.
                if let Ok(statuses) = self.get("/session/status").await
                    && !is_idle(&statuses, &self.session)
                {
                    let props =
                        json!({"sessionID": self.session, "status": statuses[&self.session]});
                    self.handle(&json!({"type": "session.status", "properties": props}));
                }
                return;
            };
            let Some(prompt) = prompt else {
                // A compaction has no message to look for.
                match self.get("/session/status").await {
                    Ok(status) if is_idle(&status, &self.session) => {
                        return self.finish(&turn, None, true);
                    }
                    Ok(_) => return,
                    Err(_) => tokio::time::sleep(REPAIR_DELAY).await,
                }
                continue;
            };
            let path = format!("/session/{}/message", url_encode(&self.session));
            let read = async {
                // The status comes first, so the messages of an idle session are all there.
                let status = self.get("/session/status").await?;
                Ok::<_, String>((status, self.get(&path).await?))
            };
            if let Ok((status, messages)) = read.await {
                let idle = is_idle(&status, &self.session);
                let messages = messages.as_array().map_or(&[][..], Vec::as_slice);
                let sent = messages.iter().position(|row| row["info"]["id"] == *prompt);
                let messages = sent.map_or(&[][..], |sent| &messages[sent..]);
                for message in messages {
                    self.show(message);
                }
                if !idle {
                    return;
                }
                let reply = messages
                    .iter()
                    .rfind(|row| row["info"]["role"] == "assistant");
                // OpenCode may not have started with the prompt yet.
                if reply.is_some() || attempt == REPAIR_ATTEMPTS {
                    return self.finish(&turn, reply, sent.is_some());
                }
            }
            tokio::time::sleep(REPAIR_DELAY).await;
        }
    }

    fn show(&self, message: &Value) {
        let info = json!({"type": "message.updated", "properties": {"info": message["info"]}});
        self.handle(&info);
        for part in message["parts"].as_array().into_iter().flatten() {
            self.handle(&json!({"type": "message.part.updated", "properties": {"part": part}}));
        }
    }

    fn finish(&self, turn: &str, reply: Option<&Value>, sent: bool) {
        if self.state().active_turn_id.as_deref() != Some(turn) {
            return;
        }
        if sent {
            let error = reply.map_or(&Value::Null, |reply| &reply["info"]["error"]);
            self.end_session(&self.session, error);
        } else {
            let error = json!({"message": "OpenCode did not get the prompt"});
            self.end_session(&self.session, &error);
        }
    }
}

/// OpenCode leaves idle sessions out.
fn is_idle(statuses: &Value, session: &str) -> bool {
    let status = &statuses[session]["type"];
    status.is_null() || status == "idle"
}
