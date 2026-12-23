//! The child sessions that OpenCode's `task` tool starts (upstream `opencode-agent.ts` and
//! `opencode/subagent-presentation.ts`).

use std::collections::{HashMap, HashSet, VecDeque};

use paseo_protocol::{
    AgentStreamEvent, AgentTimelineItem, ProviderSubagentState, ProviderSubagentStatus as Status,
    ToolCallDetail, ToolCallStatus,
};
use serde_json::Value;

use super::super::common::timeline_event;
use super::super::import::{text, timestamp};
use super::super::turn_metrics::opencode_tokens;
use super::{HTTP_TIMEOUT, HttpTarget, Parts, import, part_event, url_encode};
use crate::{ChildHistoryEntry, ProviderImageStore, SessionHistoryEntry};

/// How many child sessions are read back.
pub(super) const MAX_CHILDREN: usize = 100;

/// What the subtitle of a subagent tells.
#[derive(Clone, Default)]
pub(super) struct Facts {
    pub(super) agent: Option<String>,
    pub(super) model: Option<String>,
    pub(super) variant: Option<String>,
    pub(super) tokens: Option<f64>,
}

impl Facts {
    /// Upstream `buildOpenCodeSubagentSubtitle`.
    pub(super) fn subtitle(&self) -> Option<String> {
        let variant = self.variant.as_deref().map(|variant| match variant {
            "xhigh" => "Extra High".to_owned(),
            variant => {
                let words = variant.split(|c: char| matches!(c, '-' | '_') || c.is_whitespace());
                let words = words.filter_map(|word| {
                    let mut letters = word.chars();
                    let first = letters.next()?;
                    Some(first.to_uppercase().chain(letters).collect::<String>())
                });
                words.collect::<Vec<_>>().join(" ")
            }
        });
        let tokens = self.tokens.filter(|tokens| *tokens > 0.0).map(|tokens| {
            if tokens < 1000.0 {
                format!("{} tokens", tokens.round())
            } else {
                format!("{}k tokens", (tokens / 100.0).round() / 10.0)
            }
        });
        let parts = [self.agent.clone(), self.model.clone(), variant, tokens];
        let parts: Vec<String> = parts.into_iter().flatten().collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// What a reply tells. It counts its tokens when it is complete.
    fn read(&mut self, info: &Value) {
        let tokens = (!info["time"]["completed"].is_null())
            .then(|| opencode_tokens(&info["tokens"]))
            .flatten()
            .map(|tokens| tokens.iter().sum());
        self.agent = text(&info["agent"]).or_else(|| self.agent.take());
        self.model = text(&info["modelID"]).or_else(|| self.model.take());
        self.variant = text(&info["variant"]).or_else(|| self.variant.take());
        self.tokens = tokens.filter(|tokens: &f64| *tokens > 0.0).or(self.tokens);
    }
}

pub(super) fn new_state(id: &str, status: Status) -> ProviderSubagentState {
    ProviderSubagentState {
        id: id.to_owned(),
        parent_subagent_id: None,
        title: None,
        description: None,
        status,
        tool_call_id: None,
        subtitle: None,
        cwd: None,
    }
}

pub(super) fn upsert(provider: &str, state: &ProviderSubagentState) -> AgentStreamEvent {
    AgentStreamEvent::ProviderSubagentUpserted {
        provider: provider.to_owned(),
        subagent: state.clone(),
    }
}

pub(super) fn child_row(provider: &str, id: &str, item: AgentTimelineItem) -> AgentStreamEvent {
    AgentStreamEvent::ProviderSubagentTimeline {
        provider: provider.to_owned(),
        subagent_id: id.to_owned(),
        item,
    }
}

/// A child session of an earlier run.
pub(super) struct Restored {
    pub(super) state: ProviderSubagentState,
    pub(super) created: Option<String>,
    pub(super) rows: Vec<SessionHistoryEntry>,
}

pub(super) fn child_history(provider: &str, children: Vec<Restored>) -> Vec<ChildHistoryEntry> {
    let mut entries = Vec::new();
    for child in children {
        entries.push(ChildHistoryEntry {
            timestamp: child.created,
            event: upsert(provider, &child.state),
        });
        entries.extend(child.rows.into_iter().map(|row| ChildHistoryEntry {
            timestamp: row.timestamp,
            event: child_row(provider, &child.state.id, row.item),
        }));
    }
    entries
}

#[derive(Default)]
struct Kid {
    parts: Parts,
    facts: Facts,
    /// The session itself was reported, not only the call that started it.
    detected: bool,
    /// When the session last changed.
    updated: Option<f64>,
}

/// The child sessions of a live OpenCode 1 session.
#[derive(Default)]
pub(super) struct Subagents {
    kids: HashMap<String, Kid>,
    states: HashMap<String, ProviderSubagentState>,
    /// The child session of each call that names one.
    calls: HashMap<String, String>,
    /// The rows of running calls that do not name theirs yet.
    waiting: HashMap<String, AgentTimelineItem>,
}

impl Subagents {
    pub(super) fn knows(&self, session: &str) -> bool {
        self.kids.contains_key(session)
    }

