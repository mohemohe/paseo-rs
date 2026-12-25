//! Subscriptions to the agents of connected hosts (upstream `remoteObservation`). Each has a
//! task that follows its agent over a session of its own, and starts over when the host is
//! lost. What another host says is read leniently, as it may be of another version.
use super::*;
use crate::services::connected_hosts::{ConnectedHostsService, HostClient};
use paseo_protocol::HostErrorInfo;
use std::time::Duration;

const LONGEST_RETRY: u64 = 30;

pub(super) struct Remote {
    pub(super) record: AgentSubscription,
    /// The agent worked since its subscriber was last told that it settled.
    active: bool,
    /// The agent works, waits for others or needs permission. Not known while the host is lost.
    busy: bool,
    /// A notice is on its way to the subscriber's queue.
    pub(super) delivering: bool,
    /// The agent as its host last described it.
    snapshot: Value,
    pub(super) report: Report,
    /// Ends the task when dropped.
    follower: Option<watch::Sender<()>>,
}

impl Remote {
    pub(super) fn awaited(&self) -> bool {
        self.busy || self.delivering
    }

    pub(super) fn view(&self) -> SubscriptionView {
        let agent = &self.snapshot;
        SubscriptionView {
            record: self.record.clone(),
            title: agent["title"].as_str().map(str::to_owned),
            status: AgentStatus::deserialize(&agent["status"]).ok(),
            waiting_on: agent["waitingOn"].as_u64(),
        }
    }
}

impl Subscriptions {
    pub(super) fn remote(&self, subscriber: &str, server: &str, target: &str) -> Option<&Remote> {
        self.remote
            .iter()
            .find(|remote| is_edge(&remote.record, subscriber, server, target))
    }

    pub(super) fn remote_mut(
        &mut self,
        subscriber: &str,
        server: &str,
        target: &str,
    ) -> Option<&mut Remote> {
        self.remote
            .iter_mut()
            .find(|remote| is_edge(&remote.record, subscriber, server, target))
    }

    /// Ends the tasks, but not the subscriptions.
    pub(crate) fn stop_following(&mut self) {
        for remote in &mut self.remote {
            remote.follower = None;
        }
    }
}

fn is_edge(record: &AgentSubscription, subscriber: &str, server: &str, target: &str) -> bool {
    record.subscriber_agent_id == subscriber
        && record.target_server_id.as_deref() == Some(server)
        && record.target_agent_id == target
}

/// Whether the agent works, waits for others of its host or needs permission.
fn is_active(agent: &Value) -> bool {
    matches!(agent["status"].as_str(), Some("running" | "initializing"))
        || waits(agent) > 0
        || !permissions(agent).is_empty()
}

/// How much the agent waits for on its host. An older one tells only of background work.
fn waits(agent: &Value) -> u64 {
    let work = &agent["backgroundWork"];
    [
        &agent["localWaitingOn"],
        &agent["waitingOn"],
        &work["runningCount"],
        &work["count"],
    ]
    .into_iter()
    .find_map(Value::as_u64)
    .unwrap_or_default()
}

