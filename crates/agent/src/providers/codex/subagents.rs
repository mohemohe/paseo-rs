//! The threads of subagents (upstream `registerSubAgentToolCall`, `dispatchSubAgentNotification`
//! and `loadPersistedSubAgentHistories` in `codex-app-server-agent.ts`).

use std::collections::HashSet;

use paseo_protocol::{ProviderSubagentState, ProviderSubagentStatus};

use super::super::import::text;
use super::import::{
    ThreadItem, last_status, read_items, read_thread, row_time, rows, timeline_items,
};
use super::*;
use crate::{ChildHistoryEntry, SessionHistoryEntry};

const MAX_EARLY_THREADS: usize = 32;
const MAX_EARLY_REPORTS: usize = 128;
/// How many threads of one session are read back.
const MAX_THREADS: usize = 100;

/// The row that stands for a subagent where it was started.
#[derive(Clone, PartialEq)]
struct Card {
    id: String,
    kind: String,
    description: Option<String>,
    status: ToolCallStatus,
    error: Option<String>,
}

impl Card {
    /// Upstream `mapCollabAgentToolCallItem` and `mapSubAgentActivityItem`.
    fn read(item: &Value) -> Option<Self> {
        let id = text(&item["id"])?;
        if let Some(activity) = Activity::read(item) {
            let (kind, description) = agent_name(item["agentPath"].as_str().unwrap_or_default());
            return Some(Self {
                id,
                kind,
                description,
                status: if activity.interrupted {
                    ToolCallStatus::Canceled
                } else {
                    ToolCallStatus::Running
                },
                error: None,
            });
        }
        Some(Self {
            id,
            kind: "Sub-agent".to_owned(),
            description: text(&item["prompt"]),
            status: call_status(item),
            error: text(&item["error"]["message"]).or_else(|| text(&item["error"])),
        })
    }

    fn item(&self) -> AgentTimelineItem {
        let detail = ToolCallDetail::SubAgent {
            sub_agent_type: Some(self.kind.clone()),
            description: self.description.clone(),
            child_session_id: None,
            log: Some(String::new()),
            actions: Some(Vec::new()),
        };
        let error = self
            .error
            .clone()
            .unwrap_or_else(|| "Sub-agent failed".to_owned());
        tool_call_item(
            self.id.clone(),
            "Sub-agent".to_owned(),
            self.status,
            detail,
            Some(error),
        )
    }

    fn state(&self, thread: &str, parent: Option<&str>) -> ProviderSubagentState {
        ProviderSubagentState {
            id: thread.to_owned(),
            parent_subagent_id: parent.map(str::to_owned),
            title: Some(self.kind.clone()),
            description: self.description.clone(),
            status: match self.status {
                ToolCallStatus::Running => ProviderSubagentStatus::Running,
                ToolCallStatus::Completed => ProviderSubagentStatus::Completed,
                ToolCallStatus::Failed => ProviderSubagentStatus::Failed,
                ToolCallStatus::Canceled => ProviderSubagentStatus::Canceled,
            },
            tool_call_id: Some(self.id.clone()),
            subtitle: None,
            cwd: None,
        }
    }
}

/// The name and the description of `/root/code_reviewer`: `Code reviewer` and `code_reviewer`.
fn agent_name(path: &str) -> (String, Option<String>) {
    let name = match path.strip_prefix("/root") {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => &rest[1..],
        _ => path.rsplit(['/', '\\']).next().unwrap_or_default(),
    };
    let parts: Vec<String> = name
        .split('/')
        .filter_map(|part| {
            let words: Vec<&str> = part.split(['_', '-']).filter(|w| !w.is_empty()).collect();
            let words = words.join(" ");
            let mut letters = words.trim().chars();
            let first = letters.next()?;
            Some(first.to_uppercase().chain(letters).collect())
        })
        .collect();
    let title = if parts.is_empty() {
        "Sub-agent".to_owned()
    } else {
        parts.join(" / ")
    };
    (title, Some(name.to_owned()).filter(|name| !name.is_empty()))
}

