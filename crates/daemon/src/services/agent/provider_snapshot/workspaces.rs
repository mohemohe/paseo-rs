//! Catalogues of the providers whose models and modes depend on the workspace (upstream
//! `ProviderSnapshotManager` targets). The other providers' host-wide catalogue serves every one.

use super::*;
use std::sync::{Mutex as StdMutex, MutexGuard};
use tokio::sync::Semaphore;
use tokio::task::{AbortHandle, JoinHandle};

/// Upstream lets each provider discover this many catalogues at a time.
const PROBES_PER_PROVIDER: usize = 4;
/// When a request tries a provider again that could not list its models.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// The running reads of catalogues, by workspace and provider.
#[derive(Default)]
pub(super) struct WorkspaceProbes(StdMutex<Probes>);

#[derive(Default)]
struct Probes {
    closed: bool,
    last: u64,
    running: HashMap<(String, String), (u64, AbortHandle)>,
    limits: HashMap<String, Arc<Semaphore>>,
}

impl WorkspaceProbes {
    fn lock(&self) -> MutexGuard<'_, Probes> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn close(&self) {
        let mut probes = self.lock();
        probes.closed = true;
        for (_, (_, probe)) in probes.running.drain() {
            probe.abort();
        }
    }
}

/// One catalogue to read.
pub(super) struct Probe {
    cwd: String,
    provider: String,
    /// Whether to start over when the catalogue is being read already.
    restart: bool,
    /// Whether a failure leaves the models that were listed before.
    background: bool,
    need: Need,
}

impl State {
    /// Whether each workspace has its own catalogue of the provider.
    fn by_workspace(&self, provider: &str, global: &Record) -> bool {
        self.by_workspace.contains_key(provider)
            // Being disabled or not installed does not depend on the workspace.
            && matches!(
                global.entry.status,
                ProviderStatus::Ready | ProviderStatus::Error
            )
    }

    pub(super) fn record(&self, provider: &str, cwd: Option<&str>) -> Option<Record> {
        let global = self.records.get(provider)?;
        let Some(cwd) = cwd.filter(|_| self.by_workspace(provider, global)) else {
            return Some(global.clone());
        };
        let own = self.workspaces.get(cwd).and_then(|own| own.get(provider));
        Some(own.cloned().unwrap_or_else(|| {
            let mut entry = global.entry.clone();
            entry.status = ProviderStatus::Loading;
            entry.error = None;
            entry.models = None;
            entry.modes = None;
            entry.fetched_at = None;
            Record::new(entry)
        }))
    }

    /// What a request for the workspace still has to read.
    pub(super) fn unread(&self, cwd: &str) -> Vec<Probe> {
        self.workspace_probes(cwd, None, |_, own| {
            own.is_none_or(|own| {
                own.entry.status != ProviderStatus::Ready && own.checked.elapsed() >= RETRY_AFTER
            })
            .then_some((false, true, false))
        })
    }

    fn workspace_probes(
        &self,
        cwd: &str,
        started: Option<Instant>,
        wanted: impl Fn(&str, Option<&Record>) -> Option<(bool, bool, bool)>,
    ) -> Vec<Probe> {
        let own = self.workspaces.get(cwd);
        self.by_workspace
            .keys()
            .filter(|id| {
                let global = self.records.get(*id);
                global.is_some_and(|global| self.by_workspace(id, global))
            })
            .filter_map(|id| {
                let (restart, background, force) = wanted(id, own.and_then(|own| own.get(id)))?;
                Some(Probe {
                    cwd: cwd.to_owned(),
                    provider: id.clone(),
                    restart,
                    background,
                    need: started.map_or_else(Need::known, |started| Need::refresh(started, force)),
                })
            })
            .collect()
    }

    /// What to read again after the host-wide catalogue was refreshed, which `started` then.
    /// `requested` is the workspace that a manual refresh is for, `changed` the providers with new
    /// settings.
    pub(super) fn refreshed_workspaces(
        &self,
        reason: Refresh,
        started: Instant,
        requested: Option<&str>,
        changed: &BTreeSet<String>,
        wanted: impl Fn(&str) -> bool,
    ) -> Vec<Probe> {
        let mut probes = Vec::new();
        for cwd in self.targets.iter().flatten() {
            probes.extend(self.workspace_probes(cwd, Some(started), |id, own| {
                let on_demand = self.by_workspace.get(id) == Some(&true);
                if changed.contains(id) {
                    return Some((true, false, false));
                }
                let again = match reason {
                    Refresh::Manual => wanted(id) && requested.is_none_or(|path| path == cwd),
                    Refresh::Background => {
                        !on_demand
                            || own.is_some_and(|own| own.entry.status != ProviderStatus::Ready)
                    }
                    Refresh::Warm | Refresh::Config | Refresh::Account => false,
                };
                let asked = again && reason == Refresh::Manual;
                (again || own.is_none()).then_some((asked, !asked, asked))
            }));
        }
        probes
    }

