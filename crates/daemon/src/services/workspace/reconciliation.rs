//! Follows what happens to directories outside Paseo: a deleted one archives its workspace, and
//! `git init` or a removed `.git` changes the kind of projects and workspaces.
//!
//! Upstream: `workspace-reconciliation-service.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use notify::{Config, EventKindMask, PathOp, RecommendedWatcher, Watcher};
use paseo_core::get_pid_lock_info;
use paseo_core::managed_workspace;
use paseo_core::registry::{
    CheckoutPlacementInput, ProjectKind, ProjectRecord, WorkspaceKind, WorkspaceRecord,
    reconcile_workspace_placement,
};
use paseo_core::workspace_provisioning::{
    GitCheckout, GitClient, SystemProcessRunner, project_kind_for_checkout,
};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until, timeout};

use super::{
    WorkspaceService, WorkspaceServiceInner, announce_project, derive_project_key_for_checkout,
};
use crate::router::iso8601_utc_now;

const RESCAN_INTERVAL: Duration = Duration::from_secs(5 * 60);
const DEBOUNCE: Duration = Duration::from_millis(100);
const INSPECTION_TIMEOUT: Duration = Duration::from_secs(5);
/// A checkout read runs several git commands.
const READ_CONCURRENCY: usize = 4;

/// Directory reads that hang (a lost network share) keep their slot until the OS returns, so
/// they cannot use up the blocking threads.
pub(super) struct Inspections(Arc<Semaphore>);

impl Default for Inspections {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(2)))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum DirectoryState {
    Directory,
    Missing,
    /// Nothing is known, which is no proof of a deletion.
    Unreadable,
}

impl Inspections {
    async fn inspect(&self, path: PathBuf) -> DirectoryState {
        let slots = Arc::clone(&self.0);
        let read = async move {
            let slot = slots.acquire_owned().await.ok()?;
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                match std::fs::metadata(path) {
                    Ok(metadata) if metadata.is_dir() => DirectoryState::Directory,
                    Ok(_) => DirectoryState::Missing,
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::NotADirectory
                        ) =>
                    {
                        DirectoryState::Missing
                    }
                    Err(_) => DirectoryState::Unreadable,
                }
            })
            .await
            .ok()
        };
        match timeout(INSPECTION_TIMEOUT, read).await {
            Ok(Some(state)) => state,
            _ => DirectoryState::Unreadable,
        }
    }
}

enum Scope {
    All,
    /// Roots whose `.git` changed.
    Under(BTreeSet<String>),
}

impl Scope {
    fn covers<'a>(&self, paths: impl IntoIterator<Item = &'a String>) -> bool {
        match self {
            Self::All => true,
            Self::Under(roots) => paths
                .into_iter()
                .any(|path| roots.iter().any(|root| Path::new(path).starts_with(root))),
        }
    }
}

/// Watches the entries of every root, not what is below them.
#[derive(Default)]
struct RootWatch {
    roots: BTreeSet<String>,
    watcher: Option<RecommendedWatcher>,
    /// Watched root by the path events may name it with.
    names: HashMap<PathBuf, String>,
    changed: Arc<Mutex<HashSet<PathBuf>>>,
}

impl RootWatch {
    async fn install(&mut self, roots: BTreeSet<String>, wake: &Arc<Notify>) {
        self.roots.clone_from(&roots);
        let changed = Arc::clone(&self.changed);
        let wake = Arc::clone(wake);
        let previous = self.watcher.take();
        let installed = tokio::task::spawn_blocking(move || {
            let mut names = HashMap::new();
            for root in &roots {
                names.insert(PathBuf::from(root), root.clone());
                if let Ok(real) = std::fs::canonicalize(root) {
                    names.insert(real, root.clone());
                }
            }
            // The previous watcher goes last, so no change falls between the two.
            let watcher = watch(&roots, changed, wake);
            drop(previous);
            (names, watcher)
        })
        .await;
        if let Ok((names, watcher)) = installed {
            self.names = names;
            self.watcher = watcher;
        }
    }

    fn take_changed(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.changed.lock().expect("changed roots poisoned"))
            .iter()
            .filter_map(|path| self.names.get(path).cloned())
            .collect()
    }
}

impl Drop for RootWatch {
    fn drop(&mut self) {
        // FSEvents stops and joins its run loop on drop.
        if let Some(watcher) = self.watcher.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || drop(watcher));
        }
    }
}

