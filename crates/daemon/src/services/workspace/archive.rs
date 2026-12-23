//! Per-workspace archive/undo ordering, including cancellation before disk removal.
//! The operation belongs to the daemon, so disconnecting cannot interrupt teardown.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, FutureExt, Shared};
use paseo_core::bounded_command::run_bounded_discarding_output;
use paseo_core::paseo_config::load_paseo_config;
use paseo_core::paths::normalize_path_for_identity;
use paseo_core::registry::{WorkspaceKind, WorkspaceRecord};
use paseo_core::workspace_provisioning::{
    has_paseo_worktree_metadata, is_paseo_owned_worktree_path,
};
use paseo_protocol::{
    ArchiveWorkspaceDirectoryLeftBehind, ArchiveWorkspaceResponsePayload, CheckoutError,
    CheckoutErrorCode, PaseoWorktreeArchiveRequestPayload, PaseoWorktreeArchiveResponsePayload,
    PaseoWorktreeArchiveScope, ProjectRemoveBlockedWorkspace, RequiredNullable,
    SessionOutboundMessage, WorkspaceArchiveUndoResponsePayload, WorkspaceArchiveWarning,
    WorkspaceUpdateKind,
};

use super::archive_checks::{ArchiveChecks, summary};
use super::{
    SessionContext, WorkspaceService, backing, empty_projects_from_records, iso8601_utc_now,
};
use crate::services::{DaemonServices, agent::AgentService, plugin::lifecycle};
use tokio::sync::{OwnedMutexGuard, watch};

// Pre-stamp archives have only archivedAt, which may differ across agents.
pub(super) const ARCHIVE_MARKER: &str = "paseo.workspaceArchiveStamp";

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ArchiveAction {
    Archive {
        force: bool,
    },
    Auto,
    /// The directory was deleted outside Paseo.
    Missing,
    Undo,
    Recover,
}

#[derive(Default)]
struct ArchiveOptions {
    teardown: Vec<TeardownTarget>,
    merged_url: Option<String>,
    /// What an archive without `force` checks. None when the caller already did.
    checks: Option<ArchiveChecks>,
    /// The agent that asks, which may archive the workspace it runs in.
    actor: Option<String>,
}

#[derive(Clone)]
enum Outcome {
    Archived {
        at: String,
        removed: bool,
        left: Option<ArchiveWorkspaceDirectoryLeftBehind>,
    },
    /// The checks found something to lose. Nothing was changed.
    Blocked(Vec<WorkspaceArchiveWarning>),
    Canceled(String),
    Restored,
}

/// How far removing a project with its workspaces got.
#[derive(Default)]
pub(crate) struct ProjectRemoval {
    pub(crate) removed: Vec<String>,
    /// The project itself is gone.
    pub(crate) unregistered: bool,
    pub(crate) error: Option<String>,
    pub(crate) blocked: Option<Vec<ProjectRemoveBlockedWorkspace>>,
}

type Completion = Shared<BoxFuture<'static, Result<Outcome, String>>>;

struct Operation {
    action: ArchiveAction,
    canceled: Arc<AtomicBool>,
    done: Completion,
}

#[derive(Default)]
pub(super) struct ArchiveOperations {
    pending: Mutex<HashMap<String, Operation>>,
    started: Mutex<HashMap<String, String>>,
    pub(super) checkouts: super::KeyedLocks,
    creations: Mutex<Vec<(String, watch::Receiver<()>)>>,
}

impl ArchiveOperations {
    pub(super) async fn wait_for_archive(&self, id: &str) {
        let pending = self
            .pending
            .lock()
            .expect("archive queue poisoned")
            .get(id)
            .map(|op| op.done.clone());
        if let Some(done) = pending {
            let _ = done.await;
        }
    }

    /// Waits for an undo or a recovery that is running.
    pub(super) async fn wait_for_recovery(&self, id: &str) {
        let pending = self
            .pending
            .lock()
            .expect("archive queue poisoned")
            .get(id)
            .filter(|op| matches!(op.action, ArchiveAction::Undo | ArchiveAction::Recover))
            .map(|op| op.done.clone());
        if let Some(done) = pending {
            let _ = done.await;
        }
    }

    async fn lock_checkout(&self, record: &WorkspaceRecord) -> Result<OwnedMutexGuard<()>, String> {
        let path = record
            .worktree_root
            .clone()
            .unwrap_or_else(|| record.cwd.clone());
        let key = tokio::task::spawn_blocking(move || normalize_path_for_identity(&path))
            .await
            .map_err(|e| e.to_string())?;
        Ok(self.checkouts.lock(key).await)
    }

    // Register before reading an explicit workspace or publishing a new one.
    // Dropping the sender signals completion, including task cancellation.
    pub(super) fn track_creation(&self, id: &str) -> watch::Sender<()> {
        let (sender, receiver) = watch::channel(());
        let mut creations = self.creations.lock().expect("agent creations poisoned");
        creations.retain(|(_, old)| old.has_changed().is_ok());
        creations.push((id.to_owned(), receiver));
        sender
    }

    async fn drain_prior_creations(&self, id: &str) {
        let pending: Vec<_> = self
            .creations
            .lock()
            .expect("agent creations poisoned")
            .iter()
            .filter(|(target, _)| target == id)
            .map(|(_, done)| done.clone())
            .collect();
        for mut done in pending {
            let _ = done.changed().await;
        }
    }

    pub(super) fn archiving_at(&self, id: &str) -> Option<String> {
        self.started
            .lock()
            .expect("archive state poisoned")
            .get(id)
            .cloned()
    }