fn permissions(agent: &Value) -> &[Value] {
    agent["pendingPermissions"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

fn is_archived(agent: &Value) -> bool {
    agent["archivedAt"].is_string()
}

/// Names how the agent settled. The host tells no turn, so the time of it has to do.
fn outcome(agent: &Value) -> String {
    let at = agent["updatedAt"].as_str();
    if agent["status"] == "error" {
        let error = agent["lastError"].as_str().unwrap_or_default();
        return format!("err:{}:{error}", at.unwrap_or_default());
    }
    at.map_or_else(|| NEVER_SETTLED.to_owned(), |at| format!("remote:{at}"))
}

/// Keeps a subscription and starts to follow its agent, which `snapshot` describes if it is known.
pub(super) async fn follow(
    inner: &Arc<AgentServiceInner>,
    record: AgentSubscription,
    active: bool,
    snapshot: Value,
) {
    let (Some(server), Some(ctx)) = (record.target_server_id.clone(), inner.paseo_mcp.get()) else {
        return;
    };
    let (follower, stop) = watch::channel(());
    let task = Follower {
        weak: Arc::downgrade(inner),
        hosts: Arc::clone(ctx.hosts()),
        here: ctx.server_id().to_owned(),
        server,
        record: record.clone(),
        stop,
        seen: HashSet::new(),
        only_notices: None,
    };
    let remote = Remote {
        record,
        active,
        busy: active,
        delivering: false,
        snapshot,
        report: Report::default(),
        follower: Some(follower),
    };
    inner.state.lock().await.subscriptions.remote.push(remote);
    let mut tasks = inner
        .creations
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !tasks.closed {
        while tasks.tasks.try_join_next().is_some() {}
        tasks.tasks.spawn(task.run());
    }
}

/// Why a session with the host is over.
enum End {
    /// The subscription ended, or the daemon does.
    Stopped,
    Lost(String),
}

/// What an event of the agent says about how its turn ended.
enum Turn {
    Unknown,
    /// Only notices about the subscriber made the agent work. Telling the subscriber how that
    /// ended could go back and forth forever.
    Notified,
    Failed(Option<String>),
    Canceled,
}

struct Follower {
    weak: Weak<AgentServiceInner>,
    hosts: Arc<ConnectedHostsService>,
    /// The ID of this daemon.
    here: String,
    server: String,
    record: AgentSubscription,
    stop: watch::Receiver<()>,
    /// The permission requests already told of.
    seen: HashSet<String>,
    /// Whether what the agent was sent since its last turn were only notices about the
    /// subscriber. `None` if it was sent nothing.
    only_notices: Option<bool>,
}

impl Follower {
    async fn run(mut self) {
        let mut attempt = 0;
        while let Err(End::Lost(error)) = self.session(&mut attempt).await {
            tracing::debug!(%error, server_id = self.server, "Lost sight of a subscribed agent");
            let Ok(inner) = self.inner() else { return };
            if self.hosts.removed(&self.server).await {
                self.host_removed(&inner).await;
                return;
            }
            self.change(&inner, |remote| remote.busy = false).await;
            drop(inner);
            let seconds = (1 << attempt.min(5)).min(LONGEST_RETRY);
            attempt += 1;
            let pause = async {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                Ok(())
            };
            if self.until_stopped(pause).await.is_err() {
                return;
            }
        }
    }

    fn inner(&self) -> Result<Arc<AgentServiceInner>, End> {
        let inner = self.weak.upgrade().ok_or(End::Stopped)?;
        if shutting_down(&inner) {
            return Err(End::Stopped);
        }
        Ok(inner)
    }

    async fn until_stopped<T>(
        &mut self,
        work: impl Future<Output = Result<T, HostErrorInfo>>,
    ) -> Result<T, End> {
        tokio::select! {
            biased;
            _ = self.stop.changed() => Err(End::Stopped),
            result = work => result.map_err(|error| End::Lost(error.message)),
        }
    }

    async fn change(&self, inner: &AgentServiceInner, change: impl FnOnce(&mut Remote)) {
        let mut state = inner.state.lock().await;
        let remotes = &mut state.subscriptions.remote;
        if let Some(remote) = remotes.iter_mut().find(|r| r.record.id == self.record.id) {
            let before = remote.awaited();
            change(remote);
            let changed = remote.awaited() != before;
            drop(state);
            if changed {
                note_agent_change(inner);
            }
        }
    }

    async fn working(&self, inner: &AgentServiceInner) {
        self.change(inner, |remote| {
            remote.active = true;
            remote.busy = true;
        })
        .await;
    }

    /// Follows the agent until the subscription ends (`Ok`) or the host is lost.
    async fn session(&mut self, attempt: &mut u32) -> Result<(), End> {
        let hosts = Arc::clone(&self.hosts);
        let server = self.server.clone();
        let connect = hosts.open_session(&server, &paseo_protocol::DaemonPermission::ALL);
        let mut host = self.until_stopped(connect).await?;
        let agent = self.record.target_agent_id.clone();
        // Watch first and look second, so that nothing gets lost in between.
        self.until_stopped(host.request(json!({
            "type":"agent.timeline.set_subscription.request","agentIds":[agent]
        })))
        .await?;
        let mut agents = json!({"type":"fetch_agents_request","subscribe":{},"page":{"limit":1}});
        if host.supports("backgroundWorkspaces") {
            agents["includeBackground"] = json!(true);
        }
        self.until_stopped(host.request(agents)).await?;
        if self.look(&mut host, Turn::Unknown, true).await? {
            return Ok(());
        }
        *attempt = 0;
        loop {
            let update = self.until_stopped(host.update()).await?;
            if self.observe(&mut host, &update).await? {
                return Ok(());
            }
        }
    }

    /// Takes in an update of the host. Tells whether the subscription is over.
    async fn observe(&mut self, host: &mut HostClient, update: &Value) -> Result<bool, End> {
        let payload = &update["payload"];
        let inner = self.inner()?;
        if update["type"] == "agent_update" {
            return self.agent_changed(host, &inner, payload).await;
        }
        if payload["agentId"] != self.record.target_agent_id {
            return Ok(false);
        }
        let event = &payload["event"];
        if let Ok(event) = AgentStreamEvent::deserialize(event) {
            self.change(&inner, |remote| remote.report.observe(&event))
                .await;
        }
        self.note_message(&event["item"]);
        let ended = event["type"]
            .as_str()
            .is_some_and(|kind| matches!(kind, "turn_completed" | "turn_canceled" | "turn_failed"));
        let notified = ended && self.only_notices.take() == Some(true);
        let turn = match event["type"].as_str() {
            Some("turn_started") => {
                self.working(&inner).await;
                return Ok(false);
            }
            Some("turn_completed" | "turn_canceled") if event["nextTurnPending"] == true => {
                self.working(&inner).await;
                return Ok(false);
            }
            Some("turn_completed") if notified => Turn::Notified,
            Some("turn_completed" | "permission_requested" | "permission_resolved") => {
                Turn::Unknown
            }
            Some("turn_canceled") => Turn::Canceled,
            Some("turn_failed") => {
                let error = event["error"].as_str().filter(|e| !e.trim().is_empty());
                Turn::Failed(error.map(str::to_owned))
            }
            _ => return Ok(false),
        };
        self.look(host, turn, false).await
    }

    fn note_message(&mut self, item: &Value) {
        let call = item["callId"].as_str().unwrap_or_default();
        let delivered = ["paseo-agent-message:", "paseo-change-request:"]
            .iter()
            .any(|kind| call.starts_with(kind));
        if delivered || item["type"] == "user_message" {
            // Only its text names the agent a notice is about.
            let about = format!("Agent {} (", self.record.subscriber_agent_id);
            let text = item["detail"]["text"].as_str().unwrap_or_default();
            let notice = delivered && item["agentMessage"].is_null() && text.starts_with(&about);
            self.only_notices = Some(notice && self.only_notices != Some(false));
        }
    }

    async fn agent_changed(
        &mut self,
        host: &mut HostClient,
        inner: &Arc<AgentServiceInner>,
        payload: &Value,
    ) -> Result<bool, End> {
        let agent = &payload["agent"];
        if payload["kind"] == "remove" && payload["agentId"] == self.record.target_agent_id {
            // It may be archived as well as deleted.
            return self.look(host, Turn::Unknown, false).await;
        }
        if payload["kind"] != "upsert" || agent["id"] != self.record.target_agent_id {
            return Ok(false);
        }
        let mut before = Value::Null;
        let mut idle = false;
        self.change(inner, |remote| {
            before = std::mem::replace(&mut remote.snapshot, agent.clone());
            let known = remote.record.last_notified_turn_id.as_ref();
            idle = !remote.active && !is_active(agent) && known != Some(&outcome(agent));
        })
        .await;
        if idle {
            // Such as a new title. After a lost connection it is not to pass for a turn.
            finish(inner, &self.record, Some(outcome(agent))).await;
        }
        // What the agent waited for can end without a turn.
        let waited = before["status"] == "idle" && waits(&before) > 0 && waits(agent) == 0;
        if is_archived(agent)
            || agent["status"] == "error"
            || self.left_parent(agent)
            || (waited && !is_active(agent))
        {
            return self.look(host, Turn::Unknown, false).await;
        }
        if is_active(agent) {
            self.working(inner).await;
        }
        Ok(false)
    }

    fn left_parent(&self, agent: &Value) -> bool {
        if !self.record.bound_to_parent {
            return false;
        }
        let label = |name: &str| agent["labels"][name].as_str().map(str::trim);
        label("paseo.parent-agent-id") != Some(&self.record.subscriber_agent_id)
            || label("paseo.parent-server-id") != Some(&self.here)
    }

    /// Reads how the agent stands and tells the subscriber what is new. Tells whether the
    /// subscription is over. `first` is set for the first look of a session.
    async fn look(&mut self, host: &mut HostClient, turn: Turn, first: bool) -> Result<bool, End> {
        let id = self.record.target_agent_id.clone();
        let mut answer = self
            .until_stopped(host.request(json!({"type":"fetch_agent_request","agentId":id})))
            .await?;
        if let Some(error) = answer["error"].as_str() {
            return Err(End::Lost(error.to_owned()));
        }
        let mut agent = answer["agent"].take();
        let mut last = None;
        let settled = matches!(agent["status"].as_str(), Some("idle" | "closed" | "error"));
        if !agent.is_null() && !is_archived(&agent) && (settled || !permissions(&agent).is_empty())
        {
            // Another turn may start before its last message is read. That one then tells.
            let mut now = self
                .until_stopped(host.request(json!({
                    "type":"wait_for_finish_request","agentId":id,"timeoutMs":100
                })))
                .await?;
            if now["status"] == "timeout" {
                self.working(&*self.inner()?).await;
                return Ok(false);
            }
            let gone = format!("Agent not found: {id}");
            if let Some(error) = now["error"].as_str()
                && now["final"].is_null()
                && error != gone
            {
                return Err(End::Lost(error.to_owned()));
            }
            agent = now["final"].take();
            last = now["lastMessage"].as_str().map(str::to_owned);
        }
        let inner = self.inner()?;
        if agent.is_null() || is_archived(&agent) {
            self.closed(&inner, &agent).await;
            return Ok(true);
        }
        if self.left_parent(&agent) {
            remove(&inner, |record| record.id == self.record.id).await;
            return Ok(true);
        }
        self.change(&inner, |remote| remote.snapshot = agent.clone())
            .await;
        self.tell(&inner, &agent, last.as_deref(), turn, first)
            .await;
        Ok(false)
    }

    async fn tell(
        &mut self,
        inner: &Arc<AgentServiceInner>,
        agent: &Value,
        last: Option<&str>,
        turn: Turn,
        first: bool,
    ) {
        let open = permissions(agent);
        self.seen
            .retain(|id| open.iter().any(|request| request["id"] == **id));
        for request in open {
            let id = request["id"].as_str().unwrap_or_default();
            if !self.seen.insert(id.to_owned()) {
                continue;
            }
            self.working(inner).await;
            let mut body = String::new();
            let target = &self.record.target_agent_id;
            write_permission(&mut body, target, &self.server, id, request);
            write_response(&mut body, last);
            let reason = ("needs permission", AgentMessageEvent::PermissionRequired);
            self.deliver(inner, reason, &format!("permission:{id}"), &body, None)
                .await;
        }
        let failed = agent["status"] == "error" || matches!(turn, Turn::Failed(_));
        let canceled = matches!(turn, Turn::Canceled);
        let active = is_active(agent);
        // A turn that was stopped for the next one is no news.
        if (!failed && !canceled && active) || (canceled && agent["status"] == "running") {
            self.working(inner).await;
            return;
        }
        let outcome = outcome(agent);
        let mut told = true;
        let mut reported = false;
        self.change(inner, |remote| {
            let known = remote.record.last_notified_turn_id.as_deref();
            // Turns can end while the host is lost.
            let missed = first && known.is_some();
            told = known == Some(&outcome) || !(remote.active || missed);
            let notified = matches!(turn, Turn::Notified);
            reported = !failed && !canceled && (notified || remote.report.told());
            remote.active = active;
            remote.busy = active;
            remote.delivering = !told;
        })
        .await;
        if told {
            return;
        }
        if reported {
            finish(inner, &self.record, Some(outcome)).await;
            return;
        }
        let mut body = String::new();
        let reason = if failed || canceled {
            let error = match &turn {
                Turn::Failed(Some(error)) => Some(error.as_str()),
                _ => agent["lastError"].as_str(),
            };
            write_error(&mut body, error);
            let reason = if canceled { "was canceled" } else { "errored" };
            (reason, AgentMessageEvent::Errored)
        } else {
            ("finished", AgentMessageEvent::Finished)
        };
        write_response(&mut body, last);
        let kind = if reason.0 == "finished" {
            "idle"
        } else {
            reason.0
        };
        let id = format!("{kind}:{outcome}");
        self.deliver(inner, reason, &id, &body, Some(outcome)).await;
    }

    /// The agent is gone from its host, and the subscription with it.
    async fn closed(&mut self, inner: &Arc<AgentServiceInner>, agent: &Value) {
        let mut active = false;
        self.change(inner, |remote| active = remote.active || remote.busy)
            .await;
        if active {
            let reason = if agent.is_null() {
                "was deleted"
            } else {
                "was archived"
            };
            let body = "\n\nYour subscription to this agent has been removed.";
            let event = (reason, AgentMessageEvent::Closed);
            self.deliver(inner, event, &format!("closed:{reason}"), body, None)
                .await;
        }
        remove(inner, |record| record.id == self.record.id).await;
    }

    async fn host_removed(&mut self, inner: &Arc<AgentServiceInner>) {
        let event = ("host removed", AgentMessageEvent::Errored);
        self.deliver(inner, event, "host-removed", "", None).await;
        remove(inner, |record| record.id == self.record.id).await;
    }

    /// Hands a notice to the subscriber's queue, and tries again for as long as that is full.
    async fn deliver(
        &mut self,
        inner: &Arc<AgentServiceInner>,
        (reason, event): (&str, AgentMessageEvent),
        id: &str,
        body: &str,
        outcome: Option<String>,
    ) {
        let mut title = None;
        self.change(inner, |remote| {
            remote.delivering = true;
            title = remote.snapshot["title"].as_str().map(str::to_owned);
        })
        .await;
        let title = title.as_deref();
        let record = &self.record;
        let Some(mut notice) =
            Notice::new(inner, record, title, (reason, event), id, body, outcome)
        else {
            return;
        };
        if reason == "host removed" {
            let (server, agent) = (&self.server, &record.target_agent_id);
            let title = title.filter(|title| !title.is_empty()).unwrap_or(agent);
            notice.input.text = format!(
                "Host {server} was removed.\n\nStatus of agent {agent} ({title}) is unknown.\n\nServer: {server}\n\nYour subscription to this agent has been removed."
            )
            .into();
        }
        let mut seconds = 1;
        loop {
            match notice.enqueue(inner).await {
                Ok(claim) => return notice.done(inner, claim).await,
                Err(error) => {
                    tracing::warn!(%error, subscription_id = %self.record.id, "Retrying agent notification");
                }
            }
            tokio::select! {
                _ = self.stop.changed() => return,
                _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}
            }
            seconds = (seconds * 2).min(5);
        }
    }
}

impl AgentService {
    /// Subscribes to an agent of a connected host, which `agent` describes. `created` tells that
    /// the subscriber just created it, and whether it is its parent.
    pub(crate) async fn subscribe_remote_agent(
        &self,
        subscriber: &str,
        server: &str,
        agent: &Value,
        created: Option<bool>,
    ) -> Result<(SubscriptionView, bool), String> {
        let inner = &self.inner;
        let target = agent["id"].as_str().ok_or("The host named no agent")?;
        let active = created.is_some() || is_active(agent);
        let existing = {
            let mut state = inner.state.lock().await;
            let remote = state.subscriptions.remote_mut(subscriber, server, target);
            remote.map(|remote| {
                remote.active |= active;
                remote.snapshot = agent.clone();
                remote.view()
            })
        };
        if let Some(view) = existing {
            return Ok((view, active));
        }
        let record = AgentSubscription {
            target_server_id: Some(server.to_owned()),
            last_notified_turn_id: (!active).then(|| outcome(agent)),
            ..new_record(target, subscriber, created == Some(true))
        };
        save(inner, record.clone()).await?;
        follow(inner, record, active, agent.clone()).await;
        work::sync(inner).await;
        let state = inner.state.lock().await;
        let remote = state.subscriptions.remote(subscriber, server, target);
        let view = remote.map(Remote::view).ok_or("The subscription ended")?;
        Ok((view, active))
    }
}

#[test]
fn an_older_host_tells_what_an_agent_waits_for_as_background_work() {
    let waits = |agent: Value| waits(&agent);
    assert_eq!(waits(json!({"localWaitingOn":0,"waitingOn":2})), 0);
    assert_eq!(
        waits(json!({"waitingOn":2,"backgroundWork":{"count":1}})),
        2
    );
    let work = json!({"count":3,"runningCount":1});
    assert_eq!(waits(json!({"backgroundWork":work})), 1);
    assert_eq!(waits(json!({"backgroundWork":{"count":3}})), 3);
    assert_eq!(waits(json!({})), 0);
}
