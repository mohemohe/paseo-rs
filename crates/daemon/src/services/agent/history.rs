//! Per-view reads of an agent: `fetch_agent_timeline_request` and `wait_for_finish_request`.
//!
//! Upstream: `packages/server/src/server/session.ts` (v0.20.3)
//! `handleFetchAgentTimelineRequest` (:9406-9530) and `handleWaitForFinish` (:10467-10596).

use std::time::Duration;

use paseo_core::timeline::{
    ProjectedTimelineRow, TimelineCursor, TimelineFetchDirection, TimelineFetchOptions,
    TimelineFetchResult, TimelineScope, create_sqlite_timeline_backend,
};
use paseo_protocol::{
    AgentMetric, AgentSnapshot, AgentStatus, AgentTimelineCollapse, AgentTimelineCursor,
    AgentTimelineDirection, AgentTimelineEntry, AgentTimelineProjection, AgentTimelineRetirement,
    AgentTimelineSeqRange, AgentTimelineWindow, AttentionReason, FetchAgentTimelineRequestPayload,
    FetchAgentTimelineResponsePayload, RequiredNullable, SessionOutboundMessage,
    WaitForFinishRequestPayload, WaitForFinishResponsePayload, WaitForFinishStatus,
};
use serde_json::Value;
use tokio::time::{self, Instant};

use super::{
    AgentService, AgentServiceInner, LiveSession, agent_queue_can_dispatch, list_agent_queue,
    live_session, load_agent_records, resolve_agent_identifier, snapshot_from_record_live,
    with_agent_database,
};
use crate::router::SessionContext;
use std::collections::HashSet;
use std::sync::Arc;

/// A timeline page read from `paseo.db`, or `None` when the agent has no timeline yet.
type TimelinePage = Option<TimelineFetchResult>;

pub(super) fn wire_epoch(epoch: &str, retirements: i64, applies_rewinds: bool) -> String {
    if applies_rewinds || retirements == 0 {
        epoch.to_owned()
    } else {
        format!("{epoch}.r{retirements}")
    }
}

/// Upstream `deliverTimelineRetirement`: a capable source applies the operation
/// in place. A legacy source must invalidate its old cursor and refetch.
pub(super) async fn publish_rewind(
    inner: &AgentServiceInner,
    agent_id: &str,
    result: &paseo_core::timeline::TimelineRetireResult,
) {
    let head = &result.head;
    for recipient in super::timeline_recipients(inner, agent_id, false).await {
        let epoch = wire_epoch(
            &head.epoch,
            head.retirement_count,
            recipient.applies_rewinds,
        );
        let message = if recipient.applies_rewinds {
            SessionOutboundMessage::AgentTimelineRewind {
                payload: Box::new(paseo_protocol::AgentTimelineRewindPayload {
                    subscription_id: recipient.subscription_id,
                    agent_id: agent_id.to_owned(),
                    epoch,
                    seq: nonnegative(result.retirement.seq),
                    retire_from_seq: nonnegative(result.retirement.retire_from_seq),
                }),
            }
        } else {
            SessionOutboundMessage::AgentTimelineReplacement {
                payload: Box::new(paseo_protocol::AgentTimelineReplacementPayload {
                    subscription_id: recipient.subscription_id,
                    agent_id: agent_id.to_owned(),
                    epoch,
                }),
            }
        };
        recipient
            .outbound
            .send_text(super::encode_session_message(message))
            .await;
    }
}

fn read_cursor(cursor: &AgentTimelineCursor, applies_rewinds: bool) -> TimelineCursor {
    let mut epoch = cursor.epoch.as_str();
    let mut retirement_count = None;
    if !applies_rewinds {
        retirement_count = Some(0);
        if let Some((base, suffix)) = epoch.rsplit_once(".r")
            && !suffix.starts_with('0')
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && let Ok(count) = suffix.parse()
        {
            epoch = base;
            retirement_count = Some(count);
        }
    }
    TimelineCursor {
        epoch: epoch.to_owned(),
        seq: i64::try_from(cursor.seq).unwrap_or(i64::MAX),
        retirement_count,
    }
}

// A known agent may have no stored history yet. Keep this distinct from a failed read.
pub(super) fn history_head(
    backend: &paseo_core::timeline::SqliteTimelineBackend<'_>,
    scope: &TimelineScope,
) -> Result<Option<paseo_core::timeline::TimelineHead>, String> {
    backend.head(scope).map_err(|error| error.to_string())
}

