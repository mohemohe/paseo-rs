//! Explicit Claude session resume and refresh (upstream session.ts).
use super::*;
use paseo_protocol::{
    AgentPersistenceHandle, AgentRefreshedStatusLiteral, AgentRefreshedStatusPayload,
    AgentResumedStatusLiteral, AgentResumedStatusPayload, RefreshAgentRequestPayload,
    ResumeAgentRequestPayload,
};

impl AgentService {
    pub(super) async fn handle_resume(
        &self,
        ctx: &SessionContext,
        request: ResumeAgentRequestPayload,
    ) {
        let missing_handle = request.handle.is_none();
        match self.resume_by_handle(ctx, &request).await {
            Ok(status) => Self::send_agent_status_reply(ctx, status).await,
            Err(error) => {
                ctx.send_rpc_error(
                    request.request_id,
                    Some("resume_agent_request".into()),
                    &error,
                    Some(AGENT_RESUME_FAILED_CODE.into()),
                )
                .await;
                ctx.send_activity_log_error(if missing_handle {
                    error
                } else {
                    format!("{AGENT_RESUME_FAILED_PREFIX} {error}")
                })
                .await;
            }
        }
    }

    async fn resume_by_handle(
        &self,
        ctx: &SessionContext,
        request: &ResumeAgentRequestPayload,
    ) -> Result<AgentResumedStatusPayload, String> {
        let handle = request
            .handle
            .clone()
            .ok_or("Unable to resume agent: missing persistence handle")?;
        if request
            .overrides
            .as_ref()
            .is_some_and(|options| !options.is_empty())
        {
            return Err("Resume overrides are not supported".into());
        }
        let inner = self.inner.clone();
        let storage = inner.storage.clone();
        let agent_id = tokio::task::spawn_blocking(move || matching_agent(&storage, &handle))
            .await
            .map_err(|error| format!("agent storage task failed: {error}"))??;
        register_agent_observer(inner.clone(), ctx, agent_id.clone()).await;
        let already_live = matches!(live_session(&inner, &agent_id).await, LiveSession::Open(_));
        let commands = explicit_load(inner.clone(), &agent_id, LoadIntent::Resume)
            .await
            .map_err(|error| error.message)?;
        if !already_live {
            let _ = commands.send(SessionCommand::FlushPersistedQueue).await;
        }
        let record = load_agent_record(&inner, &agent_id).await?;
        let size = if already_live {
            hydrate_timeline(&inner, &record).await?
        } else {
            timeline_size(&inner, &agent_id).await?
        };
        let snapshot = snapshot_from_record_live(inner.clone(), &record).await;
        // A newly loaded session publishes its idle state during registration.
        if already_live {
            broadcast_agent_upsert(inner.clone(), record, None).await;
        }
        Ok(AgentResumedStatusPayload {
            status: AgentResumedStatusLiteral,
            timeline_size: Some(size),
            agent_id,
            request_id: request.request_id.clone(),
            agent: Box::new(snapshot),
        })
    }

    pub(super) async fn handle_refresh(
        &self,
        ctx: &SessionContext,
        request: RefreshAgentRequestPayload,
    ) {
        match self.refresh_agent(ctx, &request.agent_id).await {
            Ok((agent_id, size, diverged)) => {
                Self::send_agent_status_reply(
                    ctx,
                    AgentRefreshedStatusPayload {
                        status: AgentRefreshedStatusLiteral,
                        agent_id,
                        request_id: request.request_id,
                        timeline_size: Some(size),
                        history_diverged: diverged.then_some(true),
                    },
                )
                .await
            }
            Err(error) => {
                ctx.send_rpc_error(
                    request.request_id,
                    Some("refresh_agent_request".into()),
                    &error,
                    Some("agent_refresh_failed".into()),
                )
                .await;
                ctx.send_activity_log_error(format!("Failed to refresh agent: {error}"))
                    .await;
            }
        }
    }

