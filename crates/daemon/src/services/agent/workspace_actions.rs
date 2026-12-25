//! Agent-side workspace actions. Ownership is by workspace ID even when
//! several workspaces share one checkout.

use super::*;
use crate::router::{iso8601_utc_from_unix_ms, unix_time_ms};
use crate::services::workspace::{iso8601_to_unix_ms, status_priority as workspace_priority};
use paseo_core::agent_storage::{AgentStatus as Status, AttentionReason as Reason};
use paseo_protocol::WorkspaceStatus;

/// Only run before the first session can start. Approval handles belong to the
/// previous provider process and cannot be answered after a daemon restart.
pub(super) fn reconcile_startup_status(inner: &AgentServiceInner, enabled: bool) -> Vec<String> {
    let storage = &inner.storage;
    let mut candidates = Vec::new();
    let records = match storage.list_all() {
        Ok(records) => records,
        Err(error) => {
            eprintln!("failed to load agents for startup recovery: {error}");
            return candidates;
        }
    };
    for record in records {
        let pending = enabled
            && (record.resume_on_startup == Some(true) || record.last_status == Status::Running)
            && restart_eligible(inner, &record);
        if !pending
            && record.resume_on_startup == Some(false)
            && record.attention_reason.as_option() != Some(&Reason::Permission)
            && !matches!(record.last_status, Status::Running | Status::Initializing)
        {
            continue;
        }
        if let Err(error) = storage.update_with(&record.id, |record| {
            record.resume_on_startup = Some(pending);
            if record.attention_reason.as_option() == Some(&Reason::Permission) {
                set_attention(record, None, "");
            }
            // Upstream restart-recovery.prepareStartup closes stale sessions.
            // This is not a turn completion and must not generate attention.
            if matches!(record.last_status, Status::Running | Status::Initializing) {
                record.last_status = Status::Closed;
            }
        }) {
            eprintln!(
                "failed to reconcile agent {} at startup: {error}",
                record.id
            );
        } else if pending {
            candidates.push(record.id);
        }
    }
    candidates
}

pub(super) fn restart_eligible(inner: &AgentServiceInner, record: &StoredAgentRecord) -> bool {
    if !visible(record) || record.owner.is_some() || parent_id(record).is_some() {
        return false;
    }
    let Some(id) = &record.workspace_id else {
        return true;
    };
    match inner.workspaces.get(id) {
        Ok(workspace) => workspace.is_none_or(|ws| ws.archived_at.as_option().is_none()),
        Err(error) => {
            eprintln!("failed to check workspace {id} for restart: {error}");
            false
        }
    }
}

fn visible(record: &StoredAgentRecord) -> bool {
    record.internal != Some(true) && record.archived_at.as_option().is_none()
}

pub(super) fn parent_id(record: &StoredAgentRecord) -> Option<&str> {
    record
        .labels
        .get("paseo.parent-agent-id")
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
}

// The parent chain ends at a missing parent or a workspace boundary. A cycle
// has no workspace root and contributes no status, even if a member runs.
fn workspace_root<'a>(
    mut record: &'a StoredAgentRecord,
    agents: &HashMap<&str, &'a StoredAgentRecord>,
) -> Option<&'a StoredAgentRecord> {
    let mut seen = HashSet::new();
    while let Some(parent) = parent_id(record).and_then(|id| agents.get(id)) {
        if parent.workspace_id != record.workspace_id {
            break;
        }
        if !seen.insert(&record.id) {
            return None;
        }
        record = parent;
    }
    Some(record)
}

pub(super) fn bucket(record: &StoredAgentRecord) -> WorkspaceStatus {
    let reason = record.attention_reason.as_option();
    let unread = record.requires_attention == Some(true);
    if reason == Some(&Reason::Permission) {
        WorkspaceStatus::NeedsInput
    } else if unread && reason == Some(&Reason::Error) {
        WorkspaceStatus::Failed
    } else if record.last_status == Status::Running {
        WorkspaceStatus::Running
    } else if unread {
        WorkspaceStatus::Attention
    } else {
        WorkspaceStatus::Done
    }
}

/// Compare under the same storage lock used for the write. A second
/// turn_started or a provider session ID update needs no workspace event.
pub(super) async fn update_activity<T: Send + 'static>(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    update: impl FnOnce(&mut StoredAgentRecord) -> T + Send + 'static,
) -> Option<(StoredAgentRecord, T)> {
    let storage = inner.storage.clone();
    let id = agent_id.to_owned();
    let (record, changed, result) = caller::spawn_blocking(move || {
        let mut changed = false;
        let mut result = None;
        let record = storage
            .update_with(&id, |record| {
                let previous = bucket(record);
                let previous_message_at = record.last_user_message_at.clone();
                result = Some(update(record));
                changed = previous != bucket(record)
                    || previous_message_at != record.last_user_message_at;
            })
            .ok()??;
        Some((record, changed, result?))
    })
    .await
    .ok()??;
    broadcast_agent_upsert(inner.clone(), record.clone(), None).await;
    if changed
        && visible(&record)
        && record.background != Some(true)
        && let Some(id) = &record.workspace_id
    {
        inner.workspace_updates.publish_agent_status(id).await;
    }
    Some((record, result))
}