    fn enqueue(
        &self,
        workspace: WorkspaceService,
        agents: AgentService,
        connection: u64,
        id: String,
        action: ArchiveAction,
        options: ArchiveOptions,
    ) -> Completion {
        let mut pending = self.pending.lock().expect("archive queue poisoned");
        let previous = pending.get(&id);
        if let Some(current) = previous {
            if current.action == action {
                return current.done.clone();
            }
            if matches!(
                (current.action, action),
                (ArchiveAction::Archive { .. }, ArchiveAction::Archive { .. })
            ) {
                return futures_util::future::ready(Err(
                    "An archive with different force settings is already running.".to_owned(),
                ))
                .boxed()
                .shared();
            }
            if action == ArchiveAction::Undo {
                current.canceled.store(true, Ordering::Release);
            }
        }
        let previous = previous.map(|op| op.done.clone());
        let canceled = Arc::new(AtomicBool::new(false));
        let token = Arc::clone(&canceled);
        let key = id.clone();
        let task = tokio::spawn(async move {
            let interrupted = match previous {
                Some(done) => match done.await {
                    Ok(Outcome::Canceled(stamp)) => Some(stamp),
                    _ => None,
                },
                None => None,
            };

            // Workspace lane first, then the normalized backing checkout. Read
            // the target again inside the gate after any sibling operation.
            let result = async {
                if action == ArchiveAction::Recover
                    && let paseo_protocol::WorkspaceRecoveryState::Unavailable { message, .. } =
                        workspace.recovery_state(&key).await
                {
                    return Err(message);
                }
                let record = workspace.record(&key, true).await?;
                let _checkout = workspace.inner.archives.lock_checkout(&record).await?;
                match action {
                    ArchiveAction::Archive { .. }
                    | ArchiveAction::Auto
                    | ArchiveAction::Missing => {
                        workspace
                            .archive(&agents, &key, connection, action, token.clone(), options)
                            .await
                    }
                    ArchiveAction::Undo | ArchiveAction::Recover => {
                        workspace.restore(&agents, &key, interrupted, action).await
                    }
                }
            }
            .await;
            let mut pending = workspace
                .inner
                .archives
                .pending
                .lock()
                .expect("archive queue poisoned");
            if pending
                .get(&key)
                .is_some_and(|op| Arc::ptr_eq(&op.canceled, &token))
            {
                pending.remove(&key);
            }
            result
        });
        let done = task
            .map(|result| result.unwrap_or_else(|error| Err(error.to_string())))
            .boxed()
            .shared();
        pending.insert(
            id,
            Operation {
                action,
                canceled,
                done: done.clone(),
            },
        );
        done
    }
}

impl super::WorkspaceUpdatePublisher {
    /// `actor` is the agent whose turn ended the workspace's work.
    pub(crate) async fn auto_archive_workspace(
        &self,
        agents: AgentService,
        id: String,
        actor: Option<String>,
    ) {
        self.enqueue_automatic(agents, id, None, actor).await;
    }

    pub(crate) async fn enqueue_automatic(
        &self,
        agents: AgentService,
        id: String,
        merged_url: Option<String>,
        actor: Option<String>,
    ) {
        let action = if merged_url.is_some() {
            ArchiveAction::Archive { force: false }
        } else {
            ArchiveAction::Auto
        };
        let workspace = WorkspaceService {
            agents: None,
            inner: self.inner.clone(),
        };
        match self
            .inner
            .archives
            .enqueue(
                workspace,
                agents,
                0,
                id.clone(),
                action,
                ArchiveOptions {
                    merged_url,
                    checks: Some(ArchiveChecks::All),
                    actor,
                    ..Default::default()
                },
            )
            .await
        {
            Err(error) => {
                tracing::warn!(%error, workspace_id = %id, "Failed to auto-archive workspace")
            }
            Ok(Outcome::Archived {
                left: Some(left), ..
            }) => {
                tracing::warn!(workspace_id = %id, reason = %left.reason, "Auto-archive left worktree on disk")
            }
            Ok(Outcome::Blocked(warnings)) => {
                tracing::warn!(workspace_id = %id, warnings = %summary(&warnings), "Skipped auto-archive because archive checks returned warnings")
            }
            _ => {}
        }
    }
}

impl super::WorkspaceUpdatePublisher {
    pub(super) async fn archive_missing(&self, agents: AgentService, id: String) {
        let workspace = WorkspaceService {
            agents: None,
            inner: self.inner.clone(),
        };
        let outcome = self
            .inner
            .archives
            .enqueue(
                workspace,
                agents,
                0,
                id.clone(),
                ArchiveAction::Missing,
                ArchiveOptions::default(),
            )
            .await;
        match outcome {
            Ok(Outcome::Archived { .. }) => {
                tracing::info!(workspace_id = %id, "Archived a workspace whose directory is gone");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, workspace_id = %id, "Failed to archive a workspace whose directory is gone");
            }
        }
    }
}