/// A root that cannot be watched is left to the periodic pass.
fn watch(
    roots: &BTreeSet<String>,
    changed: Arc<Mutex<HashSet<PathBuf>>>,
    wake: Arc<Notify>,
) -> Option<RecommendedWatcher> {
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            let parents: Vec<_> = event
                .paths
                .iter()
                .filter(|path| path.file_name().is_some_and(|name| name == ".git"))
                .filter_map(|path| path.parent().map(Path::to_owned))
                .collect();
            if !parents.is_empty() {
                changed
                    .lock()
                    .expect("changed roots poisoned")
                    .extend(parents);
                wake.notify_one();
            }
        },
        Config::default()
            .with_event_kinds(EventKindMask::CORE)
            .with_follow_symlinks(false),
    )
    .ok()?;
    let mut paths: Vec<_> = roots.iter().map(PathOp::watch_non_recursive).collect();
    while let Err(error) = watcher.update_paths(std::mem::take(&mut paths)) {
        tracing::debug!(error = %error.source, "A project root is not watchable yet");
        error.origin.as_ref()?;
        paths = error.remaining;
    }
    Some(watcher)
}

async fn run(service: Weak<WorkspaceService>, wake: Arc<Notify>) {
    let mut watch = RootWatch::default();
    let mut rescan = Instant::now();
    loop {
        let Some(service) = service.upgrade() else {
            return;
        };
        let full = Instant::now() >= rescan;
        let roots = service.inner.watched_roots().await;
        let added: Vec<_> = roots
            .iter()
            .filter(|(root, _)| !watch.roots.contains(*root))
            .map(|(root, is_git)| (root.clone(), *is_git))
            .collect();
        if full || !added.is_empty() || roots.len() != watch.roots.len() {
            watch.install(roots.into_keys().collect(), &wake).await;
        }
        let mut dirty = watch.take_changed();
        if !full && !added.is_empty() {
            // A root may have changed before its watch was there.
            let missed = tokio::task::spawn_blocking(move || {
                added
                    .into_iter()
                    .filter(|(root, is_git)| Path::new(root).join(".git").exists() != *is_git)
                    .map(|(root, _)| root)
                    .collect::<Vec<_>>()
            })
            .await;
            dirty.extend(missed.unwrap_or_default());
        }
        if full {
            rescan = Instant::now() + RESCAN_INTERVAL;
            service.archive_missing().await;
            service.inner.reconcile(Scope::All).await;
        } else if !dirty.is_empty() {
            service.inner.reconcile(Scope::Under(dirty)).await;
        }
        drop(service);
        tokio::select! {
            _ = wake.notified() => sleep(DEBOUNCE).await,
            _ = sleep_until(rescan) => {}
        }
    }
}

impl WorkspaceService {
    pub(crate) fn start_reconciliation(self: &Arc<Self>) {
        let wake = Arc::new(Notify::new());
        let changed = Arc::clone(&wake);
        self.inner
            .projects
            .on_change(Box::new(move || changed.notify_one()));
        let changed = Arc::clone(&wake);
        self.inner
            .workspaces
            .on_change(Box::new(move || changed.notify_one()));
        let task = tokio::spawn(run(Arc::downgrade(self), wake));
        *self.inner.reconciler.lock().expect("reconciler poisoned") = Some(task);
    }

    /// Ends the passes. An archive one of them queued goes on.
    pub(crate) async fn stop_reconciliation(&self) {
        let task = self
            .inner
            .reconciler
            .lock()
            .expect("reconciler poisoned")
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    async fn archive_missing(&self) {
        let Some(agents) = &self.agents else { return };
        let Some((_, workspaces)) = self.inner.active_records().await else {
            return;
        };
        for workspace in workspaces {
            if self.inner.directory_is_gone(&workspace).await {
                self.update_publisher()
                    .archive_missing(agents.clone(), workspace.workspace_id)
                    .await;
            }
        }
    }
}

impl WorkspaceServiceInner {
    async fn active_records(
        self: &Arc<Self>,
    ) -> Option<(Vec<ProjectRecord>, Vec<WorkspaceRecord>)> {
        let inner = Arc::clone(self);
        let records = tokio::task::spawn_blocking(move || {
            Ok::<_, std::io::Error>((
                inner.projects.list_active()?,
                inner.workspaces.list_active()?,
            ))
        })
        .await;
        match records {
            Ok(Ok(records)) => Some(records),
            Ok(Err(error)) => {
                tracing::warn!(%error, "Workspace reconciliation could not read the registries");
                None
            }
            Err(_) => None,
        }
    }

