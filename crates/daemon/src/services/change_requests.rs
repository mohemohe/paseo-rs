//! Shared change-request observations and durable, per-recipient digest windows.

mod group;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use paseo_core::agent_work::DaemonWork;
use paseo_core::atomic_file::write_json_file_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::warn;

use self::group::Group;
use super::git::change_request::canonical_url;
use crate::integrations::ChangeRequestWatchTiming as WatchTiming;

pub(crate) type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub(crate) trait ChangeRequestSink: Send + Sync + 'static {
    fn withdraw_pending<'a>(
        &'a self,
        agent_id: &'a str,
        url: &'a str,
    ) -> BoxFuture<'a, Result<bool, String>>;
    fn deliver(
        &self,
        agent_id: &str,
        message_id: &str,
        url: &str,
        text: &str,
    ) -> BoxFuture<'_, Result<(), String>>;
}

#[derive(Default)]
struct PollBackoff(u32);

impl PollBackoff {
    fn record(&mut self, success: bool) {
        self.0 = if success { 0 } else { (self.0 + 1).min(6) };
    }

    fn delay(&self, interval: Duration) -> Duration {
        // Scale the production cap (300s / 15s) with the injected interval.
        interval.saturating_mul((1 << self.0.saturating_sub(1)).min(20))
    }
}

