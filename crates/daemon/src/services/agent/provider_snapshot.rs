//! Claude snapshots are computed synchronously on first use. Each target retains its
//! published record, while executable probes and discovery are shared across targets.
use super::catalog::CatalogTarget;
use super::*;
use crate::services::{events::EventSources, upload::base64_encode};
use paseo_core::config::ProviderOverride;
use paseo_protocol::{
    CompactProviderSnapshot, GetProvidersSnapshotRequestPayload,
    GetProvidersSnapshotResponsePayload, ProviderSnapshotEntry, ProvidersSnapshotUpdatePayload,
    RefreshProvidersSnapshotRequestPayload, RefreshProvidersSnapshotResponsePayload,
    SessionEventSubscription,
};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct SnapshotManager {
    state: Mutex<State>,
    events: OnceLock<Arc<EventSources>>,
}

#[derive(Default)]
struct State {
    provider: Option<Result<ProviderOverride, String>>,
    targets: BTreeMap<Option<String>, Arc<Record>>,
}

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

impl AgentService {
    pub(crate) fn bind_provider_events(&self, events: &Arc<EventSources>) {
        self.inner.snapshots.events.get_or_init(|| events.clone());
    }

    async fn snapshot(&self, target: CatalogTarget, force: bool) -> Arc<Record> {
        let manager = &self.inner.snapshots;
        let mut state = manager.state.lock().await;
        let provider = claude_provider(&self.inner).await;
        let changed = state.provider.as_ref().is_some_and(|old| old != &provider);
        if force || changed {
            self.invalidate_provider_caches().await;
        } else if let Some(record) = state.targets.get(&target.cwd)
            && record.checked.elapsed() < Duration::from_secs(60)
        {
            // Retry failed discovery on its existing one-minute cadence.
            return record.clone();
        }
        let mut keys = BTreeSet::from([target.cwd.clone()]);
        if changed || force {
            keys.insert(None);
            keys.extend(state.targets.keys().cloned());
        }
        // All Claude targets share one discovery result and refresh timestamp.
        let mut catalogue = target
            .entry(&self.inner, &iso8601_utc_now(), provider.clone(), false)
            .await;
        let fetched = catalogue.fetched_at.take();
        let content_hash = hash(serde_json::json!(["paseo.provider-result/1", catalogue]));
        let mut updates = Vec::new();
        for cwd in keys {
            let mut entry = catalogue.clone();
            let previous = state.targets.get(&cwd);
            entry.fetched_at = match previous {
                Some(old) if !force && !changed && old.content_hash == content_hash => {
                    old.entry.fetched_at.clone()
                }
                _ => fetched.clone(),
            };
            let publish = previous.map_or(force || changed, |old| {
                old.content_hash != content_hash || old.entry.fetched_at != entry.fetched_at
            });
            let record = Arc::new(Record {
                cwd: cwd.clone(),
                entry,
                content_hash: content_hash.clone(),
                checked: Instant::now(),
            });
            if publish {
                updates.push(record.clone());
            }
            state.targets.insert(cwd, record);
        }
        state.provider = Some(provider);
        let record = state.targets[&target.cwd].clone();
        drop(state);
        if let Some(events) = manager.events.get() {
            for update in updates {
                update.announce(events).await;
            }
        }
        record
    }

    async fn invalidate_provider_caches(&self) {
        self.inner.claude_versions.lock().await.clear();
        self.inner.claude_discovery.lock().await.clear();
        self.inner.availability.invalidate().await;
    }

    pub(crate) async fn refresh_known_providers(&self) {
        // Installation-only clients have no published catalogue to refresh.
        let state = self.inner.snapshots.state.lock().await;
        if state.targets.is_empty() {
            self.invalidate_provider_caches().await;
            return;
        }
        drop(state);
        self.snapshot(CatalogTarget::resolve(None), true).await;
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
            self.snapshot(CatalogTarget::resolve(request.cwd.as_deref()), true)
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
        let record = self
            .snapshot(CatalogTarget::resolve(request.cwd.as_deref()), false)
            .await;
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
    }
}
