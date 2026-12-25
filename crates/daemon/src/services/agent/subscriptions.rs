//! Durable subscriptions to other agents (upstream `agent-subscriptions`). A subscriber hears
//! each time an agent settles, fails, needs permission or closes while active, until it
//! unsubscribes or one of the two is gone.
//!
//! Session actors only note what happened under the state lock. One worker then looks at every
//! subscription together, so an agent that waits for others settles after all of them did.
use super::*;
use paseo_core::agent_storage::AgentStatus as Status;
use paseo_core::agent_subscriptions::{AgentSubscription, AgentSubscriptionStore};
use paseo_core::agent_work::AgentWorkStore;
use paseo_protocol::{AgentMessageEvent, ToolCallStatus};

mod remote;
use remote::Remote;

const MESSAGE_LIMIT: usize = 4000;
const ERROR_LIMIT: usize = 2000;
/// What the subscriber counts as told when the agent never ran a turn.
const NEVER_SETTLED: &str = "settled:initial";

#[derive(Default)]
pub(super) struct Subscriptions {
    /// By watched agent, then by subscriber.
    watches: HashMap<String, HashMap<String, Watch>>,
    /// The messages waiting for watched agents, and the agent each notifies about. `None` is
    /// any other message.
    queued: Vec<(String, Option<String>)>,
    /// Counts the messages noted, to tell when `queued` was read before one of them.
    queue_generation: u64,
    /// By agent, the turns opened by nothing but notifications, and the agents those are about.
    notice_turns: HashMap<String, HashMap<String, HashSet<String>>>,
    /// Agents being archived or deleted. `closed` tells their subscribers.
    closing: HashSet<String>,
    /// The subscriptions to agents of connected hosts.
    remote: Vec<Remote>,
}

struct Watch {
    record: AgentSubscription,
    /// The agent worked since its subscriber was last told that it settled.
    active: bool,
    /// The agent is being created, and its first turn has yet to start.
    creating: bool,
    ended: Option<Ended>,
    failures: VecDeque<Failure>,
    last_failed: Option<String>,
    /// A notice is on its way to the subscriber's queue.
    delivering: bool,
    /// The permission requests already told of.
    seen: HashSet<String>,
    report: Report,
}

/// The agent's last completed turn.
struct Ended {
    turn: String,
    /// Set when nothing but notifications about these agents opened the turn.
    notices: Option<HashSet<String>>,
}

#[derive(Clone)]
struct Failure {
    turn: String,
    canceled: bool,
    error: Option<String>,
}

/// Whether the agent already told its subscriber itself, and did nothing since.
#[derive(Default)]
struct Report {
    reported: bool,
    worked_since: bool,
    turn_ended: bool,
    running_tools: HashSet<String>,
    /// The agent's running calls of the tool it reports with.
    sending: HashSet<String>,
    /// The agent reported from another host, whose word of the call that did it is still to come.
    call_expected: bool,
}

impl Report {
    fn mark(&mut self, remote: bool) {
        self.reported = true;
        self.worked_since = false;
        self.call_expected = remote && self.sending.is_empty();
    }

    fn told(&self) -> bool {
        self.reported && !self.worked_since
    }

    fn observe(&mut self, event: &AgentStreamEvent) {
        match event {
            // A queued prompt outlives the turn before it, however that ends.
            AgentStreamEvent::TurnCompleted { .. }
            | AgentStreamEvent::TurnFailed { .. }
            | AgentStreamEvent::TurnCanceled { .. } => self.turn_ended = true,
            AgentStreamEvent::TurnStarted { .. } if self.turn_ended => {
                *self = Self::default();
            }
            AgentStreamEvent::Timeline { item, .. } => {
                let AgentTimelineItem::ToolCall {
                    name,
                    call_id,
                    status,
                    agent_message: None,
                    ..
                } = item.as_ref()
                else {
                    return;
                };
                let name = name.trim().to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "send_agent_prompt" | "paseo_send_agent_prompt" | "mcp_paseo_send_agent_prompt"
                ) || name.ends_with("__send_agent_prompt")
                    || name.ends_with(".send_agent_prompt")
                {
                    if *status == ToolCallStatus::Running {
                        self.sending.insert(call_id.clone());
                    } else {
                        self.sending.remove(call_id);
                    }
                    if std::mem::take(&mut self.call_expected) {
                        self.worked_since = false;
                    }
                    return;
                }
                // A result from work already in flight before the report
                // isn't evidence that the agent started more work.
                if *status == ToolCallStatus::Running {
                    self.running_tools.insert(call_id.clone());
                    self.worked_since = true;
                } else if !self.running_tools.remove(call_id) {
                    self.worked_since = true;
                }
            }
            _ => {}
        }
    }
}

impl Watch {
    fn new(record: AgentSubscription) -> Self {
        Self {
            record,
            active: false,
            creating: false,
            ended: None,
            failures: VecDeque::new(),
            last_failed: None,
            delivering: false,
            seen: HashSet::new(),
            report: Report::default(),
        }
    }

    fn fail(&mut self, failure: Failure) {
        if self.last_failed.as_ref() != Some(&failure.turn) {
            self.last_failed = Some(failure.turn.clone());
            self.failures.push_back(failure);
        }
        self.creating = false;
        self.ended = None;
    }
}

fn new_record(target: &str, subscriber: &str, bound_to_parent: bool) -> AgentSubscription {
    let now = iso8601_utc_now();
    AgentSubscription {
        id: uuid::Uuid::new_v4().to_string(),
        subscriber_agent_id: subscriber.to_owned(),
        target_agent_id: target.to_owned(),
        target_server_id: None,
        bound_to_parent,
        last_notified_turn_id: None,
        created_at: now.clone(),
        updated_at: now,
    }
}

/// The agent a queued message notifies about, if it is such a notice.
fn notifier(source: Option<&LosslessJson>) -> Option<String> {
    let source = source?.lossy_value();
    (source["kind"] == "agent-notification")
        .then(|| source["agentId"].as_str().map(str::to_owned))
        .flatten()
}