pub(crate) trait ChangeRequestFetcher: Send + Sync + 'static {
    fn paused_until(&self, _cr: &ResolvedChangeRequest) -> Option<Instant> {
        None
    }

    fn resolve(&self, url: &str) -> BoxFuture<'_, Result<ResolvedChangeRequest, String>>;
    fn fetch(
        &self,
        cr: &ResolvedChangeRequest,
    ) -> BoxFuture<'_, Result<ChangeRequestSnapshotData, String>>;

    /// Sources reading newest-first can stop paging at a committed activity id.
    fn fetch_known(
        &self,
        cr: &ResolvedChangeRequest,
        _seen: Option<Arc<HashSet<String>>>,
    ) -> BoxFuture<'_, Result<ChangeRequestSnapshotData, String>> {
        self.fetch(cr)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedChangeRequest {
    pub(crate) forge: String,
    pub(crate) url: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ChangeRequestSnapshotData {
    pub(crate) snapshot: ChangeRequestStatus,
    pub(crate) activity: Vec<Activity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChangeRequestStatus {
    pub(crate) state: RequestState,
    pub(crate) head_sha: String,
    pub(crate) checks_state: CheckState,
    pub(crate) checks: Vec<Check>,
    pub(crate) review_decision: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CheckState {
    Pending,
    Failed,
    Passed,
    Neutral,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Check {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) state: CheckState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Activity {
    pub(crate) id: String,
    pub(crate) kind: ActivityKind,
    pub(crate) url: String,
    pub(crate) message: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivityKind {
    Comment,
    InlineComment,
    Review,
    // GitHub reports approvals as reviews. Other forges can supply a separate event.
    Approval,
}

impl ActivityKind {
    fn label(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::InlineComment => "inline comment",
            Self::Review => "review",
            Self::Approval => "approval",
        }
    }
}

const WATCH_FILE: &str = "change-request-watches.json";
const INACTIVE: &str = "Agent is no longer active";
const CLOSED: &str = "Change request watches are closed";
const RECOVERY_FAILED: &str = "Change request watches could not recover.";

pub(crate) struct ChangeRequestWatches {
    file: PathBuf,
    fetcher: Arc<dyn ChangeRequestFetcher>,
    sink: Arc<dyn ChangeRequestSink>,
    timing: WatchTiming,
    other_poll_interval: Duration,
    state: Mutex<State>,
    work: std::sync::OnceLock<super::agent::work::Publisher>,
    // Withdrawal must also see rows whose queue admission is already in flight.
    handoffs: tokio::sync::RwLock<()>,
}

type Groups = BTreeMap<String, Arc<Group>>;
type Reply = oneshot::Sender<Result<Value, String>>;

#[derive(Default)]
struct State {
    groups: Groups,
    poll_slots: HashMap<String, Weak<Semaphore>>,
    workers: HashMap<String, Worker>,
    closed: bool,
    recovery_failed: bool,
    needs_rewrite: bool,
}

// One worker sequences polls and handoffs for a URL. Dropping its sender
// cancels a pending read, but lets a delivery already in progress finish.
struct Worker {
    wake: watch::Sender<()>,
    task: JoinHandle<()>,
    registrations: Vec<Registration>,
}

struct Registration {
    agent_id: String,
    is_active: Box<dyn Fn(&str) -> bool + Send + Sync>,
    reply: Reply,
}

tokio::task_local! {
    static POLL_SLOT: Arc<tokio::sync::OwnedSemaphorePermit>;
}

// Dropping a watch cancels its async read, but a running CLI cannot be
// cancelled. Keep its slot alive until the blocking closure returns.
pub(super) fn spawn_poll_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    let slot = POLL_SLOT.try_with(Arc::clone).ok();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        work()
    })
}

impl State {
    fn slots_for(&mut self, cr: &ResolvedChangeRequest) -> Arc<Semaphore> {
        let host = paseo_core::http_url::parse_http_url(&cr.url)
            .map(|url| match cr.forge.as_str() {
                "gitea" | "forgejo" | "codeberg" => url.origin().ascii_serialization(),
                _ => match url.port() {
                    Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
                    None => url.host_str().unwrap_or_default().to_owned(),
                },
            })
            .unwrap_or_default();
        if let Some(slots) = self.poll_slots.get(&host).and_then(Weak::upgrade) {
            return slots;
        }
        self.poll_slots.retain(|_, slots| slots.strong_count() > 0);
        let slots = Arc::new(Semaphore::new(2));
        self.poll_slots.insert(host, Arc::downgrade(&slots));
        slots
    }

    fn check_open(&self) -> Result<(), String> {
        if self.closed {
            Err(CLOSED.into())
        } else if self.recovery_failed {
            Err(RECOVERY_FAILED.into())
        } else {
            Ok(())
        }
    }

    fn stop_if_idle(&mut self, url: &str) {
        if !self.groups.contains_key(url)
            && self
                .workers
                .get(url)
                .is_some_and(|w| w.registrations.is_empty())
        {
            self.workers.remove(url);
        }
    }
}

impl ChangeRequestWatches {
    pub(crate) fn new(
        paseo_home: PathBuf,
        fetcher: Arc<dyn ChangeRequestFetcher>,
        sink: Arc<dyn ChangeRequestSink>,
        timing: impl Into<Option<WatchTiming>>,
    ) -> Arc<Self> {
        let timing = timing.into();
        let other_poll_interval = timing
            .as_ref()
            .map_or(Duration::from_secs(20), |t| t.poll_interval);
        Arc::new(Self {
            file: paseo_home.join(WATCH_FILE),
            fetcher,
            sink,
            timing: timing.unwrap_or_default(),
            other_poll_interval,
            state: Mutex::default(),
            work: Default::default(),
            handoffs: Default::default(),
        })
    }

    pub(crate) fn publish_work_to(&self, publisher: super::agent::work::Publisher) {
        let _ = self.work.set(publisher);
    }

    /// Each watch is work its agent waits on, until the change request settles.
    fn publish_work(&self, groups: &Groups) {
        const PREFIX: &str = "daemon:change-request-watch:";
        let Some(work) = self.work.get() else { return };
        let items = groups
            .values()
            .flat_map(|group| {
                group.watchers.iter().map(|watcher| {
                    (
                        watcher.agent_id.clone(),
                        DaemonWork {
                            id: format!("{PREFIX}{}", group.url),
                            kind: "monitor",
                            description: Some(group.url.clone()),
                            started_at: watcher
                                .started_at
                                .clone()
                                .unwrap_or_else(crate::router::iso8601_utc_now),
                            stop_token: String::new(),
                        },
                    )
                })
            })
            .collect();
        work.set(|id| id.starts_with(PREFIX), items);
    }

    // Serialize file writes with state changes. Neither reads from the forge
    // nor calls into the message queue run under this lock.
    async fn persist(&self, groups: &Groups) -> Result<(), String> {
        let records: Vec<_> = groups.values().cloned().collect();
        let path = self.file.clone();
        tokio::task::spawn_blocking(move || write_json_file_atomic(&path, &records))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        self.publish_work(groups);
        Ok(())
    }

    async fn commit(&self, state: &mut State, group: Group) -> Result<(), String> {
        let mut next = state.groups.clone();
        next.insert(group.url.clone(), Arc::new(group));
        self.persist(&next).await?;
        state.groups = next;
        state.needs_rewrite = false;
        Ok(())
    }

    // Pruning and delivery cannot be rolled back. Keep their results in
    // memory and retry a failed write on the next mutation or shutdown.
    async fn rewrite(&self, state: &mut State) {
        let result = self.persist(&state.groups).await;
        state.needs_rewrite = result.is_err();
        if let Err(error) = result {
            warn!(%error, "Could not persist change request watches");
        }
    }

    pub(crate) async fn restore(
        self: &Arc<Self>,
        is_active_agent: &(dyn Fn(&str) -> bool + Send + Sync),
    ) {
        let mut state = self.state.lock().await;
        if state.closed || !state.workers.is_empty() {
            return;
        }
        let records = match tokio::fs::read(&self.file).await {
            Ok(bytes) => {
                serde_json::from_slice::<Vec<Group>>(&bytes).map_err(std::io::Error::other)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => Err(e),
        };
        let records = match records {
            Ok(records) => records,
            Err(error) => {
                warn!(%error, "Could not recover change request watches");
                state.recovery_failed = true;
                return;
            }
        };
        state.recovery_failed = false;
        let mut dirty = false;
        let mut pending = Vec::new();
        for mut group in records {
            dirty |= group.prune(is_active_agent);
            if group.pending_digest.is_some() {
                pending.push(group.url.clone());
            }
            if !group.is_empty() {
                state.groups.insert(group.url.clone(), Arc::new(group));
            } else {
                dirty = true;
            }
        }
        if dirty {
            self.rewrite(&mut state).await;
        }
        drop(state);
        for url in pending {
            self.flush(&url).await;
        }
        let mut state = self.state.lock().await;
        self.publish_work(&state.groups);
        if !state.closed {
            for group in state.groups.values().cloned().collect::<Vec<_>>() {
                if !group.watchers.is_empty() || group.pending_digest.is_some() {
                    self.start_worker(&mut state, group.address());
                }
            }
        }
    }

    async fn resolve(&self, input: &str) -> Result<ResolvedChangeRequest, String> {
        {
            let state = self.state.lock().await;
            state.check_open()?;
            // Existing watches (including terminal digests) can be withdrawn
            // even while the enterprise host's auth probe is unavailable.
            if let Some(group) = state.groups.get(input.trim()).or_else(|| {
                canonical_url(input)
                    .ok()
                    .and_then(|url| state.groups.get(&url))
            }) {
                return Ok(group.address());
            }
        }
        self.fetcher.resolve(input).await
    }

    pub(crate) async fn subscribe(
        self: &Arc<Self>,
        agent_id: &str,
        url: &str,
        is_active: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Result<Value, String> {
        if !is_active(agent_id) {
            return Err(INACTIVE.into());
        }
        let cr = self.resolve(url).await?;
        let mut state = self.state.lock().await;
        state.check_open()?;
        if let Some(group) = state.groups.get(&cr.url).filter(|g| !g.watchers.is_empty()) {
            if !is_active(agent_id) {
                return Err(INACTIVE.into());
            }
            let result = group.result();
            if !group.watches(agent_id) {
                let mut next = (**group).clone();
                next.add(agent_id);
                self.commit(&mut state, next).await?;
            }
            return Ok(result);
        }
        let (reply, ready) = oneshot::channel();
        let worker = self.start_worker(&mut state, cr);
        if worker.registrations.is_empty() {
            worker.wake.send_replace(());
        }
        worker.registrations.push(Registration {
            agent_id: agent_id.into(),
            is_active: Box::new(is_active),
            reply,
        });
        drop(state);
        ready.await.map_err(|_| CLOSED.to_string())?
    }

    pub(crate) async fn unsubscribe(
        self: &Arc<Self>,
        agent_id: &str,
        url: &str,
    ) -> Result<Value, String> {
        let cr = self.resolve(url).await?;
        let _guard = self.handoffs.write().await;
        let removed = self.withdraw(agent_id, Some(&cr.url)).await?;
        let queued = self.sink.withdraw_pending(agent_id, &cr.url).await?;
        Ok(json!({ "url": cr.url, "removed": removed || queued }))
    }

    pub(crate) async fn remove_agent(&self, agent_id: &str) {
        if let Err(error) = self.withdraw(agent_id, None).await {
            warn!(%error, "Could not remove agent's change request watches");
        }
    }

    async fn withdraw(&self, agent_id: &str, target: Option<&str>) -> Result<bool, String> {
        let mut state = self.state.lock().await;
        state.check_open()?;
        let matches = |url: &str| target.is_none_or(|t| t == url);
        let mut next = state.groups.clone();
        let mut removed = false;
        next.retain(|url, group| {
            if matches(url) && (group.watches(agent_id) || group.pending_for(agent_id)) {
                Arc::make_mut(group).withdraw(agent_id);
                removed = true;
            }
            !group.is_empty()
        });
        if removed || state.needs_rewrite {
            self.persist(&next).await?;
            state.groups = next;
            state.needs_rewrite = false;
        }
        let State {
            groups, workers, ..
        } = &mut *state;
        workers.retain(|url, worker| {
            if !matches(url) {
                return true;
            }
            for registration in worker
                .registrations
                .extract_if(.., |r| r.agent_id == agent_id)
            {
                removed = true;
                let _ = registration
                    .reply
                    .send(Err("Change request observation ended".into()));
            }
            !worker.registrations.is_empty() || groups.contains_key(url)
        });
        Ok(removed)
    }

    fn start_worker<'a>(
        self: &Arc<Self>,
        state: &'a mut State,
        cr: ResolvedChangeRequest,
    ) -> &'a mut Worker {
        let slots = state.slots_for(&cr);
        state.workers.entry(cr.url.clone()).or_insert_with(|| {
            let (wake, changes) = watch::channel(());
            let task = tokio::spawn(Self::observe(Arc::downgrade(self), cr, slots, changes));
            Worker {
                wake,
                task,
                registrations: Vec::new(),
            }
        })
    }

    async fn observe(
        service: Weak<Self>,
        cr: ResolvedChangeRequest,
        slots: Arc<Semaphore>,
        mut wake: watch::Receiver<()>,
    ) {
        let mut initial = true;
        let mut backoff = PollBackoff::default();
        'poll: loop {
            let Some(this) = service.upgrade() else {
                return;
            };
            let state = this.state.lock().await;
            if wake.has_changed().is_err() {
                return;
            }
            wake.borrow_and_update();
            let group = state.groups.get(&cr.url);
            let registering = !state.workers[&cr.url].registrations.is_empty();
            let active = group.filter(|g| !g.watchers.is_empty());
            let seen = active.map(|g| Arc::new(g.seen_activity.iter().cloned().collect()));
            let delay = if initial || registering {
                this.timing.initial_delay
            } else if cr.forge == "github" {
                backoff.delay(this.timing.poll_interval)
            } else {
                backoff
                    .delay(this.other_poll_interval)
                    .min(Duration::from_secs(300))
            };
            let fetcher = this.fetcher.clone();
            let poll_interval = if cr.forge == "github" {
                this.timing.poll_interval
            } else {
                this.other_poll_interval
            };
            let mut due = group.and_then(|g| g.pending_digest.as_ref()).map(|d| d.due);
            drop(state);
            drop(this);

            // Keep the same in-flight read across a digest deadline. A closed
            // request can have a final window without another scheduled read.
            let read = async {
                if seen.is_none() && !registering {
                    return std::future::pending().await;
                }
                sleep(delay).await;
                loop {
                    let permit = slots
                        .clone()
                        .acquire_owned()
                        .await
                        .expect("poll semaphore stays open");
                    if !registering
                        && let Some(until) = fetcher
                            .paused_until(&cr)
                            .or_else(|| cr.gitea_paused_until())
                    {
                        drop(permit);
                        sleep_until(until).await;
                        continue;
                    }
                    let result = POLL_SLOT
                        .scope(Arc::new(permit), async {
                            fetcher.fetch_known(&cr, seen.clone()).await
                        })
                        .await;
                    // Admission can race another poll receiving a 429. Retry no
                    // sooner than a normal poll interval and any origin pause.
                    if !registering
                        && let Err(error) = &result
                        && cr.gitea_deferred(error)
                    {
                        let retry_at = fetcher
                            .paused_until(&cr)
                            .or_else(|| cr.gitea_paused_until())
                            .map_or(Instant::now() + poll_interval, |until| {
                                (Instant::now() + poll_interval).max(until)
                            });
                        sleep_until(retry_at).await;
                        continue;
                    }
                    return result;
                }
            };
            tokio::pin!(read);
            loop {
                tokio::select! {
                    biased;
                    changed = wake.changed() => {
                        if changed.is_err() { return; }
                        continue 'poll;
                    }
                    _ = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                        let Some(this) = service.upgrade() else { return };
                        due = this.flush(&cr.url).await;
                    }
                    result = &mut read => {
                        let Some(this) = service.upgrade() else { return };
                        let mut state = this.state.lock().await;
                        match wake.has_changed() {
                            Err(_) => return,
                            Ok(true) => continue 'poll,
                            Ok(false) => {
                                backoff.record(result.is_ok());
                                this.accept(&mut state, &cr, result).await;
                            }
                        }
                        initial = false;
                        continue 'poll;
                    }
                }
            }
        }
    }

    async fn accept(
        &self,
        state: &mut State,
        cr: &ResolvedChangeRequest,
        result: Result<ChangeRequestSnapshotData, String>,
    ) {
        let url = &cr.url;
        let mut registrations =
            std::mem::take(&mut state.workers.get_mut(url).unwrap().registrations);
        // Recheck each caller after the shared fetch, under the same lock as archive cleanup.
        for registration in registrations.extract_if(.., |r| !(r.is_active)(&r.agent_id)) {
            let _ = registration.reply.send(Err(INACTIVE.into()));
        }
        if !registrations.is_empty() {
            let response = match result {
                Ok(data) => {
                    let mut group = Group::baseline(cr, data);
                    let result = group.result();
                    if group.snapshot.state == RequestState::Open {
                        // A PR can reopen before the previous subscribers' final
                        // digest is sent. Keep their events separate.
                        group.pending_digest =
                            state.groups.get(url).and_then(|g| g.pending_digest.clone());
                        for registration in &registrations {
                            group.add(&registration.agent_id);
                        }
                        self.commit(state, group).await.map(|()| result)
                    } else {
                        Ok(result)
                    }
                }
                Err(error) => Err(error),
            };
            for registration in registrations {
                let _ = registration.reply.send(response.clone());
            }
            state.stop_if_idle(url);
            return;
        }
        let Some(group) = state.groups.get(url).filter(|g| !g.watchers.is_empty()) else {
            state.stop_if_idle(url);
            return;
        };
        let update = match result {
            Ok(data) => {
                let mut next = (**group).clone();
                if next.update(data, self.timing.digest_window) {
                    self.commit(state, next).await
                } else {
                    Arc::make_mut(state.groups.get_mut(url).unwrap()).stale = false;
                    Ok(())
                }
            }
            Err(error) => Err(error),
        };
        if let Err(error) = update {
            let group = Arc::make_mut(state.groups.get_mut(url).unwrap());
            if !group.stale {
                warn!(%error, %url, "Change request observation became stale");
            }
            group.stale = true;
        }
    }

    async fn flush(&self, url: &str) -> Option<Instant> {
        let digest = self
            .state
            .lock()
            .await
            .groups
            .get(url)?
            .pending_digest
            .clone()?;
        let mut delivered = HashSet::new();
        for recipient in &digest.recipients {
            let _guard = self.handoffs.read().await;
            let agent = &recipient.agent_id;
            // Another recipient's delivery may have yielded to an unsubscribe.
            {
                let state = self.state.lock().await;
                let group = state.groups.get(url)?;
                if group.pending_digest.as_ref()?.id != digest.id {
                    return None;
                }
                if !group.pending_for(agent) {
                    continue;
                }
            }
            let message_id = format!("change-request-digest:{}:{agent}", digest.id);
            let text = format!(
                "Paseo change request update for {url}\n{}",
                recipient.events.join("\n")
            );
            match self.sink.deliver(agent, &message_id, url, &text).await {
                Ok(()) => {
                    delivered.insert(agent.clone());
                }
                Err(error) => {
                    warn!(%error, %url, %agent, "Could not enqueue change request update")
                }
            }
        }
        let mut state = self.state.lock().await;
        let group = Arc::make_mut(state.groups.get_mut(url)?);
        if group.pending_digest.as_ref()?.id != digest.id {
            return None;
        }
        group.finish_delivery(&delivered, self.timing.retry_delay);
        let due = group.pending_digest.as_ref().map(|d| d.due);
        if group.is_empty() {
            state.groups.remove(url);
            state.stop_if_idle(url);
        }
        if !delivered.is_empty() {
            self.rewrite(&mut state).await;
        }
        due
    }

    pub(crate) async fn shutdown(&self) {
        let tasks = {
            let mut state = self.state.lock().await;
            if state.closed {
                return;
            }
            state.closed = true;
            state
                .workers
                .drain()
                .map(|(_, worker)| worker.task)
                .collect::<Vec<_>>()
        };
        for task in tasks {
            let _ = task.await;
        }
        let state = self.state.lock().await;
        if state.recovery_failed {
            return;
        }
        let pending: Vec<_> = state
            .groups
            .values()
            .filter(|g| g.pending_digest.is_some())
            .map(|g| g.url.clone())
            .collect();
        drop(state);
        for url in pending {
            self.flush(&url).await;
        }
        let mut state = self.state.lock().await;
        if state.needs_rewrite {
            self.rewrite(&mut state).await;
        }
    }
}

