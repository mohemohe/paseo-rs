//! Live workspace state on top of the registry: git/forge snapshots in
//! descriptors, the observer that re-checks observed checkouts and pushes
//! `workspace_update` upserts and `checkout_status_update` events, plus
//! `workspace.pin.set` and `project.list`.
//!
//! Upstream: `session.ts` `handleWorkspacePinSetRequest`,
//! `handleProjectListRequest`, `reconcileWorkspaceGitObservers` and
//! `WorkspaceGitService` observers.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use paseo_core::registry::WorkspaceKind as RecordWorkspaceKind;
use paseo_protocol::workspace::WorkspaceDescriptor;
use paseo_protocol::{
    DirectorySyncRequest, ProjectListResponsePayload, RequiredNullable, SessionOutboundMessage,
    WorkspacePinSetResponsePayload,
};
use tokio::sync::Notify;
use tokio::task::JoinSet;

use super::describe::apply_git_snapshot;
use super::{WorkspaceService, WorkspaceServiceInner, fan_out_upsert, project_descriptor};
use crate::router::{SessionContext, iso8601_utc_now};
use crate::services::git::GitRuntimeService;

/// How long a request waits for git reads of checkouts it describes before
/// answering with what is cached (the rest follows as upserts).
pub(super) const GIT_WARM_BUDGET: Duration = Duration::from_millis(1_500);
/// Checkouts read in parallel by one observer pass.
const OBSERVER_CONCURRENCY: usize = 4;

/// The observer loop's lazily started state.
#[derive(Default)]
pub(super) struct Observer {
    started: AtomicBool,
    kick: Notify,
}

impl WorkspaceService {
    pub(crate) fn git(&self) -> &GitRuntimeService {
        &self.inner.git
    }

    /// Starts the observer if needed and runs a pass now (a client began
    /// observing workspaces or checkout status).
    pub(crate) fn kick_observer(&self) {
        kick_observer(&self.inner);
    }

    /// Upstream `handleWorkspacePinSetRequest`.
    pub(crate) async fn handle_pin_set(
        &self,
        ctx: &SessionContext,
        workspace_id: String,
        pinned: bool,
        request_id: String,
    ) {
        let inner = Arc::clone(&self.inner);
        let id = workspace_id.clone();
        let pinned_at = pinned.then(iso8601_utc_now);
        let next_pinned_at = pinned_at.clone();
        let updated = tokio::task::spawn_blocking(move || {
            let updated_at = iso8601_utc_now();
            inner.workspaces.update_with(&id, |record| {
                record.pinned_at = next_pinned_at;
                record.updated_at = updated_at;
            })
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
        let respond = |accepted: bool, pinned_at: Option<String>, error: Option<String>| {
            SessionOutboundMessage::WorkspacePinSetResponse {
                payload: Box::new(WorkspacePinSetResponsePayload {
                    request_id: request_id.clone(),
                    workspace_id: workspace_id.clone(),
                    accepted,
                    pinned_at: RequiredNullable::from(pinned_at),
                    error: RequiredNullable::from(error),
                }),
            }
        };
        match updated {
            Ok(Some(_)) => {
                ctx.send_session(respond(true, pinned_at, None)).await;
                self.update_publisher().publish_upsert(&workspace_id).await;
            }
            Ok(None) => {
                ctx.send_session(respond(false, None, Some("Workspace not found".to_owned())))
                    .await;
            }
            Err(error) => {
                ctx.send_activity_log_error(format!("Failed to pin workspace: {error}"))
                    .await;
                ctx.send_session(respond(false, None, Some(error))).await;
            }
        }
    }

    /// Include every non-archived project, even those without active workspaces.
    pub(crate) async fn handle_project_list(
        &self,
        ctx: &SessionContext,
        request_id: String,
        sync: Option<DirectorySyncRequest>,
    ) {
        let inner = Arc::clone(&self.inner);
        let projects = tokio::task::spawn_blocking(move || inner.projects.list_all())
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
        match projects {
            Ok(projects) => {
                let projects: Vec<_> = projects
                    .iter()
                    .filter(|project| project.archived_at.as_option().is_none())
                    .map(project_descriptor)
                    .collect();
                let (projects, sync) = if let Some(cursor) = sync {
                    let directory = &self.inner.directory;
                    let (entries, metadata) = directory
                        .projects
                        .lock()
                        .expect("project sync poisoned")
                        .synchronize(
                            &projects,
                            &cursor,
                            directory.generation(false),
                            |row, seq| row.sync_seq = Some(seq),
                        );
                    (entries, Some(metadata))
                } else {
                    (projects, None)
                };
                ctx.send_session(SessionOutboundMessage::ProjectListResponse {
                    payload: Box::new(ProjectListResponsePayload {
                        request_id,
                        projects,
                        sync,
                    }),
                })
                .await;
            }
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("project.list.request".to_owned()),
                    error,
                    Some("project_list_failed".to_owned()),
                )
                .await;
            }
        }
    }
}