impl Subscriptions {
    fn all(&self) -> impl Iterator<Item = &Watch> {
        self.watches.values().flat_map(HashMap::values)
    }

    /// What `agent` is subscribed to.
    fn outgoing<'a>(&'a self, agent: &'a str) -> impl Iterator<Item = &'a Watch> {
        self.watches.values().filter_map(move |by| by.get(agent))
    }

    fn watching(&mut self, target: &str) -> impl Iterator<Item = &mut Watch> {
        self.watches
            .get_mut(target)
            .into_iter()
            .flat_map(HashMap::values_mut)
    }

    fn insert(&mut self, watch: Watch) {
        self.watches
            .entry(watch.record.target_agent_id.clone())
            .or_default()
            .insert(watch.record.subscriber_agent_id.clone(), watch);
    }

    fn get_mut(&mut self, record: &AgentSubscription) -> Option<&mut Watch> {
        self.watches
            .get_mut(&record.target_agent_id)?
            .get_mut(&record.subscriber_agent_id)
            .filter(|watch| watch.record.id == record.id)
    }

    /// The record of a subscription, and whether its subscriber is just being told something.
    fn delivery(
        &mut self,
        record: &AgentSubscription,
    ) -> Option<(&mut AgentSubscription, &mut bool)> {
        if record.target_server_id.is_some() {
            let remote = self.remote.iter_mut().find(|r| r.record.id == record.id)?;
            return Some((&mut remote.record, &mut remote.delivering));
        }
        let watch = self.get_mut(record)?;
        Some((&mut watch.record, &mut watch.delivering))
    }

    /// `server` is the host of an agent that isn't this daemon's.
    pub(super) fn is_subscribed(
        &self,
        subscriber: &str,
        server: Option<&str>,
        target: &str,
    ) -> bool {
        if let Some(server) = server {
            return self.remote(subscriber, server, target).is_some();
        }
        self.watches
            .get(target)
            .is_some_and(|by| by.contains_key(subscriber))
    }

    fn take(&mut self, gone: impl Fn(&AgentSubscription) -> bool) -> Vec<AgentSubscription> {
        let mut taken: Vec<_> = self
            .remote
            .extract_if(.., |remote| gone(&remote.record))
            .map(|remote| remote.record)
            .collect();
        self.watches.retain(|_, by| {
            taken.extend(
                by.extract_if(|_, watch| gone(&watch.record))
                    .map(|(_, watch)| watch.record),
            );
            !by.is_empty()
        });
        taken
    }

    /// Notes an event of an agent. `turn` is the turn it ends, and `continues` tells that another
    /// one follows it.
    pub(super) fn observe(
        &mut self,
        agent: &str,
        event: &AgentStreamEvent,
        turn: Option<&str>,
        continues: bool,
    ) {
        let notices = turn.and_then(|turn| self.notice_turns.get_mut(agent)?.remove(turn));
        if turn.is_some() && !continues {
            self.notice_turns.remove(agent);
        }
        for watch in self.watching(agent) {
            watch.report.observe(event);
            match (event, turn) {
                (AgentStreamEvent::TurnStarted { .. }, _) => {
                    watch.creating = false;
                    watch.ended = None;
                }
                (AgentStreamEvent::TurnCompleted { .. }, Some(turn)) => {
                    watch.creating = false;
                    watch.active = true;
                    watch.ended = Some(Ended {
                        turn: turn.to_owned(),
                        notices: notices.clone(),
                    });
                }
                (AgentStreamEvent::TurnFailed { error, .. }, Some(turn)) => watch.fail(Failure {
                    turn: turn.to_owned(),
                    canceled: false,
                    error: Some(error.clone()),
                }),
                (AgentStreamEvent::TurnCanceled { .. }, Some(turn)) if !continues => {
                    watch.fail(Failure {
                        turn: turn.to_owned(),
                        canceled: true,
                        error: None,
                    });
                }
                _ => {}
            }
        }
    }

    /// Notes a turn that ended without an event, because the provider is gone.
    pub(super) fn stopped(&mut self, agent: &str, turn: &str, error: Option<String>) {
        self.notice_turns.remove(agent);
        for watch in self.watching(agent) {
            watch.fail(Failure {
                turn: turn.to_owned(),
                canceled: error.is_none(),
                error: error.clone(),
            });
        }
    }

    /// Notes a message that is now in an agent's queue.
    pub(super) fn enqueued(&mut self, recipient: &str, source: Option<&LosslessJson>) {
        if let Some(source) = source.map(LosslessJson::lossy_value)
            && source["kind"] == "agent-message"
            && let Some(sender) = source["agentId"].as_str()
        {
            let remote = source["serverId"]
                .as_str()
                .and_then(|server| self.remote_mut(recipient, server, sender));
            if let Some(remote) = remote {
                remote.report.mark(true);
            } else if let Some(watch) = self
                .watches
                .get_mut(sender)
                .and_then(|by| by.get_mut(recipient))
            {
                watch.report.mark(false);
            }
        }
        let notifier = notifier(source);
        let mut watched = false;
        for watch in self.watching(recipient) {
            watched = true;
            watch.active |= notifier.as_deref() != Some(&watch.record.subscriber_agent_id);
        }
        if watched {
            self.queue_generation += 1;
            self.queued.push((recipient.to_owned(), notifier));
        }
    }

    /// Notes the messages a turn took from the queue. `joined` is the running turn they went to.
    pub(super) fn dispatched(
        &mut self,
        agent: &str,
        items: &[PersistedQueuedMessage],
        turn: &str,
        joined: Option<&str>,
    ) {
        let about: Option<HashSet<String>> = items
            .iter()
            .map(|item| notifier(item.source.as_ref()))
            .collect();
        let turns = self.notice_turns.entry(agent.to_owned()).or_default();
        let about = match (joined, about) {
            (None, about) => about,
            (Some(joined), Some(about)) => turns.get_mut(joined).map(|known| {
                known.extend(about);
                known.clone()
            }),
            (Some(joined), None) => {
                turns.remove(joined);
                None
            }
        };
        if let Some(about) = about {
            turns.insert(turn.to_owned(), about);
        }
        if turns.is_empty() {
            self.notice_turns.remove(agent);
        }
    }

