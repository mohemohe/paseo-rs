//! One native watcher per observed checkout. The callback only advances a
//! deadline, so a busy checkout cannot fill a queue or spawn per-event tasks.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::{Config, EventKindMask, PathOp, RecommendedWatcher, Watcher};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::GitRuntimeService;

/// Quiet time before the background observer reads a changed checkout again.
pub(crate) const OBSERVER_DEBOUNCE: Duration = Duration::from_secs(1);
/// Upstream `DiffSubscriptions.invalidate`.
pub(super) const DIFF_DEBOUNCE: Duration = Duration::from_millis(150);

const MAX_DIFF_DEBOUNCE: Duration = Duration::from_secs(3);

struct PendingChange {
    first: Instant,
    deadline: Instant,
}

pub(crate) struct CheckoutWatch {
    watcher: Option<RecommendedWatcher>,
    pending: Arc<Mutex<Option<PendingChange>>>,
}

impl CheckoutWatch {
    pub(crate) async fn start(
        git: &GitRuntimeService,
        cwd: &str,
        wake: Arc<Notify>,
        debounce: Duration,
    ) -> Option<Self> {
        let snapshot = match git.cached(cwd) {
            Some(snapshot) => snapshot,
            None => git.refresh_git(cwd, Some(super::GIT_SNAPSHOT_TTL)).await,
        };
        let facts = snapshot.git.as_ref()?;
        let root = PathBuf::from(&facts.repo_root);
        let (git_dir, common_dir) = facts.git_dirs.clone()?;
        tokio::task::spawn_blocking(move || {
            Self::install(&root, git_dir, common_dir, wake, debounce)
                .inspect_err(|err| debug_failure(&root, err))
                .ok()
        })
        .await
        .ok()
        .flatten()
    }

    fn install(
        root: &Path,
        git_dir: PathBuf,
        common_dir: PathBuf,
        wake: Arc<Notify>,
        debounce: Duration,
    ) -> notify::Result<Self> {
        let mut paths = vec![PathOp::watch_recursive(root)];
        // A normal .git is already covered by the root. Linked worktrees
        // also need the per-worktree HEAD/index and the shared refs. Watch
        // their parents so atomic replacements don't invalidate the watch.
        for dir in [&git_dir, &common_dir] {
            if !dir.starts_with(root) {
                paths.push(PathOp::watch_non_recursive(dir));
                let refs = dir.join("refs");
                if refs.is_dir() {
                    paths.push(PathOp::watch_recursive(refs));
                }
            }
            if git_dir == common_dir {
                break;
            }
        }

        let pending = Arc::new(Mutex::new(None::<PendingChange>));
        let callback_pending = Arc::clone(&pending);
        let objects = common_dir.join("objects");
        let mut watcher = RecommendedWatcher::new(
            move |result: notify::Result<notify::Event>| {
                match result {
                    Ok(event)
                        if !event.need_rescan()
                            && !event.paths.is_empty()
                            && event.paths.iter().all(|path| path.starts_with(&objects)) =>
                    {
                        return;
                    }
                    Err(err) => debug_failure(&git_dir, &err),
                    _ => {}
                }
                let mut change = callback_pending.lock().expect("watch deadline poisoned");
                let now = Instant::now();
                if let Some(change) = change.as_mut() {
                    change.deadline = now + debounce;
                } else {
                    *change = Some(PendingChange {
                        first: now,
                        deadline: now + debounce,
                    });
                    drop(change);
                    wake.notify_one();
                }
            },
            Config::default()
                .with_event_kinds(EventKindMask::CORE)
                .with_follow_symlinks(false),
        )?;
        watcher.update_paths(paths)?;
        Ok(Self {
            watcher: Some(watcher),
            pending,
        })
    }

    pub(super) async fn wait_for_change(&self, wake: &Notify) {
        loop {
            // Unlike workspace observation, live diffs have no periodic poll.
            let deadline = {
                let mut pending = self.pending.lock().expect("watch deadline poisoned");
                let deadline = pending
                    .as_ref()
                    .map(|change| change.deadline.min(change.first + MAX_DIFF_DEBOUNCE));
                if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                    *pending = None;
                    return;
                }
                deadline
            };
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => wake.notified().await,
            }
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending
            .lock()
            .expect("watch deadline poisoned")
            .as_ref()
            .map(|change| change.deadline)
    }

    pub(crate) fn take_due(&self, now: Instant) -> bool {
        self.pending
            .lock()
            .expect("watch deadline poisoned")
            .take_if(|change| change.deadline <= now)
            .is_some()
    }
}

impl Drop for CheckoutWatch {
    fn drop(&mut self) {
        // FSEvents stops and joins its run loop on drop.
        if let Some(watcher) = self.watcher.take() {
            tokio::task::spawn_blocking(move || drop(watcher));
        }
    }
}

// The daemon has no logging facade. Keep watch failures silent unless
// debug logging is explicitly enabled.
fn debug_failure(path: &Path, error: &notify::Error) {
    if matches!(std::env::var("RUST_LOG").as_deref(), Ok("debug" | "trace")) {
        eprintln!(
            "DEBUG git watch {}: {error}; polling remains active",
            path.display()
        );
    }
}