pub(super) fn fetch_page(
    database: &super::DaemonDatabase,
    scope: &TimelineScope,
    options: &TimelineFetchOptions,
) -> Result<TimelinePage, String> {
    let backend = create_sqlite_timeline_backend(database);
    if history_head(&backend, scope)?.is_none() {
        return Ok(None);
    }
    backend
        .fetch(scope, options)
        .map(Some)
        .map_err(|error| error.to_string())
}

impl AgentService {
    pub(super) async fn history_record(
        &self,
        agent_id: &str,
    ) -> Result<super::StoredAgentRecord, String> {
        load_agent_records(self.inner.clone())
            .await?
            .into_iter()
            .find(|record| record.id == agent_id)
            .ok_or_else(|| format!("Agent not found: {agent_id}"))
    }

    /// Upstream `handleFetchAgentTimelineRequest`: a projected page of the agent's stored
    /// timeline. An unknown agent (or a failed read) answers `agent: null` with `error`.
    pub(super) async fn handle_fetch_timeline(
        &self,
        ctx: &SessionContext,
        request: FetchAgentTimelineRequestPayload,
    ) {
        let direction = request.direction.unwrap_or(if request.cursor.is_some() {
            AgentTimelineDirection::After
        } else {
            AgentTimelineDirection::Tail
        });
        let merge_window = (request.merge_window == Some(true)).then_some(true);
        let payload = match self.read_timeline_page(ctx, &request, direction).await {
            Ok(payload) => payload,
            Err(error) => FetchAgentTimelineResponsePayload {
                request_id: request.request_id.clone(),
                agent_id: request.agent_id.clone(),
                agent: RequiredNullable::null(),
                direction,
                projection: AgentTimelineProjection::Projected,
                epoch: String::new(),
                reset: false,
                stale_cursor: false,
                gap: false,
                window: AgentTimelineWindow {
                    min_seq: 0,
                    max_seq: 0,
                    next_seq: 0,
                },
                start_cursor: RequiredNullable::null(),
                end_cursor: RequiredNullable::null(),
                has_older: false,
                has_newer: false,
                merge_window,
                entries: Vec::new(),
                retirements: None,
                active_segment_start_seq: None,
                error: RequiredNullable::value(error),
            },
        };
        // Stored items may come from a newer provider. Only the receiving client
        // should prune unknown variants, so keep the JSON through serialization.
        let response = serde_json::json!({
            "type": "session",
            "message": {"type": "fetch_agent_timeline_response", "payload": payload},
        });
        ctx.outbound().send_text(response.to_string()).await;
    }

    async fn read_timeline_page(
        &self,
        ctx: &SessionContext,
        request: &FetchAgentTimelineRequestPayload,
        direction: AgentTimelineDirection,
    ) -> Result<FetchAgentTimelineResponsePayload<Value>, String> {
        let inner = self.inner.clone();
        // Wait only for an in-flight submission. Do not hold the guard during the read.
        drop(super::queue_publication(&inner, &request.agent_id).await);
        let record = self.history_record(&request.agent_id).await?;
        let snapshot = snapshot_from_record_live(inner.clone(), &record).await;
        let options = TimelineFetchOptions {
            direction: Some(match direction {
                AgentTimelineDirection::Tail => TimelineFetchDirection::Tail,
                AgentTimelineDirection::Before => TimelineFetchDirection::Before,
                AgentTimelineDirection::After => TimelineFetchDirection::After,
            }),
            cursor: request
                .cursor
                .as_ref()
                .map(|cursor| read_cursor(cursor, ctx.applies_timeline_rewinds())),
            limit: request
                .limit
                .map(|limit| i64::try_from(limit).unwrap_or(i64::MAX)),
            whole_turns: request.whole_turns == Some(true),
        };
        let read = async || {
            let (scope, options) = (TimelineScope::root(record.id.clone()), options.clone());
            with_agent_database(inner.paseo_home.clone(), move |database| {
                fetch_page(database, &scope, &options)
            })
            .await
        };
        let mut page: TimelinePage = read().await?;
        if page.is_none() && read_provider_history(&inner, &record).await {
            page = read().await?;
        }
        Ok(timeline_page_payload(
            ctx, request, direction, snapshot, page,
        ))
    }