/// Routes changed snapshots to workspace upserts and checkout status events.
pub(super) fn install_change_sink(inner: &Arc<WorkspaceServiceInner>) {
    let weak = Arc::downgrade(inner);
    inner.git.set_change_sink(Arc::new(move |cwd: String| {
        let weak = weak.clone();
        tokio::spawn(async move {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            publish_cwd(&inner, &cwd).await;
            inner.git.emit_checkout_status(&cwd).await;
        });
    }));
}

fn kick_observer(inner: &Arc<WorkspaceServiceInner>) {
    if !inner.observer.started.swap(true, Ordering::SeqCst) {
        tokio::spawn(observer_loop(
            Arc::downgrade(inner),
            Arc::clone(&inner.observer),
        ));
    }
    inner.observer.kick.notify_one();
}

/// Upstream workspace git observers: while a client observes workspaces or
/// checkout status, every active non-directory workspace's checkout is re-read
/// each poll interval (changes are announced through the change sink) and its
/// forge polled when due. The loop ends with the daemon's services.
async fn observer_loop(weak: Weak<WorkspaceServiceInner>, observer: Arc<Observer>) {
    loop {
        let interval = {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if has_observers(&inner) {
                observe_once(&inner).await;
            }
            inner.git.poll_interval()
        };
        let _ = tokio::time::timeout(interval, observer.kick.notified()).await;
    }
}

fn has_observers(inner: &WorkspaceServiceInner) -> bool {
    !inner
        .subscribers
        .lock()
        .expect("workspace subscribers mutex poisoned")
        .is_empty()
        || inner.git.has_checkout_subscribers()
}

