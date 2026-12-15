//! Per-workspace archive/undo ordering, including cancellation before disk removal.
//! The operation belongs to the daemon, so disconnecting cannot interrupt teardown.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::future::{BoxFuture, FutureExt, Shared};
use paseo_core::paths::normalize_path_for_identity;
use paseo_core::registry::WorkspaceRecord;
use paseo_protocol::{
    ArchiveWorkspaceDirectoryLeftBehind, ArchiveWorkspaceResponsePayload, RequiredNullable,
    SessionOutboundMessage, WorkspaceArchiveUndoResponsePayload, WorkspaceUpdateKind,
};

use super::{
    SessionContext, WorkspaceService, backing, empty_projects_from_records, iso8601_utc_now,
};
use crate::services::{DaemonServices, agent::AgentService};
use tokio::sync::{OwnedMutexGuard, watch};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ArchiveAction {
    Archive { force: bool },
    Auto,
    Undo,
}

#[derive(Clone)]
enum Outcome {
    Archived {
        at: String,
        removed: bool,
        left: Option<ArchiveWorkspaceDirectoryLeftBehind>,
    },
    Canceled(String),
    Restored,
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
    checkouts: super::KeyedLocks,
    creations: Mutex<Vec<(String, watch::Receiver<()>)>>,
}

