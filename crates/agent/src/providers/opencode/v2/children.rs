//! The subagents of an OpenCode 2 session, which are sessions of their own (upstream
//! `opencode/v2/children.ts`).

use std::collections::{HashMap, HashSet, VecDeque};

use paseo_protocol::{
    AgentStreamEvent, AgentTimelineItem, ProviderSubagentState, ProviderSubagentStatus as Status,
};
use serde_json::Value;

use super::super::super::import::{text, timestamp, user_message};
use super::super::super::turn_metrics::opencode_tokens;
use super::super::subagents::{Facts, MAX_CHILDREN, Restored, child_row, new_state, upsert};
use super::timeline::Timeline;
use super::{Api, HTTP_TIMEOUT, history, session_path};
use crate::ProviderImageStore;

pub(super) struct Child {
    parent: String,
    timeline: Timeline,
    /// What was shown last.
    state: Option<ProviderSubagentState>,
    /// The stream told the end of its work, which the list of active sessions can lag behind.
    ended: bool,
}

/// A subagent that was there before, and what it did.
pub(super) struct Found {
    child: Child,
    pub(super) shown: Restored,
}

#[derive(Default)]
pub(super) struct Children {
    servers: Vec<String>,
    sessions: HashMap<String, Child>,
    /// The sessions to read again.
    changed: HashSet<String>,
}

/// The sessions below one, parents first.
pub(super) async fn tree(api: &Api, root: &str) -> Result<Vec<Value>, String> {
    let mut found = Vec::new();
    let mut seen = HashSet::from([root.to_owned()]);
    let mut parents = VecDeque::from([root.to_owned()]);
    while let Some(parent) = parents.pop_front() {
        for child in api.children(&parent, HTTP_TIMEOUT).await? {
            if let Some(id) = child["id"].as_str()
                && seen.insert(id.to_owned())
            {
                parents.push_back(id.to_owned());
                found.push(child);
            }
        }
    }
    Ok(found)
}

fn describe(root: &str, info: &Value, active: &Value) -> ProviderSubagentState {
    let id = info["id"].as_str().unwrap_or_default();
    let status = match info["outcome"].as_str() {
        _ if !active[id].is_null() => Status::Running,
        Some("failed") => Status::Failed,
        Some("interrupted") => Status::Canceled,
        _ => Status::Completed,
    };
    let model = &info["model"];
    let facts = Facts {
        agent: text(&info["agent"]),
        model: text(&model["id"]),
        variant: text(&model["variant"]),
        tokens: opencode_tokens(&info["tokens"]).map(|tokens| tokens.iter().sum()),
    };
    ProviderSubagentState {
        parent_subagent_id: text(&info["parentID"]).filter(|parent| parent != root),
        title: text(&info["title"]),
        subtitle: facts.subtitle(),
        cwd: text(&info["location"]["directory"]),
        ..new_state(id, status)
    }
}

/// Reads what the subagents did before.
pub(super) async fn read(
    api: &Api,
    root: &str,
    infos: &[Value],
    servers: &[String],
    images: impl Fn() -> Option<ProviderImageStore>,
) -> Result<Vec<Found>, String> {
    if infos.is_empty() {
        return Ok(Vec::new());
    }
    let active = api.data("/session/active").await?;
    let mut found = Vec::new();
    for info in infos.iter().take(MAX_CHILDREN) {
        let state = describe(root, info, &active);
        // A subagent without its rows still tells that it was there.
        let messages = history::messages(api, &state.id).await.unwrap_or_default();
        let mut timeline = Timeline::new(servers.to_vec());
        let rows = history::rows(&messages, &mut timeline, images().as_ref());
        let child = Child {
            parent: text(&info["parentID"]).unwrap_or_default(),
            timeline,
            state: Some(state.clone()),
            ended: false,
        };
        let created = timestamp(&info["time"]["created"]);
        let shown = Restored {
            state,
            created,
            rows,
        };
        found.push(Found { child, shown });
    }
    Ok(found)
}

impl Children {
    pub(super) fn new(servers: Vec<String>) -> Self {
        Self {
            servers,
            ..Self::default()
        }
    }

    pub(super) fn servers(&self) -> &[String] {
        &self.servers
    }

    /// Follows a subagent that was not there before.
    pub(super) fn add(&mut self, id: &str, parent: &str) {
        let child = || Child {
            parent: parent.to_owned(),
            timeline: Timeline::new(self.servers.clone()),
            state: None,
            ended: false,
        };
        self.sessions.entry(id.to_owned()).or_insert_with(child);
        self.changed.insert(id.to_owned());
    }

    /// Goes on with the subagents of an earlier run.
    pub(super) fn follow(&mut self, found: Vec<Found>) -> Vec<Restored> {
        let mut shown = Vec::new();
        for Found {
            mut child,
            shown: old,
        } in found
        {
            let id = old.state.id.clone();
            if old.state.status == Status::Running {
                child.state = None;
                self.changed.insert(id.clone());
            }
            self.sessions.entry(id).or_insert(child);
            shown.push(old);
        }
        shown
    }

    /// Takes the sessions that the server lists after the stream was interrupted.
    pub(super) fn reconnect(&mut self, infos: &[Value]) {
        for child in self.sessions.values_mut() {
            child.timeline.reset_streams();
            child.ended = false;
        }
        for info in infos {
            if let Some((id, parent)) = info["id"].as_str().zip(info["parentID"].as_str()) {
                self.add(id, parent);
            }
        }
    }