    /// Whether a subagent ended and did nothing since, as its record tells.
    pub(super) fn is_done(&self, session: &str, info: &Value) -> bool {
        let state = self.states.get(session);
        state.is_some_and(|state| state.status != Status::Running)
            && self.kids.get(session).is_some_and(|kid| {
                let updated = info["time"]["updated"].as_f64();
                updated.is_some() && kid.updated == updated
            })
    }

    /// Where a subagent works.
    pub(super) fn cwd(&self, session: &str) -> Option<&str> {
        self.states.get(session)?.cwd.as_deref()
    }

    /// Changes what is known about a subagent, and reports it when that made a difference.
    fn change(
        &mut self,
        provider: &str,
        id: &str,
        change: impl FnOnce(&mut ProviderSubagentState),
        out: &mut Vec<AgentStreamEvent>,
    ) {
        let known = self.states.get(id);
        let mut state = known
            .cloned()
            .unwrap_or_else(|| new_state(id, Status::Running));
        change(&mut state);
        if known != Some(&state) {
            out.push(upsert(provider, &state));
            self.states.insert(id.to_owned(), state);
        }
    }

    /// Takes the record of a session, which can be a child of `root` or of another child.
    pub(super) fn session(
        &mut self,
        provider: &str,
        root: &str,
        info: &Value,
        out: &mut Vec<AgentStreamEvent>,
    ) {
        let (Some(id), Some(parent)) = (info["id"].as_str(), info["parentID"].as_str()) else {
            return;
        };
        if id == root || !(parent == root || self.knows(parent)) {
            return;
        }
        let kid = self.kids.entry(id.to_owned()).or_default();
        kid.updated = info["time"]["updated"].as_f64().or(kid.updated);
        if !std::mem::replace(&mut kid.detected, true) {
            let facts = &mut kid.facts;
            facts.agent = facts.agent.take().or_else(|| text(&info["agent"]));
            facts.model = facts.model.take().or_else(|| text(&info["model"]["id"]));
            let variant = || text(&info["model"]["variant"]);
            facts.variant = facts.variant.take().or_else(variant);
            let facts = facts.clone();
            let describe = |state: &mut ProviderSubagentState| {
                state.parent_subagent_id = (parent != root).then(|| parent.to_owned());
                state.title = state.title.take().or_else(|| facts.agent.clone());
                state.description = state.description.take().or_else(|| text(&info["title"]));
                state.cwd = text(&info["directory"]);
                state.subtitle = facts.subtitle();
            };
            self.change(provider, id, describe, out);
        }
        // OpenCode names the session in its call only later. A single call can mean no other.
        let linked = parent != root || self.calls.values().any(|child| child == id);
        let waiting = if linked || self.waiting.len() != 1 {
            None
        } else {
            std::mem::take(&mut self.waiting).into_values().next()
        };
        if let Some(mut item) = waiting {
            if let AgentTimelineItem::ToolCall {
                detail:
                    ToolCallDetail::SubAgent {
                        child_session_id, ..
                    },
                ..
            } = &mut item
            {
                *child_session_id = Some(id.to_owned());
            }
            self.call(provider, &mut item, out);
            out.push(timeline_event(provider, item));
        }
    }