    /// Upstream `handleWaitForFinish`: waits until the agent stops running or asks for a
    /// permission, or until `timeoutMs` passes. Only a socket request abandons
    /// the wait on disconnect. A scheduled turn still needs its final result.
    pub(super) async fn handle_wait_for_finish(
        &self,
        ctx: &SessionContext,
        request: WaitForFinishRequestPayload,
    ) {
        let Some(payload) = ctx
            .until_disconnect(wait_for_finish(self.inner.clone(), &request))
            .await
        else {
            return;
        };
        ctx.send_session(SessionOutboundMessage::WaitForFinishResponse {
            payload: Box::new(payload),
        })
        .await;
    }
}

/// Fills the empty timeline of an agent that does not run from what its provider stored.
async fn read_provider_history(
    inner: &Arc<AgentServiceInner>,
    record: &super::StoredAgentRecord,
) -> bool {
    let claude = super::is_claude_record(inner, record).await;
    let saved = if claude {
        super::stored_resume_session_id(record).is_some()
    } else {
        // Reading starts the provider, so ask only for a session that can have a conversation.
        super::stored_provider_handle(record).is_some()
            && (super::is_imported(record) || record.last_user_message_at.as_option().is_some())
    };
    if !saved || matches!(live_session(inner, &record.id).await, LiveSession::Open(_)) {
        return false;
    }
    let lock = super::agent_lifecycle_lock(inner.clone(), &record.id).await;
    let guard = lock.lock().await;
    let read = if claude {
        super::resume::hydrate_timeline(inner, record).await
    } else {
        super::import::read_history(inner, record).await
    };
    drop(guard);
    super::release_agent_lifecycle_lock(inner.clone(), &record.id, &lock).await;
    match read {
        Ok(size) => size > 0,
        Err(error) => {
            eprintln!("history not read: agent_id={} error={error}", record.id);
            false
        }
    }
}

fn timeline_page_payload(
    ctx: &SessionContext,
    request: &FetchAgentTimelineRequestPayload,
    direction: AgentTimelineDirection,
    snapshot: AgentSnapshot,
    page: TimelinePage,
) -> FetchAgentTimelineResponsePayload<Value> {
    let merge_window = (request.merge_window == Some(true)).then_some(true);
    let Some(page) = page else {
        // No timeline row was ever stored for the agent: an empty page with no epoch yet.
        return FetchAgentTimelineResponsePayload {
            request_id: request.request_id.clone(),
            agent_id: request.agent_id.clone(),
            direction,
            projection: AgentTimelineProjection::Projected,
            epoch: String::new(),
            reset: false,
            stale_cursor: false,
            gap: false,
            window: AgentTimelineWindow {
                min_seq: 0,
                max_seq: 0,
                next_seq: 1,
            },
            start_cursor: RequiredNullable::null(),
            end_cursor: RequiredNullable::null(),
            has_older: false,
            has_newer: false,
            merge_window,
            entries: Vec::new(),
            retirements: ctx.applies_timeline_rewinds().then(Vec::new),
            active_segment_start_seq: Some(0),
            agent: RequiredNullable::value(Box::new(snapshot)),
            error: RequiredNullable::null(),
        };
    };
    let epoch = wire_epoch(
        &page.epoch,
        page.retirement_count,
        ctx.applies_timeline_rewinds(),
    );
    let cursor_at = |seq: Option<i64>| -> RequiredNullable<AgentTimelineCursor> {
        seq.and_then(|seq| u64::try_from(seq).ok())
            .map(|seq| AgentTimelineCursor {
                epoch: epoch.clone(),
                seq,
            })
            .into()
    };
    let entries = page
        .rows
        .into_iter()
        .filter_map(|row| timeline_entry(row, &snapshot.provider, ctx))
        .collect();
    FetchAgentTimelineResponsePayload {
        request_id: request.request_id.clone(),
        agent_id: request.agent_id.clone(),
        direction,
        projection: AgentTimelineProjection::Projected,
        epoch: epoch.clone(),
        reset: page.reset,
        stale_cursor: page.stale_cursor,
        gap: page.gap,
        window: AgentTimelineWindow {
            min_seq: nonnegative(page.window.min_seq),
            max_seq: nonnegative(page.window.max_seq),
            next_seq: nonnegative(page.window.next_seq),
        },
        start_cursor: cursor_at(page.start_seq),
        end_cursor: cursor_at(page.end_seq),
        has_older: page.has_older,
        has_newer: page.has_newer,
        merge_window,
        entries,
        retirements: ctx.applies_timeline_rewinds().then(|| {
            page.retirements
                .iter()
                .map(|retirement| AgentTimelineRetirement {
                    seq: nonnegative(retirement.seq),
                    retire_from_seq: nonnegative(retirement.retire_from_seq),
                })
                .collect()
        }),
        active_segment_start_seq: Some(nonnegative(page.active_segment_start_seq)),
        agent: RequiredNullable::value(Box::new(snapshot)),
        error: RequiredNullable::null(),
    }
}