fn plain_status(status: &str) -> ToolCallStatus {
    match status.trim().to_ascii_lowercase().as_str() {
        "failed" | "failure" | "error" | "errored" | "rejected" | "denied" | "declined" => {
            ToolCallStatus::Failed
        }
        "canceled" | "cancelled" | "interrupted" | "aborted" => ToolCallStatus::Canceled,
        "completed" | "complete" | "done" | "success" | "succeeded" => ToolCallStatus::Completed,
        _ => ToolCallStatus::Running,
    }
}

/// What a tool tells about a subagent (upstream `normalizeCollabAgentChildStatus`).
fn agent_status(status: &str, tool: &str) -> ToolCallStatus {
    match status.trim().to_ascii_lowercase().as_str() {
        "error" | "errored" if !matches!(tool, "wait" | "closeAgent") => ToolCallStatus::Running,
        "running" | "pendinginit" if tool == "closeAgent" => ToolCallStatus::Canceled,
        "shutdown" => ToolCallStatus::Canceled,
        "notfound" => ToolCallStatus::Failed,
        other => plain_status(other),
    }
}

/// Upstream `resolveCollabAgentStatus`.
fn call_status(item: &Value) -> ToolCallStatus {
    let own = plain_status(item["status"].as_str().unwrap_or_default());
    if !item["error"].is_null() || own == ToolCallStatus::Failed {
        return ToolCallStatus::Failed;
    }
    let tool = item["tool"].as_str().unwrap_or_default();
    // Sending input ends with the submission, not with what the subagent does about it.
    if tool == "sendInput" {
        return own;
    }
    let states: Vec<_> = item["agentsStates"]
        .as_object()
        .into_iter()
        .flat_map(Map::values)
        .filter_map(|state| state["status"].as_str())
        .map(|status| agent_status(status, tool))
        .collect();
    let any = |status| states.contains(&status);
    if states.is_empty() {
        own
    } else if any(ToolCallStatus::Failed) {
        ToolCallStatus::Failed
    } else if any(ToolCallStatus::Canceled) {
        ToolCallStatus::Canceled
    } else if any(ToolCallStatus::Running) {
        ToolCallStatus::Running
    } else {
        ToolCallStatus::Completed
    }
}

/// Something that happened to a subagent.
struct Activity<'a> {
    thread: &'a str,
    started: bool,
    interrupted: bool,
}

impl<'a> Activity<'a> {
    fn read(item: &'a Value) -> Option<Self> {
        let kind = item["kind"].as_str()?;
        (item["type"] == "subAgentActivity"
            && matches!(kind, "started" | "interacted" | "interrupted"))
        .then_some(Self {
            thread: item["agentThreadId"].as_str()?,
            started: kind == "started",
            interrupted: kind == "interrupted",
        })
    }
}

/// A call about subagents that run already (upstream `readCodexCollabAgentControl`).
struct Control<'a> {
    /// The call sent something to its subagents, which says nothing about how they do.
    submission: bool,
    threads: Vec<&'a str>,
    updates: Vec<(&'a str, Outcome)>,
}

#[derive(Clone, Copy)]
struct Outcome {
    status: ToolCallStatus,
    /// The subagent was put away, whatever it had done before.
    closed: bool,
}

impl Outcome {
    fn after(self, previous: ToolCallStatus) -> ToolCallStatus {
        if previous != ToolCallStatus::Running
            && (self.closed || self.status == ToolCallStatus::Running)
        {
            previous
        } else {
            self.status
        }
    }
}

impl<'a> Control<'a> {
    fn read(item: &'a Value) -> Option<Self> {
        if item["type"] != "collabAgentToolCall" {
            return None;
        }
        let tool = item["tool"].as_str()?;
        let mut threads = receivers(item);
        match tool {
            "sendInput" if item["status"] == "completed" && item["error"].is_null() => Some(Self {
                submission: true,
                threads,
                updates: Vec::new(),
            }),
            "wait" | "closeAgent" => {
                let states = item["agentsStates"].as_object().into_iter().flatten();
                let updates: Vec<_> = states
                    .filter_map(|(thread, state)| {
                        let status = state["status"].as_str()?;
                        let outcome = Outcome {
                            status: agent_status(status, tool),
                            closed: status == "shutdown" || tool == "closeAgent",
                        };
                        Some((thread.as_str(), outcome))
                    })
                    .collect();
                threads.extend(updates.iter().map(|(thread, _)| *thread));
                Some(Self {
                    submission: false,
                    threads,
                    updates,
                })
            }
            _ => None,
        }
    }
}