    /// Notes a message that went straight into a running turn.
    pub(super) fn joined(&mut self, agent: &str, turn: &str) {
        if let Some(turns) = self.notice_turns.get_mut(agent) {
            turns.remove(turn);
        }
    }

    pub(super) fn stop_closing(&mut self, agent: &str) -> bool {
        self.closing.remove(agent)
    }

    pub(super) fn is_closing(&self, agent: &str) -> bool {
        self.closing.contains(agent)
    }

    #[cfg(test)]
    pub(super) fn watch_new(&mut self, target: &str, subscriber: &str) {
        let mut watch = Watch::new(new_record(target, subscriber, false));
        watch.creating = true;
        self.insert(watch);
    }
}

/// The work an agent has of its own, apart from what it is subscribed to.
#[derive(Default)]
struct Root {
    own: bool,
    /// The agents whose notices keep it busy.
    notices: HashSet<String>,
}

impl Root {
    /// Whether work is left without the notices about `known`.
    fn beyond(&self, known: &[&str]) -> bool {
        self.own || self.notices.iter().any(|id| !known.contains(&id.as_str()))
    }
}

/// How the agents wait on each other at one moment.
struct Graph<'a> {
    subscriptions: &'a Subscriptions,
    roots: HashMap<&'a str, Root>,
    /// Leaves out what the agents of other hosts do.
    only_here: bool,
}

impl<'a> Graph<'a> {
    fn new(state: &'a AgentServiceState, work: &AgentWorkStore) -> Self {
        let subscriptions = &state.subscriptions;
        let mut roots: HashMap<&str, Root> = HashMap::new();
        for target in subscriptions.watches.keys() {
            let mut root = Root {
                own: state.restarting.contains(target)
                    || work
                        .get(target)
                        .daemon
                        .values()
                        .any(|item| !item.is_heartbeat()),
                ..Default::default()
            };
            if let Some(live) = state.live.get(target) {
                root.own |= !live.pending_permissions.is_empty()
                    || live.background.summary().is_some_and(|work| work.count > 0);
                let notices = subscriptions.notice_turns.get(target);
                for turn in live.unfinished_turns() {
                    match notices.and_then(|turns| turns.get(turn)) {
                        Some(about) => root.notices.extend(about.iter().cloned()),
                        None => root.own = true,
                    }
                }
            }
            roots.insert(target, root);
        }
        for (recipient, notifier) in &subscriptions.queued {
            if let Some(root) = roots.get_mut(recipient.as_str()) {
                match notifier {
                    Some(about) => {
                        root.notices.insert(about.clone());
                    }
                    None => root.own = true,
                }
            }
        }
        Self {
            subscriptions,
            roots,
            only_here: false,
        }
    }

    fn busy(&self, agent: &str, known: &[&str]) -> bool {
        self.roots.get(agent).is_some_and(|root| root.beyond(known))
    }

    /// Whether work leads to a notice for the subscriber, without going through `visited`.
    /// `untold` also counts agents that settled while their subscriber has yet to hear of it.
    fn reaches(&self, watch: &Watch, visited: &[&str], untold: bool) -> bool {
        let target = watch.record.target_agent_id.as_str();
        if watch.creating {
            return true;
        }
        if visited.contains(&target) {
            return false;
        }
        watch.delivering
            || (untold && watch.active)
            || self.busy(target, visited)
            || self.waits(target, visited, untold)
    }

    /// Whether `agent` still waits for one it is subscribed to.
    fn waits(&self, agent: &str, visited: &[&str], untold: bool) -> bool {
        let visited: Vec<&str> = visited.iter().copied().chain([agent]).collect();
        self.subscriptions
            .outgoing(agent)
            .any(|watch| self.reaches(watch, &visited, untold))
            || self.waits_abroad(agent)
    }

    /// Whether `agent` waits for one of another host.
    fn waits_abroad(&self, agent: &str) -> bool {
        let mut remote = self.subscriptions.remote.iter();
        !self.only_here && remote.any(|r| r.record.subscriber_agent_id == agent && r.awaited())
    }

    fn settled(&self, watch: &Watch, untold: bool) -> bool {
        let record = &watch.record;
        let visited = [record.subscriber_agent_id.as_str()];
        !self.busy(&record.target_agent_id, &visited)
            && !self.waits(&record.target_agent_id, &visited, untold)
    }

    fn active(&self, agent: &str) -> bool {
        self.busy(agent, &[]) || self.waits(agent, &[], true)
    }
}

/// How many agents each subscriber still waits to hear from.
pub(super) fn awaited(state: &AgentServiceState, work: &AgentWorkStore) -> HashMap<String, u64> {
    let mut counts = count(state, Graph::new(state, work));
    for remote in state.subscriptions.remote.iter().filter(|r| r.awaited()) {
        let subscriber = remote.record.subscriber_agent_id.clone();
        *counts.entry(subscriber).or_default() += 1;
    }
    counts
}

/// The same without the agents of other hosts. Two hosts whose agents wait for each other would
/// else keep each other waiting.
pub(super) fn awaited_here(
    state: &AgentServiceState,
    work: &AgentWorkStore,
) -> HashMap<String, u64> {
    let mut graph = Graph::new(state, work);
    graph.only_here = true;
    count(state, graph)
}

fn count(state: &AgentServiceState, graph: Graph) -> HashMap<String, u64> {
    let mut counts = HashMap::new();
    for watch in state.subscriptions.all() {
        let subscriber = &watch.record.subscriber_agent_id;
        if graph.reaches(watch, &[subscriber], true) {
            *counts.entry(subscriber.clone()).or_default() += 1;
        }
    }
    counts
}