    async fn refresh_agent(
        &self,
        ctx: &SessionContext,
        identifier: &str,
    ) -> Result<(String, u64, bool), String> {
        let inner = self.inner.clone();
        let records = load_agent_records(inner.clone()).await?;
        let resolution = resolve_agent_identifier(&records, identifier);
        let agent_id = resolution.resolved.ok_or(resolution.error)?;
        register_agent_observer(inner.clone(), ctx, agent_id.clone()).await;
        let existed = timeline_head(&inner, &agent_id).await?.is_some();
        let pending_flush =
            if let LiveSession::Open(commands) = live_session(&inner, &agent_id).await {
                let outcome =
                    join_agent_load(inner.clone(), &agent_id, LoadIntent::Refresh(commands)).await;
                let completed = completed_load(outcome).await;
                completed.session.map_err(|error| error.message)?;
                if let Some(diverged) = completed.history_diverged {
                    let size = timeline_size(&inner, &agent_id).await?;
                    return Ok((agent_id, size, diverged));
                }
                None
            } else {
                let record = records.iter().find(|record| record.id == agent_id);
                if record.is_none_or(|record| {
                    stored_resume_session_id(record).is_none()
                        && stored_provider_handle(record).is_none()
                }) {
                    if let Some(stamp) = record.and_then(|r| r.archived_at.as_option()) {
                        self.restore_for_refresh(&agent_id, stamp.clone()).await?;
                        let size = timeline_size(&inner, &agent_id).await?;
                        return Ok((agent_id, size, false));
                    }
                    return Err(format!(
                        "Agent {agent_id} cannot be refreshed because it lacks persistence"
                    ));
                }
                let commands = explicit_load(inner.clone(), &agent_id, LoadIntent::RefreshStored)
                    .await
                    .map_err(|error| error.message)?;
                Some(commands)
            };
        let diverged = if existed {
            let lock = agent_lifecycle_lock(inner.clone(), &agent_id).await;
            let guard = lock.lock().await;
            let result = reconcile_history(&inner, &agent_id).await;
            drop(guard);
            release_agent_lifecycle_lock(inner.clone(), &agent_id, &lock).await;
            result
        } else {
            Ok(false)
        };
        if let Some(commands) = pending_flush {
            let _ = commands.send(SessionCommand::FlushPersistedQueue).await;
        }
        let diverged = diverged?;
        let size = timeline_size(&inner, &agent_id).await?;
        Ok((agent_id, size, diverged))
    }
}

pub(super) async fn is_archived(inner: &AgentServiceInner, agent_id: &str) -> bool {
    load_agent_record(inner, agent_id)
        .await
        .is_ok_and(|record| record.archived_at.as_option().is_some())
}