fn nonnegative(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Apply capability gates without reinterpreting the provider's item.
fn timeline_entry(
    mut row: ProjectedTimelineRow,
    agent_provider: &str,
    ctx: &SessionContext,
) -> Option<AgentTimelineEntry<Value>> {
    let item = row.row.item.take();
    if !item.is_object() {
        tracing::warn!(seq = row.seq_end, "skipping non-object timeline item");
        return None;
    }
    if item
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| !ctx.supports_timeline_item(kind))
    {
        return None;
    }
    let reasoning_merge = ctx.supports_reasoning_merge_enum();
    let collapsed = row
        .collapsed
        .iter()
        .filter(|value| reasoning_merge || value.as_str() != "reasoning_merge")
        .filter_map(|value| {
            serde_json::from_value::<AgentTimelineCollapse>(Value::String(value.clone())).ok()
        })
        .collect();
    let turn_metrics = row
        .row
        .turn_metrics
        .take()
        .and_then(|metrics| serde_json::from_value::<Vec<AgentMetric>>(metrics).ok());
    Some(AgentTimelineEntry {
        // A row keeps the provider that wrote it; older rows have none.
        provider: row
            .row
            .provider
            .take()
            .unwrap_or_else(|| agent_provider.to_owned()),
        item,
        turn_id: row.row.turn_id.take(),
        timestamp: std::mem::take(&mut row.row.timestamp),
        seq_start: u64::try_from(row.seq_start).ok()?,
        seq_end: u64::try_from(row.seq_end).ok()?,
        source_seq_ranges: row
            .source_seq_ranges
            .iter()
            .filter_map(|range| {
                Some(AgentTimelineSeqRange {
                    start_seq: u64::try_from(range.start_seq).ok()?,
                    end_seq: u64::try_from(range.end_seq).ok()?,
                })
            })
            .collect(),
        collapsed,
        turn_metrics,
    })
}

/// What a wait settled as, before its response is built.
pub(super) struct SettledWait {
    pub(super) status: WaitForFinishStatus,
    pub(super) snapshot: AgentSnapshot,
}