fn receivers(item: &Value) -> Vec<&str> {
    let threads = item["receiverThreadIds"].as_array().into_iter().flatten();
    threads.filter_map(Value::as_str).collect()
}

/// The threads that the item started.
fn spawned(item: &Value) -> Vec<&str> {
    match Activity::read(item) {
        Some(activity) if activity.started => vec![activity.thread],
        None if item["tool"] == "spawnAgent" => receivers(item),
        _ => Vec::new(),
    }
}

fn is_about_subagents(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("subAgentActivity" | "collabAgentToolCall")
    )
}

/// Collects the events of a report.
pub(super) struct Reports<'a> {
    provider: &'a str,
    images: Option<ProviderImageStore>,
    pub(super) events: Vec<AgentStreamEvent>,
}

impl<'a> Reports<'a> {
    pub(super) fn new(provider: &'a str, images: Option<ProviderImageStore>) -> Self {
        Self {
            provider,
            images,
            events: Vec::new(),
        }
    }

    fn upsert(&mut self, thread: &str, call: &Call) {
        self.events
            .push(AgentStreamEvent::ProviderSubagentUpserted {
                provider: self.provider.to_owned(),
                subagent: call.card.state(thread, call.parent.as_deref()),
            });
    }

    /// `None` is the session's own thread.
    fn timeline(&mut self, thread: Option<&str>, item: AgentTimelineItem) {
        self.events.push(match thread {
            None => timeline_event(self.provider, item),
            Some(thread) => AgentStreamEvent::ProviderSubagentTimeline {
                provider: self.provider.to_owned(),
                subagent_id: thread.to_owned(),
                item,
            },
        });
    }
}

struct Call {
    card: Card,
    /// The thread of the subagent that made the call.
    parent: Option<String>,
    /// The items that were already counted, as each arrives twice.
    activities: HashSet<String>,
}

#[derive(Default)]
struct Thread {
    call: String,
    texts: StreamedText,
    prompts: HashSet<String>,
    compacting: bool,
}

#[derive(Default)]
pub(super) struct Subagents {
    calls: HashMap<String, Call>,
    threads: HashMap<String, Thread>,
    /// What threads reported before the call that started them.
    early: VecDeque<(String, VecDeque<(String, Value)>)>,
}

impl Subagents {
    /// Takes an item of the session's own thread `root`, or of the subagent `parent`. Returns
    /// whether it was about subagents.
    pub(super) fn item(
        &mut self,
        root: Option<&str>,
        parent: Option<&str>,
        item: &Value,
        out: &mut Reports<'_>,
    ) -> bool {
        if !is_about_subagents(item) {
            return false;
        }
        if self.is_known(item, out) {
            return true;
        }
        let Some(card) = Card::read(item) else {
            return true;
        };
        let id = card.id.clone();
        let call = self.calls.entry(id.clone()).or_insert_with(|| Call {
            card: card.clone(),
            parent: parent.map(str::to_owned),
            activities: HashSet::new(),
        });
        call.card = card;
        if Activity::read(item).is_some() {
            call.activities.insert(id.clone());
        }
        let mut started = Vec::new();
        for thread in spawned(item) {
            if root == Some(thread) {
                continue;
            }
            let known = self
                .threads
                .entry(thread.to_owned())
                .or_insert_with(|| Thread {
                    call: id.clone(),
                    ..Thread::default()
                });
            if known.call == id {
                out.upsert(thread, call);
                started.push(thread);
            }
        }
        out.timeline(call.parent.as_deref(), call.card.item());
        for thread in started {
            let position = self.early.iter().position(|(early, _)| early == thread);
            let reports = position.and_then(|position| self.early.remove(position));
            for (method, params) in reports.into_iter().flat_map(|(_, reports)| reports) {
                self.report(root, thread, &method, &params, out);
            }
        }
        true
    }