    /// Takes a row of the session itself. The call of a subagent tells what the subagent does.
    pub(super) fn call(
        &mut self,
        provider: &str,
        item: &mut AgentTimelineItem,
        out: &mut Vec<AgentStreamEvent>,
    ) {
        let copy = item.clone();
        let AgentTimelineItem::ToolCall {
            call_id,
            status,
            detail:
                ToolCallDetail::SubAgent {
                    sub_agent_type,
                    description,
                    child_session_id,
                    ..
                },
            ..
        } = item
        else {
            return;
        };
        if child_session_id.is_none() {
            *child_session_id = self.calls.get(call_id).cloned();
        }
        let Some(child) = child_session_id.clone() else {
            if *status == ToolCallStatus::Running {
                self.waiting.insert(call_id.clone(), copy);
            } else {
                self.waiting.remove(call_id);
            }
            return;
        };
        self.waiting.remove(call_id);
        if self.calls.insert(call_id.clone(), child.clone()).as_ref() == Some(&child) {
            return;
        }
        let known = self.states.contains_key(&child);
        let kid = self.kids.entry(child.clone()).or_default();
        if sub_agent_type.is_some() {
            kid.facts.agent.clone_from(sub_agent_type);
        }
        let subtitle = kid.facts.subtitle();
        let describe = |state: &mut ProviderSubagentState| {
            if !known && *status != ToolCallStatus::Running {
                state.status = Status::Completed;
            }
            state.tool_call_id = Some(call_id.clone());
            state.title = sub_agent_type.clone().or_else(|| state.title.take());
            state.description = description.clone().or_else(|| state.description.take());
            state.subtitle = subtitle;
        };
        self.change(provider, &child, describe, out);
    }

    /// Takes an event of a child session.
    pub(super) fn event(
        &mut self,
        provider: &str,
        session: &str,
        kind: &str,
        props: &Value,
        images: Option<&ProviderImageStore>,
        out: &mut Vec<AgentStreamEvent>,
    ) {
        // The server can have other sessions too.
        if !self.knows(session) {
            return;
        }
        let status = match kind {
            "session.status" => match props["status"]["type"].as_str() {
                Some("busy") => Some(Status::Running),
                _ => None,
            },
            "session.idle" => self
                .states
                .get(session)
                .is_some_and(|state| state.status == Status::Running)
                .then_some(Status::Completed),
            "session.error" => Some(end_of(&props["error"])),
            _ => None,
        };
        if let Some(status) = status {
            self.change(provider, session, |state| state.status = status, out);
        }
        let Some(kid) = self.kids.get_mut(session) else {
            return;
        };
        for item in kid.parts.items(provider, kind, props, images) {
            out.push(child_row(provider, session, item));
        }
        let info = &props["info"];
        if kind == "message.updated" && info["role"] == "assistant" {
            kid.facts.read(info);
            let (agent, subtitle) = (kid.facts.agent.clone(), kid.facts.subtitle());
            let describe = |state: &mut ProviderSubagentState| {
                state.title = state.title.take().or(agent);
                state.subtitle = subtitle;
            };
            self.change(provider, session, describe, out);
        }
    }

    /// OpenCode is gone, and its subagents with it.
    pub(super) fn cancel(&mut self, provider: &str) -> Vec<AgentStreamEvent> {
        let running = self.states.values_mut();
        running
            .filter(|state| state.status == Status::Running)
            .map(|state| {
                state.status = Status::Canceled;
                upsert(provider, state)
            })
            .collect()
    }