/// The actor mirrors pending permission state into the shared record before
/// publishing. All workspace reads, including restart, use the same snapshot.
pub(crate) fn workspace_statuses(
    storage: &AgentStorage,
) -> io::Result<HashMap<String, (WorkspaceStatus, String)>> {
    let records = storage.list_active()?;
    let agents: HashMap<_, _> = records
        .iter()
        .filter(|agent| visible(agent) && agent.background != Some(true))
        .map(|agent| (agent.id.as_str(), agent))
        .collect();
    let mut result = HashMap::new();
    for agent in agents.values() {
        let Some(workspace_id) = &agent.workspace_id else {
            continue;
        };
        let Some(root) = workspace_root(agent, &agents) else {
            continue;
        };
        let waiting = storage.work().get(&agent.id).waiting_on() > 0;
        let status = match bucket(agent) {
            WorkspaceStatus::Attention | WorkspaceStatus::Done if waiting => {
                WorkspaceStatus::Waiting
            }
            status if root.id == agent.id => status,
            // A descendant contributes only that it is busy.
            _ if agent.last_status == Status::Running => WorkspaceStatus::Running,
            _ if waiting => WorkspaceStatus::Waiting,
            _ => continue,
        };
        let timestamp = agent
            .attention_timestamp
            .as_option()
            .filter(|value| !value.is_empty())
            .unwrap_or(&agent.updated_at);
        contribute_status(&mut result, workspace_id, status, timestamp);
    }
    Ok(result)
}

/// The most urgent status wins, entered at its newest contribution.
pub(crate) fn contribute_status(
    statuses: &mut HashMap<String, (WorkspaceStatus, String)>,
    workspace_id: &str,
    status: WorkspaceStatus,
    timestamp: &str,
) {
    let (winning, entered_at) = statuses
        .entry(workspace_id.to_owned())
        .or_insert((WorkspaceStatus::Done, String::new()));
    if workspace_priority(status) < workspace_priority(*winning)
        || (status == *winning && timestamp > entered_at.as_str())
    {
        *winning = status;
        timestamp.clone_into(entered_at);
    }
}

/// What the foreground agents of each workspace wait on, and their active heartbeats
/// (upstream sums `waitingOn` and `heartbeatCount` over them).
pub(crate) fn workspace_work(storage: &AgentStorage) -> io::Result<HashMap<String, (u64, u64)>> {
    let mut result: HashMap<String, (u64, u64)> = HashMap::new();
    for agent in storage.list_active()? {
        if !visible(&agent) || agent.background == Some(true) {
            continue;
        }
        let work = storage.work().get(&agent.id);
        if let Some(workspace_id) = agent.workspace_id
            && (work.waiting_on() > 0 || work.heartbeats() > 0)
        {
            let total = result.entry(workspace_id).or_default();
            total.0 += work.waiting_on();
            total.1 += work.heartbeats();
        }
    }
    Ok(result)
}

pub(super) fn next_updated_at(record: &StoredAgentRecord) -> String {
    let previous = iso8601_to_unix_ms(&record.updated_at).unwrap_or_default();
    iso8601_utc_from_unix_ms(unix_time_ms().max(previous + 1))
}

pub(super) fn set_attention(
    record: &mut StoredAgentRecord,
    reason: Option<Reason>,
    timestamp: &str,
) {
    record.requires_attention = Some(reason.is_some());
    record.attention_reason =
        reason.map_or(StoredOptionalNullable::Null, StoredOptionalNullable::Value);
    record.attention_timestamp = if reason.is_some() {
        StoredOptionalNullable::Value(timestamp.to_owned())
    } else {
        StoredOptionalNullable::Null
    };
}

/// Upstream agent-manager.ts raises a notification on running -> idle or a
/// new error. A read error remains in the error lifecycle without a red dot.
/// Returns whether this transition should broadcast an attention event.
pub(super) fn apply_status(record: &mut StoredAgentRecord, status: Status, now: &str) -> bool {
    let previous = std::mem::replace(&mut record.last_status, status);
    if !visible(record) || record.background == Some(true) {
        return false;
    }
    let unread = record.requires_attention == Some(true);
    let reason = record.attention_reason.as_option().copied();
    match status {
        Status::Idle if previous == Status::Running => {
            if unread {
                // Keep the original timestamp for once-per-unread-finish delivery.
                return reason == Some(Reason::Finished);
            }
            set_attention(record, Some(Reason::Finished), now);
            true
        }
        Status::Error if !unread || reason == Some(Reason::Finished) => {
            set_attention(record, Some(Reason::Error), now);
            true
        }
        Status::Running if reason == Some(Reason::Error) => {
            set_attention(record, None, now);
            false
        }
        _ => false,
    }
}