    /// The workspaces whose directory is gone, such as archived worktrees.
    pub(super) async fn missing_workspaces(targets: &BTreeSet<Option<String>>) -> Vec<String> {
        let mut missing = Vec::new();
        for cwd in targets.iter().flatten() {
            let found = tokio::fs::metadata(cwd).await;
            if found.is_err_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                )
            }) {
                missing.push(cwd.clone());
            }
        }
        missing
    }

    /// Gives the workspaces with the same models what was listed for one of them, and returns
    /// whether that changed any.
    pub(super) fn share(&mut self, listed: &Record) -> bool {
        if listed.shared.is_none() {
            return false;
        }
        let provider = &listed.entry.provider;
        let others = self
            .workspaces
            .values_mut()
            .filter_map(|own| own.get_mut(provider));
        let mut changed = false;
        for other in others.chain(self.records.get_mut(provider)) {
            if other.shared == listed.shared && !other.outlives(listed) {
                *other = listed.clone();
                changed = true;
            }
        }
        changed
    }

    pub(super) fn forget_workspace(&mut self, cwd: &str) {
        self.targets.remove(&Some(cwd.to_owned()));
        self.workspaces.remove(cwd);
    }
}

impl AgentService {
    /// Starts to read the catalogues. Each one is announced when it is there.
    pub(super) fn probe_workspaces(&self, wanted: Vec<Probe>) -> Vec<JoinHandle<()>> {
        let mut probes = self.inner.snapshots.probes.lock();
        if probes.closed {
            return Vec::new();
        }
        let mut started = Vec::new();
        for probe in wanted {
            let key = (probe.cwd.clone(), probe.provider.clone());
            if let Some((_, running)) = probes.running.get(&key) {
                if !probe.restart {
                    continue;
                }
                running.abort();
            }
            probes.last += 1;
            let run = probes.last;
            let limit = probes
                .limits
                .entry(probe.provider.clone())
                .or_insert_with(|| Arc::new(Semaphore::new(PROBES_PER_PROVIDER)))
                .clone();
            let service = self.clone();
            let task = tokio::spawn(async move {
                let Ok(_permit) = limit.acquire().await else {
                    return;
                };
                let entry = service.workspace_entry(&probe).await;
                service.keep_workspace_entry(&probe, run, entry).await;
            });
            probes.running.insert(key, (run, task.abort_handle()));
            started.push(task);
        }
        started
    }

    async fn workspace_entry(&self, probe: &Probe) -> Option<PluginEntry> {
        let fetched_at = iso8601_utc_now();
        let (registry, _) = super::super::all_providers(&self.inner).await.ok()?;
        if let Some(resolved) = registry.iter().find(|known| known.id == probe.provider) {
            let target = CatalogTarget::resolve(Some(&probe.cwd));
            let entry = target
                .entry_for(&self.inner, resolved, &fetched_at, false, probe.need)
                .await;
            return Some(PluginEntry {
                entry,
                shared: None,
            });
        }
        super::super::plugin_provider_entries(
            &self.inner,
            Some(&probe.cwd),
            &fetched_at,
            probe.need,
            |id| id == probe.provider,
        )
        .await
        .pop()
    }

    async fn keep_workspace_entry(&self, probe: &Probe, run: u64, listed: Option<PluginEntry>) {
        let manager = &self.inner.snapshots;
        let mut state = manager.state.lock().await;
        {
            let mut probes = manager.probes.lock();
            let key = (probe.cwd.clone(), probe.provider.clone());
            if probes.running.get(&key).is_none_or(|(id, _)| *id != run) {
                return;
            }
            probes.running.remove(&key);
        }
        let target = Some(probe.cwd.clone());
        let Some(listed) = listed.filter(|_| state.targets.contains(&target)) else {
            return;
        };
        let record = Record::listed(listed);
        let own = state.workspaces.entry(probe.cwd.clone()).or_default();
        if probe.background
            && let Some(old) = own.get_mut(&probe.provider)
            && old.outlives(&record)
        {
            old.checked = Instant::now();
            return;
        }
        own.insert(probe.provider.clone(), record.clone());
        let updates = if state.share(&record) {
            state.snapshots()
        } else {
            Vec::from_iter(SnapshotSet::from_state(&state, target))
        };
        drop(state);
        manager.publish(updates).await;
    }
}