    /// Applies an item to the subagents that it is about. Returns whether it needs no row.
    fn is_known(&mut self, item: &Value, out: &mut Reports<'_>) -> bool {
        if let Some(control) = Control::read(item) {
            for (thread, outcome) in &control.updates {
                let Some(id) = self.threads.get(*thread).map(|thread| thread.call.clone()) else {
                    continue;
                };
                if let Some(call) = self.calls.get(&id) {
                    let status = outcome.after(call.card.status);
                    self.change(&id, status, true, None, out);
                }
            }
            return !control.submission
                && !control.threads.is_empty()
                && !item["id"]
                    .as_str()
                    .is_some_and(|id| self.calls.contains_key(id))
                && control
                    .threads
                    .iter()
                    .all(|t| self.threads.contains_key(*t));
        }
        let Some(activity) = Activity::read(item) else {
            return false;
        };
        let Some(id) = self.threads.get(activity.thread).map(|t| t.call.clone()) else {
            return false;
        };
        let Some(call) = self.calls.get_mut(&id) else {
            return false;
        };
        if let Some(item_id) = item["id"].as_str()
            && !call.activities.insert(item_id.to_owned())
        {
            return true;
        }
        let status = if activity.interrupted {
            ToolCallStatus::Canceled
        } else {
            ToolCallStatus::Running
        };
        let kind = Card::read(item).map(|card| card.kind);
        self.change(&id, status, false, kind, out);
        true
    }

    /// Only a new turn starts a subagent again that had ended.
    fn change(
        &mut self,
        id: &str,
        status: ToolCallStatus,
        reopen: bool,
        kind: Option<String>,
        out: &mut Reports<'_>,
    ) {
        let Some(call) = self.calls.get_mut(id) else {
            return;
        };
        let mut card = call.card.clone();
        if reopen || status != ToolCallStatus::Running || card.status == ToolCallStatus::Running {
            card.status = status;
        }
        if let Some(kind) = kind {
            card.kind = kind;
        }
        if card == call.card {
            return;
        }
        call.card = card;
        for (thread, _) in self.threads.iter().filter(|(_, thread)| thread.call == id) {
            out.upsert(thread, call);
        }
        out.timeline(call.parent.as_deref(), call.card.item());
    }

    /// Takes what a thread other than `root` reports.
    pub(super) fn report(
        &mut self,
        root: Option<&str>,
        thread: &str,
        method: &str,
        params: &Value,
        out: &mut Reports<'_>,
    ) {
        if !matches!(
            method,
            "thread/started"
                | "thread/compacted"
                | "turn/started"
                | "turn/completed"
                | "item/started"
                | "item/completed"
                | "item/agentMessage/delta"
                | "item/reasoning/summaryTextDelta"
                | "item/reasoning/textDelta"
        ) {
            return;
        }
        let Some(state) = self.threads.get_mut(thread) else {
            self.hold(thread, method, params);
            return;
        };
        let id = state.call.clone();
        let item = &params["item"];
        match method {
            "thread/started" | "turn/started" => {
                self.change(&id, ToolCallStatus::Running, true, None, out);
            }
            "thread/compacted" => state.end_compaction(thread, out),
            "turn/completed" => {
                state.end_compaction(thread, out);
                let status = match params["turn"]["status"].as_str() {
                    Some("failed") => ToolCallStatus::Failed,
                    Some("interrupted") => ToolCallStatus::Canceled,
                    _ => ToolCallStatus::Completed,
                };
                self.change(&id, status, false, None, out);
            }
            _ if item["type"] == "userMessage" => {
                let item_id = item["id"].as_str().unwrap_or_default();
                if !item_id.is_empty() && state.prompts.insert(item_id.to_owned()) {
                    for item in timeline_items(item, None) {
                        out.timeline(Some(thread), item);
                    }
                }
                self.change(&id, ToolCallStatus::Running, false, None, out);
            }
            _ if item["type"] == "contextCompaction" => {
                if method == "item/completed" {
                    state.end_compaction(thread, out);
                } else if !state.compacting {
                    state.compacting = true;
                    out.timeline(Some(thread), compaction_item(true, None));
                }
            }
            _ => {
                if is_about_subagents(item) {
                    self.item(root, Some(thread), item, out);
                } else {
                    let images = out.images.clone();
                    for item in reported_items(&mut state.texts, images.as_ref(), method, params) {
                        out.timeline(Some(thread), item);
                    }
                }
                if method == "item/started" {
                    self.change(&id, ToolCallStatus::Running, false, None, out);
                }
            }
        }
    }