fn unread_reason(record: &StoredAgentRecord) -> Option<Reason> {
    if !visible(record)
        || record.background == Some(true)
        || record.requires_attention == Some(true)
    {
        return None;
    }
    match record.last_status {
        Status::Closed | Status::Idle => Some(Reason::Finished),
        Status::Error => Some(Reason::Error),
        _ => None,
    }
}

fn clearable(record: &StoredAgentRecord) -> bool {
    visible(record)
        && record.requires_attention == Some(true)
        && record.attention_reason.as_option() != Some(&Reason::Permission)
}

// Per-agent reads can acknowledge permission attention without resolving
// the pending request. Workspace reads intentionally leave it untouched.
fn agent_clearable(record: &StoredAgentRecord, live: bool) -> bool {
    record.requires_attention == Some(true)
        && record.archived_at.as_option().is_none()
        && (live || record.internal != Some(true))
}

#[derive(Default)]
struct MutationOutcome {
    metadata: Option<paseo_protocol::EntityMetadata>,
    changed: bool,
    archived_at: Option<String>,
}

enum Mutation {
    Delete,
    Metadata(paseo_protocol::EntityMetadata),
    Update(Option<String>, BTreeMap<String, String>),
    MarkUnread,
    Clear,
    ClearAgent {
        live: bool,
    },
    /// When, and the agent that asked for it.
    Archive(String, Option<String>),
    Detach,
    Restore(String),
    RestoreBeforeWorkspaceActivation(String),
}

impl Mutation {
    fn apply(&self, record: &mut StoredAgentRecord) -> bool {
        match self {
            Self::Metadata(patch) => {
                for (key, value) in patch {
                    if value.is_null() {
                        record.metadata.remove(key);
                    } else {
                        record.metadata.insert(key.clone(), value.clone());
                    }
                }
                record.updated_at = next_updated_at(record);
            }
            Self::Update(title, labels) => {
                if let Some(title) = title {
                    record.title = StoredOptionalNullable::Value(title.clone());
                }
                record.labels.extend(labels.clone());
                record.updated_at = next_updated_at(record);
            }
            Self::MarkUnread => {
                let Some(reason) = unread_reason(record) else {
                    return false;
                };
                let now = next_updated_at(record);
                set_attention(record, Some(reason), &now);
                record.updated_at = now;
            }
            Self::Clear | Self::ClearAgent { .. } => {
                let eligible = match self {
                    Self::ClearAgent { live } => agent_clearable(record, *live),
                    _ => clearable(record),
                };
                if !eligible {
                    return false;
                }
                let now = next_updated_at(record);
                set_attention(record, None, &now);
                record.updated_at = now;
            }
            Self::Detach => {
                record.labels.retain(|key, _| {
                    key != "paseo.parent-agent-id" && !key.starts_with("paseo.open-agent-tab.")
                });
                record.updated_at = next_updated_at(record);
            }
            Self::Archive(stamp, _) if record.archived_at.as_option().is_none() => {
                record.archived_at = StoredOptionalNullable::Value(stamp.clone());
                if stamp > &record.updated_at {
                    record.updated_at.clone_from(stamp);
                }
                if matches!(record.last_status, Status::Running | Status::Initializing) {
                    record.last_status = Status::Idle;
                }
                set_attention(record, None, stamp);
            }
            Self::Restore(stamp) | Self::RestoreBeforeWorkspaceActivation(stamp)
                if record.archived_at.as_option() == Some(stamp) =>
            {
                record.archived_at = StoredOptionalNullable::Null;
                record.updated_at = iso8601_utc_now();
            }
            _ => return false,
        }
        true
    }
}