pub(super) async fn wait_for_finish(
    inner: Arc<AgentServiceInner>,
    request: &WaitForFinishRequestPayload,
) -> WaitForFinishResponsePayload {
    let error_response =
        |error: String, snapshot: Option<AgentSnapshot>| WaitForFinishResponsePayload {
            request_id: request.request_id.clone(),
            status: WaitForFinishStatus::Error,
            final_agent: snapshot.map(Box::new).into(),
            error: RequiredNullable::value(error),
            last_message: RequiredNullable::null(),
        };
    let records = match load_agent_records(inner.clone()).await {
        Ok(records) => records,
        Err(error) => return error_response(error, None),
    };
    let resolution = resolve_agent_identifier(&records, &request.agent_id);
    let Some(agent_id) = resolution.resolved else {
        return error_response(resolution.error, None);
    };
    let deadline = request
        .timeout_ms
        .filter(|timeout| *timeout > 0)
        .map(|timeout| Instant::now() + Duration::from_millis(timeout));
    let mut changes = inner.agent_changes.subscribe();
    // Upstream `waitForDispatch` (session.ts:10500, delivery.ts:1512): the messages the queue
    // already admitted when the wait begins (a retried send's row included) are dispatched
    // before the agent's state counts as finished. Read after subscribing, so a dispatch
    // landing after this read wakes the wait.
    let mut undispatched = match list_agent_queue(inner.clone(), &agent_id).await {
        Ok(items) => items
            .into_iter()
            .map(|item| item.id.lossy().to_owned())
            .collect::<HashSet<_>>(),
        Err(error) => {
            let snapshot = current_snapshot(inner.clone(), &agent_id).await;
            return error_response(error, snapshot);
        }
    };
    loop {
        // Mark the current generation seen before reading the agent, so a change landing
        // after the read wakes the wait below.
        changes.borrow_and_update();
        let settled = settled_wait(inner.clone(), &agent_id, &mut undispatched).await;
        #[cfg(test)]
        if matches!(settled, Ok(None)) {
            super::SubscriptionTestHooks::run(&inner.subscription_hooks.wait_for_finish_unsettled)
                .await;
        }
        match settled {
            Ok(Some(settled)) => {
                let last_message = last_assistant_message(inner.clone(), &agent_id).await;
                let error = (settled.status == WaitForFinishStatus::Error).then(|| {
                    settled
                        .snapshot
                        .last_error
                        .clone()
                        .filter(|message| !message.trim().is_empty())
                        .unwrap_or_else(|| "Agent failed".to_owned())
                });
                return WaitForFinishResponsePayload {
                    request_id: request.request_id.clone(),
                    status: settled.status,
                    final_agent: RequiredNullable::value(Box::new(settled.snapshot)),
                    error: error.into(),
                    last_message: last_message.into(),
                };
            }
            Ok(None) => {}
            Err(error) => {
                let snapshot = current_snapshot(inner.clone(), &agent_id).await;
                return error_response(error, snapshot);
            }
        }
        let changed = match deadline {
            Some(deadline) => time::timeout_at(deadline, changes.changed()).await.ok(),
            None => Some(changes.changed().await),
        };
        match changed {
            Some(Ok(())) => {}
            // The service is shutting down: nothing will change any more.
            Some(Err(_)) => {
                let snapshot = current_snapshot(inner.clone(), &agent_id).await;
                return error_response("Agent service stopped".to_owned(), snapshot);
            }
            None => {
                let snapshot = current_snapshot(inner.clone(), &agent_id).await;
                return match snapshot {
                    Some(snapshot) => WaitForFinishResponsePayload {
                        request_id: request.request_id.clone(),
                        status: WaitForFinishStatus::Timeout,
                        final_agent: RequiredNullable::value(Box::new(snapshot)),
                        error: RequiredNullable::null(),
                        last_message: RequiredNullable::null(),
                    },
                    None => {
                        error_response(format!("Agent {agent_id} disappeared while waiting"), None)
                    }
                };
            }
        }
    }
}

/// `Some` once the agent no longer runs: a pending permission, `error`, or otherwise `idle`
/// (upstream `waitForAgentEvent` for a live agent, `readSettledAgent` for a stored one).
///
/// `undispatched` holds the queue rows admitted when the wait began that may still be
/// dispatched: until each has left the queue the agent is still to run them, unless a
/// permission or a held queue stops it first (upstream `waitForDispatch` checkpoints). It is
/// emptied once that settles, and the agent's state is read only after it, as upstream reads
/// it after `waitForDispatch`: a dispatch records the agent running before its row leaves.
pub(super) async fn settled_wait(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    undispatched: &mut HashSet<String>,
) -> Result<Option<SettledWait>, String> {
    let state = inner.state.lock().await;
    if state.restarting.contains(agent_id) || state.subscriptions.is_closing(agent_id) {
        return Ok(None);
    }
    drop(state);
    if !undispatched.is_empty() {
        if !dispatch_settled(inner.clone(), agent_id, undispatched).await? {
            return Ok(None);
        }
        undispatched.clear();
    }
    let (snapshot, live) = read_wait_state(inner.clone(), agent_id).await?;
    let permission = waits_on_permission(&snapshot, live);
    let status = if live {
        if permission {
            WaitForFinishStatus::Permission
        } else if matches!(
            snapshot.status,
            AgentStatus::Running | AgentStatus::Initializing
        ) {
            return Ok(None);
        } else if snapshot.status == AgentStatus::Error {
            WaitForFinishStatus::Error
        } else {
            WaitForFinishStatus::Idle
        }
    } else if permission {
        WaitForFinishStatus::Permission
    } else if snapshot.status == AgentStatus::Error {
        WaitForFinishStatus::Error
    } else {
        WaitForFinishStatus::Idle
    };
    Ok(Some(SettledWait { status, snapshot }))
}

