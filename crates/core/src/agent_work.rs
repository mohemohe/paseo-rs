//! Work an agent started and still waits to hear from. It lives in memory beside the stored
//! records (see `AgentStorage::work`), so the agent and workspace services read the same counts.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard},
};

/// One item the daemon itself runs for an agent (upstream `DaemonBackgroundWork`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonWork {
    /// Wire id, unique per agent.
    pub id: String,
    pub kind: &'static str,
    pub description: Option<String>,
    pub started_at: String,
    /// Filled in when the item is recorded, and kept for as long as it stays.
    pub stop_token: String,
}

impl DaemonWork {
    pub const HEARTBEAT_PREFIX: &'static str = "heartbeat:";

    /// A heartbeat recurs without end, so it never counts as something being waited on.
    pub fn is_heartbeat(&self) -> bool {
        self.id.starts_with(Self::HEARTBEAT_PREFIX)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentWork {
    /// Items in the provider's inventory; `None` until it sends one.
    pub provider: Option<u64>,
    /// Agents whose finish notification this agent awaits.
    pub awaited: u64,
    /// Those of them that wait for nothing but agents of this daemon.
    pub awaited_here: u64,
    pub daemon: BTreeMap<String, DaemonWork>,
}

impl AgentWork {
    /// Every item, or `None` when there is no inventory at all.
    pub fn count(&self) -> Option<u64> {
        (self.provider.is_some() || !self.daemon.is_empty())
            .then(|| self.provider.unwrap_or(0) + self.daemon.len() as u64)
    }

    pub fn heartbeats(&self) -> u64 {
        self.daemon.values().filter(|w| w.is_heartbeat()).count() as u64
    }

    /// The items that count toward waiting (upstream `countedBackgroundWork`).
    pub fn running(&self) -> u64 {
        self.count().unwrap_or(0) - self.heartbeats()
    }

    /// Upstream `getAgentWaitingOn`.
    pub fn waiting_on(&self) -> u64 {
        self.running() + self.awaited
    }

    /// Upstream `getAgentLocalWaitingOn`, which the agents of other hosts go by.
    pub fn local_waiting_on(&self) -> u64 {
        self.running() + self.awaited_here
    }
}

#[derive(Clone, Debug, Default)]
pub struct AgentWorkStore(Arc<Mutex<HashMap<String, AgentWork>>>);

impl AgentWorkStore {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, AgentWork>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, agent_id: &str) -> AgentWork {
        self.lock().get(agent_id).cloned().unwrap_or_default()
    }

    /// Replaces every agent's provider and awaited counts. Returns the agents that now wait on
    /// more or less than before.
    pub fn set_live(
        &self,
        provider: &HashMap<String, u64>,
        awaited: &HashMap<String, u64>,
        awaited_here: &HashMap<String, u64>,
    ) -> Vec<String> {
        let mut work = self.lock();
        let ids: BTreeSet<String> = work
            .keys()
            .chain(provider.keys())
            .chain(awaited.keys())
            .cloned()
            .collect();
        let mut changed = Vec::new();
        for id in ids {
            let entry = work.entry(id.clone()).or_default();
            let before = (entry.waiting_on(), entry.local_waiting_on());
            entry.provider = provider.get(&id).copied();
            entry.awaited = awaited.get(&id).copied().unwrap_or(0);
            entry.awaited_here = awaited_here.get(&id).copied().unwrap_or(0);
            if (entry.waiting_on(), entry.local_waiting_on()) != before {
                changed.push(id);
            }
        }
        work.retain(|_, entry| *entry != AgentWork::default());
        changed
    }

    /// Replaces the daemon items whose id `owned` accepts. Returns the agents that changed.
    pub fn set_daemon(
        &self,
        owned: impl Fn(&str) -> bool,
        items: Vec<(String, DaemonWork)>,
    ) -> Vec<String> {
        let mut work = self.lock();
        let mut previous: HashMap<String, BTreeMap<String, DaemonWork>> = HashMap::new();
        for (agent, entry) in work.iter_mut() {
            let taken: BTreeMap<_, _> = entry.daemon.extract_if(.., |id, _| owned(id)).collect();
            if !taken.is_empty() {
                previous.insert(agent.clone(), taken);
            }
        }
        let mut touched: BTreeSet<String> = previous.keys().cloned().collect();
        for (agent, mut item) in items {
            item.stop_token = previous
                .get(&agent)
                .and_then(|old| old.get(&item.id))
                .map_or_else(
                    || uuid::Uuid::new_v4().to_string(),
                    |old| old.stop_token.clone(),
                );
            touched.insert(agent.clone());
            work.entry(agent)
                .or_default()
                .daemon
                .insert(item.id.clone(), item);
        }
        let changed = touched
            .into_iter()
            .filter(|agent| {
                let now: BTreeMap<_, _> = work
                    .get(agent)
                    .into_iter()
                    .flat_map(|entry| &entry.daemon)
                    .filter(|(id, _)| owned(id))
                    .map(|(id, item)| (id.clone(), item.clone()))
                    .collect();
                previous.get(agent).cloned().unwrap_or_default() != now
            })
            .collect();
        work.retain(|_, entry| *entry != AgentWork::default());
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str) -> DaemonWork {
        DaemonWork {
            id: id.into(),
            kind: "x",
            description: None,
            started_at: "t".into(),
            stop_token: String::new(),
        }
    }

    #[test]
    fn heartbeats_count_as_items_but_never_as_waiting() {
        let store = AgentWorkStore::default();
        assert_eq!(store.get("a").count(), None);
        let provider = HashMap::from([("a".to_owned(), 2)]);
        let awaited = HashMap::from([("a".to_owned(), 1)]);
        let here = HashMap::new();
        assert_eq!(store.set_live(&provider, &awaited, &here), ["a"]);
        assert!(store.set_live(&provider, &awaited, &here).is_empty());
        assert_eq!(store.get("a").local_waiting_on(), 2);
        let heartbeat = |items| store.set_daemon(|id| id == "heartbeat:h", items);
        assert_eq!(heartbeat(vec![("a".into(), item("heartbeat:h"))]), ["a"]);
        let token = store.get("a").daemon["heartbeat:h"].stop_token.clone();
        assert!(heartbeat(vec![("a".into(), item("heartbeat:h"))]).is_empty());
        assert_eq!(store.get("a").daemon["heartbeat:h"].stop_token, token);
        store.set_daemon(
            |id| id.starts_with("daemon:"),
            vec![("a".into(), item("daemon:watch"))],
        );
        let work = store.get("a");
        assert_eq!(
            (
                work.count(),
                work.running(),
                work.heartbeats(),
                work.waiting_on()
            ),
            (Some(4), 3, 1, 4)
        );
        assert_eq!(heartbeat(vec![]), ["a"]);
        assert!(heartbeat(vec![]).is_empty());
    }
}