/// The state, with the queued messages of the watched agents up to date.
async fn current(
    inner: &AgentServiceInner,
) -> Result<tokio::sync::MutexGuard<'_, AgentServiceState>, String> {
    loop {
        let generation = inner.state.lock().await.subscriptions.queue_generation;
        let rows = with_agent_database(inner.paseo_home.clone(), |database| {
            create_sqlite_agent_message_queue_store(database)
                .pending_sources()
                .map_err(|error| error.to_string())
        })
        .await?;
        let mut state = inner.state.lock().await;
        if state.subscriptions.queue_generation != generation {
            continue;
        }
        let queued = rows
            .into_iter()
            .filter(|(recipient, id, _)| {
                !state.unpersisted_holds.contains(recipient)
                    && !state
                        .settled_queue_rows
                        .contains(&(recipient.clone(), id.clone()))
            })
            .map(|(recipient, _, source)| (recipient, notifier(source.as_ref())))
            .collect();
        state.subscriptions.queued = queued;
        return Ok(state);
    }
}

pub(super) fn shutting_down(inner: &AgentServiceInner) -> bool {
    inner
        .creations
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .closed
}

/// What a subscriber is told.
enum Outcome {
    Settled {
        ended: Option<Ended>,
        reported: bool,
    },
    Failed(Failure),
    Permission(Box<paseo_protocol::AgentPermissionRequest>),
}

/// Tells subscribers what happened until nothing is left to tell.
pub(super) async fn evaluate(inner: &Arc<AgentServiceInner>) {
    while !shutting_down(inner) {
        let due = match collect(inner).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "Failed to read what subscribed agents wait for");
                break;
            }
        };
        if due.is_empty() {
            break;
        }
        for (record, outcome) in due {
            settle(inner, record, outcome).await;
        }
    }
    work::sync(inner).await;
}

async fn collect(inner: &AgentServiceInner) -> Result<Vec<(AgentSubscription, Outcome)>, String> {
    let work = inner.storage.work();
    {
        // While nobody watched does anything, the queues need not be read.
        let state = inner.state.lock().await;
        let graph = Graph::new(&state, work);
        if state.subscriptions.all().all(|watch| {
            let record = &watch.record;
            !watch.active
                && watch.failures.is_empty()
                && !graph.busy(&record.target_agent_id, &[&record.subscriber_agent_id])
        }) {
            return Ok(Vec::new());
        }
    }
    let mut state = current(inner).await?;
    let state = &mut *state;
    let busy: HashSet<(String, String)> = {
        let graph = Graph::new(state, work);
        let watches = state.subscriptions.all().map(|watch| &watch.record);
        watches
            .filter(|record| graph.busy(&record.target_agent_id, &[&record.subscriber_agent_id]))
            .map(|record| {
                (
                    record.target_agent_id.clone(),
                    record.subscriber_agent_id.clone(),
                )
            })
            .collect()
    };
    let mut due = Vec::new();
    for (target, by) in &mut state.subscriptions.watches {
        if state.subscriptions.closing.contains(target) {
            continue;
        }
        let permissions = state.live.get(target).map(|live| &live.pending_permissions);
        for (subscriber, watch) in by {
            if busy.contains(&(target.clone(), subscriber.clone())) {
                watch.active = true;
            }
            if watch.delivering {
                continue;
            }
            watch
                .seen
                .retain(|id| permissions.is_some_and(|open| open.contains_key(id)));
            let outcome = if let Some(failure) = watch.failures.pop_front() {
                // The failure tells how the agent stands, unless it goes on.
                watch.active = false;
                Outcome::Failed(failure)
            } else if let Some((id, request)) = permissions
                .into_iter()
                .flatten()
                .find(|(id, _)| !watch.seen.contains(*id))
            {
                watch.seen.insert(id.clone());
                Outcome::Permission(Box::new(request.clone()))
            } else {
                continue;
            };
            watch.delivering = true;
            due.push((watch.record.clone(), outcome));
        }
    }
    if !due.is_empty() {
        return Ok(due);
    }
    // Agents that wait on each other in a circle would never settle while each still has to
    // hear of the next. Only then those are left out.
    for untold in [true, false] {
        let settled: Vec<AgentSubscription> = {
            let graph = Graph::new(state, work);
            let watches = state.subscriptions.all().filter(|watch| {
                watch.active
                    && !watch.creating
                    && !watch.delivering
                    && !state
                        .subscriptions
                        .closing
                        .contains(&watch.record.target_agent_id)
                    && graph.settled(watch, untold)
            });
            watches.map(|watch| watch.record.clone()).collect()
        };
        for record in settled {
            let Some(watch) = state.subscriptions.get_mut(&record) else {
                continue;
            };
            watch.active = false;
            watch.delivering = true;
            let outcome = Outcome::Settled {
                ended: watch.ended.take(),
                reported: watch.report.told(),
            };
            due.push((record, outcome));
        }
        if !due.is_empty() {
            break;
        }
    }
    Ok(due)
}

async fn settle(inner: &Arc<AgentServiceInner>, record: AgentSubscription, outcome: Outcome) {
    let (known, notice) = match notice(inner, &record, outcome).await {
        Ok(next) => next,
        Err(error) => {
            tracing::warn!(%error, subscription_id = %record.id, "Failed to prepare an agent notification");
            (None, None)
        }
    };
    let Some(notice) = notice else {
        finish(inner, &record, known).await;
        return;
    };
    match notice.enqueue(inner).await {
        Ok(claim) => notice.done(inner, claim).await,
        Err(error) => notice.retry(inner, error),
    }
}

/// The delivery is over. `known` is the turn its subscriber knows of now.
async fn finish(inner: &AgentServiceInner, record: &AgentSubscription, known: Option<String>) {
    {
        let mut state = inner.state.lock().await;
        let Some((record, delivering)) = state.subscriptions.delivery(record) else {
            return;
        };
        *delivering = false;
        if known.is_some() {
            record.last_notified_turn_id.clone_from(&known);
        }
    }
    if let Some(turn) = known {
        let id = record.id.clone();
        let saved = with_agent_database(inner.paseo_home.clone(), move |database| {
            AgentSubscriptionStore::new(database)
                .set_last_notified(&id, &turn, &iso8601_utc_now())
                .map_err(|error| error.to_string())
        });
        if let Err(error) = saved.await {
            tracing::warn!(%error, "Failed to store what a subscriber was told");
        }
    }
    note_agent_change(inner);
}