/// Whether the wait no longer waits for the `undispatched` rows (upstream `waitForDispatch`):
/// each left the queue, the agent asks for a permission, the queue is held, or the last
/// owner (including a startup recovery task) exited without a session to dispatch them.
async fn dispatch_settled(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    undispatched: &mut HashSet<String>,
) -> Result<bool, String> {
    let (snapshot, live) = read_wait_state(inner.clone(), agent_id).await?;
    if waits_on_permission(&snapshot, live) {
        return Ok(true);
    }
    #[cfg(test)]
    super::SubscriptionTestHooks::run(&inner.subscription_hooks.wait_for_finish_before_queue_read)
        .await;
    if !agent_queue_can_dispatch(&inner, agent_id).await {
        return Ok(true);
    }
    let items = list_agent_queue(inner.clone(), agent_id).await?;
    // A queue whose every row is held waits for the next prompt (as the session's flush
    // reads it): its rows are not dispatched by themselves.
    let held = items.iter().all(|item| item.held);
    let present = items
        .iter()
        .map(|item| item.id.lossy())
        .collect::<HashSet<_>>();
    undispatched.retain(|id| present.contains(id.as_str()));
    Ok(held || undispatched.is_empty())
}

/// The agent's snapshot, and whether it has a session.
///
/// The session is looked up before the agent is read, as upstream reads `getAgent` before
/// `readSettledAgent`: a session's teardown stores its terminal status (a failed turn's
/// `error`) before it removes its handle, so once no session is found the stored agent is
/// settled. Read the other way round, a snapshot taken just before the teardown would keep
/// the session's `running` and settle as `idle`.
async fn read_wait_state(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Result<(AgentSnapshot, bool), String> {
    let live = !matches!(live_session(&inner, agent_id).await, LiveSession::Absent);
    #[cfg(test)]
    super::SubscriptionTestHooks::run(&inner.subscription_hooks.wait_for_finish_between_reads)
        .await;
    let snapshot = current_snapshot(inner.clone(), agent_id)
        .await
        .ok_or_else(|| format!("Agent not found: {agent_id}"))?;
    Ok((snapshot, live))
}

/// A live agent's pending permission, or a stored agent's permission attention.
fn waits_on_permission(snapshot: &AgentSnapshot, live: bool) -> bool {
    if live {
        !snapshot.pending_permissions.is_empty()
    } else {
        snapshot.attention_reason.as_value() == Some(&AttentionReason::Permission)
    }
}

async fn current_snapshot(inner: Arc<AgentServiceInner>, agent_id: &str) -> Option<AgentSnapshot> {
    let records = load_agent_records(inner.clone()).await.ok()?;
    let record = records.into_iter().find(|record| record.id == agent_id)?;
    Some(snapshot_from_record_live(inner, &record).await)
}

/// Upstream `getLastAssistantMessage`: the latest assistant message text in the timeline.
pub(super) async fn last_assistant_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> Option<String> {
    let scope = TimelineScope::root(agent_id.to_owned());
    with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        if backend
            .head(&scope)
            .map_err(|error| error.to_string())?
            .is_none()
        {
            return Ok(None);
        }
        backend
            .last_assistant_message(&scope, None)
            .map_err(|error| error.to_string())
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
#[tokio::test]
async fn request_disconnect_stops_an_unbounded_finish_wait() {
    use super::tests::{
        LIFECYCLE_AGENT, agent_with_an_undispatched_queued_message, bounded, test_inner,
    };

    let home = tempfile::tempdir().unwrap();
    let inner = test_inner(home.path(), super::default_agent_resumer());
    let (_session, mut unsettled) =
        agent_with_an_undispatched_queued_message(&inner, "pending").await;
    let (disconnect, signal) = tokio::sync::watch::channel(false);
    let (outbound, frames) = crate::router::outbound_channel(1, signal.clone());
    let ctx = SessionContext::new(1, outbound, signal);
    let service = AgentService { inner };
    let task = tokio::spawn(async move {
        service
            .handle_wait_for_finish(
                &ctx,
                WaitForFinishRequestPayload {
                    request_id: "wait".into(),
                    agent_id: LIFECYCLE_AGENT.into(),
                    timeout_ms: None,
                },
            )
            .await;
    });

    bounded(unsettled.recv())
        .await
        .expect("waiting on the queued message");
    disconnect.send_replace(true);
    bounded(task).await.unwrap();
    assert!(frames.is_empty());
}