async fn observe_once(inner: &Arc<WorkspaceServiceInner>) {
    let cwds = active_git_cwds(inner).await;
    let emit_status = inner.git.has_checkout_subscribers();
    let mut tasks = JoinSet::new();
    for cwd in cwds {
        while tasks.len() >= OBSERVER_CONCURRENCY {
            let _ = tasks.join_next().await;
        }
        let git = inner.git.clone();
        tasks.spawn(async move {
            git.observe_git(&cwd).await;
            git.spawn_forge_refresh_if_due(&cwd);
            if emit_status {
                git.emit_checkout_status(&cwd).await;
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

/// Checkout directories of active, non-directory workspaces.
pub(super) async fn active_git_cwds(inner: &Arc<WorkspaceServiceInner>) -> Vec<String> {
    let registries = Arc::clone(inner);
    tokio::task::spawn_blocking(move || {
        let archived_projects: BTreeSet<String> = registries
            .projects
            .list_all()
            .unwrap_or_default()
            .into_iter()
            .filter(|project| project.archived_at.as_option().is_some())
            .map(|project| project.project_id)
            .collect();
        registries
            .workspaces
            .list_active()
            .unwrap_or_default()
            .into_iter()
            .filter(|workspace| {
                workspace.archived_at.as_option().is_none()
                    && workspace.kind != RecordWorkspaceKind::Directory
                    && !archived_projects.contains(&workspace.project_id)
            })
            .map(|workspace| workspace.cwd)
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Reads every listed checkout that has no fresh snapshot, within
/// [`GIT_WARM_BUDGET`] overall, so a listing carries git data. Reads still
/// running afterwards announce their result.
pub(super) async fn warm_cwds(git: &GitRuntimeService, cwds: Vec<String>) {
    let stale: Vec<String> = cwds
        .into_iter()
        .filter(|cwd| {
            let fresh = git.is_fresh(cwd, crate::services::git::GIT_SNAPSHOT_TTL);
            if fresh {
                git.spawn_forge_refresh_if_due(cwd);
            }
            !fresh
        })
        .collect();
    if stale.is_empty() {
        return;
    }
    // At most [`OBSERVER_CONCURRENCY`] reads at once, like the observer; the
    // budget covers the whole batch and the rest keeps running detached.
    let reads = tokio::spawn({
        let git = git.clone();
        async move {
            let mut tasks = JoinSet::new();
            for cwd in stale {
                while tasks.len() >= OBSERVER_CONCURRENCY {
                    let _ = tasks.join_next().await;
                }
                let git = git.clone();
                tasks.spawn(async move {
                    git.warm(&cwd, GIT_WARM_BUDGET).await;
                    git.spawn_forge_refresh_if_due(&cwd);
                });
            }
            while tasks.join_next().await.is_some() {}
        }
    });
    let _ = tokio::time::timeout(GIT_WARM_BUDGET + Duration::from_millis(100), reads).await;
}

/// Fills a just-built descriptor with its checkout's snapshot, reading git
/// first when there is no fresh one.
pub(super) async fn warm_descriptor(git: &GitRuntimeService, descriptor: &mut WorkspaceDescriptor) {
    if descriptor.workspace_kind == paseo_protocol::WorkspaceKind::Directory {
        return;
    }
    let cwd = descriptor.workspace_directory.clone();
    if let Some(snapshot) = git.warm(&cwd, GIT_WARM_BUDGET).await {
        apply_git_snapshot(descriptor, &snapshot);
    }
    git.spawn_forge_refresh_if_due(&cwd);
}

/// Fills a descriptor with its checkout's cached snapshot, without running git.
pub(super) fn apply_cached_git(git: &GitRuntimeService, descriptor: &mut WorkspaceDescriptor) {
    if descriptor.workspace_kind == paseo_protocol::WorkspaceKind::Directory {
        return;
    }
    if let Some(snapshot) = git.cached(&descriptor.workspace_directory) {
        apply_git_snapshot(descriptor, &snapshot);
    }
}

/// Sends an upsert for every active workspace checked out at `cwd`.
async fn publish_cwd(inner: &Arc<WorkspaceServiceInner>, cwd: &str) {
    // Read the snapshot under the lock, so concurrent announcements for one
    // cwd cannot publish an older snapshot last.
    let _guard = inner.publication_lock.lock().await;
    let Some(snapshot) = inner.git.cached(cwd) else {
        return;
    };
    let registries = Arc::clone(inner);
    let owned_cwd = cwd.to_owned();
    let descriptors = tokio::task::spawn_blocking(move || {
        let workspaces = registries.workspaces.list_active().unwrap_or_default();
        let activity =
            super::WorkspaceActivity::load(&registries.agents, &workspaces).unwrap_or_default();
        workspaces
            .iter()
            .filter(|workspace| {
                workspace.archived_at.as_option().is_none()
                    && workspace.kind != RecordWorkspaceKind::Directory
                    && workspace.cwd == owned_cwd
            })
            .filter_map(|workspace| {
                let project = registries
                    .projects
                    .get(&workspace.project_id)
                    .ok()
                    .flatten();
                if project
                    .as_ref()
                    .is_some_and(|project| project.archived_at.as_option().is_some())
                {
                    return None;
                }
                Some(registries.describe_active(workspace, project.as_ref(), &activity))
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    for mut descriptor in descriptors {
        apply_git_snapshot(&mut descriptor, &snapshot);
        fan_out_upsert(inner, &descriptor, None).await;
    }
}