impl WorkspaceService {
    pub(super) async fn archive_paseo(
        &self,
        ctx: &SessionContext,
        agents: AgentService,
        request: PaseoWorktreeArchiveRequestPayload,
    ) -> PaseoWorktreeArchiveResponsePayload {
        let mut response = PaseoWorktreeArchiveResponsePayload {
            request_id: request.request_id.clone(),
            success: false,
            removed_agents: Some(Vec::new()),
            removed_directory: None,
            directory_left_behind: None,
            warnings: None,
            error: RequiredNullable::null(),
        };
        let action = ArchiveAction::Archive {
            force: request.force.unwrap_or(false),
        };
        let inner = self.inner.clone();
        let result = async {
            let (records, mut targets, removed_agents) = tokio::task::spawn_blocking(move || {
                let active = inner.workspaces.list_active().map_err(archive_error)?;
                let records = archive_targets(&inner.paseo_home, active, &request)?;
                let mut ids = Vec::new();
                let mut targets: Vec<TeardownTarget> = Vec::new();
                for record in &records {
                    ids.push(record.workspace_id.clone());
                    let target = TeardownTarget::of(record);
                    if !targets.iter().any(|known| known.cwd == target.cwd) {
                        targets.push(target);
                    }
                }
                let removed_agents = inner
                    .agents
                    .list_active()
                    .map_err(archive_error)?
                    .into_iter()
                    .filter(|agent| {
                        agent
                            .workspace_id
                            .as_ref()
                            .is_some_and(|id| ids.contains(id))
                    })
                    .map(|agent| agent.id)
                    .collect();
                Ok::<_, CheckoutError>((records, targets, removed_agents))
            })
            .await
            .map_err(archive_error)??;
            let ids: Vec<_> = records.iter().map(|r| r.workspace_id.clone()).collect();
            if action == (ArchiveAction::Archive { force: false }) {
                // Ask about all of them before the first one goes.
                let warnings = self
                    .archive_warnings(&agents, &records, &ids, ctx.archive_checks(), None)
                    .await;
                if !warnings.is_empty() {
                    let message = summary(&warnings);
                    response.warnings = Some(warnings);
                    return Err(CheckoutError {
                        code: CheckoutErrorCode::NotAllowed,
                        message,
                    });
                }
            }
            let mut removed_directory = false;
            let mut ids = ids.into_iter().peekable();
            while let Some(id) = ids.next() {
                // Only the final target can remove the shared checkout.
                let teardown = if ids.peek().is_none() {
                    std::mem::take(&mut targets)
                } else {
                    Vec::new()
                };
                let outcome = self
                    .inner
                    .archives
                    .enqueue(
                        WorkspaceService {
                            inner: self.inner.clone(),
                            agents: None,
                        },
                        agents.clone(),
                        match ctx.archive_checks() {
                            ArchiveChecks::All => 0,
                            ArchiveChecks::Plugins => ctx.connection_id(),
                        },
                        id,
                        action,
                        ArchiveOptions {
                            teardown,
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(archive_error)?;
                match outcome {
                    Outcome::Archived { removed, left, .. } => {
                        removed_directory |= removed;
                        response.directory_left_behind = left;
                    }
                    Outcome::Canceled(_) => {
                        return Err(archive_error("Workspace archive was undone"));
                    }
                    Outcome::Blocked(warnings) => return Err(archive_error(summary(&warnings))),
                    Outcome::Restored => unreachable!("archive joined an undo"),
                }
            }
            response.removed_agents = Some(removed_agents);
            response.removed_directory = Some(removed_directory);
            Ok(())
        }
        .await;
        match result {
            Ok(()) => response.success = true,
            Err(error) => response.error = RequiredNullable::value(error),
        }
        response
    }

    pub(super) async fn recover(&self, connection: u64, id: String) -> Result<(), String> {
        let agents = self.agents.clone().ok_or("Agent service unavailable")?;
        self.inner
            .archives
            .enqueue(
                WorkspaceService {
                    agents: None,
                    inner: self.inner.clone(),
                },
                agents,
                connection,
                id,
                ArchiveAction::Recover,
                ArchiveOptions::default(),
            )
            .await
            .map(|_| ())
    }

    pub(crate) fn begin_archive(
        &self,
        services: Arc<DaemonServices>,
        ctx: SessionContext,
        workspace_id: String,
        request_id: String,
        action: ArchiveAction,
    ) {
        let done = self.inner.archives.enqueue(
            WorkspaceService {
                agents: None,
                inner: services.workspace.inner.clone(),
            },
            services.agent.clone(),
            ctx.connection_id(),
            workspace_id.clone(),
            action,
            ArchiveOptions {
                checks: Some(ctx.archive_checks()),
                ..Default::default()
            },
        );
        tokio::spawn(async move {
            let outcome = done.await;
            let message = match action {
                ArchiveAction::Recover => unreachable!("recovery uses its own response"),
                ArchiveAction::Undo => SessionOutboundMessage::WorkspaceArchiveUndoResponse {
                    payload: Box::new(WorkspaceArchiveUndoResponsePayload {
                        request_id,
                        workspace_id,
                        accepted: outcome.is_ok(),
                        error: outcome.err().into(),
                    }),
                },
                ArchiveAction::Archive { .. } | ArchiveAction::Auto | ArchiveAction::Missing => {
                    let mut reply = ArchiveWorkspaceResponsePayload {
                        workspace_id,
                        request_id,
                        error: RequiredNullable::null(),
                        archived_at: RequiredNullable::null(),
                        removed_directory: None,
                        directory_left_behind: None,
                        canceled: None,
                        warnings: None,
                    };
                    match outcome {
                        Ok(Outcome::Archived { at, removed, left }) => {
                            reply.archived_at = RequiredNullable::value(at);
                            reply.removed_directory = Some(removed);
                            reply.directory_left_behind = left;
                        }
                        Ok(Outcome::Canceled(_)) => {
                            reply.error =
                                RequiredNullable::value("Workspace archive was undone".to_owned());
                            reply.canceled = Some(true);
                        }
                        Ok(Outcome::Blocked(warnings)) => {
                            reply.error = RequiredNullable::value(summary(&warnings));
                            reply.warnings = Some(warnings);
                        }
                        Err(error) => reply.error = RequiredNullable::value(error),
                        Ok(Outcome::Restored) => unreachable!("archive joined an undo"),
                    }
                    SessionOutboundMessage::ArchiveWorkspaceResponse {
                        payload: Box::new(reply),
                    }
                }
            };
            ctx.send_session(message).await;
        });
    }

    pub(crate) async fn finish_archives(&self) {
        let pending: Vec<_> = self
            .inner
            .archives
            .pending
            .lock()
            .expect("archive queue poisoned")
            .values()
            .map(|op| op.done.clone())
            .collect();
        for done in pending {
            let _ = done.await;
        }
    }

    async fn archive(
        &self,
        agents: &AgentService,
        id: &str,
        connection: u64,
        action: ArchiveAction,
        canceled: Arc<AtomicBool>,
        options: ArchiveOptions,
    ) -> Result<Outcome, String> {
        let record = self.record(id, true).await?;
        let ArchiveOptions {
            teardown,
            merged_url,
            checks,
            actor,
        } = options;
        let missing = action == ArchiveAction::Missing;
        // Something may have archived it or made the directory again since it was found missing.
        if missing
            && (record.archived_at.as_option().is_some()
                || !self.inner.directory_is_gone(&record).await)
        {
            return Ok(Outcome::Blocked(Vec::new()));
        }
        let force = matches!(action, ArchiveAction::Archive { force: true });
        if !force && let Some(checks) = checks {
            let warnings = self
                .archive_warnings(
                    agents,
                    std::slice::from_ref(&record),
                    &[],
                    checks,
                    actor.as_deref(),
                )
                .await;
            if canceled.load(Ordering::Acquire) {
                return Ok(Outcome::Canceled(iso8601_utc_now()));
            }
            if !warnings.is_empty() {
                return Ok(Outcome::Blocked(warnings));
            }
        }
        let inner = Arc::clone(&self.inner);
        let (record, expected) = tokio::task::spawn_blocking(move || {
            if missing {
                return Ok((record, None));
            }
            // A client that shows warnings does not read the checkout status before it archives.
            let observed = (checks != Some(ArchiveChecks::All))
                .then(|| inner.git.checkout_observation(&record.cwd, connection))
                .flatten();
            let expected = backing::preflight(
                &inner.paseo_home,
                &inner.workspaces,
                &record,
                !force && teardown.is_empty(),
                observed.as_ref(),
            );
            // Auto-archive consumes a one-shot turn event. A failed safety check
            // must block removal (no expected checkout), but not record archival.
            let mut expected = match action {
                ArchiveAction::Auto => expected.unwrap_or(None),
                _ => expected?,
            };
            if let Some(checkout) = &mut expected {
                checkout.teardown = teardown;
            }
            Ok::<_, std::io::Error>((record, expected))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        if let Some(at) = record.archived_at.as_option().cloned() {
            // The workspace stamp bars new launches, but a crash may have
            // interrupted teardown. Finish it with the original undo stamp.
            self.finish_agent_archive(agents, id, &at).await?;
            return self
                .remove_backing(record, at, force, expected, canceled)
                .await;
        }
        let at = iso8601_utc_now();
        if canceled.load(Ordering::Acquire) {
            return Ok(Outcome::Canceled(at));
        }
        self.inner
            .archives
            .started
            .lock()
            .expect("archive state poisoned")
            .insert(id.to_owned(), at.clone());
        let publisher = self.update_publisher();
        publisher.publish_agent_status(id).await;
        let result = async {
            if canceled.load(Ordering::Acquire) {
                return Ok(Outcome::Canceled(at.clone()));
            }
            if missing {
                return self.archive_missing_record(id, &at).await;
            }
            let checked_head = expected.as_ref().map(|checkout| checkout.head.clone());
            let archived = self
                .archive_contents(agents, record, &at, checked_head, merged_url)
                .await?;
            self.remove_backing(archived, at.clone(), force, expected, canceled)
                .await
        }
        .await;
        self.inner
            .archives
            .started
            .lock()
            .expect("archive state poisoned")
            .remove(id);
        let current = self.record(id, true).await?;
        if current.archived_at.as_option().is_some() {
            self.publish_removals(
                &[current.workspace_id],
                current.project_id.as_deref(),
                false,
            )
            .await;
        } else {
            // A failed shutdown must not leave a visible workspace's agents archived.
            if result.is_err() {
                let _ = agents.restore_workspace_agents(id, &at, false, false).await;
            }
            publisher.publish_agent_status(id).await;
        }
        result
    }

    /// Agents and terminals stay: what they hold is not lost with the directory.
    async fn archive_missing_record(&self, id: &str, at: &str) -> Result<Outcome, String> {
        let registry = self.inner.workspaces.clone();
        let (key, stamp) = (id.to_owned(), at.to_owned());
        tokio::task::spawn_blocking(move || {
            registry.update_with(&key, |current| {
                current.updated_at = stamp.clone();
                current
                    .metadata
                    .insert(ARCHIVE_MARKER.into(), stamp.clone().into());
                current.archived_at = Some(stamp).into();
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        self.inner.scripts.stop_all(Some(id)).await;
        Ok(Outcome::Archived {
            at: at.to_owned(),
            removed: false,
            left: None,
        })
    }

    // Project unregister stops here. Only an ordinary workspace archive can
    // proceed to remove_backing, even for a daemon-managed worktree.
    async fn archive_contents(
        &self,
        agents: &AgentService,
        record: WorkspaceRecord,
        at: &str,
        checked_head: Option<String>,
        merged_url: Option<String>,
    ) -> Result<WorkspaceRecord, String> {
        let id = record.workspace_id.clone();
        let registry = self.inner.workspaces.clone();
        let stamp = at.to_owned();
        let previous = record.auto_archived_change_request_url.clone();
        let archived = tokio::task::spawn_blocking(move || {
            let head = checked_head.or_else(|| backing::head(&record));
            registry.update_with(&record.workspace_id, |current| {
                current.updated_at = stamp.clone();
                current
                    .metadata
                    .insert(ARCHIVE_MARKER.into(), stamp.clone().into());
                current.archived_at = Some(stamp).into();
                current.head = head;
                if merged_url.is_some() {
                    current.auto_archived_change_request_url = merged_url;
                }
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Workspace not found: {id}"))?;
        if let Err(error) = self.finish_agent_archive(agents, &id, at).await {
            let registry = self.inner.workspaces.clone();
            let key = id;

            tokio::task::spawn_blocking(move || {
                registry.update_with(&key, |current| {
                    current.metadata.remove(ARCHIVE_MARKER);
                    current.archived_at = None.into();
                    current.auto_archived_change_request_url = previous;
                })
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            return Err(error);
        }
        lifecycle::emit_workspace(&self.inner.paseo_home, "workspace.archive.after", &archived);
        Ok(archived)
    }

    pub(crate) async fn unregister_project(
        &self,
        agents: &AgentService,
        project_id: &str,
    ) -> Result<(Vec<String>, bool), String> {
        let inner = Arc::clone(&self.inner);
        let key = project_id.to_owned();
        let records = tokio::task::spawn_blocking(move || {
            // Registry removal is idempotent. Even with no project record,
            // upstream still archives any active workspaces matching the ID.
            let mut records = inner.workspaces.list_active()?;
            records.retain(|record| record.project_id.as_ref() == Some(&key));
            Ok::<_, std::io::Error>(records)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

        let at = iso8601_utc_now();
        let ids: Vec<_> = records
            .iter()
            .map(|record| record.workspace_id.clone())
            .collect();
        let started = &self.inner.archives.started;
        started
            .lock()
            .expect("archive state poisoned")
            .extend(ids.iter().map(|id| (id.clone(), at.clone())));
        let publisher = self.update_publisher();
        for id in &ids {
            publisher.publish_agent_status(id).await;
        }
        let mut archived = Vec::new();
        let result = async {
            for record in records {
                let _checkout = self.inner.archives.lock_checkout(&record).await?;
                let record = self
                    .archive_contents(agents, record, &at, None, None)
                    .await?;
                archived.push(record.workspace_id);
            }
            let projects = self.inner.projects.clone();
            let key = project_id.to_owned();
            tokio::task::spawn_blocking(move || projects.remove(&key))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        }
        .await;
        {
            let mut started = started.lock().expect("archive state poisoned");
            for id in &ids {
                started.remove(id);
            }
        }
        self.publish_removals(&archived, Some(project_id), matches!(result, Ok(true)))
            .await;
        // A partially failed unregister leaves the project and remaining
        // workspaces visible. Clear their transient archiving indicators.
        if let Some(failed) = ids.get(archived.len()) {
            let _ = agents
                .restore_workspace_agents(failed, &at, false, false)
                .await;
            for id in &ids[archived.len()..] {
                publisher.publish_agent_status(id).await;
            }
        }
        result.map(|removed| (archived, removed))
    }

    /// Archives the project's workspaces, deleting their worktrees, and then the project
    /// (upstream `archiveSet`). Stops at the first one that stays or leaves its directory.
    pub(crate) async fn remove_project(
        &self,
        agents: &AgentService,
        connection: u64,
        project_id: &str,
        force: bool,
    ) -> ProjectRemoval {
        let mut removal = ProjectRemoval::default();
        let registry = self.inner.workspaces.clone();
        let active = tokio::task::spawn_blocking(move || registry.list_active())
            .await
            .map_err(|e| e.to_string())
            .and_then(|active| active.map_err(|e| e.to_string()));
        let mut records = match active {
            Ok(active) => active,
            Err(error) => {
                removal.error = Some(error);
                return removal;
            }
        };
        records.retain(|record| record.project_id.as_deref() == Some(project_id));
        // A nested workspace goes before the one that contains it.
        records
            .sort_by_key(|record| std::cmp::Reverse(Path::new(&record.cwd).components().count()));
        let ids: Vec<_> = records.into_iter().map(|r| r.workspace_id).collect();
        if !force {
            let blocked: Vec<_> = self
                .inspect_archive(agents, &ids)
                .await
                .into_iter()
                .filter(|workspace| !workspace.warnings.is_empty())
                .map(|workspace| ProjectRemoveBlockedWorkspace {
                    workspace_id: workspace.workspace_id,
                    warnings: workspace.warnings,
                })
                .collect();
            if !blocked.is_empty() {
                removal.block(blocked);
                return removal;
            }
        }
        let at = iso8601_utc_now();
        self.inner
            .archives
            .started
            .lock()
            .expect("archive state poisoned")
            .extend(ids.iter().map(|id| (id.clone(), at.clone())));
        let publisher = self.update_publisher();
        for id in &ids {
            publisher.publish_agent_status(id).await;
        }
        for id in &ids {
            let service = WorkspaceService {
                agents: None,
                inner: self.inner.clone(),
            };
            let outcome = self
                .inner
                .archives
                .enqueue(
                    service,
                    agents.clone(),
                    connection,
                    id.clone(),
                    ArchiveAction::Archive { force },
                    ArchiveOptions {
                        checks: Some(ArchiveChecks::All),
                        ..Default::default()
                    },
                )
                .await;
            match outcome {
                Ok(Outcome::Archived { left, .. }) => {
                    removal.removed.push(id.clone());
                    removal.error = left.map(|left| {
                        format!(
                            "Couldn't delete {}: {}. The project was kept.",
                            left.path, left.reason
                        )
                    });
                }
                Ok(Outcome::Blocked(warnings)) => {
                    removal.block(vec![ProjectRemoveBlockedWorkspace {
                        workspace_id: id.clone(),
                        warnings,
                    }]);
                }
                Ok(Outcome::Canceled(_) | Outcome::Restored) => {
                    removal.error = Some("Workspace archive was undone".into());
                }
                Err(error) => removal.error = Some(error),
            }
            if removal.error.is_some() {
                break;
            }
        }
        {
            let mut started = self
                .inner
                .archives
                .started
                .lock()
                .expect("archive state poisoned");
            for id in &ids {
                started.remove(id);
            }
        }
        for id in ids.iter().filter(|id| !removal.removed.contains(id)) {
            publisher.publish_agent_status(id).await;
        }
        if removal.error.is_none() {
            match self.unregister_project(agents, project_id).await {
                Ok((archived, unregistered)) => {
                    removal.removed.extend(archived);
                    removal.unregistered = unregistered;
                }
                Err(error) => removal.error = Some(error),
            }
        }
        removal
    }

    async fn finish_agent_archive(
        &self,
        agents: &AgentService,
        id: &str,
        at: &str,
    ) -> Result<(), String> {
        self.inner.archives.drain_prior_creations(id).await;
        self.inner.scripts.stop_all(Some(id)).await;
        // Setup can open terminals, so it stops first.
        self.inner.setups.stop(id).await;
        self.inner.terminals.kill_workspace(id).await;
        agents.archive_workspace_agents(id, at).await
    }

    async fn remove_backing(
        &self,
        record: WorkspaceRecord,
        at: String,
        force: bool,
        expected: Option<backing::ArchiveCheckout>,
        canceled: Arc<AtomicBool>,
    ) -> Result<Outcome, String> {
        let inner = Arc::clone(&self.inner);
        let removal = tokio::task::spawn_blocking(move || {
            backing::remove_if_unreferenced(
                &inner.paseo_home,
                &inner.workspaces,
                &inner.agents,
                &record,
                force,
                expected.as_ref(),
                &canceled,
            )
        })
        .await
        .map_err(|e| e.to_string())?;
        Ok(match removal {
            Some((removed, left)) => Outcome::Archived { at, removed, left },
            None => Outcome::Canceled(at),
        })
    }

    async fn publish_removals(
        &self,
        ids: &[String],
        project_id: Option<&str>,
        project_removed: bool,
    ) {
        let _guard = self.inner.publication_lock.lock().await;
        {
            let mut history = self
                .inner
                .status_history
                .lock()
                .expect("workspace status history poisoned");
            for id in ids {
                history.remove(id);
            }
        }
        // Journal real archives once, even when nobody saw the workspace.
        let removals: Vec<_> = {
            let mut journal = self
                .inner
                .directory
                .workspaces
                .lock()
                .expect("workspace sync poisoned");
            ids.iter()
                .map(|id| (id, journal.published_removal(id)))
                .collect()
        };
        let empty_project = if project_removed {
            None
        } else {
            let inner = Arc::clone(&self.inner);
            let key = project_id.map(str::to_owned);
            tokio::task::spawn_blocking(move || {
                let project = inner.projects.get(&key?).ok()??;
                let active = inner.workspaces.list_active().ok()?;
                empty_projects_from_records(&inner.paseo_home, &active, &[project], false)
                    .pop()
                    .map(Box::new)
            })
            .await
            .ok()
            .flatten()
        };
        let mut recipients = Vec::new();
        {
            let mut subscribers = self
                .inner
                .subscribers
                .lock()
                .expect("workspace subscribers mutex poisoned");
            for subscriber in subscribers.values_mut() {
                let mut visible: Vec<_> = removals
                    .iter()
                    .copied()
                    .filter(|(id, _)| subscriber.delivered.remove(*id))
                    .map(|(id, seq)| (id.clone(), Some(seq)))
                    .collect();
                if project_removed
                    && let Some(project_id) = project_id
                    && subscriber.visible_empty_projects.remove(project_id)
                    && visible.is_empty()
                {
                    // Empty project rows have no workspace ID in fetch_workspaces.
                    visible.push((project_id.to_owned(), None));
                }
                if visible.is_empty() {
                    continue;
                }
                if empty_project.is_some()
                    && let Some(project_id) = project_id
                {
                    subscriber
                        .visible_empty_projects
                        .insert(project_id.to_owned());
                }
                recipients.push((
                    subscriber.ctx.clone(),
                    subscriber.subscription_id.clone(),
                    visible,
                ));
            }
        }
        for (ctx, subscription_id, visible) in recipients {
            for (id, seq) in visible {
                ctx.send_update(WorkspaceUpdateKind::Remove {
                    subscription_id: Some(subscription_id.clone()),
                    id,
                    empty_project: empty_project.clone(),
                    removed_project_id: project_id.filter(|_| project_removed).map(str::to_owned),
                    generation: None,
                    seq,
                })
                .await;
            }
        }
    }

    async fn restore(
        &self,
        agents: &AgentService,
        id: &str,
        interrupted: Option<String>,
        action: ArchiveAction,
    ) -> Result<Outcome, String> {
        let workspace = self.record(id, true).await?;
        let archived_at = workspace.archived_at.as_option().cloned();
        let legacy = archived_at.is_some() && !workspace.metadata.contains_key(ARCHIVE_MARKER);
        let mut recreated = None;
        if archived_at.is_some() {
            let inner = Arc::clone(&self.inner);
            recreated = tokio::task::spawn_blocking(move || {
                let project = inner
                    .projects
                    .of_workspace(&workspace)
                    .map_err(|e| e.to_string())?;
                if let Some(id) = &workspace.project_id
                    && project.is_none()
                {
                    return Err(format!("Unknown project: {id}"));
                }
                if workspace.is_paseo_owned_directory && !Path::new(&workspace.cwd).is_dir() {
                    backing::recreate_managed(&inner.paseo_home, &workspace)
                        .map_err(|e| e.to_string())?;
                }
                let root = project.as_ref().map_or(&workspace.cwd, |p| &p.root_path);
                let checkout =
                    if action == ArchiveAction::Recover || !Path::new(&workspace.cwd).is_dir() {
                        backing::recover(
                            &inner.paseo_home,
                            &inner.workspaces,
                            &workspace,
                            root,
                            action == ArchiveAction::Recover,
                        )
                    } else {
                        backing::restore(&inner.paseo_home, &workspace, root).map(|_| None)
                    }
                    .map_err(|e| e.to_string())?;
                if let Some(project) = &project
                    && project.archived_at.as_option().is_some()
                {
                    inner
                        .projects
                        .update_with(&project.project_id, |current| {
                            current.archived_at = None.into();
                            current.updated_at = iso8601_utc_now();
                        })
                        .map_err(|e| e.to_string())?;
                }
                Ok::<_, String>(checkout)
            })
            .await
            .map_err(|e| e.to_string())??;
        }
        // The stamp is the durable retry key. Already restored agents no
        // longer match it if a later write fails or the daemon exits.
        if let Some(stamp) = archived_at.as_ref().or(interrupted.as_ref()) {
            agents
                .restore_workspace_agents(id, stamp, legacy, archived_at.is_some())
                .await?;
        }
        if archived_at.is_some() {
            let registry = self.inner.workspaces.clone();
            let key = id.to_owned();
            tokio::task::spawn_blocking(move || {
                let result = registry.update_with(&key, |current| {
                    if let Some(record) = &recreated {
                        current.worktree_manager_plugin_id =
                            record.worktree_manager_plugin_id.clone();
                        current.worktree_root = record.worktree_root.clone();
                    }
                    if let Some(head) = recreated.as_ref().and_then(|r| r.head.clone()) {
                        current.branch = head.strip_prefix("refs/heads/").map(str::to_owned);
                        current.head = Some(head);
                    }
                    current.metadata.remove(ARCHIVE_MARKER);
                    current.archived_at = None.into();
                    current.updated_at = iso8601_utc_now();
                })?;
                if let Some(record) = recreated {
                    let root = backing::checkout_identity(&record);
                    for sibling in registry.list_all()? {
                        if sibling.workspace_id != key
                            && backing::checkout_identity(&sibling) == root
                            && sibling.worktree_manager_plugin_id
                                != record.worktree_manager_plugin_id
                        {
                            registry.update_with(&sibling.workspace_id, |current| {
                                current.worktree_manager_plugin_id =
                                    record.worktree_manager_plugin_id.clone();
                                current.updated_at = iso8601_utc_now();
                            })?;
                        }
                    }
                }
                Ok::<_, std::io::Error>(result)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Workspace not found: {id}"))?;
        }
        self.update_publisher().publish_upsert(id).await;
        if archived_at.is_some() {
            agents.publish_active_workspace_agents(id).await?;
        }
        Ok(Outcome::Restored)
    }
}

impl ProjectRemoval {
    fn block(&mut self, blocked: Vec<ProjectRemoveBlockedWorkspace>) {
        let warnings: Vec<_> = blocked
            .iter()
            .flat_map(|workspace| workspace.warnings.clone())
            .collect();
        self.error = Some(summary(&warnings));
        self.blocked = Some(blocked);
    }
}

fn archive_error(message: impl ToString) -> CheckoutError {
    CheckoutError {
        code: CheckoutErrorCode::Unknown,
        message: message.to_string(),
    }
}

fn archive_targets(
    home: &Path,
    mut active: Vec<WorkspaceRecord>,
    request: &PaseoWorktreeArchiveRequestPayload,
) -> Result<Vec<WorkspaceRecord>, CheckoutError> {
    let by_id = request
        .workspace_id
        .as_ref()
        .and_then(|id| active.iter().find(|r| r.workspace_id == *id));
    if request.scope == PaseoWorktreeArchiveScope::Workspace && request.workspace_id.is_some() {
        return Ok(by_id.cloned().into_iter().collect());
    }
    let path = if let Some(path) = &request.worktree_path {
        path.clone()
    } else if let (Some(repo), Some(branch)) = (&request.repo_root, &request.branch_name) {
        super::paseo_worktree::list_worktrees(home, repo)?
            .into_iter()
            .find(|w| w.branch_name.as_value() == Some(branch))
            .ok_or_else(|| archive_error(format!("Paseo worktree not found for branch {branch}")))?
            .worktree_path
    } else if let Some(record) = by_id {
        record.cwd.clone()
    } else {
        return Err(archive_error(
            "worktreePath, worktreeSlug, or repoRoot+branchName is required",
        ));
    };
    let path = normalize_path_for_identity(&path);
    if request.scope == PaseoWorktreeArchiveScope::Workspace {
        return Ok(active
            .into_iter()
            .filter(|r| normalize_path_for_identity(&r.cwd) == path)
            .min_by_key(|r| r.kind != WorkspaceKind::Worktree)
            .into_iter()
            .collect());
    }

    let root = backing::git(Path::new(&path), &["rev-parse", "--show-toplevel"])
        .map(|value| normalize_path_for_identity(value.trim_end()))
        .unwrap_or(path);
    if !is_paseo_owned_worktree_path(
        &root,
        home,
        crate::services::worktrees_root(home).as_deref(),
    ) && !has_paseo_worktree_metadata(Path::new(&root))
    {
        return Err(CheckoutError {
            code: CheckoutErrorCode::NotAllowed,
            message: "Worktree is not a Paseo-owned worktree".into(),
        });
    }
    active.retain(|r| {
        let cwd = normalize_path_for_identity(&r.cwd);
        if cwd == root {
            return true;
        }
        if !Path::new(&cwd).starts_with(&root) {
            return false;
        }
        backing::git(Path::new(&cwd), &["rev-parse", "--show-toplevel"])
            .is_ok_and(|value| normalize_path_for_identity(value.trim_end()) == root)
    });
    // Let an owning worktree record take the last-reference removal path.
    active.sort_by_key(|r| r.kind == WorkspaceKind::Worktree && r.is_paseo_owned_worktree);
    Ok(active)
}

/// A workspace whose teardown commands run before the checkout goes.
pub(super) struct TeardownTarget {
    workspace_id: String,
    cwd: String,
}

impl TeardownTarget {
    fn of(workspace: &WorkspaceRecord) -> Self {
        Self {
            workspace_id: workspace.workspace_id.clone(),
            cwd: normalize_path_for_identity(&workspace.cwd),
        }
    }
}

pub(super) enum Teardown {
    Skipped,
    Completed,
    Failed,
}

pub(super) fn run_teardown(
    home: &Path,
    root: &Path,
    repo: &Path,
    workspace: &WorkspaceRecord,
    targets: &[TeardownTarget],
) -> io::Result<Teardown> {
    let own = [TeardownTarget {
        workspace_id: workspace.workspace_id.clone(),
        cwd: workspace.cwd.clone(),
    }];
    let targets = if targets.is_empty() { &own } else { targets };
    let mut result = Teardown::Skipped;
    for target in targets {
        match teardown_at(home, root, repo, workspace, target)? {
            Teardown::Failed => return Ok(Teardown::Failed),
            Teardown::Completed => result = Teardown::Completed,
            Teardown::Skipped => {}
        }
    }
    Ok(result)
}

fn teardown_at(
    home: &Path,
    root: &Path,
    repo: &Path,
    workspace: &WorkspaceRecord,
    target: &TeardownTarget,
) -> io::Result<Teardown> {
    let cwd = Path::new(&target.cwd).canonicalize()?;
    if !cwd.starts_with(root) {
        return Err(io::Error::other(
            "Worktree teardown cwd is outside the worktree",
        ));
    }
    let config = load_paseo_config(&cwd)?.unwrap_or_default().worktree;
    if config.teardown.is_empty() {
        return Ok(Teardown::Skipped);
    }
    let admin = backing::git(root, &["rev-parse", "--absolute-git-dir"])?;
    let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(
        Path::new(admin.trim_end()).join("paseo/worktree.json"),
    )?)?;
    if !metadata["untrustedSource"].is_null() {
        return Ok(Teardown::Skipped);
    }
    let port = metadata["runtime"]["worktreePort"]
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .filter(|p| *p != 0);
    let branch = workspace
        .head
        .as_deref()
        .and_then(|head| head.strip_prefix("refs/heads/"))
        .or(workspace.branch.as_deref())
        .unwrap_or_default();
    // One deadline covers all commands, with output sent directly to the null device.
    let deadline =
        Instant::now() + Duration::from_millis(config.teardown_timeout_ms.unwrap_or(60_000));
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut env = BTreeMap::from([
        ("PASEO_SOURCE_CHECKOUT_PATH".to_owned(), text(repo)),
        ("PASEO_ROOT_PATH".to_owned(), text(repo)),
        ("PASEO_WORKTREE_PATH".to_owned(), text(root)),
        ("PASEO_BRANCH_NAME".to_owned(), branch.to_owned()),
    ]);
    if let Some(port) = port {
        env.insert("PASEO_WORKTREE_PORT".to_owned(), port.to_string());
    }
    for command in config.teardown {
        let launch = lifecycle::before_command_run(
            home,
            lifecycle::CommandLaunch {
                workspace_id: &target.workspace_id,
                cwd: &text(&cwd),
                purpose: "teardown",
                command: &command,
                env: env.clone(),
            },
            Some(deadline),
        );
        let launch = match launch {
            Ok(launch) => launch,
            Err(error) => {
                eprintln!(
                    "Worktree teardown command refused during archive of {}: {error}",
                    workspace.workspace_id
                );
                return Ok(Teardown::Failed);
            }
        };
        let (program, args) = launch.command("bash", &["-c", &command]);
        let mut shell = Command::new(program);
        shell
            .args(args)
            .current_dir(&cwd)
            .env_remove("PASEO_WORKTREE_PORT")
            .envs(&launch.env)
            .env_remove("BASH_ENV")
            .env_remove("PASEO_PASSWORD");
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero()
            || !run_bounded_discarding_output(&mut shell, remaining)
                .is_ok_and(|status| status.success())
        {
            // Upstream keeps the archived record and suppresses directoryLeftBehind.
            eprintln!(
                "Worktree teardown failed during archive of {}",
                workspace.workspace_id
            );
            return Ok(Teardown::Failed);
        }
    }
    Ok(Teardown::Completed)
}

impl WorkspaceService {
    pub(in crate::services) async fn tool_archive_workspace(
        &self,
        agents: AgentService,
        id: &str,
        force: bool,
        actor: Option<String>,
    ) -> Result<
        (
            Vec<String>,
            bool,
            Option<ArchiveWorkspaceDirectoryLeftBehind>,
        ),
        String,
    > {
        let record = self.record(id, false).await?;
        let storage = self.inner.agents.clone();
        let active = tokio::task::spawn_blocking(move || storage.list_active())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let ids = active
            .into_iter()
            .filter(|a| a.workspace_id.as_deref() == Some(id))
            .map(|a| a.id)
            .collect();
        // As in archive_paseo, defer the cleanliness check until removal so a
        // dirty checkout stays on disk while the workspace itself is archived.
        let options = ArchiveOptions {
            teardown: vec![TeardownTarget::of(&record)],
            checks: Some(ArchiveChecks::All),
            actor,
            ..Default::default()
        };
        let service = WorkspaceService {
            inner: self.inner.clone(),
            agents: None,
        };
        match self
            .inner
            .archives
            .enqueue(
                service,
                agents,
                0,
                id.to_owned(),
                ArchiveAction::Archive { force },
                options,
            )
            .await?
        {
            Outcome::Archived { removed, left, .. } => Ok((ids, removed, left)),
            Outcome::Blocked(warnings) => Err(std::iter::once("Archive blocked:".to_owned())
                .chain(warnings.iter().map(|w| format!("- {}", w.message)))
                .chain(std::iter::once("Nothing was changed.".to_owned()))
                .collect::<Vec<_>>()
                .join("\n")),
            _ => Err("Workspace archive was undone".into()),
        }
    }
}