    fn hold(&mut self, thread: &str, method: &str, params: &Value) {
        let report = (method.to_owned(), params.clone());
        if let Some((_, reports)) = self.early.iter_mut().find(|(early, _)| early == thread) {
            if reports.len() >= MAX_EARLY_REPORTS {
                reports.pop_front();
            }
            reports.push_back(report);
            return;
        }
        if self.early.len() >= MAX_EARLY_THREADS {
            self.early.pop_front();
        }
        self.early
            .push_back((thread.to_owned(), VecDeque::from([report])));
    }

    /// Codex is gone, and its subagents with it.
    pub(super) fn cancel(&mut self, out: &mut Reports<'_>) {
        let ids: HashSet<String> = self.threads.values().map(|t| t.call.clone()).collect();
        for id in ids {
            let call = self.calls.get(&id);
            if call.is_some_and(|call| call.card.status == ToolCallStatus::Running) {
                self.change(&id, ToolCallStatus::Canceled, false, None, out);
            }
        }
    }

    /// Follows the subagents of an earlier run, which the session can still talk to.
    pub(super) fn restore(&mut self, children: &[Child]) {
        for child in children {
            if self.threads.contains_key(&child.thread) {
                continue;
            }
            let id = child.card.id.clone();
            self.calls.entry(id.clone()).or_insert_with(|| Call {
                activities: HashSet::from([id.clone()]),
                card: child.card.clone(),
                parent: child.parent.map(|parent| children[parent].thread.clone()),
            });
            let thread = Thread {
                call: id,
                ..Thread::default()
            };
            self.threads.insert(child.thread.clone(), thread);
        }
    }
}

impl Thread {
    fn end_compaction(&mut self, thread: &str, out: &mut Reports<'_>) {
        if std::mem::take(&mut self.compacting) {
            out.timeline(Some(thread), compaction_item(false, None));
        }
    }
}

/// The rows of a stored thread and the subagents it started.
pub(super) struct History {
    pub(super) rows: Vec<SessionHistoryEntry>,
    routes: Vec<Route>,
}

struct Route {
    thread: String,
    card: Card,
    /// Where the card is.
    row: usize,
    time: Option<String>,
    /// The subagent was given more to do, so what it did before no longer counts.
    follow_up: bool,
}

/// Upstream `projectCodexThreadHistory`.
pub(super) fn project(items: &[ThreadItem], images: Option<&ProviderImageStore>) -> History {
    let mut history = History {
        rows: Vec::new(),
        routes: Vec::new(),
    };
    for row in items {
        if is_about_subagents(&row.item) {
            history.add(row);
        } else {
            history.rows.extend(rows(row, images));
        }
    }
    history
}