#[cfg(test)]
mod poll_tests {
    use super::*;
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    fn request(port: u16, id: u32) -> ResolvedChangeRequest {
        ResolvedChangeRequest {
            forge: "gitea".into(),
            url: format!("https://forge.example:{port}/o/r/pulls/{id}"),
        }
    }

    #[test]
    fn poll_slots_distinguish_ports_and_share_an_instance() {
        let mut state = State::default();
        for forge in ["gitea", "gitlab"] {
            let cr = |port, id| ResolvedChangeRequest {
                forge: forge.into(),
                ..request(port, id)
            };
            let first = state.slots_for(&cr(8443, 1));
            assert!(Arc::ptr_eq(&first, &state.slots_for(&cr(8443, 2))));
            assert!(!Arc::ptr_eq(&first, &state.slots_for(&cr(9443, 1))));
        }
    }

    type Started = (String, oneshot::Sender<()>);
    struct Fixture(mpsc::UnboundedSender<Started>);

    impl ChangeRequestFetcher for Fixture {
        fn resolve(&self, _: &str) -> BoxFuture<'_, Result<ResolvedChangeRequest, String>> {
            unreachable!()
        }

        fn fetch(
            &self,
            cr: &ResolvedChangeRequest,
        ) -> BoxFuture<'_, Result<ChangeRequestSnapshotData, String>> {
            let url = cr.url.clone();
            let started = self.0.clone();
            Box::pin(async move {
                spawn_poll_blocking(move || {
                    let (release, wait) = oneshot::channel();
                    if started.send((url, release)).is_ok() {
                        let _ = wait.blocking_recv();
                    }
                })
                .await
                .unwrap();
                Err("finished".into())
            })
        }
    }

    impl ChangeRequestSink for Fixture {
        fn withdraw_pending<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<bool, String>> {
            unreachable!()
        }

        fn deliver(&self, _: &str, _: &str, _: &str, _: &str) -> BoxFuture<'_, Result<(), String>> {
            unreachable!()
        }
    }

    fn setup() -> (Arc<ChangeRequestWatches>, mpsc::UnboundedReceiver<Started>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let fixture = Arc::new(Fixture(tx));
        let service = ChangeRequestWatches::new(
            PathBuf::new(),
            fixture.clone(),
            fixture,
            WatchTiming {
                initial_delay: Duration::ZERO,
                ..Default::default()
            },
        );
        (service, rx)
    }

    async fn start(service: &Arc<ChangeRequestWatches>, cr: ResolvedChangeRequest) {
        let mut state = service.state.lock().await;
        service
            .start_worker(&mut state, cr)
            .registrations
            .push(Registration {
                agent_id: "agent".into(),
                is_active: Box::new(|_| true),
                reply: oneshot::channel().0,
            });
    }

    async fn next(
        rx: &mut mpsc::UnboundedReceiver<Started>,
        cr: &ResolvedChangeRequest,
    ) -> oneshot::Sender<()> {
        let (url, release) = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(url, cr.url);
        release
    }

    #[tokio::test]
    async fn cancelled_read_holds_slot_until_blocking_fetch_finishes() {
        let (service, mut rx) = setup();
        let cr = request(8443, 1);
        start(&service, cr.clone()).await;
        let release = next(&mut rx, &cr).await;
        let mut state = service.state.lock().await;
        let slots = state.slots_for(&cr);
        let worker = state.workers.remove(&cr.url).unwrap();
        drop(state);
        drop(worker.wake);
        worker.task.await.unwrap();
        assert_eq!(slots.available_permits(), 1);
        release.send(()).unwrap();
        let _both = timeout(Duration::from_secs(5), slots.acquire_many(2))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn poll_slots_limit_each_host_independently() {
        let (service, mut rx) = setup();
        let first = request(8443, 1);
        let second = request(8443, 2);
        let third = request(8443, 3);
        let other = request(9443, 1);
        start(&service, first.clone()).await;
        let release = next(&mut rx, &first).await;
        start(&service, second.clone()).await;
        let _second = next(&mut rx, &second).await;
        assert_eq!(
            service
                .state
                .lock()
                .await
                .slots_for(&first)
                .available_permits(),
            0
        );
        start(&service, third.clone()).await;
        start(&service, other.clone()).await;
        let _other = next(&mut rx, &other).await;
        assert!(rx.try_recv().is_err());
        release.send(()).unwrap();
        let _third = next(&mut rx, &third).await;
    }

    struct Deferring {
        calls: Mutex<Vec<Instant>>,
    }

    impl ChangeRequestFetcher for Deferring {
        fn resolve(&self, input: &str) -> BoxFuture<'_, Result<ResolvedChangeRequest, String>> {
            let url = canonical_url(input);
            Box::pin(async move {
                Ok(ResolvedChangeRequest {
                    forge: "gitea".into(),
                    url: url?,
                })
            })
        }

        fn fetch(
            &self,
            cr: &ResolvedChangeRequest,
        ) -> BoxFuture<'_, Result<ChangeRequestSnapshotData, String>> {
            let error = format!("Gitea rate limit reached for {}.", cr.url);
            Box::pin(async move {
                let mut calls = self.calls.lock().await;
                calls.push(Instant::now());
                if (2..5).contains(&calls.len()) {
                    return Err(error);
                }
                Ok(ChangeRequestSnapshotData {
                    snapshot: ChangeRequestStatus {
                        state: RequestState::Open,
                        head_sha: "abc".into(),
                        checks_state: CheckState::Pending,
                        checks: Vec::new(),
                        review_decision: None,
                    },
                    activity: Vec::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn deferred_gitea_retries_wait_for_the_poll_interval() {
        let fetcher = Arc::new(Deferring {
            calls: Mutex::new(Vec::new()),
        });
        let (sink, _rx) = mpsc::unbounded_channel();
        let sink = Arc::new(Fixture(sink));
        let interval = Duration::from_millis(50);
        let home = tempfile::tempdir().unwrap();
        let service = ChangeRequestWatches::new(
            home.path().to_owned(),
            fetcher.clone(),
            sink,
            WatchTiming {
                initial_delay: Duration::ZERO,
                poll_interval: interval,
                digest_window: Duration::from_millis(20),
                retry_delay: Duration::from_millis(10),
            },
        );
        let cr = request(8443, 1);
        let result = service.subscribe("agent", &cr.url, |_| true).await.unwrap();
        assert_eq!(result["state"], "open");
        timeout(Duration::from_secs(5), async {
            while fetcher.calls.lock().await.len() < 4 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let calls = fetcher.calls.lock().await.clone();
        for pair in calls[1..4].windows(2) {
            assert!(
                pair[1].duration_since(pair[0]) >= interval,
                "{:?}",
                pair[1].duration_since(pair[0])
            );
        }
        service.shutdown().await;
    }
}