impl ArchiveOperations {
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
                let record = workspace.record(&key, true).await?;
                let _checkout = workspace.inner.archives.lock_checkout(&record).await?;
                match action {
                    ArchiveAction::Archive { .. } | ArchiveAction::Auto => {
                        workspace
                            .archive(&agents, &key, connection, action, token.clone())
                            .await
                    }
                    ArchiveAction::Undo => workspace.restore(&agents, &key, interrupted).await,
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
    pub(crate) async fn auto_archive_worktree(&self, agents: AgentService, id: String) {
        let workspace = WorkspaceService {
            inner: self.inner.clone(),
        };
        match self
            .inner
            .archives
            .enqueue(workspace, agents, 0, id.clone(), ArchiveAction::Auto)
            .await
        {
            Err(error) => eprintln!("Failed to auto-archive worktree {id}: {error}"),
            Ok(Outcome::Archived {
                left: Some(left), ..
            }) => eprintln!("Auto-archive left worktree {id} on disk: {}", left.reason),
            _ => {}
        }
    }
}

impl WorkspaceService {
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
                inner: services.workspace.inner.clone(),
            },
            services.agent.clone(),
            ctx.connection_id(),
            workspace_id.clone(),
            action,
        );
        tokio::spawn(async move {
            let outcome = done.await;
            let message = match action {
                ArchiveAction::Undo => SessionOutboundMessage::WorkspaceArchiveUndoResponse {
                    payload: Box::new(WorkspaceArchiveUndoResponsePayload {
                        request_id,
                        workspace_id,
                        accepted: outcome.is_ok(),
                        error: outcome.err().into(),
                    }),
                },
                ArchiveAction::Archive { .. } | ArchiveAction::Auto => {
                    let mut reply = ArchiveWorkspaceResponsePayload {
                        workspace_id,
                        request_id,
                        error: RequiredNullable::null(),
                        archived_at: RequiredNullable::null(),
                        removed_directory: None,
                        directory_left_behind: None,
                        canceled: None,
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
    ) -> Result<Outcome, String> {
        let record = self.record(id, true).await?;
        let force = matches!(action, ArchiveAction::Archive { force: true });
        let inner = Arc::clone(&self.inner);
        let (record, expected) = tokio::task::spawn_blocking(move || {
            let observed = inner.git.checkout_observation(&record.cwd, connection);
            let expected = backing::preflight(
                &inner.paseo_home,
                &inner.workspaces,
                &record,
                force,
                observed.as_ref(),
            );
            // Auto-archive consumes a one-shot turn event. A failed safety check
            // must block removal (no expected checkout), but not record archival.
            let expected = match action {
                ArchiveAction::Auto => expected.unwrap_or(None),
                _ => expected?,
            };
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
            let checked_head = expected.as_ref().map(|checkout| checkout.head.clone());
            let archived = self
                .archive_contents(agents, record, &at, checked_head)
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
            self.publish_removals(&[current.workspace_id], &current.project_id, false)
                .await;
        } else {
            // A failed shutdown must not leave a visible workspace's agents archived.
            if result.is_err() {
                let _ = agents.restore_workspace_agents(id, &at, false).await;
            }
            publisher.publish_agent_status(id).await;
        }
        result
    }

    // Project unregister stops here. Only an ordinary workspace archive can
    // proceed to remove_backing, even for a daemon-managed worktree.
    async fn archive_contents(
        &self,
        agents: &AgentService,
        record: WorkspaceRecord,
        at: &str,
        checked_head: Option<String>,
    ) -> Result<WorkspaceRecord, String> {
        let id = record.workspace_id.clone();
        let registry = self.inner.workspaces.clone();
        let stamp = at.to_owned();
        let archived = tokio::task::spawn_blocking(move || {
            let head = checked_head.or_else(|| backing::head(&record));
            registry.update_with(&record.workspace_id, |current| {
                current.updated_at = stamp.clone();
                current.archived_at = Some(stamp).into();
                current.head = head;
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Workspace not found: {id}"))?;
        if let Err(error) = self.finish_agent_archive(agents, &id, at).await {
            let registry = self.inner.workspaces.clone();
            let key = id;
            tokio::task::spawn_blocking(move || registry.unarchive(&key))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            return Err(error);
        }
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
            records.retain(|record| record.project_id == key);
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
                let record = self.archive_contents(agents, record, &at, None).await?;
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
        self.publish_removals(&archived, project_id, matches!(result, Ok(true)))
            .await;
        // A partially failed unregister leaves the project and remaining
        // workspaces visible. Clear their transient archiving indicators.
        if let Some(failed) = ids.get(archived.len()) {
            let _ = agents.restore_workspace_agents(failed, &at, false).await;
            for id in &ids[archived.len()..] {
                publisher.publish_agent_status(id).await;
            }
        }
        result.map(|removed| (archived, removed))
    }

    async fn finish_agent_archive(
        &self,
        agents: &AgentService,
        id: &str,
        at: &str,
    ) -> Result<(), String> {
        self.inner.archives.drain_prior_creations(id).await;
        self.inner.scripts.stop_all(Some(id)).await;
        self.inner.setups.stop(id).await;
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

    async fn publish_removals(&self, ids: &[String], project_id: &str, project_removed: bool) {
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
            let key = project_id.to_owned();
            tokio::task::spawn_blocking(move || {
                let project = inner.projects.get(&key).ok()??;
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
                    && subscriber.visible_empty_projects.remove(project_id)
                    && visible.is_empty()
                {
                    // Empty project rows have no workspace ID in fetch_workspaces.
                    visible.push((project_id.to_owned(), None));
                }
                if visible.is_empty() {
                    continue;
                }
                if empty_project.is_some() {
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
                    removed_project_id: project_removed.then(|| project_id.to_owned()),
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
    ) -> Result<Outcome, String> {
        let workspace = self.record(id, true).await?;
        let archived_at = workspace.archived_at.as_option().cloned();
        if archived_at.is_some() {
            let inner = Arc::clone(&self.inner);
            tokio::task::spawn_blocking(move || {
                let project = inner
                    .projects
                    .get(&workspace.project_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Unknown project: {}", workspace.project_id))?;
                backing::restore(&inner.paseo_home, &workspace, &project.root_path)
                    .map_err(|e| e.to_string())?;
                if project.archived_at.as_option().is_some() {
                    inner
                        .projects
                        .update_with(&project.project_id, |current| {
                            current.archived_at = None.into();
                            current.updated_at = iso8601_utc_now();
                        })
                        .map_err(|e| e.to_string())?;
                }
                Ok::<_, String>(())
            })
            .await
            .map_err(|e| e.to_string())??;
        }
        // The stamp is the durable retry key. Already restored agents no
        // longer match it if a later write fails or the daemon exits.
        if let Some(stamp) = archived_at.as_ref().or(interrupted.as_ref()) {
            agents
                .restore_workspace_agents(id, stamp, archived_at.is_some())
                .await?;
        }
        if archived_at.is_some() {
            let registry = self.inner.workspaces.clone();
            let key = id.to_owned();
            tokio::task::spawn_blocking(move || {
                registry.update_with(&key, |current| {
                    current.archived_at = None.into();
                    current.updated_at = iso8601_utc_now();
                })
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