    /// Follows the subagents of an earlier run.
    pub(super) fn restore(&mut self, children: &[Child]) {
        for child in children {
            let id = &child.shown.state.id;
            if self.knows(id) {
                continue;
            }
            if let Some(call) = &child.shown.state.tool_call_id {
                self.calls.insert(call.clone(), id.clone());
            }
            self.states.insert(id.clone(), child.shown.state.clone());
            let kid = Kid {
                parts: Parts::shown(child.parts.iter().cloned()),
                facts: child.facts.clone(),
                detected: true,
                updated: child.updated,
            };
            self.kids.insert(id.clone(), kid);
        }
    }
}

fn end_of(error: &Value) -> Status {
    if error["name"] == "MessageAbortedError" {
        Status::Canceled
    } else {
        Status::Failed
    }
}

pub(super) struct Child {
    shown: Restored,
    facts: Facts,
    /// The parts that the rows already show.
    parts: Vec<String>,
    updated: Option<f64>,
}

/// Reads the child sessions below a session, whose own messages tell what they were for.
pub(super) async fn read(
    target: &HttpTarget,
    provider: &str,
    root: &str,
    cwd: &str,
    messages: &[&Value],
    images: Option<&ProviderImageStore>,
) -> Result<Vec<Child>, String> {
    let get = async |path: String| target.request_json("GET", &path, None, HTTP_TIMEOUT).await;
    let mut calls = HashMap::new();
    let parts = messages.iter().filter_map(|row| row["parts"].as_array());
    for part in parts.flatten() {
        if let Some(AgentStreamEvent::Timeline { item, .. }) = part_event(provider, part)
            && let AgentTimelineItem::ToolCall {
                call_id,
                detail:
                    ToolCallDetail::SubAgent {
                        sub_agent_type,
                        description,
                        child_session_id: Some(child),
                        ..
                    },
                ..
            } = *item
        {
            calls.insert(child, (call_id, sub_agent_type, description));
        }
    }
    let mut children = Vec::new();
    let mut statuses: HashMap<String, Value> = HashMap::new();
    let mut seen = HashSet::from([root.to_owned()]);
    let mut queue = VecDeque::from([(root.to_owned(), cwd.to_owned())]);
    while let Some((parent, directory)) = queue.pop_front() {
        let path = format!(
            "/session/{}/children?directory={}",
            url_encode(&parent),
            url_encode(&directory)
        );
        for info in get(path).await?.as_array().into_iter().flatten() {
            let Some(id) = info["id"].as_str() else {
                continue;
            };
            if children.len() >= MAX_CHILDREN || !seen.insert(id.to_owned()) {
                continue;
            }
            let own = text(&info["directory"]).unwrap_or_else(|| directory.clone());
            let query = format!("?directory={}", url_encode(&own));
            queue.push_back((id.to_owned(), own.clone()));
            if !statuses.contains_key(&own) {
                let status = get(format!("/session/status{query}")).await;
                statuses.insert(own.clone(), status.unwrap_or_default());
            }
            let path = format!("/session/{}/message{query}", url_encode(id));
            // A subagent without its rows still tells that it was there.
            let stored = get(path).await.unwrap_or_default();
            let mut stored = import::active_messages(info, &stored);
            let last = stored
                .iter()
                .rfind(|row| row["info"]["role"] == "assistant");
            let last = last.map_or(&Value::Null, |row| &row["info"]);
            let status = &statuses[&own][id]["type"];
            let mut state = new_state(id, Status::Completed);
            if matches!(status.as_str(), Some("busy" | "retry")) {
                state.status = Status::Running;
            } else if !last["error"].is_null() {
                state.status = end_of(&last["error"]);
            }
            let mut facts = Facts {
                agent: text(&info["agent"]),
                model: text(&info["model"]["id"]),
                variant: text(&info["model"]["variant"]),
                tokens: None,
            };
            facts.read(last);
            // What is still being written comes with the events.
            stored.retain(|row| {
                row["info"]["role"] != "assistant" || !row["info"]["time"]["completed"].is_null()
            });
            let (call, kind, description) = calls.remove(id).map_or_else(
                || (None, None, None),
                |(call, kind, description)| (Some(call), kind, description),
            );
            state.parent_subagent_id = (parent != root).then(|| parent.clone());
            state.title = kind.or_else(|| facts.agent.clone());
            state.description = description.or_else(|| text(&info["title"]));
            state.tool_call_id = call;
            state.subtitle = facts.subtitle();
            state.cwd = Some(own);
            let parts = stored.iter().filter_map(|row| row["parts"].as_array());
            children.push(Child {
                parts: parts
                    .flatten()
                    .filter_map(|part| text(&part["id"]))
                    .collect(),
                shown: Restored {
                    state,
                    created: timestamp(&info["time"]["created"]),
                    rows: import::history(provider, &stored, images),
                },
                facts,
                updated: info["time"]["updated"].as_f64(),
            });
        }
    }
    Ok(children)
}

pub(super) fn entries(provider: &str, children: Vec<Child>) -> Vec<ChildHistoryEntry> {
    let shown = children.into_iter().map(|child| child.shown);
    child_history(provider, shown.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subtitle_tells_who_works_with_what() {
        let facts = |variant: &str, tokens| Facts {
            agent: Some("explore".into()),
            model: Some("m".into()),
            variant: Some(variant.into()),
            tokens,
        };
        let shown = |facts: Facts| facts.subtitle().unwrap();
        assert_eq!(shown(facts("very-high", None)), "explore · m · Very High");
        assert_eq!(
            shown(facts("xhigh", Some(999.4))),
            "explore · m · Extra High · 999 tokens"
        );
        assert_eq!(
            shown(facts("max", Some(12_345.0))),
            "explore · m · Max · 12.3k tokens"
        );
        assert_eq!(Facts::default().subtitle(), None);
    }
}
