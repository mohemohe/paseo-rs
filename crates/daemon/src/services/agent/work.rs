//! What agents wait on: provider background work, the daemon's own items, and agents whose
//! finish they asked to hear about. The counts live beside the records (`AgentStorage::work`).
use super::*;
use paseo_core::agent_work::{AgentWork, AgentWorkStore, DaemonWork};
use paseo_protocol::{
    AgentBackgroundWorkItem, AgentBackgroundWorkSummary, AgentBackgroundWorkUpdatePayload,
};
use tokio::sync::mpsc;

const WATCH_PREFIX: &str = "daemon:change-request-watch:";

/// The agents still to publish; the task `start` spawns drains them.
#[derive(Default)]
pub(crate) struct Changes(std::sync::OnceLock<mpsc::UnboundedSender<Change>>);

struct Change {
    agent_id: String,
    /// The item list changed as well as the counts.
    items: bool,
}

/// Records work a daemon service runs for agents.
#[derive(Clone)]
pub(crate) struct Publisher {
    store: AgentWorkStore,
    changes: Option<mpsc::UnboundedSender<Change>>,
}

impl Publisher {
    pub(crate) fn set(&self, owned: impl Fn(&str) -> bool, items: Vec<(String, DaemonWork)>) {
        for agent_id in self.store.set_daemon(owned, items) {
            if let Some(changes) = &self.changes {
                let _ = changes.send(Change {
                    agent_id,
                    items: true,
                });
            }
        }
    }
}

pub(super) fn start(inner: &Arc<AgentServiceInner>) {
    let (sender, mut changes) = mpsc::unbounded_channel::<Change>();
    if inner.work_changes.0.set(sender).is_err() {
        return;
    }
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        while let Some(change) = changes.recv().await {
            let mut pending = BTreeMap::from([(change.agent_id, change.items)]);
            while let Ok(change) = changes.try_recv() {
                *pending.entry(change.agent_id).or_default() |= change.items;
            }
            for (id, items) in pending {
                let Some(inner) = weak.upgrade() else { return };
                publish(inner, &id, items).await;
            }
        }
    });
}

async fn publish(inner: Arc<AgentServiceInner>, id: &str, list_changed: bool) {
    let Ok(record) = load_agent_record(&inner, id).await else {
        return;
    };
    if record.internal == Some(true) {
        return;
    }
    if list_changed {
        let mut all = inner
            .state
            .lock()
            .await
            .live
            .get(id)
            .and_then(|live| live.background.list().ok().map(<[_]>::to_vec))
            .unwrap_or_default();
        all.extend(items(&inner.storage.work().get(id)));
        let update = SessionOutboundMessage::AgentBackgroundWorkUpdate {
            payload: Box::new(AgentBackgroundWorkUpdatePayload {
                subscription_id: None,
                agent_id: id.to_owned(),
                items: all,
            }),
        };
        provider_work::deliver(&inner, id, update).await;
    }
    let workspace = record.workspace_id.clone();
    broadcast_agent_upsert(inner.clone(), record, None).await;
    if let Some(workspace) = workspace {
        inner
            .workspace_updates
            .publish_agent_status(&workspace)
            .await;
    }
}

/// Brings the counts that follow live agent state up to date, and queues the agents they
/// changed for publication.
pub(super) async fn sync(inner: &AgentServiceInner) {
    let changed = {
        let state = inner.state.lock().await;
        let provider = state
            .live
            .iter()
            .filter_map(|(id, live)| Some((id.clone(), live.background.summary()?.count)))
            .collect();
        let work = inner.storage.work();
        let awaited = subscriptions::awaited(&state, work);
        let awaited_here = subscriptions::awaited_here(&state, work);
        work.set_live(&provider, &awaited, &awaited_here)
    };
    if let Some(changes) = inner.work_changes.0.get() {
        for agent_id in changed {
            let _ = changes.send(Change {
                agent_id,
                items: false,
            });
        }
    }
}

pub(super) fn apply(snapshot: &mut AgentSnapshot, work: &AgentWork) {
    if snapshot.internal == Some(true) || snapshot.archived_at.as_value().is_some() {
        return;
    }
    let running = work.running();
    snapshot.background_work = work.count().map(|count| AgentBackgroundWorkSummary {
        count,
        running_count: (running != count).then_some(running),
        heartbeat_count: Some(work.heartbeats()).filter(|count| *count > 0),
    });
    snapshot.waiting_on = Some(work.waiting_on());
    snapshot.local_waiting_on = Some(work.local_waiting_on());
}

pub(super) fn is_daemon_item(id: &str) -> bool {
    id.starts_with(DaemonWork::HEARTBEAT_PREFIX) || id.starts_with("daemon:")
}

pub(super) fn items(work: &AgentWork) -> Vec<AgentBackgroundWorkItem> {
    work.daemon
        .values()
        .map(|item| AgentBackgroundWorkItem {
            id: item.id.clone(),
            kind: item.kind.to_owned(),
            description: item.description.clone(),
            command: None,
            started_at: item.started_at.clone(),
            can_stop: Some(true),
            stop_token: Some(item.stop_token.clone()),
        })
        .collect()
}

impl AgentService {
    pub(crate) fn work_publisher(&self) -> Publisher {
        Publisher {
            store: self.inner.storage.work().clone(),
            changes: self.inner.work_changes.0.get().cloned(),
        }
    }

    pub(super) async fn stop_daemon_work(
        &self,
        agent_id: &str,
        item_id: &str,
        stop_token: &str,
    ) -> Result<(), String> {
        let stale = || background::STALE.to_owned();
        let record = lookup_agent_record(&self.inner, agent_id).await?;
        check_visible_agent(agent_id, record.as_ref(), None)?;
        let work = self.inner.storage.work().get(agent_id);
        work.daemon
            .get(item_id)
            .filter(|item| item.stop_token == stop_token)
            .ok_or_else(stale)?;
        if let Some(id) = item_id.strip_prefix(DaemonWork::HEARTBEAT_PREFIX) {
            let schedules = self
                .inner
                .schedules
                .get()
                .and_then(Weak::upgrade)
                .ok_or_else(stale)?;
            schedules.delete(id.to_owned()).await?;
        } else {
            let url = item_id.strip_prefix(WATCH_PREFIX).ok_or_else(stale)?;
            let watches = self
                .inner
                .paseo_mcp
                .get()
                .and_then(|ctx| ctx.workspace.change_requests.upgrade())
                .ok_or_else(stale)?;
            watches.unsubscribe(agent_id, url).await?;
        }
        Ok(())
    }
}