    /// Whether each root is known to be a repository.
    async fn watched_roots(self: &Arc<Self>) -> BTreeMap<String, bool> {
        let (projects, workspaces) = self.active_records().await.unwrap_or_default();
        workspaces
            .into_iter()
            .filter(|workspace| workspace.project_id.is_none())
            .map(|workspace| (workspace.cwd, workspace.kind != WorkspaceKind::Directory))
            .chain(
                projects
                    .into_iter()
                    .map(|project| (project.root_path, project.kind == ProjectKind::Git)),
            )
            .collect()
    }

    /// Whether the workspace lost its directory while the place it belongs to is still there. A
    /// missing project root means an unmounted volume or an offline share, where absence proves
    /// nothing.
    pub(super) async fn directory_is_gone(self: &Arc<Self>, workspace: &WorkspaceRecord) -> bool {
        let cwd = Path::new(&workspace.cwd);
        if self.inspections.inspect(cwd.to_owned()).await != DirectoryState::Missing {
            return false;
        }
        let inner = Arc::clone(self);
        let record = workspace.clone();
        let anchor = tokio::task::spawn_blocking(move || {
            if record.project_id.is_some() {
                let project = inner.projects.of_workspace(&record).ok()??;
                return project
                    .archived_at
                    .as_option()
                    .is_none()
                    .then(|| PathBuf::from(project.root_path));
            }
            if managed_workspace::scope(&inner.paseo_home, &record.cwd).is_some() {
                return Some(inner.paseo_home.clone());
            }
            let owned = record.is_paseo_owned_directory;
            let anchor = Path::new(&record.cwd).parent()?.parent()?;
            owned.then(|| anchor.to_owned())
        })
        .await;
        // Read after the workspace: a volume lost in between withholds the archive.
        match anchor {
            Ok(Some(anchor)) => self.inspections.inspect(anchor).await == DirectoryState::Directory,
            _ => false,
        }
    }

    async fn reconcile(self: &Arc<Self>, scope: Scope) {
        let Some((mut projects, mut workspaces)) = self.active_records().await else {
            return;
        };
        projects.retain(|project| scope.covers([&project.root_path]));
        workspaces.retain(|workspace| {
            scope.covers(
                [&workspace.cwd]
                    .into_iter()
                    .chain(&workspace.worktree_root)
                    .chain(&workspace.main_repo_root),
            )
        });
        let checkouts = self
            .read_checkouts(
                projects
                    .iter()
                    .map(|project| &project.root_path)
                    .chain(workspaces.iter().map(|workspace| &workspace.cwd))
                    .cloned()
                    .collect(),
            )
            .await;
        let inner = Arc::clone(self);
        let changed = tokio::task::spawn_blocking(move || {
            let changed_projects = inner.update_projects(projects, &checkouts);
            let changed_workspaces = inner.update_workspaces(workspaces, &checkouts);
            (changed_projects, changed_workspaces)
        })
        .await;
        let Ok((projects, workspaces)) = changed else {
            return;
        };
        if projects.is_empty() && workspaces.is_empty() {
            return;
        }
        let mut ids = BTreeSet::new();
        for (id, cwd) in workspaces {
            // Descriptors take their branch from this cache, which is older than the change.
            self.git.refresh_git(&cwd, None).await;
            ids.insert(id);
        }
        tracing::info!(?projects, workspaces = ?ids, "Workspace reconciliation applied changes");
        for project in &projects {
            announce_project(self, project).await;
        }
        if !projects.is_empty()
            && let Some((_, workspaces)) = self.active_records().await
        {
            ids.extend(
                workspaces
                    .into_iter()
                    .filter(|workspace| {
                        workspace
                            .project_id
                            .as_ref()
                            .is_some_and(|id| projects.contains(id))
                    })
                    .map(|workspace| workspace.workspace_id),
            );
        }
        let publisher = super::WorkspaceUpdatePublisher {
            inner: Arc::clone(self),
        };
        for id in &ids {
            publisher.publish_upsert(id).await;
        }
    }

    /// What git says about each directory. One it cannot tell about is left out.
    async fn read_checkouts(
        self: &Arc<Self>,
        directories: BTreeSet<String>,
    ) -> HashMap<String, Option<GitCheckout>> {
        let mut checkouts = HashMap::new();
        let mut reads = JoinSet::new();
        for cwd in directories {
            if self.inspections.inspect(PathBuf::from(&cwd)).await != DirectoryState::Directory {
                continue;
            }
            if reads.len() >= READ_CONCURRENCY
                && let Some(Ok(Some((cwd, checkout)))) = reads.join_next().await
            {
                checkouts.insert(cwd, checkout);
            }
            reads.spawn_blocking(move || {
                let git = GitClient {
                    runner: SystemProcessRunner,
                };
                let checkout = git.checkout(Path::new(&cwd));
                if let Err(error) = &checkout
                    && holds_git_data(Path::new(&cwd))
                {
                    tracing::warn!(%error, %cwd, "Skipped workspace reconciliation after a git read failed");
                    return None;
                }
                Some((cwd, checkout.ok()))
            });
        }
        while let Some(read) = reads.join_next().await {
            if let Ok(Some((cwd, checkout))) = read {
                checkouts.insert(cwd, checkout);
            }
        }
        checkouts
    }