/// What to send for an outcome, if the subscriber doesn't know of it yet, and else the turn it
/// is to be counted as knowing.
async fn notice(
    inner: &Arc<AgentServiceInner>,
    record: &AgentSubscription,
    outcome: Outcome,
) -> Result<(Option<String>, Option<Notice>), String> {
    let subscriber = record.subscriber_agent_id.as_str();
    let Some(target) = lookup_agent_record(inner, &record.target_agent_id).await? else {
        return Ok((None, None));
    };
    let known = record.last_notified_turn_id.as_deref();
    let (reason, event, id, turn, error, permission) = match outcome {
        Outcome::Settled { ended, reported } => {
            // A failure was told when it happened.
            if ended.is_none() && target.last_status == Status::Error {
                return Ok((None, None));
            }
            let notices = ended.as_ref().and_then(|ended| ended.notices.as_ref());
            let echo = notices.is_some_and(|about| about.iter().all(|id| id == subscriber));
            let turn = ended
                .map(|ended| ended.turn)
                .or_else(|| target.last_settled_turn_id.clone());
            let Some(turn) = turn.filter(|turn| Some(turn.as_str()) != known) else {
                return Ok((None, None));
            };
            if echo || reported {
                return Ok((Some(turn), None));
            }
            let id = format!("idle:{turn}");
            let event = AgentMessageEvent::Finished;
            ("finished", event, id, Some(turn), None, None)
        }
        Outcome::Failed(failure) => {
            if Some(failure.turn.as_str()) == known {
                return Ok((None, None));
            }
            let reason = if failure.canceled {
                "was canceled"
            } else {
                "errored"
            };
            let id = format!("{reason}:{}", failure.turn);
            let event = AgentMessageEvent::Errored;
            (reason, event, id, Some(failure.turn), failure.error, None)
        }
        Outcome::Permission(request) => {
            let id = format!("permission:{}", request.id);
            let event = AgentMessageEvent::PermissionRequired;
            ("needs permission", event, id, None, None, Some(request))
        }
    };
    let last = history::last_assistant_message(inner.clone(), &target.id).await;
    let mut body = String::new();
    write_error(&mut body, error.as_deref());
    if let (Some(request), Some(ctx)) = (permission, inner.paseo_mcp.get()) {
        write_permission(
            &mut body,
            &target.id,
            ctx.server_id(),
            &request.id,
            &json!(request),
        );
    }
    write_response(&mut body, last.as_deref());
    let title = target.title.as_option().map(String::as_str);
    let notice = Notice::new(inner, record, title, (reason, event), &id, &body, turn);
    Ok((None, notice))
}

fn write_error(body: &mut String, error: Option<&str>) {
    let error = error.map(trim_javascript_whitespace).unwrap_or_default();
    if error.is_empty() {
        return;
    }
    let _ = write!(body, "\n\nError: {}", utf16_prefix(error, ERROR_LIMIT));
    let length = error.encode_utf16().count();
    if length > ERROR_LIMIT {
        let _ = write!(body, "\n[truncated {} chars]", length - ERROR_LIMIT);
    }
}

fn write_permission(body: &mut String, agent: &str, server: &str, id: &str, request: &Value) {
    let permission = json!({
        "agentId": agent, "serverId": server, "requestId": id, "request": request,
    });
    let _ = write!(
        body,
        "\n\nRespond with `respond_to_permission` using the `agentId` and `requestId` below.\n\n<permission-request>\n{permission:#}\n</permission-request>"
    );
}

fn write_response(body: &mut String, last: Option<&str>) {
    let text = last.map(trim_javascript_whitespace).unwrap_or_default();
    if text.is_empty() {
        return;
    }
    let _ = write!(
        body,
        "\n\n<agent-response>\n{}",
        utf16_prefix(text, MESSAGE_LIMIT)
    );
    let length = text.encode_utf16().count();
    if length > MESSAGE_LIMIT {
        let _ = write!(
            body,
            "\n[truncated {} chars; use get_agent_activity for the full response]",
            length - MESSAGE_LIMIT
        );
    }
    body.push_str("\n</agent-response>");
}

struct Notice {
    subscription: AgentSubscription,
    /// The turn the subscriber then knows of.
    turn: Option<String>,
    input: EnqueueStoreInput,
}

impl Notice {
    fn new(
        inner: &AgentServiceInner,
        subscription: &AgentSubscription,
        title: Option<&str>,
        (reason, event): (&str, AgentMessageEvent),
        id: &str,
        body: &str,
        turn: Option<String>,
    ) -> Option<Self> {
        let here = inner.paseo_mcp.get()?.server_id();
        let server = subscription.target_server_id.as_deref().unwrap_or(here);
        let agent = subscription.target_agent_id.as_str();
        let title = title.filter(|title| !title.is_empty()).unwrap_or(agent);
        let message_id = format!("{}:{id}", subscription.id);
        // A restart can observe a different title for the same outcome. Its durable
        // identity, not the observation time, wins.
        let fingerprint = digest_json(&json!(["agent-notification", agent, message_id]));
        Some(Self {
            input: EnqueueStoreInput {
                author: None,
                id: message_id.into(),
                recipient_id: subscription.subscriber_agent_id.clone(),
                enqueued_at: iso8601_utc_now(),
                text: format!("Agent {agent} ({title}) {reason}.\n\nServer: {server}{body}").into(),
                source: Some(LosslessJson::from_value(json!({
                    "kind": "agent-notification", "agentId": agent, "serverId": server,
                    "title": title, "event": event,
                }))),
                attachments: Vec::new(),
                session_mode: None,
                provider_switch: None,
                unarchive: false,
                clear_pending_permissions: false,
                urgency: Some(QueuedMessageUrgency::Steer),
                held: false,
                fingerprint: Some(fingerprint.into()),
                insert_before_id: None,
            },
            subscription: subscription.clone(),
            turn,
        })
    }