impl AgentService {
    async fn workspace_records(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<StoredAgentRecord>, String> {
        let storage = self.inner.storage.clone();
        let id = workspace_id.to_owned();
        caller::spawn_blocking(move || storage.list_by_workspace(&id))
            .await
            .map_err(|error| error.to_string())?
            .map_err(io_error_message)
    }

    pub(crate) async fn mark_workspace_unread(&self, workspace_id: &str) -> Result<String, String> {
        let records = self.workspace_records(workspace_id).await?;
        let agents: HashMap<_, _> = records
            .iter()
            .filter(|record| visible(record))
            .map(|record| (record.id.as_str(), record))
            .collect();
        let id = {
            let state = self.inner.state.lock().await;
            agents
                .values()
                .filter(|record| unread_reason(record).is_some())
                .filter(|record| !has_pending_permissions(&state, &record.id))
                .filter(|record| {
                    workspace_root(record, &agents).is_some_and(|root| root.id == record.id)
                })
                .min_by(|a, b| {
                    b.updated_at
                        .cmp(&a.updated_at)
                        .then_with(|| a.id.cmp(&b.id))
                })
                .map(|record| record.id.clone())
                .ok_or_else(|| {
                    format!("Workspace has no read agent to mark unread: {workspace_id}")
                })?
        };
        if !self
            .mutate_workspace_agent(workspace_id, &id, Mutation::MarkUnread)
            .await?
        {
            return Err(format!("Agent is no longer settled and read: {id}"));
        }
        Ok(id)
    }

    pub(crate) async fn clear_workspace_attention(
        &self,
        workspace_id: &str,
        cleared_agent_ids: &mut Vec<String>,
    ) -> Result<(), String> {
        for record in self
            .workspace_records(workspace_id)
            .await?
            .into_iter()
            .filter(clearable)
        {
            if self
                .mutate_workspace_agent(workspace_id, &record.id, Mutation::Clear)
                .await?
            {
                cleared_agent_ids.push(record.id);
            }
        }
        Ok(())
    }

    pub(super) async fn clear_selected_agent(&self, agent_id: &str) -> Result<(), String> {
        let live = self.inner.state.lock().await.live.contains_key(agent_id);
        if let Some(record) = lookup_agent_record(&self.inner, agent_id).await?
            && agent_clearable(&record, live)
        {
            self.mutate_agent(None, agent_id, Mutation::ClearAgent { live })
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn archive_workspace_agents(
        &self,
        workspace_id: &str,
        archived_at: &str,
    ) -> Result<(), String> {
        for record in self.workspace_records(workspace_id).await? {
            if record.archived_at.as_option().is_none() {
                self.mutate_workspace_agent(
                    workspace_id,
                    &record.id,
                    Mutation::Archive(archived_at.to_owned(), None),
                )
                .await?;
            }
        }
        // A concurrent storage deletion can make update_with return no record.
        // Fail closed if any agent is still active after the lifecycle mutations.
        if self
            .workspace_records(workspace_id)
            .await?
            .iter()
            .any(|record| record.archived_at.as_option().is_none())
        {
            return Err(format!(
                "Agent teardown incomplete for workspace {workspace_id}"
            ));
        }
        Ok(())
    }

    // During undo, the placement stays archived until all agent writes commit.
    // Re-read active records to include agents restored by an interrupted attempt.
    pub(crate) async fn publish_active_workspace_agents(&self, id: &str) -> Result<(), String> {
        for record in self.workspace_records(id).await? {
            if record.archived_at.as_option().is_none() {
                broadcast_agent_upsert(self.inner.clone(), record, None).await;
            }
        }
        Ok(())
    }

    pub(super) async fn restore_for_refresh(&self, id: &str, stamp: String) -> Result<(), String> {
        self.mutate_agent(None, id, Mutation::Restore(stamp))
            .await?;
        Ok(())
    }

    pub(crate) async fn restore_workspace_agents(
        &self,
        workspace_id: &str,
        archived_at: &str,
        allow_legacy: bool,
        defer_publish: bool,
    ) -> Result<(), String> {
        let records = self.workspace_records(workspace_id).await?;
        let legacy = allow_legacy
            && !records.iter().any(|record| {
                record
                    .archived_at
                    .as_option()
                    .is_some_and(|stamp| stamp == archived_at)
            });
        for record in records {
            let Some(stamp) = record.archived_at.into_option() else {
                continue;
            };
            // Pre-0.15.3 archives used separate timestamps, up to one minute apart.
            let within_minute = || {
                iso8601_to_unix_ms(archived_at)
                    .zip(iso8601_to_unix_ms(&stamp))
                    .is_some_and(|(workspace, agent)| (0..=60_000).contains(&(workspace - agent)))
            };
            if stamp == archived_at || (legacy && within_minute()) {
                let mutation = if defer_publish {
                    Mutation::RestoreBeforeWorkspaceActivation(stamp)
                } else {
                    Mutation::Restore(stamp)
                };
                self.mutate_workspace_agent(workspace_id, &record.id, mutation)
                    .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn remove_agent(&self, agent_id: &str) -> Result<(), String> {
        let mutated = self.mutate_agent(None, agent_id, Mutation::Delete);
        mutated.await.map(drop)
    }

    pub(crate) async fn delete_agent(
        &self,
        ctx: &SessionContext,
        request_id: String,
        agent_id: String,
    ) {
        let service = self.clone();
        let id = agent_id.clone();
        let result =
            caller::spawn(async move { service.mutate_agent(None, &id, Mutation::Delete).await })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
        match result {
            Ok(_) => {
                ctx.send_session(SessionOutboundMessage::AgentDeleted {
                    payload: Box::new(paseo_protocol::AgentDeletedPayload {
                        request_id,
                        agent_id,
                    }),
                })
                .await
            }
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("delete_agent_request".into()),
                    format!("Request failed: {error}"),
                    Some("handler_error".into()),
                )
                .await
            }
        };
    }

    /// `active` tells whether the agent worked when it was stopped.
    async fn delete_stopped_agent(
        &self,
        agent_id: &str,
        active: bool,
    ) -> Result<MutationOutcome, String> {
        let inner = &self.inner;
        let storage = inner.storage.clone();
        let id = agent_id.to_owned();
        let (record, messages) = with_agent_database(inner.paseo_home.clone(), move |database| {
            let record = storage.get(&id).map_err(io_error_message)?;
            storage.begin_delete(&id);
            let result = (|| {
                storage.flush().map_err(io_error_message)?;
                create_sqlite_timeline_backend(database)
                    .delete(&TimelineScope::root(id.clone()))
                    .map_err(|error| error.to_string())?;
                let messages = create_sqlite_agent_message_queue_store(database)
                    .clear_recipient(&id)
                    .map_err(|error| error.to_string())?;
                if record.is_some() {
                    storage.remove(&id).map_err(io_error_message)?;
                } else {
                    storage.abandon_delete(&id);
                }
                Ok((record, messages))
            })();
            if result.is_err() {
                storage.abandon_delete(&id);
            }
            result
        })
        .await?;
        let Some(record) = record else {
            return Ok(MutationOutcome::default());
        };
        subscriptions::closed(inner, &record, true, None, active, &messages).await;
        messaging::notify_undelivered(inner, &record, true, None, messages).await;
        note_agent_change(inner);
        broadcast_directory_update(inner, agent_id, None, None, None).await;
        if let Some(id) = record.workspace_id {
            inner.workspace_updates.publish_agent_status(&id).await;
        }
        Ok(MutationOutcome {
            changed: true,
            ..Default::default()
        })
    }

    pub(crate) async fn update_metadata(
        &self,
        ctx: &SessionContext,
        request: paseo_protocol::AgentMetadataUpdateRequest,
    ) {
        use paseo_protocol::{
            AgentMetadataUpdateRequest, AgentMetadataUpdateResponsePayload, RequiredNullable,
        };
        let AgentMetadataUpdateRequest {
            request_id,
            agent_id,
            patch,
        } = request;
        let result = if let Some(key) = patch.keys().find(|key| reserved_agent_metadata(key)) {
            Err(format!("Reserved metadata key: {key}"))
        } else {
            self.mutate_agent(None, &agent_id, Mutation::Metadata(patch))
                .await
                .and_then(|outcome| {
                    outcome
                        .metadata
                        .ok_or_else(|| format!("Agent not found: {agent_id}"))
                })
        };
        let accepted = result.is_ok();
        let (metadata, error) = match result {
            Ok(map) => (RequiredNullable::value(map), RequiredNullable::null()),
            Err(error) => (RequiredNullable::null(), RequiredNullable::value(error)),
        };
        ctx.send_session(SessionOutboundMessage::AgentMetadataUpdateResponse {
            payload: Box::new(AgentMetadataUpdateResponsePayload {
                request_id,
                agent_id,
                accepted,
                metadata,
                error,
            }),
        })
        .await;
    }

    pub(crate) async fn archive_agent(
        &self,
        ctx: &SessionContext,
        request_id: String,
        agent_id: String,
    ) {
        // Disconnecting drops the join handle but must not interrupt teardown or publication.
        let service = self.clone();
        let id = agent_id.clone();
        let result = caller::spawn(async move { service.archive_tree(&id, None).await })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result)
            .and_then(|outcome| {
                outcome
                    .archived_at
                    .ok_or_else(|| format!("Unknown agent '{agent_id}'"))
            });
        match result {
            Ok(archived_at) => {
                ctx.send_session(SessionOutboundMessage::AgentArchived {
                    payload: Box::new(paseo_protocol::AgentArchivedPayload {
                        request_id,
                        agent_id,
                        archived_at,
                    }),
                })
                .await;
            }
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("archive_agent_request".into()),
                    format!("Request failed: {error}"),
                    Some("handler_error".into()),
                )
                .await;
            }
        }
    }

    pub(crate) async fn update_agent(
        &self,
        ctx: &SessionContext,
        request_id: String,
        agent_id: String,
        name: Option<String>,
        labels: Option<BTreeMap<String, String>>,
    ) {
        let title = name
            .as_deref()
            .map(trim_javascript_whitespace)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let labels = labels.unwrap_or_default();
        let error = if title.is_none() && labels.is_empty() {
            Some("Nothing to update (provide name and/or labels)".to_owned())
        } else {
            let error = match self
                .mutate_agent(None, &agent_id, Mutation::Update(title, labels))
                .await
            {
                Ok(outcome) if outcome.changed => None,
                Ok(_) => Some(format!("Agent not found: {agent_id}")),
                Err(error) => Some(error),
            };
            if let Some(error) = &error {
                ctx.send_activity_log_error(format!("Failed to update agent: {error}"))
                    .await;
            }
            error
        };
        ctx.send_session(SessionOutboundMessage::UpdateAgentResponse {
            payload: Box::new(paseo_protocol::AgentActionAck {
                request_id,
                agent_id,
                accepted: error.is_none(),
                error: error.map_or_else(
                    paseo_protocol::RequiredNullable::null,
                    paseo_protocol::RequiredNullable::value,
                ),
                notice: paseo_protocol::OptionalNullable::Missing,
            }),
        })
        .await;
    }

    async fn archive_tree(
        &self,
        id: &str,
        actor: Option<String>,
    ) -> Result<MutationOutcome, String> {
        let stamp = iso8601_utc_now();
        let root = self
            .mutate_agent(None, id, Mutation::Archive(stamp.clone(), actor.clone()))
            .await?;
        if !root.changed {
            return Ok(root);
        }
        // Never hold a parent's lifecycle lock while retiring a child.
        let records = load_agent_records(self.inner.clone()).await?;
        let mut children = HashMap::<_, Vec<_>>::new();
        for record in &records {
            if record.archived_at.as_option().is_none()
                && let Some(parent) = parent_id(record)
            {
                children.entry(parent).or_default().push(record);
            }
        }
        let mut pending: Vec<_> = records.iter().filter(|r| r.id == id).collect();
        // Removing each adjacency list bounds traversal even for cyclic labels.
        while let Some(parent) = pending.pop() {
            for child in children.remove(parent.id.as_str()).unwrap_or_default() {
                let cross_workspace = matches!((&parent.workspace_id, &child.workspace_id), (Some(a), Some(b)) if a != b);
                if cross_workspace
                    || child.labels.iter().any(|(key, value)| {
                        key.starts_with("paseo.open-agent-tab.") && value == "true"
                    })
                {
                    self.mutate_agent(None, &child.id, Mutation::Detach).await?;
                } else if self
                    .mutate_agent(
                        None,
                        &child.id,
                        Mutation::Archive(stamp.clone(), actor.clone()),
                    )
                    .await?
                    .changed
                {
                    pending.push(child);
                }
            }
        }
        Ok(root)
    }

    pub(crate) async fn archive_for_tool(
        &self,
        id: &str,
        actor: Option<String>,
    ) -> Result<(), String> {
        self.archive_tree(id, actor)
            .await?
            .archived_at
            .ok_or_else(|| format!("Agent {id} not found"))?;
        Ok(())
    }

    pub(crate) async fn update_for_tool(
        &self,
        id: &str,
        name: Option<String>,
        labels: BTreeMap<String, String>,
    ) -> Result<(), String> {
        let title = name
            .as_deref()
            .map(trim_javascript_whitespace)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if title.is_some() || !labels.is_empty() {
            let outcome = self
                .mutate_agent(None, id, Mutation::Update(title, labels))
                .await?;
            if !outcome.changed {
                return Err(format!("Agent {id} not found"));
            }
        }
        Ok(())
    }

    pub(crate) async fn retire_for_tool(&self, agent_id: &str) -> Result<(), String> {
        let lifecycle = agent_lifecycle_lock(self.inner.clone(), agent_id).await;
        let guard = lifecycle.lock().await;
        self.retire_session_locked(agent_id).await;
        let closed =
            publish_terminal_status(self.inner.clone(), agent_id, Status::Closed, None).await;
        drop(guard);
        release_agent_lifecycle_lock(self.inner.clone(), agent_id, &lifecycle).await;
        closed
            .then_some(())
            .ok_or_else(|| format!("Failed to close agent {agent_id}"))
    }

    async fn retire_session_locked(&self, agent_id: &str) {
        let inner = &self.inner;
        if let Some(ctx) = inner.paseo_mcp.get() {
            ctx.plugin_tools.detach(agent_id).await;
        }
        let session = inner
            .sessions
            .lock()
            .await
            .get(agent_id)
            .map(|s| (s.commands.clone(), s.generation, s.torn_down.clone()));
        if let Some((commands, generation, torn_down)) = session {
            // Let the actor finish pending writes before stamping the record.
            let _ = commands.send(SessionCommand::Retire(None)).await;
            wait_for_session_teardown(inner, agent_id, generation, torn_down).await;
            plugin_events::closed(inner, agent_id).await;
        }
    }

    async fn mutate_workspace_agent(
        &self,
        workspace_id: &str,
        agent_id: &str,
        mutation: Mutation,
    ) -> Result<bool, String> {
        self.mutate_agent(Some(workspace_id), agent_id, mutation)
            .await
            .map(|outcome| outcome.changed)
    }

    async fn mutate_agent(
        &self,
        workspace_id: Option<&str>,
        agent_id: &str,
        mutation: Mutation,
    ) -> Result<MutationOutcome, String> {
        let inner = &self.inner;
        let lifecycle = agent_lifecycle_lock(inner.clone(), agent_id).await;
        let guard = lifecycle.lock().await;
        let result = self
            .mutate_in_lifecycle(workspace_id, agent_id, mutation)
            .await;
        let mut state = inner.state.lock().await;
        let closed = state.subscriptions.stop_closing(agent_id);
        drop(state);
        if closed {
            note_agent_change(inner);
        }
        drop(guard);
        release_agent_lifecycle_lock(inner.clone(), agent_id, &lifecycle).await;
        result
    }

    async fn mutate_in_lifecycle(
        &self,
        workspace_id: Option<&str>,
        agent_id: &str,
        mutation: Mutation,
    ) -> Result<MutationOutcome, String> {
        let inner = &self.inner;
        let mut active = false;
        if matches!(mutation, Mutation::Archive(..) | Mutation::Delete) {
            active = subscriptions::closing(inner, agent_id).await;
            if let Some(watches) = inner
                .paseo_mcp
                .get()
                .and_then(|ctx| ctx.workspace.change_requests.upgrade())
            {
                watches.remove_agent(agent_id).await;
            }
            self.retire_session_locked(agent_id).await;
            if matches!(mutation, Mutation::Delete) {
                return self.delete_stopped_agent(agent_id, active).await;
            }
        } else if matches!(mutation, Mutation::MarkUnread | Mutation::Clear)
            && has_pending_permissions(&*inner.state.lock().await, agent_id)
        {
            return Ok(MutationOutcome::default());
        }
        if let Mutation::Restore(stamp) | Mutation::RestoreBeforeWorkspaceActivation(stamp) =
            &mutation
            && let Some(record) = lookup_agent_record(inner, agent_id).await?
            && record.archived_at.as_option() == Some(stamp)
        {
            provider_archive::sync(inner, &record, false).await?;
        }
        let storage = inner.storage.clone();
        let agent_id = agent_id.to_owned();
        let defer_publication = matches!(mutation, Mutation::RestoreBeforeWorkspaceActivation(_));
        let archive = matches!(mutation, Mutation::Archive(..));
        let actor = match &mutation {
            Mutation::Archive(_, actor) => actor.clone(),
            _ => None,
        };
        let publish_status = workspace_id.is_none()
            && matches!(
                mutation,
                Mutation::Archive(..) | Mutation::ClearAgent { .. }
            );
        let workspace_id = workspace_id.map(str::to_owned);
        let (updated, outcome) = caller::spawn_blocking(move || {
            let mut outcome = MutationOutcome::default();
            storage
                .update_with(&agent_id, |record| {
                    if workspace_id.is_none() || record.workspace_id == workspace_id {
                        outcome.changed = mutation.apply(record);
                        if matches!(mutation, Mutation::Metadata(_)) {
                            outcome.metadata = Some(record.metadata.clone().into_iter().collect());
                        }
                        outcome.archived_at = record.archived_at.as_option().cloned();
                    }
                })
                .map(|record| (record.filter(|_| outcome.changed), outcome))
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(io_error_message)?;
        if let Some(record) = updated
            && !defer_publication
        {
            if archive {
                // What waited for the agent must not bring it back.
                let cleared = queue_sync::mutate(inner, &record.id, |store, recipient| {
                    store.clear_recipient(recipient)
                });
                let actor = actor.as_deref();
                let cleared = cleared.await;
                let dropped = cleared.as_deref().unwrap_or_default();
                subscriptions::closed(inner, &record, false, actor, active, dropped).await;
                match cleared {
                    Ok(messages) => {
                        messaging::notify_undelivered(inner, &record, false, actor, messages).await;
                    }
                    Err(error) => {
                        tracing::warn!(%error, agent_id = %record.id, "Failed to clear the queue of an archived agent");
                    }
                }
                plugin_events::archived(inner, &record);
                // Best effort: it only reports what failed.
                let _ = provider_archive::sync(inner, &record, true).await;
            }
            if archive
                && let Some(service) = inner.schedules.get().and_then(Weak::upgrade)
                && let Err(error) = service.agent_archived(&record.id).await
            {
                tracing::warn!(%error, agent_id = %record.id, "Failed to complete archived agent schedules");
            }
            let workspace = record.workspace_id.clone();
            broadcast_agent_upsert(inner.clone(), record, None).await;
            if publish_status && let Some(id) = workspace {
                inner.workspace_updates.publish_agent_status(&id).await;
            }
        }
        Ok(outcome)
    }
}

fn has_pending_permissions(state: &AgentServiceState, agent_id: &str) -> bool {
    state
        .live
        .get(agent_id)
        .is_some_and(|live| !live.pending_permissions.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "2026-11-16T00:00:00.000Z";
    const FINISH: &str = "2026-11-16T00:00:01.000Z";

    fn agent(id: &str) -> StoredAgentRecord {
        let mut agent = StoredAgentRecord::minimal(id, "claude", "/tmp/checkout", START);
        agent.workspace_id = Some("workspace".to_owned());
        agent
    }

    #[test]
    fn attention_follows_turn_transitions_and_preserves_permissions() {
        let mut record = agent("turn");
        apply_status(&mut record, Status::Idle, START);
        assert_eq!(bucket(&record), WorkspaceStatus::Done);
        apply_status(&mut record, Status::Running, START);
        apply_status(&mut record, Status::Idle, FINISH);
        assert_eq!(bucket(&record), WorkspaceStatus::Attention);
        let timestamp = record.attention_timestamp.clone();
        apply_status(&mut record, Status::Running, FINISH);
        assert!(apply_status(&mut record, Status::Idle, START));
        assert_eq!(record.attention_timestamp, timestamp);
        assert!(apply_status(&mut record, Status::Error, FINISH));
        assert!(!apply_status(&mut record, Status::Error, START));
        assert_eq!(bucket(&record), WorkspaceStatus::Failed);
        assert!(Mutation::Clear.apply(&mut record));
        assert_eq!(bucket(&record), WorkspaceStatus::Done);
        assert!(Mutation::MarkUnread.apply(&mut record));
        assert_eq!(bucket(&record), WorkspaceStatus::Failed);
        set_attention(&mut record, Some(Reason::Permission), FINISH);
        assert!(!Mutation::Clear.apply(&mut record));
        assert!(!Mutation::MarkUnread.apply(&mut record));
        assert_eq!(bucket(&record), WorkspaceStatus::NeedsInput);
    }

    #[test]
    fn selected_agent_clear_acknowledges_permission_and_skips_archived_or_internal_storage() {
        let mut record = agent("selected");
        set_attention(&mut record, Some(Reason::Permission), START);
        let stored = Mutation::ClearAgent { live: false };
        let live = Mutation::ClearAgent { live: true };
        record.internal = Some(true);
        assert!(!stored.apply(&mut record));
        record.internal = Some(false);
        record.archived_at = StoredOptionalNullable::Value(FINISH.into());
        assert!(!stored.apply(&mut record));
        assert!(!live.apply(&mut record));
        record.archived_at = StoredOptionalNullable::Null;
        assert!(!Mutation::Clear.apply(&mut record));
        assert!(live.apply(&mut record));
        assert_eq!(record.requires_attention, Some(false));
        assert!(record.attention_reason.is_null());
        assert!(record.attention_timestamp.is_null());
        assert!(record.updated_at.as_str() > START);
        assert!(!stored.apply(&mut record));
        set_attention(&mut record, Some(Reason::Error), FINISH);
        assert!(stored.apply(&mut record));
    }

    #[test]
    fn workspace_status_uses_foreground_roots_and_running_descendants() {
        let home = tempfile::tempdir().unwrap();
        let storage = AgentStorage::new(home.path().join("agents"));
        let status = || {
            workspace_statuses(&storage)
                .unwrap()
                .remove("workspace")
                .unwrap()
        };
        let mut root = agent("root");
        set_attention(&mut root, Some(Reason::Finished), FINISH);
        storage.upsert(root.clone()).unwrap();
        let mut child = agent("child");
        child
            .labels
            .insert("paseo.parent-agent-id".into(), " root ".into());
        set_attention(&mut child, Some(Reason::Permission), FINISH);
        storage.upsert(child.clone()).unwrap();
        let mut background = agent("background");
        background.background = Some(true);
        set_attention(&mut background, Some(Reason::Permission), FINISH);
        storage.upsert(background).unwrap();
        assert_eq!(status(), (WorkspaceStatus::Attention, FINISH.to_owned()));
        child.last_status = Status::Running;
        storage.upsert(child.clone()).unwrap();
        assert_eq!(status().0, WorkspaceStatus::Running);
        set_attention(&mut root, Some(Reason::Error), FINISH);
        storage.upsert(root.clone()).unwrap();
        assert_eq!(status().0, WorkspaceStatus::Failed);
        root.workspace_id = Some("sibling".into());
        storage.upsert(root.clone()).unwrap();
        assert_eq!(status().0, WorkspaceStatus::NeedsInput);
        root.workspace_id = Some("workspace".into());
        root.labels
            .insert("paseo.parent-agent-id".into(), "child".into());
        storage.upsert(root).unwrap();
        assert!(workspace_statuses(&storage).unwrap().is_empty());
    }

    #[test]
    fn archive_keeps_a_newer_update_and_restores_only_the_matching_stamp() {
        let mut record = agent("archived");
        record.last_status = Status::Running;
        record.updated_at = FINISH.into();
        set_attention(&mut record, Some(Reason::Permission), FINISH);
        assert!(Mutation::Archive(START.into(), None).apply(&mut record));
        assert_eq!(record.last_status, Status::Idle);
        assert_eq!(record.updated_at, FINISH);
        assert_eq!(record.requires_attention, Some(false));
        assert!(record.attention_reason.is_null());
        assert!(record.attention_timestamp.is_null());
        assert!(!Mutation::Restore(FINISH.into()).apply(&mut record));
        assert!(Mutation::Restore(START.into()).apply(&mut record));
        assert!(record.archived_at.is_null());
    }
}
