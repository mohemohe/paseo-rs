//! Release idle Claude processes without closing their durable agents.
use super::*;
use crate::router::unix_time_ms;
use crate::services::workspace::iso8601_to_unix_ms;
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior};

const IDLE_MS: i64 = 60 * 60 * 1000;
const INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Worker {
    stop: watch::Sender<bool>,
    task: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Worker {
    pub(super) fn start(&self, inner: Weak<AgentServiceInner>, enabled: watch::Receiver<bool>) {
        self.start_with_clock(inner, enabled, INTERVAL, unix_time_ms);
    }

    fn start_with_clock(
        &self,
        inner: Weak<AgentServiceInner>,
        enabled: watch::Receiver<bool>,
        interval: Duration,
        now: fn() -> i64,
    ) {
        let sweep = Sweep {
            enabled,
            stop: self.stop.subscribe(),
        };
        *self.task.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(tokio::spawn(sweep.run(inner, interval, now)));
    }

    pub(super) async fn stop(&self) {
        self.stop.send_replace(true);
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

/// Each clone captures the config watch version. Even a quick off/on invalidates
/// a pending close. A close already committed runs through actor teardown.
#[derive(Clone)]
struct Sweep {
    enabled: watch::Receiver<bool>,
    stop: watch::Receiver<bool>,
}

impl Sweep {
    fn current(&self) -> bool {
        let enabled = self.enabled.borrow();
        *enabled && !enabled.has_changed() && !*self.stop.borrow()
    }

    async fn run(mut self, inner: Weak<AgentServiceInner>, interval: Duration, now: fn() -> i64) {
        let mut timer = tokio::time::interval_at(Instant::now() + interval, interval);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut protection = HashMap::new();
        loop {
            tokio::select! {
                _ = self.stop.changed() => break,
                _ = timer.tick() => {}
            }
            let Some(inner) = inner.upgrade() else { break };
            self.enabled.borrow_and_update();
            // The single timer task also owns the sweep, so ticks never overlap.
            if let Err(error) = self.collect(&inner, now(), &mut protection).await {
                tracing::warn!(%error, "Idle runtime sweep failed");
            }
        }
    }

    async fn collect(
        &self,
        inner: &Arc<AgentServiceInner>,
        now: i64,
        protection: &mut Protection,
    ) -> Result<(), String> {
        if !self.current() || inner.sessions.lock().await.is_empty() {
            return Ok(());
        }
        let runtimes = snapshot(inner, None, std::convert::identity).await?;
        protection.retain(|key, _| runtimes.values().any(|runtime| runtime.identity == *key));
        for (id, runtime) in &runtimes {
            if !self.current() {
                break;
            }
            if runtime.session_id.is_none() {
                continue;
            }
            let family = family_of(&runtimes, id);
            if !family.values().all(|member| member.eligible) {
                protection.insert(runtime.identity, None);
                continue;
            }
            // A veto protects the runtime until one full idle period after the
            // first sweep that finds the entire family eligible again.
            let since = protection
                .get_mut(&runtime.identity)
                .map(|at| *at.get_or_insert(now))
                .unwrap_or_default();
            let last = runtime
                .updated_at
                .max(runtime.identity.opened_at)
                .max(since);
            if now.saturating_sub(last) < IDLE_MS {
                continue;
            }

            let lifecycle = agent_lifecycle_lock(inner.clone(), id).await;
            let closed = if let Ok(_guard) = lifecycle.try_lock() {
                self.close(inner, id, runtime.identity, family).await
            } else {
                false
            };
            release_agent_lifecycle_lock(inner.clone(), id, &lifecycle).await;
            if closed {
                tracing::info!(agent_id = %id, "Collected idle agent runtime");
                protection.remove(&runtime.identity);
            } else if self.current() {
                protection.insert(runtime.identity, None);
            }
        }
        Ok(())
    }

    async fn close(
        &self,
        inner: &AgentServiceInner,
        id: &str,
        identity: Identity,
        family: Family,
    ) -> bool {
        let (accepted, mut reply) = oneshot::channel();
        let torn_down = {
            let sessions = inner.sessions.lock().await;
            let Some(handle) = sessions.get(id) else {
                return false;
            };
            if handle.generation != identity.generation || !self.current() {
                return false;
            }
            let request = Request {
                sweep: self.clone(),
                family,
                accepted,
            };
            if handle
                .commands
                .try_send(SessionCommand::Retire(Some(Box::new(request))))
                .is_err()
            {
                return false;
            }
            handle.torn_down.clone()
        };
        // Cancel even when the actor has not picked up its command. If it
        // already committed, retain the lifecycle lock until teardown ends.
        let mut sweep = self.clone();
        let canceled = tokio::select! {
            result = &mut reply => {
                if result.is_err() { return false; }
                false
            }
            _ = sweep.enabled.changed() => true,
            _ = sweep.stop.changed() => true,
            _ = tokio::time::sleep(Duration::from_secs(10)) => true,
        };
        if canceled {
            reply.close();
            if reply.try_recv().is_err() {
                return false;
            }
        }
        wait_for_session_teardown(inner, id, identity.generation, torn_down).await;
        true
    }
}

// Refresh may replace the provider while keeping the actor generation.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Identity {
    generation: u64,
    opened_at: i64,
}

type Protection = HashMap<Identity, Option<i64>>;

#[derive(Clone, PartialEq, Eq)]
struct Candidate {
    identity: Identity,
    parent: Option<String>,
    session_id: Option<String>,
    updated_at: i64,
    eligible: bool,
}

type Family = BTreeMap<String, Candidate>;

fn family_of(runtimes: &Family, root: &str) -> Family {
    let mut family = Family::new();
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if family.contains_key(id) {
            continue;
        }
        if let Some(runtime) = runtimes.get(id) {
            family.insert(id.to_owned(), runtime.clone());
            for (child, candidate) in runtimes {
                if candidate.parent.as_deref() == Some(id) {
                    pending.push(child);
                }
            }
        }
    }
    family
}

pub(super) struct Request {
    sweep: Sweep,
    family: Family,
    accepted: oneshot::Sender<()>,
}

impl Request {
    /// Called by the actor between commands. The session map owns the only
    /// permanent sender. Under its lock, an extra sender means an admission has
    /// already started, and a buffered command must also win over collection.
    /// Closing the receiver here makes later lookups wait for teardown and resume.
    pub(super) async fn try_close(
        self,
        inner: &AgentServiceInner,
        id: &str,
        commands: &mut mpsc::Receiver<SessionCommand>,
        can_stop: impl FnOnce() -> bool,
    ) -> bool {
        if !self.sweep.current() {
            return false;
        }
        snapshot(inner, Some(id), |runtimes| {
            if family_of(&runtimes, id) != self.family || !can_stop() {
                return false;
            }
            let enabled = self.sweep.enabled.borrow();
            let stopped = self.sweep.stop.borrow();
            if !*enabled || enabled.has_changed() || *stopped || self.accepted.send(()).is_err() {
                return false;
            }
            commands.close();
            true
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, agent_id = %id, "Idle runtime revalidation failed");
            false
        })
    }
}