    async fn enqueue(&self, inner: &Arc<AgentServiceInner>) -> Result<Option<QueueClaim>, String> {
        let record = &self.subscription;
        let subscriber = record.subscriber_agent_id.as_str();
        // The subscription may have ended while the queue was full.
        let mut state = inner.state.lock().await;
        if state.subscriptions.delivery(record).is_none() {
            return Ok(None);
        }
        drop(state);
        // Another host's word of who the parent is comes with the state of the agent.
        let left_parent = record.bound_to_parent && record.target_server_id.is_none() && {
            let target = lookup_agent_record(inner, &record.target_agent_id).await?;
            target.as_ref().and_then(workspace_actions::parent_id) != Some(subscriber)
        };
        let recipient = lookup_agent_record(inner, subscriber).await?;
        if left_parent || check_visible_agent(subscriber, recipient.as_ref(), None).is_err() {
            remove(inner, |other| other.id == record.id).await;
            return Ok(None);
        }
        self.admit(inner).await
    }

    async fn admit(&self, inner: &Arc<AgentServiceInner>) -> Result<Option<QueueClaim>, String> {
        let recipient = &self.input.recipient_id;
        let (result, claim) =
            enqueue_row(inner.clone(), recipient, self.input.clone(), false).await?;
        match result {
            EnqueueStoreResult::Inserted { .. } => Ok(Some(claim)),
            EnqueueStoreResult::Duplicate { .. } => Ok(None),
            EnqueueStoreResult::Full { .. } => Err("Agent notification queue is full".into()),
            EnqueueStoreResult::Conflict => Err("Agent notification ID conflict".into()),
        }
    }

    async fn done(self, inner: &Arc<AgentServiceInner>, claim: Option<QueueClaim>) {
        finish(inner, &self.subscription, self.turn).await;
        if let Some(claim) = claim {
            resume_owned_queue(claim, None);
        }
    }

    // Retry this exact notice, even if the agent starts another turn.
    fn retry(self, inner: &Arc<AgentServiceInner>, error: String) {
        let mut tasks = inner
            .creations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if tasks.closed {
            return;
        }
        tracing::warn!(%error, subscriber_id = self.input.recipient_id, "Retrying agent notification");
        let weak = Arc::downgrade(inner);
        while tasks.tasks.try_join_next().is_some() {}
        tasks.tasks.spawn(async move {
            let mut seconds = 1;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
                let Some(inner) = weak.upgrade() else { return };
                if let Ok(claim) = self.enqueue(&inner).await {
                    self.done(&inner, claim).await;
                    return;
                }
                seconds = (seconds * 2).min(5);
            }
        });
    }
}

/// Whether the subscription is to this agent of this daemon.
fn is_here(record: &AgentSubscription, agent: &str) -> bool {
    record.target_server_id.is_none() && record.target_agent_id == agent
}

/// Ends the subscriptions `gone` picks.
async fn remove(
    inner: &AgentServiceInner,
    gone: impl Fn(&AgentSubscription) -> bool + Send,
) -> Vec<AgentSubscription> {
    let records = inner.state.lock().await.subscriptions.take(gone);
    if records.is_empty() {
        return records;
    }
    let ids: Vec<String> = records.iter().map(|record| record.id.clone()).collect();
    if let Err(error) = forget(inner, ids).await {
        tracing::warn!(%error, "Failed to remove agent subscriptions");
    }
    work::sync(inner).await;
    note_agent_change(inner);
    records
}

async fn forget(inner: &AgentServiceInner, ids: Vec<String>) -> Result<(), String> {
    with_agent_database(inner.paseo_home.clone(), move |database| {
        AgentSubscriptionStore::new(database)
            .remove(&ids)
            .map_err(|error| error.to_string())
    })
    .await
}

async fn save(inner: &AgentServiceInner, record: AgentSubscription) -> Result<(), String> {
    with_agent_database(inner.paseo_home.clone(), move |database| {
        AgentSubscriptionStore::new(database)
            .save(&record)
            .map_err(|error| error.to_string())
    })
    .await
}

/// The agent is about to be archived or deleted. Tells whether it still works, and keeps what
/// stopping it brings about from its subscribers until `closed` tells them.
pub(super) async fn closing(inner: &AgentServiceInner, agent: &str) -> bool {
    let mut state = inner.state.lock().await;
    let subscriptions = &mut state.subscriptions;
    if !subscriptions.watches.contains_key(agent) {
        // Those who wait for it, such as other hosts, are not to take this for its end.
        subscriptions.closing.insert(agent.to_owned());
        return false;
    }
    drop(state);
    let work = inner.storage.work();
    match current(inner).await {
        Ok(mut state) => {
            let active = Graph::new(&state, work).active(agent);
            state.subscriptions.closing.insert(agent.to_owned());
            active
        }
        Err(error) => {
            tracing::warn!(%error, agent_id = agent, "Failed to read the queue of a closing agent");
            let mut state = inner.state.lock().await;
            state.subscriptions.closing.insert(agent.to_owned());
            true
        }
    }
}