/// The session that takes a message (upstream `sendPreparedPromptToAgent`). An archived agent
/// comes back for it, unless its session does not open.
pub(super) async fn session_for_message(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> AgentLoadOutcome {
    if is_archived(&inner, agent_id).await {
        return explicit_load(inner, agent_id, LoadIntent::Resume).await;
    }
    ensure_agent_session(inner, agent_id).await
}

/// The session that takes the queued messages. Not every message brings back an archived agent.
pub(super) async fn session_for_queue(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
) -> AgentLoadOutcome {
    let unarchive = persisted_agent_queue(&inner, agent_id)
        .await
        .is_ok_and(|rows| rows.iter().any(|row| row.unarchive && !row.held));
    if unarchive {
        return session_for_message(inner, agent_id).await;
    }
    ensure_agent_session(inner, agent_id).await
}

async fn explicit_load(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    intent: LoadIntent,
) -> AgentLoadOutcome {
    let outcome = join_agent_load(inner.clone(), agent_id, intent.clone()).await;
    let result = wait_for_agent_load(outcome).await;
    // An incidental load already in flight may have rejected the archived record.
    if matches!(&result, Err(error) if matches!(error.reason, AgentResumeFailureReason::AgentNotFound))
        && is_archived(&inner, agent_id).await
    {
        return wait_for_agent_load(join_agent_load(inner, agent_id, intent).await).await;
    }
    result
}

async fn set_archive_stamp(
    inner: &AgentServiceInner,
    agent_id: &str,
    stamp: Option<String>,
) -> Result<StoredAgentRecord, AgentResumeError> {
    let storage = inner.storage.clone();
    let id = agent_id.to_owned();
    tokio::task::spawn_blocking(move || {
        storage.update_with(&id, |record| {
            record.archived_at = optional_string_to_stored(stamp);
        })
    })
    .await
    .map_err(|error| AgentResumeError::new(AgentResumeFailureReason::Storage, error.to_string()))?
    .map_err(|error| {
        AgentResumeError::new(AgentResumeFailureReason::Storage, io_error_message(error))
    })?
    .ok_or_else(|| {
        AgentResumeError::new(
            AgentResumeFailureReason::AgentNotFound,
            format!("Agent not found: {agent_id}"),
        )
    })
}

/// Runs inside the detached load task with the lifecycle lock held through rollback.
pub(super) async fn load_stored_session(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    intent: LoadIntent,
) -> AgentLoadOutcome {
    if let Err(error) = provider_switch::reconcile(&inner, agent_id).await {
        eprintln!("pending provider switch not settled: agent_id={agent_id} error={error}");
    }
    if let LoadIntent::Switch(request) = &intent {
        let (switch, message_id) = request.as_ref();
        if let Some(outcome) =
            provider_switch::open_stored(&inner, agent_id, switch, message_id).await
        {
            return outcome;
        }
    }
    let archived = if matches!(intent, LoadIntent::Incidental | LoadIntent::Switch(_)) {
        None
    } else {
        load_agent_record(&inner, agent_id)
            .await
            .map_err(|error| AgentResumeError::new(AgentResumeFailureReason::Storage, error))?
            .archived_at
            .as_option()
            .cloned()
    };
    if archived.is_some() {
        let record = load_agent_record(&inner, agent_id)
            .await
            .map_err(|error| AgentResumeError::new(AgentResumeFailureReason::Storage, error))?;
        provider_archive::sync(&inner, &record, false)
            .await
            .map_err(|error| AgentResumeError::new(AgentResumeFailureReason::Storage, error))?;
        let record = set_archive_stamp(&inner, agent_id, None).await?;
        // Refresh publishes the unarchive before reload and keeps it on failure.
        if !matches!(intent, LoadIntent::Resume) {
            broadcast_agent_upsert(inner.clone(), record, None).await;
        }
    }
    let resume = (inner.resume)(inner.clone(), agent_id.to_owned());
    let result = tokio::spawn(resume).await.unwrap_or_else(|error| {
        Err(AgentResumeError::new(
            AgentResumeFailureReason::ClaudeLaunchFailed,
            format!("agent load task failed: {error}"),
        ))
    });
    if let Some(stamp) = archived {
        if result.is_err() && matches!(intent, LoadIntent::Resume) {
            let record = set_archive_stamp(&inner, agent_id, Some(stamp)).await?;
            let _ = provider_archive::sync(&inner, &record, true).await;
            broadcast_agent_upsert(inner.clone(), record, None).await;
        } else if let Ok(record) = load_agent_record(&inner, agent_id).await
            && let Some(id) = record.workspace_id
        {
            inner.workspace_updates.publish_agent_status(&id).await;
        }
    }
    result
}

fn matching_agent(
    storage: &AgentStorage,
    handle: &AgentPersistenceHandle,
) -> Result<String, String> {
    storage
        .list_by_provider_session(&handle.provider, &handle.session_id)
        .map_err(io_error_message)?
        .into_iter()
        .filter(|record| record.provider == handle.provider)
        .max_by(|a, b| {
            a.updated_at
                .cmp(&b.updated_at)
                .then_with(|| a.created_at.cmp(&b.created_at))
        })
        .map(|record| record.id)
        .ok_or_else(|| {
            format!(
                "No stored agent matches Claude session {}",
                handle.session_id
            )
        })
}

pub(super) async fn hydrate_timeline(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
) -> Result<u64, String> {
    if !is_claude_record(inner, record).await {
        return timeline_size(inner, &record.id).await;
    }
    let provider = claude_provider_for(inner, &record.provider).await?;
    let launch = resolve_claude_launch(inner, &provider, record.launch_env.as_ref())?;
    hydrate_from_root(inner, record, claude_root(&launch.env)).await
}

pub(super) async fn hydrate_from_root(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    root: Result<PathBuf, String>,
) -> Result<u64, String> {
    let history = stage_history(inner, record, HistorySource::Claude(root), false).await?;
    provider_work::apply_history(inner, record, history.children).await;
    Ok(history.size)
}

/// Where a session's history comes from.
pub(super) enum HistorySource {
    Claude(Result<PathBuf, String>),
    /// Already read from another provider.
    Read(
        Vec<paseo_agent::SessionHistoryEntry>,
        Vec<paseo_agent::ChildHistoryEntry>,
    ),
}

#[derive(Default)]
pub(super) struct History {
    pub size: u64,
    pub append: Option<paseo_core::timeline::TimelineAppendResult>,
    pub title: Option<String>,
    pub children: children::ChildHistory,
}

fn read_history(
    images: &paseo_agent::ProviderImageStore,
    root: &Path,
    session_id: &str,
    cwd: &Path,
) -> Result<
    (
        Vec<paseo_agent::SessionHistoryEntry>,
        children::ChildHistory,
    ),
    String,
> {
    let replay = paseo_agent::PersistedSession::read_replay_with_images(
        root,
        session_id,
        Some(cwd),
        Some(images),
    )
    .map_err(io_error_message)?;
    Ok((replay.root, child_events(replay.children)))
}

pub(super) fn child_events(entries: Vec<paseo_agent::ChildHistoryEntry>) -> children::ChildHistory {
    let entries = entries.into_iter();
    entries
        .map(|entry| (entry.timestamp, entry.event))
        .collect()
}

/// Only archived imports reconcile existing roots. Always stage children until
/// registration succeeds, since they may be missing after restart.
pub(super) async fn stage_history(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    source: HistorySource,
    reimport: bool,
) -> Result<History, String> {
    let scope = TimelineScope::root(record.id.clone());
    let cwd = PathBuf::from(&record.cwd);
    let images = super::config::provider_image_store(&inner.paseo_home);
    let session_id = stored_resume_session_id(record);
    let provider = record.provider.clone();
    with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        let head = backend.head(&scope).map_err(|e| e.to_string())?;
        let reconcile = head.as_ref().filter(|h| reimport && can_reconcile(h));
        let mut history = History {
            size: u64::try_from(head.as_ref().map_or(0, |h| h.size)).map_err(|e| e.to_string())?,
            ..History::default()
        };
        let (rows, children) = match source {
            HistorySource::Read(rows, children) => (rows, child_events(children)),
            HistorySource::Claude(root) => {
                let Some(session_id) = session_id else {
                    return Ok(history);
                };
                match root.and_then(|root| read_history(&images, &root, &session_id, &cwd)) {
                    Ok(replay) => replay,
                    Err(error) if head.is_some() && reconcile.is_none() => {
                        eprintln!("Failed to read child history for session {session_id}: {error}");
                        return Ok(history);
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        history.children = children;
        if let Some(head) = reconcile {
            let entries = replay_entries(rows, &provider)?;
            let (_, commit) = reconcile_entries(&backend, &scope, head, entries)?;
            if let Some(commit) = commit {
                history.size = u64::try_from(commit.head.size).map_err(|e| e.to_string())?;
                history.append = Some(commit);
            }
            return Ok(history);
        }
        if head.is_some() {
            return Ok(history);
        }
        let title = rows
            .iter()
            .find_map(|event| match &event.item {
                AgentTimelineItem::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .and_then(derive_initial_agent_title);
        let mut entries = replay_entries(rows, &provider)?;
        limit_replay_content(&mut entries);
        // Recheck atomically so a concurrent writer's scope (even empty) wins.
        match backend
            .import_if_absent(&scope, entries)
            .map_err(|error| error.to_string())?
        {
            paseo_core::timeline::TimelineImportOutcome::Imported { count } => {
                history.size = u64::try_from(count).map_err(|error| error.to_string())?;
                history.title = title;
            }
            paseo_core::timeline::TimelineImportOutcome::Kept => {
                let latest = backend.head(&scope).map_err(|e| e.to_string())?;
                history.size =
                    u64::try_from(latest.map_or(0, |h| h.size)).map_err(|e| e.to_string())?;
            }
        }
        Ok(history)
    })
    .await
}

fn replay_entries(
    history: Vec<paseo_agent::SessionHistoryEntry>,
    provider: &str,
) -> Result<Vec<TimelineEntry>, String> {
    let mut entries = Vec::with_capacity(history.len());
    for event in history {
        let mut entry = TimelineEntry::new(
            serde_json::to_value(&event.item).map_err(|error| error.to_string())?,
        );
        entry.provider = Some(provider.to_owned());
        entry.timestamp = event.timestamp;
        if !event.turn_metrics.is_empty() {
            let metrics = serde_json::to_value(&event.turn_metrics);
            entry.turn_metrics = Some(metrics.map_err(|error| error.to_string())?);
        }
        if let AgentTimelineItem::UserMessage { message_id, .. } = event.item {
            entry.provider_message_id = message_id;
        }
        entries.push(entry);
    }
    Ok(entries)
}

// Keep the original prompt for subsequent refreshes if the stored display
// text has to be shortened, just as for a live rendered attachment.
fn limit_replay_content(entries: &mut [TimelineEntry]) {
    for entry in entries {
        let prompt = (entry.item["type"] == "user_message")
            .then(|| entry.item["text"].as_str().map(str::to_owned))
            .flatten();
        entry.limit_content();
        entry.provider_prompt_text = prompt.filter(|text| entry.item["text"] != *text);
    }
}

fn can_reconcile(head: &paseo_core::timeline::TimelineHead) -> bool {
    head.rewind.is_none() && head.provider_switch.is_none()
}

fn reconcile_entries(
    backend: &paseo_core::timeline::SqliteTimelineBackend<'_>,
    scope: &TimelineScope,
    head: &paseo_core::timeline::TimelineHead,
    mut entries: Vec<TimelineEntry>,
) -> Result<(bool, Option<paseo_core::timeline::TimelineAppendResult>), String> {
    use paseo_core::provider_history::{ProviderHistoryPlan, plan_provider_history};
    let prompts = backend.prompt_rows(scope).map_err(|e| e.to_string())?;
    match plan_provider_history(&prompts, &entries, head.active_segment_start_seq) {
        ProviderHistoryPlan::Unchanged => Ok((false, None)),
        ProviderHistoryPlan::Diverged => Ok((true, None)),
        ProviderHistoryPlan::Append { from } => {
            limit_replay_content(&mut entries[from..]);
            let commit = backend
                .append(scope, &entries[from..])
                .map_err(|e| e.to_string())?;
            Ok((false, Some(commit)))
        }
    }
}

pub(super) async fn publish_append(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    provider: &str,
    commit: paseo_core::timeline::TimelineAppendResult,
) -> Result<(), String> {
    for row in commit.rows {
        deliver_agent_stream(
            inner.clone(),
            agent_id,
            AgentStreamPayload {
                subscription_id: None,
                agent_id: agent_id.to_owned(),
                event: AgentStreamEvent::Timeline {
                    provider: provider.to_owned(),
                    item: serde_json::from_value(row.item.clone()).map_err(|e| e.to_string())?,
                    turn_id: None,
                    turn_metrics: None,
                },
                timestamp: row.timestamp.clone(),
                seq: Some(u64::try_from(row.seq).map_err(|e| e.to_string())?),
                epoch: Some(commit.head.epoch.clone()),
            },
            commit.head.retirement_count,
        )
        .await;
    }
    Ok(())
}

async fn reconcile_history(inner: &Arc<AgentServiceInner>, agent_id: &str) -> Result<bool, String> {
    let record = load_agent_record(inner, agent_id).await?;
    if !is_claude_record(inner, &record).await {
        return Ok(false);
    }
    let Some(session_id) = stored_resume_session_id(&record) else {
        return Ok(false);
    };
    let provider = claude_provider_for(inner, &record.provider).await?;
    let launch = resolve_claude_launch(inner, &provider, record.launch_env.as_ref())?;
    let root = claude_root(&launch.env)?;
    let scope = TimelineScope::root(agent_id);
    let cwd = PathBuf::from(&record.cwd);
    let images = super::config::provider_image_store(&inner.paseo_home);
    let entry_provider = record.provider.clone();
    let (diverged, commit) = with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        let head = backend
            .head(&scope)
            .map_err(|e| e.to_string())?
            .ok_or("Missing timeline")?;
        if !can_reconcile(&head) {
            return Ok((false, None));
        }
        let (history, children) = read_history(&images, &root, &session_id, &cwd)?;
        let entries = replay_entries(history, &entry_provider)?;
        let (diverged, commit) = reconcile_entries(&backend, &scope, &head, entries)?;
        Ok((diverged, commit.map(|commit| (commit, children))))
    })
    .await?;
    let Some((commit, children)) = commit else {
        return Ok(diverged);
    };
    publish_append(inner, agent_id, &record.provider, commit).await?;
    provider_work::apply_history(inner, &record, children).await;
    if let Some((record, ())) = update_activity(inner, agent_id, |record| {
        record.updated_at = workspace_actions::next_updated_at(record);
    })
    .await
    {
        broadcast_agent_upsert(inner.clone(), record, None).await;
    }
    Ok(diverged)
}

pub(super) async fn timeline_size(
    inner: &AgentServiceInner,
    agent_id: &str,
) -> Result<u64, String> {
    let head = timeline_head(inner, agent_id).await?;
    u64::try_from(head.map_or(0, |head| head.size)).map_err(|error| error.to_string())
}

async fn timeline_head(
    inner: &AgentServiceInner,
    agent_id: &str,
) -> Result<Option<paseo_core::timeline::TimelineHead>, String> {
    let scope = TimelineScope::root(agent_id);
    with_agent_database(inner.paseo_home.clone(), move |database| {
        create_sqlite_timeline_backend(database)
            .head(&scope)
            .map_err(|error| error.to_string())
    })
    .await
}

/// Called by the shared load task under the lifecycle lock, never by the actor itself.
pub(super) async fn refresh_live_session(
    inner: &AgentServiceInner,
    agent_id: &str,
    commands: mpsc::Sender<SessionCommand>,
) -> Result<(mpsc::Sender<SessionCommand>, bool), AgentResumeError> {
    let (respond, response) = oneshot::channel();
    let result = if commands
        .send(SessionCommand::Refresh { respond })
        .await
        .is_ok()
    {
        response
            .await
            .unwrap_or_else(|_| Err("Agent session stopped before the refresh completed".into()))
    } else {
        Err("Agent session is no longer running".into())
    };
    let diverged = match result {
        Ok(diverged) => diverged,
        Err(error) => {
            if let LiveSession::Closing {
                generation,
                torn_down,
            } = live_session(inner, agent_id).await
            {
                wait_for_session_teardown(inner, agent_id, generation, torn_down).await;
            }
            return Err(AgentResumeError::new(
                AgentResumeFailureReason::ClaudeLaunchFailed,
                error,
            ));
        }
    };
    Ok((commands, diverged))
}

pub(super) async fn refresh_provider(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) -> Result<bool, String> {
    let _ = interrupt_active_turn(&inner, agent_id, session).await?;
    if let Err(error) = settle_and_relaunch(inner.clone(), agent_id, session).await {
        // Launch preparation can fail before relaunch closes the retiring process.
        if provider_session_live(session) {
            config::retire_provider(inner, agent_id, session).await;
        }
        return Err(error);
    }
    publish_idle_session(inner.clone(), agent_id).await;
    // The load task holds the lifecycle lock and this actor still owns dispatch.
    // A newly submitted queue row may not yet be in Claude's journal.
    let history = match timeline_head(&inner, agent_id).await {
        Ok(Some(_)) => reconcile_history(&inner, agent_id).await,
        Ok(None) => Ok(false),
        Err(error) => Err(error),
    };
    flush_agent_queue(inner, agent_id, session, &mut None).await;
    history
}

pub(super) async fn publish_idle_session(inner: Arc<AgentServiceInner>, agent_id: &str) {
    if let Some((record, notify)) = update_agent_status(
        inner.clone(),
        agent_id,
        Some(paseo_core::agent_storage::AgentStatus::Idle),
        None,
        None,
    )
    .await
    {
        if notify {
            Box::pin(super::attention::broadcast(&inner, &record, None)).await;
        }
        broadcast_agent_status(inner, agent_id, record).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::agent_storage::AgentPersistenceHandle as StoredHandle;

    #[test]
    fn provider_image_replay_materializes_read_results_without_the_raw_tool_payload() {
        use std::fs;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("Paseo 猫");
        let project = root.path().join("projects/test");
        fs::create_dir_all(&project).unwrap();
        let call = json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"t","name":"Read","input":{"file_path":"screenshot.png"}}
        ]}});
        let result = json!({"type":"user","toolUseResult":{"type":"image","data":"iVBORw0KGgo="},
        "message":{"content":[{"type":"tool_result","tool_use_id":"t","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}},
            {"type":"text","text":" and "},
            {"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"YWJj"}}
        ]}]}});
        fs::write(project.join("shot.jsonl"), format!("{call}\n{result}\n")).unwrap();
        let store = config::provider_image_store(&home);
        let (rows, _) = read_history(&store, root.path(), "shot", root.path()).unwrap();
        let items: Vec<_> = rows.into_iter().map(|row| json!(row.item)).collect();
        assert_eq!(items.len(), 4, "{items:?}");
        assert_eq!(items[1]["detail"]["content"], "[image] and [image]");
        let dir = home.join("paseo-attachments");
        let png = dir.join("4c4b6a3be1314ab86138bef4314dde022e600960d8689a2c8f8631802d20dab6.png");
        let jpg = dir.join("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.jpg");
        assert_eq!(fs::read(&png).unwrap(), b"\x89PNG\r\n\x1a\n");
        assert_eq!(fs::read(&jpg).unwrap(), b"abc");
        for (item, path) in items[2..].iter().zip([&png, &jpg]) {
            assert_eq!(item["type"], "assistant_message");
            let text = item["text"].as_str().unwrap();
            assert!(text.starts_with("\n\n![Image](file:///"), "{text}");
            assert!(
                text.contains("Paseo%20%E7%8C%AB/paseo-attachments/"),
                "{text}"
            );
            assert!(text.ends_with(&format!(
                "{})\n\n",
                path.file_name().unwrap().to_str().unwrap()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
            assert_eq!(png.metadata().unwrap().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn matches_current_session_or_native_handle_by_update_then_creation_time() {
        let home = tempfile::tempdir().unwrap();
        let storage = AgentStorage::new(home.path());
        let handle = AgentPersistenceHandle {
            provider: "claude".into(),
            session_id: "wanted".into(),
            native_handle: None,
            metadata: None,
        };
        for (id, created, updated) in [
            ("older", "01", "04"),
            ("latest", "02", "04"),
            ("newer", "03", "03"),
            ("previous", "05", "05"),
            ("other", "06", "06"),
        ] {
            let date = |day: &str| format!("2026-01-{day}T00:00:00.000Z");
            let mut record = StoredAgentRecord::minimal(id, "claude", "/tmp", date(created));
            record.updated_at = date(updated);
            let mut persistence = StoredHandle::new("claude", "wanted");
            match id {
                "latest" => {
                    persistence.session_id = "saved".into();
                    persistence.native_handle = StoredOptionalNullable::Value(json!("wanted"));
                }
                "previous" => {
                    record.previous_sessions = Some(vec![persistence]);
                    persistence = StoredHandle::new("claude", "current");
                }
                "other" => record.provider = "other".into(),
                _ => {}
            }
            record.persistence = StoredOptionalNullable::Value(persistence);
            storage.upsert(record).unwrap();
        }
        assert_eq!(matching_agent(&storage, &handle).unwrap(), "latest");
    }
}