/// Closing the runtime is not new activity. Keep the timestamps and the
/// persistence handle that the next incidental load will resume.
pub(super) async fn publish_closed(inner: Arc<AgentServiceInner>, id: &str) {
    if let Some((record, ())) = update_activity(&inner, id, |record| {
        record.last_status = paseo_core::agent_storage::AgentStatus::Closed;
    })
    .await
    {
        broadcast_agent_status(inner, id, record).await;
    } else {
        tracing::warn!(agent_id = %id, "Failed to persist idle runtime closure");
    }
}

/// Read storage off the async executor. Only the final in-memory checks and
/// admission decision run under the service locks, never provider shutdown.
async fn snapshot<T>(
    inner: &AgentServiceInner,
    closing: Option<&str>,
    decide: impl FnOnce(Family) -> T,
) -> Result<T, String> {
    let ids: Vec<_> = inner.sessions.lock().await.keys().cloned().collect();
    let storage = inner.storage.clone();
    let records = with_agent_database(inner.paseo_home.clone(), move |db| {
        let queue = create_sqlite_agent_message_queue_store(db);
        let mut records = HashMap::new();
        for id in ids {
            let record = storage.get(&id).map_err(io_error_message)?;
            let queued = !queue
                .list_by_recipient(&id)
                .map_err(|e| e.to_string())?
                .is_empty();
            records.insert(id, (record, queued));
        }
        Ok(records)
    })
    .await?;
    let children = inner.state.lock().await.children.clone();
    let children = children.lock().await;
    let sessions = inner.sessions.lock().await;
    let state = inner.state.lock().await;
    let claims = inner
        .claimed_queues
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut runtimes = Family::new();
    for (id, handle) in sessions.iter() {
        let Some((record, queued)) = records.get(id) else {
            return Err("New runtime registered during snapshot".into());
        };
        let (Some(record), Some(live)) = (record, state.live.get(id)) else {
            continue;
        };
        let root = closing == Some(id);
        // The lock map holds one reference, plus this sweep's own lifecycle
        // guard for the root. Other owners include mutations waiting to enter.
        let lifecycle_busy = state
            .message_receipt_locks
            .get(&agent_lifecycle_key(id))
            .is_some_and(|lock| Arc::strong_count(lock) > if root { 2 } else { 1 });
        let eligible = record.provider == "claude"
            && record.last_status == paseo_core::agent_storage::AgentStatus::Idle
            && record.archived_at.as_option().is_none()
            && record.internal != Some(true)
            && !live.internal
            && live.session_generation == handle.generation
            && live.active_turn.is_none()
            && live.pending_turn_ids.is_empty()
            && live.pending_permissions.is_empty()
            && live.queued_successor_turns.is_empty()
            && !live.restart_needed
            && live.background.summary().is_none_or(|work| work.count == 0)
            && !children.has_running(id)
            && !state.restarting.contains(id)
            && !state.pending_loads.contains_key(id)
            && !state
                .direct_message_claims
                .values()
                .any(|claim| claim.agent_id == *id)
            && !claims.contains_key(id)
            && !queued
            && !lifecycle_busy
            && (root || handle.idle.load(Ordering::Acquire))
            && !handle.commands.is_closed()
            && handle.commands.strong_count() == 1
            && handle.commands.capacity() == handle.commands.max_capacity();
        runtimes.insert(
            id.clone(),
            Candidate {
                identity: Identity {
                    generation: handle.generation,
                    opened_at: live.runtime_opened_at,
                },
                parent: workspace_actions::parent_id(record).map(str::to_owned),
                session_id: stored_resume_session_id(record),
                updated_at: iso8601_to_unix_ms(&record.updated_at).unwrap_or(i64::MAX),
                eligible,
            },
        );
    }
    Ok(decide(runtimes))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        FakeSession, LIFECYCLE_AGENT as ID, bounded, enqueue_test_message, register_fake_session,
        test_inner,
    };
    use super::*;
    use crate::router::iso8601_utc_from_unix_ms;

    const OPENED: i64 = 1_800_000_000_000;
    const DUE: i64 = OPENED + IDLE_MS;

    async fn register(inner: &AgentServiceInner, id: &str, parent: Option<&str>) -> FakeSession {
        let mut record = StoredAgentRecord::minimal(
            id,
            "claude",
            "/tmp",
            iso8601_utc_from_unix_ms(OPENED - 1000),
        );
        record.last_status = paseo_core::agent_storage::AgentStatus::Idle;
        if let Some(parent) = parent {
            record
                .labels
                .insert("paseo.parent-agent-id".into(), parent.into());
        } else {
            record.persistence =
                StoredOptionalNullable::Value(StoredHandle::new("claude", "same-session"));
        }
        inner.storage.upsert(record).unwrap();
        let (_, actor) = register_fake_session(inner, id).await;
        inner
            .state
            .lock()
            .await
            .live
            .get_mut(id)
            .unwrap()
            .runtime_opened_at = OPENED;
        actor
    }

    fn sweep(inner: &AgentServiceInner, enabled: &watch::Sender<bool>) -> Sweep {
        Sweep {
            enabled: enabled.subscribe(),
            stop: inner.idle_cleanup.stop.subscribe(),
        }
    }

    async fn request(actor: &mut FakeSession) -> Box<Request> {
        let Some(SessionCommand::Retire(Some(request))) = actor.commands.recv().await else {
            panic!("expected conditional retirement");
        };
        request
    }

    #[tokio::test]
    async fn threshold_and_concurrent_prompt_resume_the_same_session() {
        let home = tempfile::tempdir().unwrap();
        let (resumed, mut receive) = mpsc::unbounded_channel();
        let inner = test_inner(
            home.path(),
            Arc::new(move |inner, id| {
                let resumed = resumed.clone();
                Box::pin(async move {
                    let record = load_agent_record(&inner, &id).await.unwrap();
                    assert_eq!(
                        stored_resume_session_id(&record).as_deref(),
                        Some("same-session")
                    );
                    assert_eq!(
                        record.last_status,
                        paseo_core::agent_storage::AgentStatus::Closed
                    );
                    assert_eq!(record.updated_at, iso8601_utc_from_unix_ms(OPENED - 1000));
                    let (sender, actor) = register_fake_session(&inner, &id).await;
                    resumed.send(actor).unwrap();
                    Ok(sender)
                })
            }),
        );
        let mut actor = register(&inner, ID, None).await;
        let enabled = watch::Sender::new(true);
        let sweep = sweep(&inner, &enabled);
        let mut protection = Protection::new();
        bounded(sweep.collect(&inner, DUE - 1, &mut protection))
            .await
            .unwrap();
        assert!(actor.commands.is_empty());

        let drive = async {
            let close = request(&mut actor).await;
            assert!(
                close
                    .try_close(&inner, ID, &mut actor.commands, || true)
                    .await
            );
            let service = AgentService {
                inner: inner.clone(),
            };
            let prompt = service.send_schedule_prompt(ID, "after cleanup".into());
            tokio::pin!(prompt);
            assert!(futures_util::poll!(&mut prompt).is_pending());
            assert!(receive.is_empty());
            publish_closed(inner.clone(), ID).await;
            actor.stop(&inner, ID).await;
            let accept = async {
                let mut replacement = receive.recv().await.unwrap();
                let Some(SessionCommand::SendPrompt {
                    prompt, respond, ..
                }) = replacement.commands.recv().await
                else {
                    panic!("expected resumed prompt");
                };
                assert_eq!(prompt.text, "after cleanup");
                respond.send(Ok(())).unwrap();
                replacement
            };
            let (result, _replacement) = tokio::join!(prompt, accept);
            result.unwrap();
        };
        bounded(async {
            let (result, ()) = tokio::join!(sweep.collect(&inner, DUE, &mut protection), drive);
            result.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn busy_descendant_permission_queue_and_lifecycle_veto_collection() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let actor = register(&inner, ID, None).await;
        let _child = register(&inner, "child", Some(ID)).await;
        let _grandchild = register(&inner, "grandchild", Some("child")).await;
        let enabled = watch::Sender::new(true);
        let sweep = sweep(&inner, &enabled);
        let vetoed = || async {
            let mut protection = Protection::new();
            bounded(sweep.collect(&inner, DUE, &mut protection))
                .await
                .unwrap();
            assert_eq!(protection.values().copied().collect::<Vec<_>>(), vec![None]);
            assert!(actor.commands.is_empty());
        };
        {
            let mut state = inner.state.lock().await;
            state.live.get_mut("grandchild").unwrap().active_turn = Some(AgentActiveTurn {
                turn_id: "busy".into(),
                started_at: RequiredNullable::value(iso8601_utc_now()),
            });
        }
        vetoed().await;
        {
            let mut state = inner.state.lock().await;
            state.live.get_mut("grandchild").unwrap().active_turn = None;
            state.live.get_mut(ID).unwrap().pending_permissions.insert(
                "p".into(),
                serde_json::from_value(json!({
                    "id":"p", "name":"Read", "kind":"tool", "provider":"claude"
                }))
                .unwrap(),
            );
        }
        vetoed().await;
        inner
            .state
            .lock()
            .await
            .live
            .get_mut(ID)
            .unwrap()
            .pending_permissions
            .clear();
        let lock = agent_lifecycle_lock(inner.clone(), ID).await;
        let guard = lock.lock().await;
        vetoed().await;
        drop(guard);
        release_agent_lifecycle_lock(inner.clone(), ID, &lock).await;
        enqueue_test_message(&inner, "queued").await;
        vetoed().await;
    }

    #[tokio::test]
    async fn provider_veto_restarts_idle_clock_and_revalidation_checks_admission() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let mut actor = register(&inner, ID, None).await;
        let enabled = watch::Sender::new(true);
        let sweep = sweep(&inner, &enabled);
        let mut protection = Protection::new();
        bounded(async {
            let (result, ()) = tokio::join!(sweep.collect(&inner, DUE, &mut protection), async {
                let close = request(&mut actor).await;
                assert!(
                    !close
                        .try_close(&inner, ID, &mut actor.commands, || false)
                        .await
                );
            });
            result.unwrap();
            let eligible = DUE + 60_000;
            sweep
                .collect(&inner, eligible, &mut protection)
                .await
                .unwrap();
            sweep
                .collect(&inner, eligible + IDLE_MS - 1, &mut protection)
                .await
                .unwrap();
            assert!(actor.commands.is_empty());
            let (result, ()) = tokio::join!(
                sweep.collect(&inner, eligible + IDLE_MS, &mut protection),
                async {
                    let close = request(&mut actor).await;
                    let sender = ensure_agent_session(inner.clone(), ID).await.unwrap();
                    assert!(
                        !close
                            .try_close(&inner, ID, &mut actor.commands, || true)
                            .await
                    );
                    assert!(!sender.is_closed());
                }
            );
            result.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_cancels_an_unanswered_close_and_joins_the_worker() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let mut actor = register(&inner, ID, None).await;
        let enabled = watch::Sender::new(true);
        inner.idle_cleanup.start_with_clock(
            Arc::downgrade(&inner),
            enabled.subscribe(),
            Duration::from_millis(1),
            || DUE,
        );
        let close = bounded(request(&mut actor)).await;
        bounded(inner.idle_cleanup.stop()).await;
        assert!(
            !close
                .try_close(&inner, ID, &mut actor.commands, || true)
                .await
        );
        assert!(actor.commands.is_empty());
        assert!(!actor.commands.is_closed());
    }

    #[tokio::test]
    async fn recent_update_delays_cleanup_and_new_child_invalidates_close() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let mut actor = register(&inner, ID, None).await;
        inner
            .storage
            .update_with(ID, |record| {
                record.updated_at = iso8601_utc_from_unix_ms(OPENED + 1000);
            })
            .unwrap();
        let enabled = watch::Sender::new(true);
        let sweep = sweep(&inner, &enabled);
        let mut protection = Protection::new();
        bounded(async {
            sweep.collect(&inner, DUE, &mut protection).await.unwrap();
            assert!(actor.commands.is_empty());
            let (result, ()) =
                tokio::join!(sweep.collect(&inner, DUE + 1000, &mut protection), async {
                    let close = request(&mut actor).await;
                    let _child = register(&inner, "new-child", Some(ID)).await;
                    assert!(
                        !close
                            .try_close(&inner, ID, &mut actor.commands, || true)
                            .await
                    );
                });
            result.unwrap();
        })
        .await;
        assert!(!actor.commands.is_closed());
    }

    #[tokio::test]
    async fn disable_invalidates_a_sweep_even_after_reenable() {
        let home = tempfile::tempdir().unwrap();
        let inner = test_inner(home.path(), default_agent_resumer());
        let mut actor = register(&inner, ID, None).await;
        let enabled = watch::Sender::new(false);
        let mut protection = Protection::new();
        bounded(sweep(&inner, &enabled).collect(&inner, DUE, &mut protection))
            .await
            .unwrap();
        assert!(actor.commands.is_empty());
        enabled.send_replace(true);
        let sweep = sweep(&inner, &enabled);
        bounded(async {
            let (result, ()) = tokio::join!(sweep.collect(&inner, DUE, &mut protection), async {
                let close = request(&mut actor).await;
                enabled.send_replace(false);
                enabled.send_replace(true);
                assert!(
                    !close
                        .try_close(&inner, ID, &mut actor.commands, || true)
                        .await
                );
            });
            result.unwrap();
        })
        .await;
        assert!(!actor.commands.is_closed());
        assert!(protection.is_empty());
    }
}