    /// Whether a subagent that is followed has to be read again.
    pub(super) fn is_changed(&self) -> bool {
        self.changed.iter().any(|id| self.sessions.contains_key(id))
    }

    /// Reads those again that still work, in case the stream lost their end.
    pub(super) fn recover(&mut self) {
        let open = self.sessions.iter().filter(|(_, child)| {
            let state = child.state.as_ref();
            state.is_none_or(|state| state.status == Status::Running)
        });
        self.changed.extend(open.map(|(id, _)| id.clone()));
    }

    /// Takes an event of a subagent, and returns the text that shows at once.
    pub(super) fn observe(
        &mut self,
        session: &str,
        kind: &str,
        data: &Value,
    ) -> Option<AgentTimelineItem> {
        let Some(child) = self.sessions.get_mut(session) else {
            self.changed.insert(session.to_owned());
            return None;
        };
        let (family, action) = kind.rsplit_once('.').unwrap_or_default();
        if matches!(family, "session.text" | "session.reasoning")
            && matches!(action, "started" | "delta")
        {
            let part = super::worker::part_kind(kind);
            let ordinal = data["ordinal"].as_u64().unwrap_or_default();
            let message = data["assistantMessageID"].as_str().unwrap_or_default();
            let timeline = &mut child.timeline;
            // What came before has to show first.
            let shown = timeline.open.contains(message) && !self.changed.contains(session);
            if action == "started" {
                timeline.start_part(message, part, ordinal);
            } else {
                let delta = data["delta"].as_str().unwrap_or_default();
                if shown {
                    return timeline.delta(message, part, ordinal, delta);
                }
                timeline.buffer(message, part, ordinal, delta);
            }
            if !shown {
                self.changed.insert(session.to_owned());
            }
            return None;
        }
        match kind {
            "session.execution.started" => child.ended = false,
            _ if family == "session.execution" => child.ended = true,
            // Only the finished input shows.
            _ if action == "delta" => return None,
            _ => {}
        }
        self.changed.insert(session.to_owned());
        None
    }

    /// Shows what changed. Returns whether some of it has to be asked for again soon.
    pub(super) async fn sync(
        &mut self,
        api: &Api,
        provider: &str,
        root: &str,
        images: Option<&ProviderImageStore>,
        emit: impl Fn(AgentStreamEvent),
    ) -> Result<bool, String> {
        let active = api.data("/session/active").await?;
        // The others wait until it is known what they did before.
        let sessions = &self.sessions;
        let known = |id: &String| sessions.contains_key(id);
        let mut changed: Vec<String> = self.changed.extract_if(known).collect();
        // A subagent shows before those that it started.
        changed.sort_by_key(|id| self.depth(id));
        let mut again = false;
        for id in changed {
            let Some(child) = self.sessions.get_mut(&id) else {
                continue;
            };
            let info = match api
                .call("GET", &session_path(&id, ""), None, HTTP_TIMEOUT)
                .await
            {
                Ok(mut answer) => answer["data"].take(),
                Err(refusal) => {
                    if refusal.status == Some(404) {
                        self.sessions.remove(&id);
                    } else {
                        eprintln!("OpenCode did not show a subagent: {}", refusal.message);
                    }
                    continue;
                }
            };
            let state = describe(root, &info, &active);
            let running = state.status == Status::Running;
            if child.state.as_ref() != Some(&state) {
                emit(upsert(provider, &state));
                child.state = Some(state);
            }
            let messages = if child.timeline.settled.is_empty() {
                history::messages(api, &id).await
            } else {
                history::tail(api, &id, &child.timeline).await
            };
            match messages {
                Ok(messages) => {
                    for message in messages {
                        for item in child_items(&mut child.timeline, &message, images) {
                            emit(child_row(provider, &id, item));
                        }
                    }
                }
                Err(error) => eprintln!("OpenCode did not show a subagent: {error}"),
            }
            if running && child.ended {
                again = true;
                self.changed.insert(id);
            }
        }
        Ok(again)
    }

    fn depth(&self, id: &str) -> usize {
        let mut depth = 0;
        let mut next = self.sessions.get(id);
        while let Some(child) = next.filter(|_| depth < MAX_CHILDREN) {
            depth += 1;
            next = self.sessions.get(&child.parent);
        }
        depth
    }

    /// The server is gone, and its subagents with it.
    pub(super) fn cancel(&mut self, provider: &str) -> Vec<AgentStreamEvent> {
        let states = self.sessions.values_mut();
        states
            .filter_map(|child| child.state.as_mut())
            .filter(|state| state.status == Status::Running)
            .map(|state| {
                state.status = Status::Canceled;
                upsert(provider, state)
            })
            .collect()
    }
}

/// The rows of a message. Nobody but OpenCode shows the prompt of a subagent.
fn child_items(
    timeline: &mut Timeline,
    message: &Value,
    images: Option<&ProviderImageStore>,
) -> Vec<AgentTimelineItem> {
    let id = message["id"].as_str().unwrap_or_default();
    let new = !timeline.settled.contains(id);
    let mut items = timeline.message(message, images);
    if new && message["type"] == "user" {
        let prompt = message["text"].as_str().unwrap_or_default();
        items.push(user_message(prompt.to_owned(), Some(id.to_owned())));
    }
    items
}
