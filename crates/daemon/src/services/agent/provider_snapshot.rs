//! Host-wide provider catalogue snapshot and daemon-owned refresh worker.
use super::catalog::CatalogTarget;
use super::*;
use crate::services::{events::EventSources, upload::base64_encode};
use paseo_core::config::ProviderOverride;
use paseo_protocol::{
    CompactProviderSnapshot, GetProvidersSnapshotRequestPayload,
    GetProvidersSnapshotResponsePayload, ProviderSnapshotEntry, ProviderStatus,
    ProvidersSnapshotUpdatePayload, RefreshProvidersSnapshotRequestPayload,
    RefreshProvidersSnapshotResponsePayload, SessionEventSubscription,
};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

mod catalogs;
mod workspaces;

pub(super) use catalogs::{CatalogRequest, Catalogs, ListedCatalog, Need};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
pub(super) struct SnapshotManager {
    state: Mutex<State>,
    events: OnceLock<Arc<EventSources>>,
    refresh: Mutex<()>,
    probes: workspaces::WorkspaceProbes,
    catalogs: Catalogs,
    wake: Arc<Notify>,
    worker: OnceLock<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct State {
    overrides: Option<Result<BTreeMap<String, ProviderOverride>, String>>,
    order: Vec<String>,
    records: BTreeMap<String, Record>,
    targets: BTreeSet<Option<String>>,
    /// Providers that list other models or modes in each workspace, and whether they list them
    /// only on demand.
    by_workspace: BTreeMap<String, bool>,
    /// What those listed, by workspace and provider.
    workspaces: BTreeMap<String, BTreeMap<String, Record>>,
    /// The process of the plugin that contributes each provider.
    generations: BTreeMap<String, u64>,
    started: Option<Instant>,
}

/// What a plugin's provider lists. Workspaces with the same `shared` key have the same models.
pub(super) struct PluginEntry {
    pub(super) entry: ProviderSnapshotEntry,
    pub(super) shared: Option<String>,
}

#[derive(Clone)]
struct Record {
    entry: ProviderSnapshotEntry,
    shared: Option<String>,
    content_hash: String,
    checked: Instant,
}

#[derive(Clone)]
struct SnapshotSet {
    cwd: Option<String>,
    records: Vec<Record>,
    checked: Instant,
}

fn hash(value: Value) -> String {
    base64_encode(&Sha256::digest(value.to_string().as_bytes()))
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn client_entry_for(
    entry: &ProviderSnapshotEntry,
    custom_mode_icons: bool,
) -> ProviderSnapshotEntry {
    let mut entry = entry.clone();
    if !custom_mode_icons && let Some(modes) = &mut entry.modes {
        for mode in modes {
            if let Some(icon) = &mut mode.icon
                && !matches!(
                    icon.as_str(),
                    "" | "ShieldCheck" | "ShieldAlert" | "ShieldOff" | "ShieldQuestionMark"
                )
            {
                *icon = "ShieldCheck".into();
            }
        }
    }
    entry
}

impl SnapshotSet {
    fn from_state(state: &State, cwd: Option<String>) -> Option<Self> {
        if state.records.is_empty() {
            return None;
        }
        let mut records = Vec::with_capacity(state.records.len());
        let mut seen = BTreeSet::new();
        for id in &state.order {
            if seen.insert(id.as_str())
                && let Some(record) = state.record(id, cwd.as_deref())
            {
                records.push(record);
            }
        }
        for id in state.records.keys() {
            if seen.insert(id.as_str()) {
                records.extend(state.record(id, cwd.as_deref()));
            }
        }
        let checked = state
            .records
            .values()
            .map(|r| r.checked)
            .min()
            .unwrap_or_else(Instant::now);
        Some(Self {
            cwd,
            records,
            checked,
        })
    }

    fn project(
        &self,
        ctx: &SessionContext,
        push: bool,
        condition: Option<&str>,
    ) -> (ProvidersSnapshotUpdatePayload, bool) {
        let caps = ctx.delivery_capabilities();
        let mut payload = ProvidersSnapshotUpdatePayload {
            subscription_id: None,
            cwd: self.cwd.clone(),
            entries: vec![],
            compact_snapshot: None,
            snapshot_hash: None,
            fetched_at: None,
            generated_at: iso8601_utc_now(),
        };
        if !caps.compact_provider_snapshots {
            payload.entries = self
                .records
                .iter()
                .map(|r| client_entry_for(&r.entry, caps.custom_mode_icons))
                .collect();
            return (payload, false);
        }
        let references = caps.provider_snapshot_references;
        let hash_entries: Vec<Value> = self
            .records
            .iter()
            .map(|r| {
                let freshness = if references {
                    None
                } else {
                    r.entry.fetched_at.as_deref()
                };
                serde_json::json!([r.entry.provider, r.content_hash, freshness])
            })
            .collect();
        let snapshot_hash = hash(serde_json::json!([
            "paseo.providers-snapshot/1",
            if references { "references" } else { "embedded" },
            if caps.custom_mode_icons {
                "icons"
            } else {
                "legacy-icons"
            },
            hash_entries,
        ]));
        let matched = condition == Some(snapshot_hash.as_str());
        payload.snapshot_hash = Some(snapshot_hash);
        if references {
            let mut map = BTreeMap::new();
            for r in &self.records {
                if let Some(at) = &r.entry.fetched_at {
                    map.insert(r.entry.provider.clone(), at.clone());
                }
            }
            if !map.is_empty() {
                payload.fetched_at = Some(map);
            }
        }
        if !(matched || push && references) {
            let entries: Vec<ProviderSnapshotEntry> = self
                .records
                .iter()
                .map(|r| {
                    let mut entry = client_entry_for(&r.entry, caps.custom_mode_icons);
                    if references {
                        entry.fetched_at = None;
                    }
                    entry
                })
                .collect();
            payload.compact_snapshot = Some(CompactProviderSnapshot::compact(&entries));
        }
        (payload, matched)
    }

    async fn announce(&self, events: &EventSources) {
        for (ctx, tags) in events.recipients(SessionEventSubscription::ProvidersSnapshotUpdate) {
            let (payload, _) = self.project(&ctx, true, None);
            for subscription_id in tags {
                ctx.send_session(SessionOutboundMessage::ProvidersSnapshotUpdate {
                    payload: Box::new(ProvidersSnapshotUpdatePayload {
                        subscription_id,
                        ..payload.clone()
                    }),
                })
                .await;
            }
        }
    }
}

impl State {
    fn snapshots(&self) -> Vec<SnapshotSet> {
        self.targets
            .iter()
            .filter_map(|cwd| SnapshotSet::from_state(self, cwd.clone()))
            .collect()
    }
}

impl SnapshotManager {
    pub(super) fn catalogs(&self) -> &Catalogs {
        &self.catalogs
    }

    async fn publish(&self, updates: Vec<SnapshotSet>) {
        if let Some(events) = self.events.get() {
            for update in updates {
                update.announce(events).await;
            }
        }
    }

    fn abort_refresh_worker(&self) {
        self.probes.close();
        if let Some(worker) = self.worker.get() {
            worker.abort();
        }
    }

    pub(super) async fn stop_refresh_worker(&self) {
        self.abort_refresh_worker();
        // abort() schedules cancellation. Let the timer task finish dropping.
        if let Some(worker) = self.worker.get() {
            while !worker.is_finished() {
                tokio::task::yield_now().await;
            }
        }
    }
}

impl Drop for SnapshotManager {
    fn drop(&mut self) {
        self.abort_refresh_worker();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Refresh {
    Warm,
    Config,
    Background,
    Manual,
    /// Another account can list other models. Nobody asked, so no plugin has to renew its login.
    Account,
}

impl Record {
    /// Whether a background refresh leaves this record: nothing changed, or only `next` failed.
    fn outlives(&self, next: &Record) -> bool {
        self.content_hash == next.content_hash
            || (self.entry.status == ProviderStatus::Ready
                && next.entry.status != ProviderStatus::Ready)
    }

    fn new(mut entry: ProviderSnapshotEntry) -> Self {
        let fetched = entry.fetched_at.take();
        let content_hash = hash(serde_json::json!(["paseo.provider-result/1", entry]));
        entry.fetched_at = fetched;
        Self {
            entry,
            shared: None,
            content_hash,
            checked: Instant::now(),
        }
    }

    fn listed(listed: PluginEntry) -> Self {
        Self {
            shared: listed.shared,
            ..Self::new(listed.entry)
        }
    }
}

fn initial_record_for(resolved: &ResolvedProviderConfig) -> Record {
    let default_mode_id = match &resolved.default_mode_id {
        Some(id) => OptionalNullable::Value(id.clone()),
        None => OptionalNullable::Null,
    };
    let shown_models = if resolved.shown_models.is_empty() {
        None
    } else {
        let mut seen = BTreeSet::new();
        let unique: Vec<_> = resolved
            .shown_models
            .iter()
            .filter(|id| seen.insert(*id))
            .cloned()
            .collect();
        (!unique.is_empty()).then_some(unique)
    };
    Record::new(ProviderSnapshotEntry {
        provider: resolved.id.clone(),
        status: if resolved.enabled {
            ProviderStatus::Loading
        } else {
            ProviderStatus::Unavailable
        },
        enabled: Some(resolved.enabled),
        source: Some(resolved.source.to_owned()),
        error: None,
        models: None,
        modes: (!resolved.default_modes.is_empty()).then(|| resolved.default_modes.clone()),
        fetched_at: None,
        label: Some(resolved.label.clone()),
        description: Some(resolved.description.clone()),
        icon_svg: None,
        docs_url: resolved.docs_url.clone(),
        default_mode_id,
        launch_wrap: resolved.launch_wrap.then_some(true),
        shown_models,
        authentication: None,
        instance_settings: None,
    })
}

impl AgentService {
    pub(crate) fn bind_provider_events(&self, events: &Arc<EventSources>) {
        self.inner.snapshots.events.get_or_init(|| events.clone());
        self.watch_instances();
        self.start_refresh_worker(REFRESH_INTERVAL);
    }

    fn start_refresh_worker(&self, interval: Duration) {
        // Serialize worker registration with finish_creations closing the service.
        let creations = self
            .inner
            .creations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if creations.closed {
            return;
        }
        let manager = &self.inner.snapshots;
        manager.worker.get_or_init(|| {
            let inner = Arc::downgrade(&self.inner);
            let wake = manager.wake.clone();
            let changes = self
                .inner
                .daemon_config
                .as_ref()
                .map(|config| config.provider_changes.clone())
                .unwrap_or_default();
            tokio::spawn(async move {
                let mut timer =
                    tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
                timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    let reason = tokio::select! {
                        _ = timer.tick() => Refresh::Background,
                        _ = changes.notified() => Refresh::Config,
                        _ = wake.notified() => Refresh::Warm,
                    };
                    let Some(inner) = inner.upgrade() else { break };
                    // Keep the probe in the worker so stopping it cancels discovery too.
                    let service = AgentService { inner };
                    service.refresh(None, None, reason, interval).await;
                }
            })
            .abort_handle()
        });
    }

    async fn snapshot(&self, target: CatalogTarget) -> SnapshotSet {
        let manager = &self.inner.snapshots;
        loop {
            let overrides = read_provider_overrides(&self.inner.paseo_home);
            let mut state = manager.state.lock().await;
            state.targets.insert(target.cwd.clone());
            if state.overrides.as_ref() == Some(&overrides)
                && let Some(set) = SnapshotSet::from_state(&state, target.cwd.clone())
            {
                let unread = target.cwd.as_deref().map(|cwd| state.unread(cwd));
                self.probe_workspaces(unread.unwrap_or_default());
                return set;
            }
            drop(state);
            self.refresh(None, None, Refresh::Warm, REFRESH_INTERVAL)
                .await;
        }
    }

    async fn refresh(
        &self,
        requested: Option<CatalogTarget>,
        filter: Option<Vec<String>>,
        reason: Refresh,
        interval: Duration,
    ) {
        let manager = &self.inner.snapshots;
        let refreshing = manager.refresh.lock().await;
        let started = Instant::now();
        let linked: BTreeSet<String> = match (reason, &filter) {
            (Refresh::Account, Some(ids)) => ids.iter().cloned().collect(),
            _ => BTreeSet::new(),
        };
        let catalogs = &manager.catalogs;
        catalogs.forget(&self.inner.paseo_home, &linked).await;
        let mut state = manager.state.lock().await;
        let workspace = requested.as_ref().and_then(|target| target.cwd.clone());
        if let Some(target) = requested {
            state.targets.insert(target.cwd);
        }
        if state.targets.is_empty() {
            if reason == Refresh::Manual {
                drop(state);
                self.invalidate_provider_caches().await;
            }
            return;
        }
        let overrides = read_provider_overrides(&self.inner.paseo_home);
        if reason == Refresh::Background && overrides.is_err() {
            return;
        }
        let changed = state
            .overrides
            .as_ref()
            .is_some_and(|old| old != &overrides);
        let all_warm = !state.records.is_empty()
            && state
                .records
                .values()
                .all(|r| r.checked.elapsed() < Duration::from_secs(60));
        if !changed {
            match reason {
                Refresh::Config => return,
                Refresh::Warm if all_warm => return,
                Refresh::Background
                    if state.started.is_some_and(|at| {
                        at.elapsed() < interval.saturating_sub(Duration::from_secs(1))
                    }) =>
                {
                    return;
                }
                _ => {}
            }
        }
        let old_overrides = state.overrides.clone();
        state.overrides = Some(overrides.clone());
        if changed || matches!(reason, Refresh::Manual | Refresh::Background) {
            state.started = Some(Instant::now());
        }

        let (registry, plugins) = match super::all_providers(&self.inner).await {
            Ok(providers) => providers,
            Err(error) => {
                let record = Record::new(ProviderSnapshotEntry {
                    provider: "claude".to_owned(),
                    status: ProviderStatus::Error,
                    enabled: Some(true),
                    source: Some("builtin".to_owned()),
                    error: Some(error),
                    models: None,
                    modes: None,
                    fetched_at: Some(iso8601_utc_now()),
                    label: Some("Claude".to_owned()),
                    description: None,
                    icon_svg: None,
                    docs_url: None,
                    default_mode_id: OptionalNullable::Null,
                    launch_wrap: None,
                    shown_models: None,
                    authentication: None,
                    instance_settings: None,
                });
                state.order = vec!["claude".to_owned()];
                state.records.clear();
                state.by_workspace.clear();
                state.workspaces.clear();
                state.records.insert("claude".to_owned(), record);
                let updates = state.snapshots();
                drop(state);
                manager.publish(updates).await;
                return;
            }
        };

        let mut new_order: Vec<String> = registry.iter().map(|r| r.id.clone()).collect();
        new_order.extend(plugins.iter().map(|plugin| plugin.config.id.clone()));
        let active_ids: BTreeSet<String> = new_order.iter().cloned().collect();
        let old_map = old_overrides.and_then(Result::ok).unwrap_or_default();
        let new_map = overrides.clone().unwrap_or_default();

        // Remove deleted providers from the cached records.
        let removed: BTreeSet<String> = state
            .records
            .keys()
            .filter(|id| !active_ids.contains(*id))
            .cloned()
            .collect();
        state.records.retain(|id, _| active_ids.contains(id));
        state.by_workspace = registry
            .iter()
            .filter(|resolved| paseo_agent::providers::lists_models_by_workspace(resolved.kind))
            .map(|resolved| (resolved.id.clone(), false))
            .chain(plugins.iter().map(|plugin| {
                let refresh = plugin.metadata.catalog_refresh.as_deref();
                (plugin.config.id.clone(), refresh == Some("on_demand"))
            }))
            .collect();
        let mut changed_ids = linked;
        if changed {
            changed_ids.extend(
                new_order
                    .iter()
                    .filter(|id| old_map.get(*id) != new_map.get(*id))
                    .cloned(),
            );
        }
        // Another version of a plugin can list other models.
        let generations: BTreeMap<String, u64> = plugins
            .iter()
            .map(|plugin| (plugin.config.id.clone(), plugin.generation))
            .collect();
        for (id, generation) in &generations {
            let before = state.generations.get(id);
            if before.is_some_and(|before| before != generation) {
                changed_ids.insert(id.clone());
            }
        }
        state.generations = generations;
        for own in state.workspaces.values_mut() {
            own.retain(|id, _| active_ids.contains(id) && !changed_ids.contains(id));
        }
        state.order = new_order;

        // Determine which providers to probe.
        let filter_set: Option<BTreeSet<String>> = filter
            .filter(|ids| !ids.is_empty())
            .map(|ids| ids.into_iter().collect());
        let to_probe: Vec<ResolvedProviderConfig> = registry
            .iter()
            .filter(|resolved| {
                if let Some(ids) = &filter_set {
                    return ids.contains(&resolved.id);
                }
                reason != Refresh::Background || resolved.enabled
            })
            .cloned()
            .collect();

        // Publish immediate loading placeholders for newly added/changed providers.
        let mut invalidated = false;
        if changed {
            for resolved in &registry {
                let provider_changed = old_map.get(&resolved.id) != new_map.get(&resolved.id)
                    || !state.records.contains_key(&resolved.id);
                if provider_changed {
                    state
                        .records
                        .insert(resolved.id.clone(), initial_record_for(resolved));
                    invalidated = true;
                }
            }
        }
        let initial_publish = if invalidated {
            state.snapshots()
        } else {
            Vec::new()
        };
        // Upstream keeps an on-demand catalog, which can start an agent process, until someone
        // asks for a refresh.
        let mut kept = BTreeSet::new();
        if !changed && matches!(reason, Refresh::Background | Refresh::Warm) {
            let on_demand = registry
                .iter()
                .filter(|known| paseo_agent::providers::lists_models_on_demand(known.kind))
                .map(|known| &known.id)
                .chain(
                    plugins
                        .iter()
                        .filter(|plugin| {
                            plugin.metadata.catalog_refresh.as_deref() == Some("on_demand")
                        })
                        .map(|plugin| &plugin.config.id),
                );
            for id in on_demand {
                if !changed_ids.contains(id)
                    && let Some(record) = state.records.get_mut(id)
                    && record.entry.status == ProviderStatus::Ready
                {
                    record.checked = Instant::now();
                    kept.insert(id.clone());
                }
            }
        }
        // Reading a missing directory can only run into a timeout.
        let everywhere = reason == Refresh::Manual && workspace.is_none();
        let known = (everywhere || reason == Refresh::Background).then(|| state.targets.clone());
        drop(state);

        manager.publish(initial_publish).await;
        manager
            .catalogs
            .forget(&self.inner.paseo_home, &removed)
            .await;
        let missing = State::missing_workspaces(&known.unwrap_or_default()).await;
        if changed || !matches!(reason, Refresh::Warm | Refresh::Account) {
            self.invalidate_provider_caches().await;
        }

        let fetched_at = iso8601_utc_now();
        let target = CatalogTarget::resolve(None);
        let inner = &self.inner;
        let need = Need::refresh(started, reason == Refresh::Manual);
        let probed = to_probe
            .iter()
            .filter(|resolved| !kept.contains(&resolved.id))
            .map(|resolved| target.entry_for(inner, resolved, &fetched_at, false, need));
        let probed = futures_util::future::join_all(probed).await;
        let mut probed: Vec<Record> = probed.into_iter().map(Record::new).collect();
        let wanted = |provider: &str| {
            !kept.contains(provider) && filter_set.as_ref().is_none_or(|ids| ids.contains(provider))
        };
        let listed = super::plugin_provider_entries(inner, None, &fetched_at, need, wanted).await;
        probed.extend(listed.into_iter().map(Record::listed));

        let background = !changed && !matches!(reason, Refresh::Manual | Refresh::Account);
        let claude_incomplete = background
            && self
                .inner
                .claude_discovery
                .lock()
                .await
                .values()
                .any(|cell| cell.get().is_some_and(Result::is_err));

        // A config commit can arrive while probing.
        if overrides != read_provider_overrides(&self.inner.paseo_home) {
            manager.wake.notify_one();
            return;
        }

        let mut state = manager.state.lock().await;
        for cwd in missing {
            state.forget_workspace(&cwd);
        }
        let had_records = !state.records.is_empty();
        let mut any_changed = invalidated;
        for record in probed {
            let id = record.entry.provider.clone();
            let incomplete = id == "claude" && claude_incomplete;
            if background
                && let Some(old) = state.records.get_mut(&id)
                && (old.outlives(&record)
                    || (old.entry.status == ProviderStatus::Ready && incomplete))
            {
                old.checked = Instant::now();
                continue;
            }
            any_changed = true;
            state.records.insert(id, record.clone());
            state.share(&record);
        }

        let wanted = |provider: &str| filter_set.as_ref().is_none_or(|ids| ids.contains(provider));
        let probes = self.probe_workspaces(state.refreshed_workspaces(
            reason,
            started,
            workspace.as_deref(),
            &changed_ids,
            wanted,
        ));
        let initial = reason == Refresh::Warm && !changed && !had_records;
        let updates = if any_changed && !initial {
            state.snapshots()
        } else {
            Vec::new()
        };
        drop(state);
        drop(refreshing);
        manager.publish(updates).await;
        // The answer to a manual refresh of a workspace tells that its models are there.
        if reason == Refresh::Manual && workspace.is_some() {
            futures_util::future::join_all(probes).await;
        }
    }

    async fn invalidate_provider_caches(&self) {
        self.inner.claude_versions.lock().await.clear();
        self.inner.claude_discovery.lock().await.clear();
        self.inner.availability.invalidate().await;
    }

    pub(crate) async fn refresh_known_providers(&self) {
        Box::pin(self.refresh(None, None, Refresh::Manual, REFRESH_INTERVAL)).await;
    }

    /// Reads again what the providers list that sign in with this source, and returns them (upstream
    /// `invalidateAuthenticationSource`).
    pub(crate) async fn authentication_changed(&self, source_id: &str) -> Vec<String> {
        let plugins = super::plugin_providers(&self.inner)
            .await
            .unwrap_or_default();
        let linked: Vec<_> = plugins
            .into_iter()
            .filter(|plugin| {
                let link = plugin.metadata.authentication.as_ref();
                link.is_some_and(|link| link.source_id == source_id)
            })
            .map(|plugin| plugin.config.id)
            .collect();
        if !linked.is_empty() {
            self.refresh_accounts(linked.clone());
        }
        linked
    }

    /// Reads again what providers list that have another account or secret now. They can take
    /// their time, and nothing has to wait for it.
    pub(super) fn refresh_accounts(&self, providers: Vec<String>) {
        let service = self.clone();
        tokio::spawn(async move {
            service
                .refresh(None, Some(providers), Refresh::Account, REFRESH_INTERVAL)
                .await;
        });
    }

    pub(super) async fn refresh_providers_snapshot(
        &self,
        ctx: &SessionContext,
        request: RefreshProvidersSnapshotRequestPayload,
    ) {
        Box::pin(self.refresh(
            Some(CatalogTarget::resolve(request.cwd.as_deref())),
            request.providers,
            Refresh::Manual,
            REFRESH_INTERVAL,
        ))
        .await;
        ctx.send_session(SessionOutboundMessage::RefreshProvidersSnapshotResponse {
            payload: Box::new(RefreshProvidersSnapshotResponsePayload {
                request_id: request.request_id,
                acknowledged: true,
            }),
        })
        .await;
    }

    pub(super) async fn handle_providers_snapshot(
        &self,
        ctx: &SessionContext,
        request: GetProvidersSnapshotRequestPayload,
    ) {
        let snapshot =
            Box::pin(self.snapshot(CatalogTarget::resolve(request.cwd.as_deref()))).await;
        let (payload, matched) = snapshot.project(ctx, false, request.if_none_match.as_deref());
        ctx.send_session(SessionOutboundMessage::GetProvidersSnapshotResponse {
            payload: Box::new(GetProvidersSnapshotResponsePayload {
                cwd: payload.cwd,
                entries: payload.entries,
                compact_snapshot: payload.compact_snapshot,
                snapshot_hash: payload.snapshot_hash,
                fetched_at: payload.fetched_at,
                not_modified: matched.then_some(true),
                generated_at: payload.generated_at,
                request_id: request.request_id,
            }),
        })
        .await;
        if snapshot.checked.elapsed() >= Duration::from_secs(60) {
            self.inner.snapshots.wake.notify_one();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::{bounded, test_inner};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn teardown_stops_sleeping_refresh_worker_with_service_retained() {
        let home = tempfile::tempdir().unwrap();
        let service = AgentService {
            inner: test_inner(home.path(), default_agent_resumer()),
        };
        service.start_refresh_worker(REFRESH_INTERVAL);
        tokio::task::yield_now().await;
        let worker = service.inner.snapshots.worker.get().unwrap();
        assert!(!worker.is_finished());
        tokio::time::timeout(
            Duration::from_secs(2),
            service.finish_creations(Duration::from_secs(10)),
        )
        .await
        .expect("refresh worker should not consume the creation grace period");
        assert!(worker.is_finished());
    }

    #[tokio::test]
    async fn teardown_cancels_in_flight_refresh() {
        let home = tempfile::tempdir().unwrap();
        let service = AgentService {
            inner: test_inner(home.path(), default_agent_resumer()),
        };
        let manager = &service.inner.snapshots;
        // Block refresh after it acquires the probe lock, without launching Claude.
        let _state = manager.state.lock().await;
        service.start_refresh_worker(REFRESH_INTERVAL);
        manager.wake.notify_one();
        bounded(async {
            while manager.refresh.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await;

        tokio::time::timeout(
            Duration::from_secs(2),
            service.finish_creations(Duration::from_secs(10)),
        )
        .await
        .expect("an active refresh should not consume the creation grace period");
        assert!(manager.refresh.try_lock().is_ok());
    }

    #[tokio::test]
    async fn periodic_refresh_discovers_installation_and_keeps_ready_on_failure() {
        let home = tempfile::tempdir().unwrap();
        let command = home.path().join("probe");
        let config = serde_json::json!({"agents":{"providers":{"claude":{
            "command":[command], "models":[{"id":"local","label":"Local"}],
            "env":{"CLAUDE_CONFIG_DIR":home.path()}
        }}}});
        std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let service = AgentService {
            inner: test_inner(home.path(), default_agent_resumer()),
        };
        let target = || CatalogTarget::resolve(Some("/workspace"));
        service
            .refresh(Some(target()), None, Refresh::Manual, REFRESH_INTERVAL)
            .await;
        let claude = |snap: &SnapshotSet| {
            snap.records
                .iter()
                .find(|r| r.entry.provider == "claude")
                .cloned()
                .expect("claude record in snapshot")
        };
        assert_eq!(
            claude(&service.snapshot(target()).await).entry.status,
            ProviderStatus::Unavailable
        );
        std::fs::write(&command, "#!/bin/sh\necho '2.1.326 (Claude Code)'\n").unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
        service.start_refresh_worker(Duration::from_millis(25));
        let ready = bounded(async {
            loop {
                let record = claude(&service.snapshot(target()).await);
                if record.entry.status == ProviderStatus::Ready {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        std::fs::remove_file(command).unwrap();
        let removed = Instant::now();
        bounded(async {
            loop {
                let record = claude(&service.snapshot(target()).await);
                if record.checked > removed {
                    assert_eq!(record.entry, ready.entry);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        service.finish_creations(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn snapshot_lists_default_providers_and_tracks_custom_add_remove() {
        let home = tempfile::tempdir().unwrap();
        let service = AgentService {
            inner: test_inner(home.path(), default_agent_resumer()),
        };
        let target = || CatalogTarget::resolve(Some("/workspace"));
        service
            .refresh(Some(target()), None, Refresh::Manual, REFRESH_INTERVAL)
            .await;
        let ids: Vec<String> = service
            .snapshot(target())
            .await
            .records
            .iter()
            .map(|r| r.entry.provider.clone())
            .collect();
        for expected in [
            "claude",
            "codex",
            "copilot",
            "opencode",
            "pi",
            "omp",
            "antigravity",
            "muse",
        ] {
            assert!(
                ids.iter().any(|id| id == expected),
                "missing default provider {expected} in {ids:?}"
            );
        }
        let omp = service
            .snapshot(target())
            .await
            .records
            .into_iter()
            .find(|r| r.entry.provider == "omp")
            .unwrap();
        assert_eq!(omp.entry.enabled, Some(false));

        let add_cfg = serde_json::json!({
            "agents": {
                "providers": {
                    "my-acp": {
                        "extends": "acp",
                        "label": "My ACP",
                        "command": ["/nonexistent/my-acp"]
                    }
                }
            }
        });
        std::fs::write(home.path().join("config.json"), add_cfg.to_string()).unwrap();
        service
            .refresh(Some(target()), None, Refresh::Manual, REFRESH_INTERVAL)
            .await;
        assert!(
            service
                .snapshot(target())
                .await
                .records
                .iter()
                .any(|r| r.entry.provider == "my-acp")
        );

        std::fs::write(
            home.path().join("config.json"),
            r#"{"agents":{"providers":{}}}"#,
        )
        .unwrap();
        service
            .refresh(Some(target()), None, Refresh::Manual, REFRESH_INTERVAL)
            .await;
        assert!(
            !service
                .snapshot(target())
                .await
                .records
                .iter()
                .any(|r| r.entry.provider == "my-acp")
        );
        service.finish_creations(Duration::from_secs(1)).await;
    }
}