    fn update_projects(
        &self,
        projects: Vec<ProjectRecord>,
        checkouts: &HashMap<String, Option<GitCheckout>>,
    ) -> BTreeSet<String> {
        let server_id = get_pid_lock_info(&self.paseo_home)
            .ok()
            .flatten()
            .and_then(|info| info.server_id)
            .flatten();
        let mut changed = BTreeSet::new();
        for project in projects {
            let Some(checkout) = checkouts.get(&project.root_path) else {
                continue;
            };
            let kind = project_kind_for_checkout(checkout.is_some());
            let key = derive_project_key_for_checkout(
                &project.root_path,
                checkout.as_ref(),
                server_id.as_deref(),
            );
            if project.kind == kind && project.project_key == key {
                continue;
            }
            let mut applied = false;
            let updated = self.projects.update_with(&project.project_id, |current| {
                if current.archived_at.as_option().is_some()
                    || current.root_path != project.root_path
                {
                    return;
                }
                current.kind = kind;
                current.project_key = key;
                current.updated_at = iso8601_utc_now();
                applied = true;
            });
            match updated {
                Ok(_) if applied => {
                    changed.insert(project.project_id);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, project_id = %project.project_id, "Failed to reconcile project");
                }
            }
        }
        changed
    }

    fn update_workspaces(
        &self,
        workspaces: Vec<WorkspaceRecord>,
        checkouts: &HashMap<String, Option<GitCheckout>>,
    ) -> BTreeMap<String, String> {
        let mut changed = BTreeMap::new();
        for workspace in workspaces {
            let Some(checkout) = checkouts.get(&workspace.cwd) else {
                continue;
            };
            let managed = workspace.project_id.is_none()
                && managed_workspace::scope(&self.paseo_home, &workspace.cwd).is_some();
            let observed = self.placement_input(checkout.as_ref(), managed);
            let now = iso8601_utc_now();
            if reconcile_workspace_placement(&workspace, Some(&observed), &now).is_none() {
                continue;
            }
            let mut applied = false;
            let updated = self
                .workspaces
                .update_with(&workspace.workspace_id, |current| {
                    // An archive removes the directory after the record, so this read may have
                    // seen it half deleted. It may also be older than a branch rename.
                    if current.archived_at.as_option().is_some()
                        || current.cwd != workspace.cwd
                        || current.project_id != workspace.project_id
                        || current.branch != workspace.branch
                        || current.kind != workspace.kind
                    {
                        return;
                    }
                    if let Some(next) =
                        reconcile_workspace_placement(current, Some(&observed), &now)
                    {
                        *current = next;
                        applied = true;
                    }
                });
            match updated {
                Ok(_) if applied => {
                    changed.insert(workspace.workspace_id, workspace.cwd);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, workspace_id = %workspace.workspace_id, "Failed to reconcile workspace");
                }
            }
        }
        changed
    }

    pub(super) fn placement_input(
        &self,
        checkout: Option<&GitCheckout>,
        managed: bool,
    ) -> CheckoutPlacementInput {
        CheckoutPlacementInput {
            is_git: checkout.is_some(),
            current_branch: checkout.and_then(|checkout| checkout.branch.clone()),
            worktree_root: checkout.map(|checkout| checkout.root_path.clone()),
            is_paseo_owned_worktree: !managed
                && checkout.is_some_and(|checkout| {
                    crate::services::is_paseo_owned_worktree_path(
                        &checkout.root_path,
                        &self.paseo_home,
                    )
                }),
            main_repo_root: checkout
                .and_then(|checkout| checkout.main_repo_root.clone())
                .filter(|_| !managed),
        }
    }
}

/// A failed read of a repository (no git, a refused owner, a bare repository) does not mean that
/// there is none.
fn holds_git_data(cwd: &Path) -> bool {
    let boundary = managed_workspace::git_boundary(cwd);
    cwd.ancestors()
        .take_while(|path| boundary.is_none_or(|boundary| path.starts_with(boundary)))
        .any(|path| path.join(".git").exists())
        || (cwd.join("HEAD").is_file() && cwd.join("objects").is_dir())
}
