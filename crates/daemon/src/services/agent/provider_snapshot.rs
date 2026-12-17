//! Claude targets share one host-wide catalogue and a daemon-owned refresh worker.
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

const REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
pub(super) struct SnapshotManager {
    state: Mutex<State>,
    events: OnceLock<Arc<EventSources>>,
    refresh: Mutex<()>,
    wake: Arc<Notify>,
    worker: OnceLock<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct State {
    provider: Option<Result<ProviderOverride, String>>,
    targets: BTreeSet<Option<String>>,
    record: Option<Record>,
    started: Option<Instant>,
}

#[derive(Clone)]
struct Record {
    cwd: Option<String>,
    entry: ProviderSnapshotEntry,
    content_hash: String,
    checked: Instant,
}

fn hash(value: Value) -> String {
    base64_encode(&Sha256::digest(value.to_string().as_bytes()))
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

impl Record {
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
        let client_entry = || {
            let mut entry = self.entry.clone();
            if !caps.custom_mode_icons
                && let Some(modes) = &mut entry.modes
            {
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
        };
        if !caps.compact_provider_snapshots {
            payload.entries.push(client_entry());
            return (payload, false);
        }
        let references = caps.provider_snapshot_references;
        let freshness = self.entry.fetched_at.as_deref();
        let snapshot_hash = hash(serde_json::json!([
            "paseo.providers-snapshot/1",
            if references { "references" } else { "embedded" },
            if caps.custom_mode_icons {
                "icons"
            } else {
                "legacy-icons"
            },
            [[
                self.entry.provider,
                self.content_hash,
                if references { None } else { freshness }
            ]]
        ]));
        let matched = condition == Some(snapshot_hash.as_str());
        payload.snapshot_hash = Some(snapshot_hash);
        if references {
            payload.fetched_at =
                freshness.map(|at| BTreeMap::from([(self.entry.provider.clone(), at.to_owned())]));
        }
        if !(matched || push && references) {
            let mut entry = client_entry();
            if references {
                entry.fetched_at = None;
            }
            payload.compact_snapshot = Some(CompactProviderSnapshot::compact(&[entry]));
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

impl SnapshotManager {
    fn abort_refresh_worker(&self) {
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
}

impl Record {
    fn new(mut entry: ProviderSnapshotEntry) -> Self {
        let fetched = entry.fetched_at.take();
        let content_hash = hash(serde_json::json!(["paseo.provider-result/1", entry]));
        entry.fetched_at = fetched;
        Self {
            cwd: None,
            entry,
            content_hash,
            checked: Instant::now(),
        }
    }

    async fn publish(&self, manager: &SnapshotManager, targets: BTreeSet<Option<String>>) {
        if let Some(events) = manager.events.get() {
            let mut update = self.clone();
            for cwd in targets {
                update.cwd = cwd;
                update.announce(events).await;
            }
        }
    }
}

impl AgentService {
    pub(crate) fn bind_provider_events(&self, events: &Arc<EventSources>) {
        self.inner.snapshots.events.get_or_init(|| events.clone());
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
                    service.refresh(None, reason, interval).await;
                }
            })
            .abort_handle()
        });
    }

    async fn snapshot(&self, target: CatalogTarget) -> Record {
        let manager = &self.inner.snapshots;
        loop {
            let mut state = manager.state.lock().await;
            state.targets.insert(target.cwd.clone());
            if let Some(record) = &state.record
                && state.provider.as_ref() == Some(&claude_provider(&self.inner).await)
            {
                let mut record = record.clone();
                record.cwd = target.cwd;
                return record;
            }
            // Warm rechecks the cache under the refresh lock, so cold readers
            // share discovery even when they arrive during another probe.
            drop(state);
            self.refresh(None, Refresh::Warm, REFRESH_INTERVAL).await;
        }
    }

    async fn initial_record(&self, mut initial: Result<ProviderOverride, String>) -> Record {
        // Reuse the catalogue's metadata projection without launching Claude.
        let enabled = initial.as_ref().is_ok_and(|p| p.enabled != Some(false));
        if let Ok(config) = &mut initial {
            config.enabled = Some(false);
        }
        let mut entry = CatalogTarget::resolve(None)
            .entry(&self.inner, "", initial, false)
            .await;
        entry.fetched_at = None;
        if enabled {
            entry.enabled = Some(true);
            entry.status = ProviderStatus::Loading;
        }
        Record::new(entry)
    }

    async fn refresh(&self, requested: Option<CatalogTarget>, reason: Refresh, interval: Duration) {
        let manager = &self.inner.snapshots;
        let _probe = manager.refresh.lock().await;
        let mut state = manager.state.lock().await;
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
        let provider = claude_provider(&self.inner).await;
        if reason == Refresh::Background && provider.is_err() {
            return;
        }
        let changed = state.provider.as_ref().is_some_and(|old| old != &provider);
        if !changed {
            match reason {
                Refresh::Config => return,
                Refresh::Background
                    if provider.as_ref().is_ok_and(|p| p.enabled == Some(false)) =>
                {
                    return;
                }
                Refresh::Warm
                    if state
                        .record
                        .as_ref()
                        .is_some_and(|r| r.checked.elapsed() < Duration::from_secs(60)) =>
                {
                    return;
                }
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
        state.provider = Some(provider.clone());
        if changed {
            state.record = None;
        }
        if changed || matches!(reason, Refresh::Manual | Refresh::Background) {
            state.started = Some(Instant::now());
        }
        let invalidated = changed.then(|| state.targets.clone());
        drop(state);
        if let Some(targets) = invalidated {
            self.initial_record(provider.clone())
                .await
                .publish(manager, targets)
                .await;
        }
        if changed || reason != Refresh::Warm {
            self.invalidate_provider_caches().await;
        }
        let entry = CatalogTarget::resolve(None)
            .entry(&self.inner, &iso8601_utc_now(), provider.clone(), false)
            .await;
        let background = !changed && reason != Refresh::Manual;
        // Discovery failure still yields a ready manifest with gated models omitted.
        let incomplete = background
            && self
                .inner
                .claude_discovery
                .lock()
                .await
                .values()
                .any(|cell| cell.get().is_some_and(Result::is_err));
        // A config commit can arrive while the process is still probing.
        if provider != claude_provider(&self.inner).await {
            manager.wake.notify_one();
            return;
        }
        let record = Record::new(entry);
        let mut state = manager.state.lock().await;
        if background
            && let Some(old) = &mut state.record
            && (old.content_hash == record.content_hash
                || old.entry.status == ProviderStatus::Ready
                    && (record.entry.status != ProviderStatus::Ready || incomplete))
        {
            old.checked = Instant::now();
            return;
        }
        let initial = reason == Refresh::Warm && !changed && state.record.is_none();
        state.record = Some(record.clone());
        if initial {
            return;
        }
        let targets = state.targets.clone();
        drop(state);
        record.publish(manager, targets).await;
    }

    async fn invalidate_provider_caches(&self) {
        self.inner.claude_versions.lock().await.clear();
        self.inner.claude_discovery.lock().await.clear();
        self.inner.availability.invalidate().await;
    }

    pub(crate) async fn refresh_known_providers(&self) {
        Box::pin(self.refresh(None, Refresh::Manual, REFRESH_INTERVAL)).await;
    }

    pub(super) async fn refresh_providers_snapshot(
        &self,
        ctx: &SessionContext,
        request: RefreshProvidersSnapshotRequestPayload,
    ) {
        if request
            .providers
            .as_ref()
            .is_none_or(|ids| ids.is_empty() || ids.iter().any(|p| p == "claude"))
        {
            Box::pin(self.refresh(
                Some(CatalogTarget::resolve(request.cwd.as_deref())),
                Refresh::Manual,
                REFRESH_INTERVAL,
            ))
            .await;
        }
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
        let record = Box::pin(self.snapshot(CatalogTarget::resolve(request.cwd.as_deref()))).await;
        let (payload, matched) = record.project(ctx, false, request.if_none_match.as_deref());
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
        if record.checked.elapsed() >= Duration::from_secs(60) {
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
            .refresh(Some(target()), Refresh::Manual, REFRESH_INTERVAL)
            .await;
        assert_eq!(
            service.snapshot(target()).await.entry.status,
            ProviderStatus::Unavailable
        );
        std::fs::write(&command, "#!/bin/sh\necho '2.1.326 (Claude Code)'\n").unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
        service.start_refresh_worker(Duration::from_millis(25));
        let ready = bounded(async {
            loop {
                let record = service.snapshot(target()).await;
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
                let record = service.snapshot(target()).await;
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
}