impl History {
    fn add(&mut self, row: &ThreadItem) {
        let item = &row.item;
        if let Some(control) = Control::read(item) {
            for route in &mut self.routes {
                if control.submission && control.threads.contains(&route.thread.as_str()) {
                    route.follow_up = true;
                }
                let update = control.updates.iter().find(|(id, _)| *id == route.thread);
                if let Some((_, outcome)) = update {
                    route.card.status = if std::mem::take(&mut route.follow_up) {
                        outcome.status
                    } else {
                        outcome.after(route.card.status)
                    };
                    self.rows[route.row].item = route.card.item();
                }
            }
            let known = |thread: &&str| self.routes.iter().any(|route| route.thread == *thread);
            if !control.submission
                && !control.threads.is_empty()
                && control.threads.iter().all(known)
            {
                return;
            }
        }
        let Some(mut card) = Card::read(item) else {
            return;
        };
        if let Some(activity) = Activity::read(item) {
            // A stored activity is over, whatever the subagent did then.
            if !activity.interrupted {
                card.status = ToolCallStatus::Completed;
            }
            let mut routes = self.routes.iter_mut();
            if let Some(route) = routes.find(|route| route.thread == activity.thread) {
                route.card.status = card.status;
                route.card.kind = card.kind;
                self.rows[route.row].item = route.card.item();
                return;
            }
        }
        let time = row_time(row);
        for thread in spawned(item) {
            self.routes.push(Route {
                thread: thread.to_owned(),
                card: card.clone(),
                row: self.rows.len(),
                time: time.clone(),
                follow_up: false,
            });
        }
        self.rows.push(SessionHistoryEntry::new(time, card.item()));
    }
}

/// A subagent of an earlier run.
pub(super) struct Child {
    thread: String,
    card: Card,
    /// The index of the subagent that started it.
    parent: Option<usize>,
    time: Option<String>,
    rows: Vec<SessionHistoryEntry>,
}

/// Reads the threads of the subagents that `history` names, and theirs.
pub(super) async fn read_children(
    rpc: &JsonRpcProcess,
    root: &str,
    history: &mut History,
    images: Option<&ProviderImageStore>,
) -> Vec<Child> {
    let mut children: Vec<Child> = Vec::new();
    let mut seen = HashSet::from([root.to_owned()]);
    let routes = std::mem::take(&mut history.routes);
    let mut queue: VecDeque<(Option<usize>, Route)> =
        routes.into_iter().map(|route| (None, route)).collect();
    while let Some((parent, mut route)) = queue.pop_front() {
        if children.len() >= MAX_THREADS {
            break;
        }
        if !seen.insert(route.thread.clone()) {
            continue;
        }
        // The card stays without its thread.
        let thread = read_thread(rpc, &route.thread, false).await;
        let thread = thread.unwrap_or_default();
        let items = read_items(rpc, &thread, &route.thread).await;
        let items = items.unwrap_or_default();
        if route.card.status == ToolCallStatus::Running {
            // Nothing runs before the session goes on.
            let last = last_status(rpc, &thread, &route.thread).await;
            route.card.status = match last.as_deref() {
                Some("failed") => ToolCallStatus::Failed,
                Some("interrupted") => ToolCallStatus::Canceled,
                _ => ToolCallStatus::Completed,
            };
        }
        let own = project(&items, images);
        let above = match parent {
            None => &mut history.rows,
            Some(parent) => &mut children[parent].rows,
        };
        above[route.row].item = route.card.item();
        let index = children.len();
        queue.extend(own.routes.into_iter().map(|route| (Some(index), route)));
        children.push(Child {
            thread: route.thread,
            card: route.card,
            parent,
            time: route.time,
            rows: own.rows,
        });
    }
    children
}

/// The events that show the subagents again.
pub(super) fn child_history(provider: &str, children: Vec<Child>) -> Vec<ChildHistoryEntry> {
    let threads: Vec<String> = children.iter().map(|child| child.thread.clone()).collect();
    let mut entries = Vec::new();
    for child in children {
        let parent = child.parent.map(|parent| threads[parent].as_str());
        entries.push(ChildHistoryEntry {
            timestamp: child.time,
            event: AgentStreamEvent::ProviderSubagentUpserted {
                provider: provider.to_owned(),
                subagent: child.card.state(&child.thread, parent),
            },
        });
        entries.extend(child.rows.into_iter().map(|row| ChildHistoryEntry {
            timestamp: row.timestamp,
            event: AgentStreamEvent::ProviderSubagentTimeline {
                provider: provider.to_owned(),
                subagent_id: child.thread.clone(),
                item: row.item,
            },
        }));
    }
    entries
}