/// Ends the subscriptions of and to an agent that is gone, and tells who waited for it. `actor`
/// removed the agent itself, so it knows. Those with a message in `dropped` hear of that instead.
pub(super) async fn closed(
    inner: &Arc<AgentServiceInner>,
    gone: &StoredAgentRecord,
    deleted: bool,
    actor: Option<&str>,
    active: bool,
    dropped: &[PersistedQueuedMessage],
) {
    let id = gone.id.as_str();
    let records = remove(inner, |record| {
        is_here(record, id) || record.subscriber_agent_id == id
    })
    .await;
    if !active {
        return;
    }
    let (reason, state) = if deleted {
        ("was deleted", "deleted")
    } else {
        ("was archived", "archived")
    };
    for record in records {
        let subscriber = record.subscriber_agent_id.as_str();
        let told = dropped.iter().any(|message| {
            message.source.as_ref().is_some_and(|source| {
                let source = source.lossy_value();
                source["kind"] == "agent-message" && source["agentId"] == subscriber
            })
        });
        if subscriber == id || Some(subscriber) == actor || told {
            continue;
        }
        let recipient = lookup_agent_record(inner, subscriber).await.ok().flatten();
        if check_visible_agent(subscriber, recipient.as_ref(), None).is_err() {
            continue;
        }
        let event = (reason, AgentMessageEvent::Closed);
        let message = format!("closed:{state}");
        let body = "\n\nYour subscription to this agent has been removed.";
        let title = gone.title.as_option().map(String::as_str);
        let Some(notice) = Notice::new(inner, &record, title, event, &message, body, None) else {
            return;
        };
        match notice.admit(inner).await {
            Ok(Some(claim)) => resume_owned_queue(claim, None),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, agent_id = subscriber, "Failed to tell that an agent is gone");
            }
        }
    }
}

/// The agent no longer belongs to its parent, whose subscription came with creating it.
pub(super) async fn detached(inner: &AgentServiceInner, agent: &str) {
    remove(inner, |record| {
        is_here(record, agent) && record.bound_to_parent
    })
    .await;
}

/// Watches an agent that is about to be created.
pub(super) async fn created(
    inner: &AgentServiceInner,
    target: &str,
    subscriber: &str,
    bound_to_parent: bool,
) -> Result<(), String> {
    let record = new_record(target, subscriber, bound_to_parent);
    save(inner, record.clone()).await?;
    let mut watch = Watch::new(record);
    watch.active = true;
    watch.creating = true;
    inner.state.lock().await.subscriptions.insert(watch);
    Ok(())
}

/// The creation is over. An agent that could not start is of no interest to its creator.
pub(super) async fn creation_ended(inner: &AgentServiceInner, target: &str, failed: bool) {
    if failed {
        remove(inner, |record| is_here(record, target)).await;
        return;
    }
    for watch in inner.state.lock().await.subscriptions.watching(target) {
        watch.creating = false;
    }
    note_agent_change(inner);
}

/// A subscription as the tools report it.
pub(crate) struct SubscriptionView {
    pub(crate) record: AgentSubscription,
    pub(crate) title: Option<String>,
    pub(crate) status: Option<AgentStatus>,
    pub(crate) waiting_on: Option<u64>,
}

impl AgentService {
    fn subscription_view(
        &self,
        record: AgentSubscription,
        target: Option<&StoredAgentRecord>,
    ) -> SubscriptionView {
        let work = self.inner.storage.work().get(&record.target_agent_id);
        SubscriptionView {
            title: target.and_then(|target| target.title.as_option().cloned()),
            status: target.map(|target| wire_status(target.last_status)),
            waiting_on: Some(work.waiting_on()),
            record,
        }
    }

    /// Subscribes to an agent, or keeps the subscription there is. Also tells whether the agent
    /// is active now.
    pub(crate) async fn subscribe_agent(
        &self,
        subscriber: &str,
        target: &str,
    ) -> Result<(SubscriptionView, bool), String> {
        let inner = &self.inner;
        let agent = load_agent_record(inner, target).await?;
        let mut record = new_record(target, subscriber, false);
        let (active, existing) = {
            let mut state = current(inner).await?;
            let existing = state.subscriptions.is_subscribed(subscriber, None, target);
            if !existing {
                // Work is only looked up for agents that someone watches.
                let watch = Watch::new(record.clone());
                state.subscriptions.insert(watch);
            }
            let active = {
                let graph = Graph::new(&state, inner.storage.work());
                graph.busy(target, &[subscriber]) || graph.waits(target, &[subscriber], true)
            };
            let watches = &mut state.subscriptions.watches;
            let watch = watches
                .get_mut(target)
                .and_then(|by| by.get_mut(subscriber))
                .ok_or("The subscription ended")?;
            if !existing {
                watch.active = active;
                watch.record.last_notified_turn_id = (!active).then(|| {
                    let settled = agent.last_settled_turn_id.clone();
                    settled.unwrap_or_else(|| NEVER_SETTLED.to_owned())
                });
            }
            record.clone_from(&watch.record);
            (active, existing)
        };
        if !existing && let Err(error) = save(inner, record.clone()).await {
            remove(inner, |other| other.id == record.id).await;
            return Err(error);
        }
        work::sync(inner).await;
        note_agent_change(inner);
        Ok((self.subscription_view(record, Some(&agent)), active))
    }

    /// `server` is the host of an agent that isn't this daemon's.
    pub(crate) async fn is_subscribed(
        &self,
        subscriber: &str,
        server: Option<&str>,
        target: &str,
    ) -> bool {
        let state = self.inner.state.lock().await;
        state
            .subscriptions
            .is_subscribed(subscriber, server, target)
    }

    pub(crate) async fn unsubscribe_agent(
        &self,
        subscriber: &str,
        server: Option<&str>,
        target: &str,
    ) -> bool {
        let removed = remove(&self.inner, |record| {
            record.subscriber_agent_id == subscriber
                && record.target_server_id.as_deref() == server
                && record.target_agent_id == target
        });
        !removed.await.is_empty()
    }

    pub(crate) async fn agent_subscriptions(
        &self,
        subscriber: &str,
    ) -> Result<Vec<SubscriptionView>, String> {
        let (records, mut views): (Vec<_>, Vec<_>) = {
            let state = self.inner.state.lock().await;
            let watches = state.subscriptions.outgoing(subscriber);
            let remote = state.subscriptions.remote.iter();
            (
                watches.map(|watch| watch.record.clone()).collect(),
                remote
                    .filter(|remote| remote.record.subscriber_agent_id == subscriber)
                    .map(Remote::view)
                    .collect(),
            )
        };
        for record in records {
            let target = lookup_agent_record(&self.inner, &record.target_agent_id).await?;
            views.push(self.subscription_view(record, target.as_ref()));
        }
        views.sort_by(|a, b| {
            let key = |view: &SubscriptionView| {
                let record = &view.record;
                (record.created_at.clone(), record.id.clone())
            };
            key(a).cmp(&key(b))
        });
        Ok(views)
    }
}

