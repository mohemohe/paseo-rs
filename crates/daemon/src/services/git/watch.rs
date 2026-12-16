//! One native watcher per observed checkout. The callback only advances a
//! deadline, so a busy checkout cannot fill a queue or spawn per-event tasks.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::{Config, EventKindMask, PathOp, RecommendedWatcher, Watcher};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::GitRuntimeService;

const DEBOUNCE: Duration = Duration::from_secs(1);

pub(crate) struct CheckoutWatch {
    watcher: Option<RecommendedWatcher>,
    deadline: Arc<Mutex<Option<Instant>>>,
}

impl CheckoutWatch {
    pub(crate) async fn start(
        git: &GitRuntimeService,
        cwd: &str,
        wake: Arc<Notify>,
    ) -> Option<Self> {
        let snapshot = match git.cached(cwd) {
            Some(snapshot) => snapshot,
            None => git.refresh_git(cwd, Some(super::GIT_SNAPSHOT_TTL)).await,
        };
        let facts = snapshot.git.as_ref()?;
        let root = PathBuf::from(&facts.repo_root);
        let (git_dir, common_dir) = facts.git_dirs.clone()?;
        tokio::task::spawn_blocking(move || {
            Self::install(&root, git_dir, common_dir, wake)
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

        let deadline = Arc::new(Mutex::new(None));
        let pending = Arc::clone(&deadline);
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
                let first = pending
                    .lock()
                    .expect("watch deadline poisoned")
                    .replace(Instant::now() + DEBOUNCE)
                    .is_none();
                if first {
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
            deadline,
        })
    }

    pub(super) async fn wait_for_change(&self, wake: &Notify) {
        loop {
            match self.deadline() {
                Some(deadline) => {
                    tokio::time::sleep_until(deadline).await;
                    if self.take_due(Instant::now()) {
                        return;
                    }
                }
                None => wake.notified().await,
            }
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        *self.deadline.lock().expect("watch deadline poisoned")
    }

    pub(crate) fn take_due(&self, now: Instant) -> bool {
        self.deadline
            .lock()
            .expect("watch deadline poisoned")
            .take_if(|deadline| *deadline <= now)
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