/// Tells subscribers from now on. Teardown ends the worker.
pub(super) fn start(inner: &Arc<AgentServiceInner>) {
    let mut changes = inner.agent_changes.subscribe();
    changes.mark_changed();
    let weak = Arc::downgrade(inner);
    let mut tasks = inner
        .creations
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if tasks.closed {
        return;
    }
    tasks.tasks.spawn(async move {
        while changes.changed().await.is_ok() {
            let Some(inner) = weak.upgrade() else { return };
            if shutting_down(&inner) {
                return;
            }
            evaluate(&inner).await;
        }
    });
}

/// A one-shot subscription as `finish-subscriptions.json` held it until it became durable.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Legacy {
    id: String,
    caller_agent_id: String,
    child_agent_id: String,
    #[serde(default)]
    require_parent_ownership: bool,
    message_id: Option<String>,
}

async fn migrate(inner: &AgentServiceInner) -> Result<(), String> {
    let path = inner.paseo_home.join("finish-subscriptions.json");
    let data = match tokio::fs::read(&path).await {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    let legacy: Vec<Legacy> = serde_json::from_slice(&data).unwrap_or_else(|error| {
        tracing::warn!(%error, "Ignoring unreadable finish subscriptions");
        Vec::new()
    });
    with_agent_database(inner.paseo_home.clone(), move |database| {
        let store = AgentSubscriptionStore::new(database);
        let known = store.list().map_err(|error| error.to_string())?;
        // What waited for the answer to one message was over with it.
        for old in legacy.iter().filter(|old| old.message_id.is_none()) {
            if known.iter().any(|record| {
                record.subscriber_agent_id == old.caller_agent_id
                    && record.target_agent_id == old.child_agent_id
            }) {
                continue;
            }
            let record = AgentSubscription {
                id: old.id.clone(),
                ..new_record(
                    &old.child_agent_id,
                    &old.caller_agent_id,
                    old.require_parent_ownership,
                )
            };
            store.save(&record).map_err(|error| error.to_string())?;
        }
        Ok(())
    })
    .await?;
    tokio::fs::rename(&path, path.with_extension("json.migrated"))
        .await
        .map_err(|error| format!("failed to rename {}: {error}", path.display()))
}

/// Brings the stored subscriptions back after a restart. `start` then tells what was missed.
pub(super) async fn restore(
    inner: &Arc<AgentServiceInner>,
    claims: &mut Vec<QueueClaim>,
) -> Result<(), String> {
    migrate(inner).await?;
    let records = with_agent_database(inner.paseo_home.clone(), |database| {
        AgentSubscriptionStore::new(database)
            .list()
            .map_err(|error| error.to_string())
    })
    .await?;
    if records.is_empty() {
        return Ok(());
    }
    let agents: HashMap<_, _> = load_agent_records(inner.clone())
        .await?
        .into_iter()
        .map(|record| (record.id.clone(), record))
        .collect();
    let visible = |id: &str| check_visible_agent(id, agents.get(id), None).is_ok();
    let mut removed = Vec::new();
    let mut lost = Vec::new();
    let mut abroad = Vec::new();
    {
        let mut state = inner.state.lock().await;
        for record in records {
            if record.target_server_id.is_some() {
                if visible(&record.subscriber_agent_id) {
                    abroad.push(record);
                } else {
                    removed.push(record.id);
                }
                continue;
            }
            let known = record.last_notified_turn_id.as_ref();
            if !visible(&record.subscriber_agent_id) || !visible(&record.target_agent_id) {
                removed.push(record.id.clone());
                if known.is_none() && visible(&record.subscriber_agent_id) {
                    lost.push(record);
                }
                continue;
            }
            let target = &agents[&record.target_agent_id];
            let settled = target.last_settled_turn_id.as_ref();
            let missed = settled.is_some() && settled != known;
            let failed = target.last_status == Status::Error;
            let mut watch = Watch::new(record.clone());
            if failed && (missed || known.is_none()) {
                let turn = settled.cloned();
                watch.fail(Failure {
                    turn: turn.unwrap_or_else(|| format!("err:{}", target.updated_at)),
                    canceled: false,
                    error: target.last_error.as_option().cloned(),
                });
            } else {
                watch.active = missed;
            }
            state.subscriptions.insert(watch);
        }
    }
    forget(inner, removed).await?;
    for record in abroad {
        let active = record.last_notified_turn_id.is_none();
        remote::follow(inner, record, active, Value::Null).await;
    }
    for record in lost {
        let gone = agents.get(&record.target_agent_id);
        let deleted = gone.is_none();
        let title = gone.and_then(|gone| gone.title.as_option().map(String::as_str));
        let reason = if deleted {
            "was deleted"
        } else {
            "was archived"
        };
        let event = (reason, AgentMessageEvent::Closed);
        let id = format!("closed:{}", if deleted { "deleted" } else { "archived" });
        let body = "\n\nYour subscription to this agent has been removed.";
        let Some(notice) = Notice::new(inner, &record, title, event, &id, body, None) else {
            continue;
        };
        match notice.admit(inner).await {
            Ok(claim) => claims.extend(claim),
            Err(error) => tracing::warn!(%error, "Failed to tell that an agent is gone"),
        }
    }
    // An agent with messages left goes on with them.
    let mut state = current(inner).await?;
    let queued = std::mem::take(&mut state.subscriptions.queued);
    for (recipient, about) in &queued {
        for watch in state.subscriptions.watching(recipient) {
            watch.active |= about.as_deref() != Some(&watch.record.subscriber_agent_id);
        }
    }
    state.subscriptions.queued = queued;
    drop(state);
    work::sync(inner).await;
    Ok(())
}
