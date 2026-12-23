//! Directory picker and composer search (upstream utils/directory-suggestions.ts).
use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::file_explorer::readable_path;
use icu_collator::{Collator, CollatorBorrowed};
use paseo_protocol::{
    DirectoryMatchMode, DirectorySuggestionEntry as Entry, DirectorySuggestionKind as Kind,
    DirectorySuggestionsRequest, DirectorySuggestionsResponse, RequiredNullable,
};

const HIDDEN: &[&str] = &[
    ".agents",
    ".claude",
    ".codex",
    ".cursor",
    ".github",
    ".opencode",
    ".paseo",
    ".vscode",
];
const SKIP: &[&str] = &[
    "node_modules",
    "venv",
    "env",
    "virtualenv",
    "dist",
    "build",
    "target",
    "out",
    "coverage",
    "vendor",
    "__pycache__",
    ".git",
];

type Children = Vec<(String, fs::FileType)>;

const MAX_CALLS: usize = 2;
const MAX_WORKERS: usize = 32;
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_CALLS);
type CallResult = Option<Arc<dyn Any + Send + Sync>>;
static IN_FLIGHT: LazyLock<Mutex<HashMap<PathBuf, Flight>>> = LazyLock::new(Default::default);

struct Flight {
    kind: TypeId,
    result: tokio::sync::watch::Sender<CallResult>,
    waiters: std::sync::Weak<Waiters>,
}

// A search can expire while another search still needs the same operation.
struct Waiters {
    cancelled: Arc<AtomicBool>,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for Waiters {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

// The blocking closure owns the reservation even after its last waiter times out.
struct Reservation(PathBuf);

impl Drop for Reservation {
    fn drop(&mut self) {
        IN_FLIGHT.lock().unwrap().remove(&self.0);
    }
}

#[derive(Clone)]
struct SearchFs {
    timeout: Duration,
    // Bound for waiting on another operation for the same path, separate from execution.
    wait: Duration,
    read: fn(&Path, &AtomicBool) -> Option<Children>,
    cancelled: Arc<AtomicBool>,
}

impl Default for SearchFs {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(2),
            wait: Duration::from_secs(2),
            read: read_children,
            cancelled: Arc::default(),
        }
    }
}

impl SearchFs {
    async fn call<T: Clone + Send + Sync + 'static>(
        &self,
        path: &Path,
        operation: impl FnOnce(&Path, &AtomicBool) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        self.call_with_slots(&SLOTS, path, operation).await
    }

    async fn call_with_slots<T: Clone + Send + Sync + 'static>(
        &self,
        slots: &'static tokio::sync::Semaphore,
        path: &Path,
        operation: impl FnOnce(&Path, &AtomicBool) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let mut permit = None;
        let wait_deadline = tokio::time::Instant::now() + self.wait;
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            // Each filesystem operation has a distinct result type.
            let kind = TypeId::of::<T>();
            let flight = {
                let mut paths = IN_FLIGHT.lock().unwrap();
                if let Some(active) = paths.get(path) {
                    // No remaining waiters means this path already stalled.
                    let live = active.waiters.upgrade()?;
                    Some((
                        active.result.subscribe(),
                        (active.kind == kind).then_some(live),
                        None,
                    ))
                } else if let Some(slot) = permit.take() {
                    // Stalled calls retain their worker after releasing their slot.
                    if paths.len() >= MAX_WORKERS {
                        return None;
                    }
                    let waiters = Arc::new(Waiters {
                        cancelled: Arc::default(),
                        _permit: slot,
                    });
                    let (result, rx) = tokio::sync::watch::channel(None);
                    paths.insert(
                        path.to_owned(),
                        Flight {
                            kind,
                            result: result.clone(),
                            waiters: Arc::downgrade(&waiters),
                        },
                    );
                    Some((
                        rx,
                        Some(waiters),
                        Some((Reservation(path.to_owned()), result)),
                    ))
                } else {
                    None
                }
            };
            let Some((mut rx, waiters, start)) = flight else {
                // Recheck the path after queuing in case another caller started it.
                permit = Some(slots.acquire().await.ok()?);
                continue;
            };
            drop(permit.take());
            let Some(waiters) = waiters else {
                // The worker can keep its sender alive after its own waiters expire.
                let _ = tokio::time::timeout_at(wait_deadline, rx.changed())
                    .await
                    .ok()?;
                continue;
            };
            let deadline = tokio::time::Instant::now() + self.timeout;
            if let Some((slot, result)) = start {
                let cancelled = waiters.cancelled.clone();
                tokio::task::spawn_blocking(move || {
                    let value = if cancelled.load(Ordering::Relaxed) {
                        None
                    } else {
                        operation(&slot.0, &cancelled).map(|v| Arc::new(v) as Arc<_>)
                    };
                    drop(slot);
                    let _ = result.send(value);
                });
            }
            tokio::time::timeout_at(deadline, rx.changed())
                .await
                .ok()?
                .ok()?;
            return rx.borrow().as_ref()?.downcast_ref::<T>().cloned();
        }
    }

    async fn resolve(&self, path: &Path) -> Option<PathBuf> {
        self.call(path, |p, _| fs::canonicalize(p).ok()).await
    }

    async fn metadata(&self, path: &Path) -> Option<fs::Metadata> {
        self.call(path, |p, _| fs::metadata(p).ok()).await
    }
}

pub(crate) async fn handle(
    home: PathBuf,
    request: DirectorySuggestionsRequest,
) -> DirectorySuggestionsResponse {
    handle_with_fs(home, request, SearchFs::default()).await
}

async fn handle_with_fs(
    home: PathBuf,
    request: DirectorySuggestionsRequest,
    filesystem: SearchFs,
) -> DirectorySuggestionsResponse {
    let progress = Arc::new(Mutex::new(Some(Progress::default())));
    let worker_progress = Arc::clone(&progress);
    let worker_request = request.clone();
    let cancelled = filesystem.cancelled.clone();
    let worker = tokio::spawn(async move {
        search(
            &worker_request,
            &home,
            std::env::home_dir(),
            &worker_progress,
            filesystem,
        )
        .await
    });
    finish_search(
        request,
        &progress,
        worker,
        cancelled,
        Duration::from_secs(5),
    )
    .await
}

#[derive(Default)]
struct Progress {
    exact: Option<Entry>,
    matches: Vec<(Rank, Entry)>,
}

type SharedProgress = Mutex<Option<Progress>>;

async fn finish_search(
    request: DirectorySuggestionsRequest,
    progress: &SharedProgress,
    worker: tokio::task::JoinHandle<Option<()>>,
    cancelled: Arc<AtomicBool>,
    deadline: Duration,
) -> DirectorySuggestionsResponse {
    struct CancelOnDrop(Arc<AtomicBool>, tokio::task::AbortHandle);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            self.1.abort();
        }
    }
    let guard = CancelOnDrop(cancelled, worker.abort_handle());
    let outcome = tokio::time::timeout(deadline, worker).await;
    drop(guard);
    let found = progress.lock().unwrap().take().unwrap();
    if let Ok(Err(_)) = outcome {
        return DirectorySuggestionsResponse {
            request_id: request.request_id,
            entries: vec![],
            directories: vec![],
            error: Some("Directory search failed".to_owned()).into(),
        };
    }
    response(request, found)
}

fn response(request: DirectorySuggestionsRequest, found: Progress) -> DirectorySuggestionsResponse {
    let limit = usize::from(request.limit.unwrap_or(30).clamp(1, 100));
    let mut matches = found.matches;
    matches.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| collator().compare(&x.path, &y.path)));
    let entries: Vec<_> = found
        .exact
        .into_iter()
        .chain(matches.into_iter().map(|(_, entry)| entry))
        .take(limit)
        .collect();
    let directories = entries
        .iter()
        .filter(|e| e.kind == Kind::Directory)
        .map(|e| e.path.clone())
        .collect();
    DirectorySuggestionsResponse {
        request_id: request.request_id,
        directories,
        entries,
        error: RequiredNullable::null(),
    }
}

const CACHE_TTL: Duration = Duration::from_secs(8);

// Preserve insertion order on refresh, as in the upstream Map caches.
struct Cache<T> {
    entries: HashMap<PathBuf, (Instant, Arc<T>)>,
    order: VecDeque<PathBuf>,
}

impl<T> Cache<T> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, path: &Path) -> Option<Arc<T>> {
        let (expires, value) = self.entries.get(path)?;
        (*expires > Instant::now()).then(|| Arc::clone(value))
    }

    fn insert(&mut self, path: &Path, value: Arc<T>, limit: usize, prune_expired: bool) {
        let now = Instant::now();
        if self
            .entries
            .insert(path.to_owned(), (now + CACHE_TTL, value))
            .is_none()
        {
            self.order.push_back(path.to_owned());
        }
        if prune_expired && self.entries.len() > limit {
            self.entries.retain(|_, (expires, _)| *expires > now);
            self.order.retain(|key| self.entries.contains_key(key));
        }
        while self.entries.len() > limit {
            let oldest = self.order.pop_front().unwrap();
            self.entries.remove(&oldest);
        }
    }
}

type IgnoredPaths = Arc<HashSet<PathBuf>>;
static IGNORED: LazyLock<Mutex<Cache<HashSet<PathBuf>>>> =
    LazyLock::new(|| Mutex::new(Cache::new()));

fn ignored_paths(root: &Path, cancelled: &AtomicBool) -> Option<IgnoredPaths> {
    // SearchFs::call already shares the running scan for this root.
    if let Some(paths) = IGNORED.lock().unwrap().get(root) {
        return Some(paths);
    }
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-o",
            "-i",
            "--directory",
            "--exclude-standard",
            "-z",
        ]);
    paseo_core::bounded_command::stop_git_discovery(&mut command);
    let paths = Arc::new(load_ignored_paths(root, cancelled, command));
    if !cancelled.load(Ordering::Relaxed) {
        IGNORED
            .lock()
            .unwrap()
            .insert(root, paths.clone(), 256, true);
    }
    Some(paths)
}

fn load_ignored_paths(
    root: &Path,
    cancelled: &AtomicBool,
    mut command: Command,
) -> HashSet<PathBuf> {
    let deadline = Instant::now() + Duration::from_secs(10);
    paseo_core::bounded_command::configure_background_command(&mut command);
    super::process::strip_daemon_password(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    let Ok(mut child) = command.spawn() else {
        return HashSet::new();
    };
    // Drain large listings concurrently. Keep the group leader unreaped until EOF
    // so descendants holding the pipe can also be stopped safely.
    let mut pipe = child.stdout.take().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = send.send(pipe.read_to_end(&mut bytes).map(|_| bytes));
    });
    let poll = Duration::from_millis(20);
    let mut output = None;
    while !cancelled.load(Ordering::Relaxed) && Instant::now() < deadline {
        if output.is_none() {
            match receive.recv_timeout(poll) {
                Ok(Ok(bytes)) => output = Some(bytes),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                _ => break,
            }
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return parse_ignored_paths(root, output.as_ref().unwrap());
            }
            Ok(Some(_)) => return HashSet::new(),
            Ok(None) => std::thread::sleep(poll),
            Err(_) => break,
        }
    }
    #[cfg(unix)]
    let _ = Command::new("/bin/kill")
        .arg("-KILL")
        .arg(format!("-{}", child.id()))
        .status();
    let _ = child.kill();
    let _ = child.wait();
    HashSet::new()
}

fn parse_ignored_paths(root: &Path, output: &[u8]) -> HashSet<PathBuf> {
    String::from_utf8_lossy(output)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(|s| root.join(s))
        .collect()
}

fn collator() -> &'static CollatorBorrowed<'static> {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR.get_or_init(|| {
        Collator::try_new(Default::default(), Default::default()).expect("compiled ICU data")
    })
}

struct Search {
    fs: SearchFs,
    configured: PathBuf,
    root: PathBuf,
    protected: PathBuf,
    workspace: bool,
    files: bool,
    dirs: bool,
    ignored: IgnoredPaths,
    visited: HashSet<PathBuf>,
    children_only: bool,
}

impl Search {
    fn allowed(&self, resolved: &Path) -> bool {
        resolved.starts_with(&self.root) && readable_path(&self.protected, resolved)
    }

    fn entry(&self, relative: &Path, dir: bool) -> Option<Entry> {
        if (dir && !self.dirs) || (!dir && !self.files) {
            return None;
        }
        Some(Entry {
            path: if self.workspace {
                relative.to_str()?.to_owned()
            } else {
                self.configured.join(relative).to_str()?.to_owned()
            },
            kind: if dir { Kind::Directory } else { Kind::File },
        })
    }

    // Suffix retrieval of an explicitly named path bypasses discovery filters.
    async fn exact(&self, relative: &Path) -> Option<Entry> {
        let resolved = self.fs.resolve(&self.root.join(relative)).await?;
        if !self.allowed(&resolved) {
            return None;
        }
        let meta = self.fs.metadata(&resolved).await?;
        if !meta.is_dir() && !meta.is_file() {
            return None;
        }
        self.entry(relative, meta.is_dir())
    }
}

async fn search(
    req: &DirectorySuggestionsRequest,
    daemon_home: &Path,
    user_home: Option<PathBuf>,
    progress: &SharedProgress,
    filesystem: SearchFs,
) -> Option<()> {
    let cwd = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let workspace = cwd.is_some();
    let configured = Path::new(cwd.unwrap_or("~"));
    let configured = if let Ok(rest) = configured.strip_prefix("~") {
        user_home?.join(rest)
    } else {
        configured.to_owned()
    };
    let root = filesystem.resolve(&configured).await?;
    let protected = filesystem.resolve(daemon_home).await?;
    let files = req.include_files.unwrap_or(false);
    let dirs = req.include_directories.unwrap_or(true);
    if !readable_path(&protected, &root)
        || !filesystem.metadata(&root).await?.is_dir()
        || (!files && !dirs)
    {
        return None;
    }
    let typed = req.query.trim().replace('\\', "/");
    if !workspace && typed.is_empty() {
        return None;
    }
    let mut query = typed.as_str();
    let mut rooted = false;
    if !workspace && (query == "~" || query.starts_with("~/")) {
        rooted = true;
        query = query[1..].trim_start_matches('/');
    }
    let absolute = Path::new(query).is_absolute();
    if absolute {
        rooted = true;
        query = Path::new(query)
            .strip_prefix(&root)
            .or_else(|_| Path::new(query).strip_prefix(&configured))
            .ok()?
            .to_str()?;
    }
    if let Some(rest) = query.strip_prefix("./") {
        rooted = true;
        query = rest.trim_start_matches('/');
    }
    let mut query = query
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/");
    if query.split('/').any(|s| s == "..") {
        return None;
    }
    if !query.is_empty() && typed.ends_with('/') {
        query.push('/');
    }
    let path_query = rooted || workspace && query.contains('/');
    let browse_absolute = absolute && root.parent().is_none() && !query.contains('/');
    let suffix = matches!(req.match_mode, Some(DirectoryMatchMode::Suffix));
    let limit = usize::from(req.limit.unwrap_or(30).clamp(1, 100));
    let mut search = Search {
        fs: filesystem,
        configured,
        root,
        protected,
        workspace,
        files,
        dirs,
        ignored: Arc::default(),
        visited: HashSet::new(),
        children_only: query.is_empty() || browse_absolute,
    };
    let mut exact_entry = None;
    if !query.is_empty()
        && (browse_absolute || path_query && (suffix || !workspace))
        && let Some(exact) = search.exact(Path::new(query.trim_end_matches('/'))).await
    {
        progress.lock().unwrap().as_mut()?.exact = Some(exact.clone());
        exact_entry = Some(exact);
        if limit == 1 {
            return Some(());
        }
    }
    let mut start = PathBuf::new();
    if browse_absolute {
        start.push(&query);
    } else if !workspace
        && rooted
        && let Some((parent, _)) = query.rsplit_once('/')
        && let Some(real) = search.fs.resolve(&search.root.join(parent)).await
        && search.allowed(&real)
        && search.fs.metadata(&real).await.is_some_and(|m| m.is_dir())
    {
        start.push(parent);
        if cfg!(target_os = "macos") && real.starts_with(search.root.join("Library")) {
            search.children_only = true;
        }
    }
    if workspace {
        // Git has its own process timeout and remains subject to the overall deadline.
        let git = SearchFs {
            timeout: Duration::from_secs(10),
            wait: Duration::from_secs(2),
            ..search.fs.clone()
        };
        search.ignored = git.call(&search.root, ignored_paths).await?;
    }
    let mut tree = Branch::new(start, 0);
    let query = query.to_lowercase();
    let mut confident = false;
    let mut scanned = 0;
    let confidence_threshold = query.encode_utf16().count() * 2;
    while let Some((relative, dir)) = tree.next(&mut search, progress).await {
        scanned += 1;
        if let Some(name) = relative.file_name().and_then(|n| n.to_str())
            && !name.starts_with('.')
            && let Some(entry) = search.entry(&relative, dir)
            && exact_entry.as_ref() != Some(&entry)
            && let Some(rank) = rank(
                &query,
                &relative.to_string_lossy().to_lowercase(),
                path_query,
                suffix,
                dir,
            )
        {
            confident |= rank.tier < 4 || rank.spread <= confidence_threshold;
            progress
                .lock()
                .unwrap()
                .as_mut()?
                .matches
                .push((rank, entry));
        }
        if !search.children_only
            && (scanned >= 20_000 || !workspace && scanned >= 5000 && confident)
        {
            break;
        }
    }
    Some(())
}

struct Listing {
    #[cfg(unix)]
    stamp: (i64, i64, i64, i64),
    children: Children,
}

#[cfg(unix)]
static LISTINGS: LazyLock<Mutex<Cache<Listing>>> = LazyLock::new(|| Mutex::new(Cache::new()));

async fn listing(parent: &Path, filesystem: &SearchFs) -> Option<Arc<Listing>> {
    // Windows directory timestamps cannot reliably validate child changes.
    #[cfg(unix)]
    let stamp = {
        use std::os::unix::fs::MetadataExt;
        let meta = filesystem.metadata(parent).await?;
        let stamp = (
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        );
        if let Some(hit) = LISTINGS.lock().unwrap().get(parent)
            && hit.stamp == stamp
        {
            return Some(hit);
        }
        stamp
    };
    let mut children = filesystem.call(parent, filesystem.read).await?;
    children.sort_by(|a, b| collator().compare(&a.0, &b.0));
    let listing = Arc::new(Listing {
        #[cfg(unix)]
        stamp,
        children,
    });
    #[cfg(unix)]
    LISTINGS
        .lock()
        .unwrap()
        .insert(parent, listing.clone(), 4_000, false);
    Some(listing)
}

fn read_children(parent: &Path, cancelled: &AtomicBool) -> Option<Children> {
    let mut children = Vec::new();
    let mut entries = fs::read_dir(parent).ok()?;
    while !cancelled.load(Ordering::Relaxed) {
        let Some(entry) = entries.next() else {
            return Some(children);
        };
        let entry = entry.ok()?;
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        if let (Ok(name), Ok(kind)) = (entry.file_name().into_string(), entry.file_type())
            && (kind.is_dir() || kind.is_file() || kind.is_symlink())
        {
            children.push((name, kind));
        }
    }
    None
}

// Give each sibling subtree one turn per round, recursively, so a large
// dependency tree cannot exhaust the scan budget ahead of its peers.
struct Branch {
    relative: PathBuf,
    depth: usize,
    children: Option<(PathBuf, Arc<Listing>, usize)>,
    branches: VecDeque<Branch>,
}
impl Branch {
    fn new(relative: PathBuf, depth: usize) -> Self {
        Self {
            relative,
            depth,
            children: None,
            branches: VecDeque::new(),
        }
    }
    async fn next(
        &mut self,
        search: &mut Search,
        progress: &SharedProgress,
    ) -> Option<(PathBuf, bool)> {
        progress.lock().unwrap().as_ref()?;
        if self.children.is_none() {
            let parent = search.fs.resolve(&search.root.join(&self.relative)).await?;
            if !search.allowed(&parent) || !search.visited.insert(parent.clone()) {
                return None;
            }
            let entries = listing(&parent, &search.fs).await?;
            self.children = Some((parent, entries, 0));
        }
        let (parent, entries, index) = self.children.as_mut()?;
        while let Some((name, meta)) = entries.children.get(*index) {
            if search.fs.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            *index += 1;
            let path = parent.join(name);
            let dir = if meta.is_symlink() {
                let Some(real) = search.fs.resolve(&path).await else {
                    continue;
                };
                if !search.allowed(&real)
                    || real.ancestors().any(|p| search.ignored.contains(p))
                    || (!search.workspace
                        && cfg!(target_os = "macos")
                        && !search.children_only
                        && real.starts_with(search.root.join("Library")))
                {
                    continue;
                }
                let Some(kind) = search.fs.metadata(&real).await else {
                    continue;
                };
                if !kind.is_dir() && !kind.is_file() {
                    continue;
                }
                kind.is_dir()
            } else {
                if !search.allowed(&path)
                    || search.ignored.contains(&path)
                    || (!search.workspace
                        && cfg!(target_os = "macos")
                        && path == search.root.join("Library"))
                    || (!meta.is_dir() && !meta.is_file())
                {
                    continue;
                }
                meta.is_dir()
            };
            if dir {
                if SKIP.contains(&name.as_str())
                    || name.starts_with('.')
                        && !(search.workspace && HIDDEN.contains(&name.as_str()))
                {
                    continue;
                }
            } else if !search.files || name.starts_with('.') {
                continue;
            }
            let relative = self.relative.join(name);
            if dir && !search.children_only && self.depth + 1 < 12 {
                self.branches
                    .push_back(Self::new(relative.clone(), self.depth + 1));
            }
            return Some((relative, dir));
        }
        while let Some(mut child) = self.branches.pop_front() {
            progress.lock().unwrap().as_ref()?;
            if let Some(entry) = Box::pin(child.next(search, progress)).await {
                self.branches.push_back(child);
                return Some(entry);
            }
        }
        None
    }
}

#[derive(PartialOrd, Ord, PartialEq, Eq)]
struct Rank {
    tier: u8,
    segment: usize,
    offset: usize,
    spread: usize,
    depth: usize,
    file: bool,
}

fn rank(query: &str, path: &str, path_query: bool, suffix: bool, dir: bool) -> Option<Rank> {
    const NONE: usize = usize::MAX;
    let segments: Vec<_> = path.split('/').collect();
    let mut score = Rank {
        tier: 5,
        segment: NONE,
        offset: NONE,
        spread: NONE,
        depth: segments.len(),
        file: !dir,
    };
    if query.is_empty() {
        return Some(score);
    }
    if suffix && !Path::new(path).ends_with(query) {
        return None;
    }
    if !path_query {
        let basename = segments.last()?;
        let fuzzy = subsequence(query, basename, false)
            .map(|(start, width)| start + width - query.encode_utf16().count());
        let offset = path
            .find(query)
            .map(|n| path[..n].encode_utf16().count())
            .unwrap_or(NONE);
        for (index, segment) in segments.iter().enumerate() {
            let tier = if *segment == query {
                0
            } else if segment.starts_with(query) {
                1
            } else if segment.contains(query) {
                2
            } else {
                continue;
            };
            if tier < score.tier {
                score.tier = tier;
                score.segment = index;
            }
        }
        if score.tier < 5 || fuzzy.is_some() {
            score.tier = score.tier.min(4);
            score.offset = offset;
            score.spread = fuzzy.unwrap_or(NONE);
            return Some(score);
        }
    }
    if let Some((tier, offset, spread)) = path_match(query, path) {
        score.tier = tier;
        score.offset = offset;
        score.spread = spread;
    } else if !suffix {
        return None;
    }
    Some(score)
}

fn subsequence(query: &str, text: &str, word_only: bool) -> Option<(usize, usize)> {
    let mut remaining = query.chars().peekable();
    let mut first = None;
    let mut offset = 0;
    for c in text.chars() {
        if word_only && c.is_whitespace() {
            remaining = query.chars().peekable();
            first = None;
        } else if remaining.next_if_eq(&c).is_some() {
            let start = *first.get_or_insert(offset);
            if remaining.peek().is_none() {
                return Some((start, offset + c.len_utf16() - start));
            }
        }
        offset += c.len_utf16();
    }
    None
}

// The protocol's scorePathMatch retries against just ASCII alphanumerics,
// mapping the compact offset back into the original UTF-16 path.
fn path_match(query: &str, path: &str) -> Option<(u8, usize, usize)> {
    if let Some(score) = text_match(query, path) {
        return Some(score);
    }
    let compact: String = query.chars().filter(char::is_ascii_alphanumeric).collect();
    if compact.is_empty() {
        return None;
    }
    let candidate: String = path.chars().filter(char::is_ascii_alphanumeric).collect();
    let (tier, index, spread) = text_match(&compact, &candidate)?;
    let (offset, _) = path
        .char_indices()
        .filter(|(_, c)| c.is_ascii_alphanumeric())
        .nth(index)?;
    Some((tier, path[..offset].encode_utf16().count(), spread))
}

fn text_match(query: &str, path: &str) -> Option<(u8, usize, usize)> {
    if query == path {
        return Some((0, 0, usize::MAX));
    }
    let mut best = None;
    let mut position = 0;
    while let Some(found) = path[position..].find(query) {
        let i = position + found;
        let before = i == 0 || !path.as_bytes()[i - 1].is_ascii_alphanumeric();
        let after = !path
            .as_bytes()
            .get(i + query.len())
            .is_some_and(u8::is_ascii_alphanumeric);
        let tier = if before && after {
            1
        } else if i == 0 {
            2
        } else if before {
            3
        } else {
            4
        };
        if best.is_none_or(|(t, _, _)| tier < t) {
            best = Some((tier, path[..i].encode_utf16().count(), usize::MAX));
        }
        if tier == 1 {
            break;
        }
        position = i + query.chars().next()?.len_utf8();
    }
    best.or_else(|| subsequence(query, path, true).map(|(start, width)| (4, start, width)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    fn request(root: &Path, query: &str) -> DirectorySuggestionsRequest {
        DirectorySuggestionsRequest {
            request_id: "test".into(),
            query: query.into(),
            cwd: Some(root.to_string_lossy().into_owned()),
            include_files: Some(true),
            include_directories: None,
            match_mode: None,
            limit: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_tree_reuses_listing_across_requests() {
        let tmp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for i in 0..128 {
            fs::create_dir(root.join(format!("folder{i:03}"))).unwrap();
        }
        fs::write(root.join("folder127/needle.txt"), "").unwrap();
        let cached = || LISTINGS.lock().unwrap().get(&root).unwrap();
        let first = handle(state.path().to_owned(), request(&root, "folder")).await;
        assert!(!first.directories.is_empty());
        let before = cached();
        let second = handle(state.path().to_owned(), request(&root, "needle")).await;
        assert_eq!(second.entries[0].path, "folder127/needle.txt");
        assert!(Arc::ptr_eq(&before, &cached()));
    }

    #[test]
    fn workspace_fuzzy_and_suffix() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        fs::write(root.join(".gitignore"), "generated/\n").unwrap();
        for folder in [
            "src",
            "generated",
            ".claude",
            ".private",
            "target",
            "node_modules",
            "state",
        ] {
            fs::create_dir(root.join(folder)).unwrap();
            fs::write(root.join(folder).join("index.ts"), "").unwrap();
        }
        fs::write(root.join("otherindex.ts"), "").unwrap();
        let paths = |req| {
            suggestions(req, &root.join("state"))
                .entries
                .into_iter()
                .map(|e| e.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            paths(request(root, "idx")),
            [".claude/index.ts", "src/index.ts", "otherindex.ts"]
        );
        assert_eq!(paths(request(root, "src index")), ["src/index.ts"]);
        let mut req = request(root, "INDEX.ts");
        req.match_mode = Some(DirectoryMatchMode::Suffix);
        assert_eq!(paths(req.clone()), ["src/index.ts", ".claude/index.ts"]);
        req.query = "generated/index.ts".into();
        assert_eq!(paths(req), ["generated/index.ts"]);
    }

    #[test]
    fn blank_children_and_ranked_limits() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        for name in ["test", "tests", "atest", "toast"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::create_dir(root.join("tests/nested")).unwrap();
        fs::write(root.join("test.txt"), "").unwrap();
        let mut req = request(root, "");
        req.include_files = None;
        let state_dir = tempdir().unwrap();
        let state = state_dir.path();
        assert_eq!(
            suggestions(req.clone(), state).directories,
            ["atest", "test", "tests", "toast"]
        );
        req.query = "test".into();
        req.limit = Some(2);
        assert_eq!(suggestions(req, state).directories, ["test", "tests"]);
    }

    #[test]
    fn managed_worktrees_are_readable_but_daemon_state_is_private() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let checkout = home.join("worktrees/checkout");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("example.rs"), "").unwrap();
        fs::write(home.join("config.json"), "").unwrap();
        assert_eq!(
            suggestions(request(&checkout, "example"), home)
                .entries
                .len(),
            1
        );
        assert!(
            suggestions(request(home, "config"), home)
                .entries
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_symlinks_cannot_escape_even_for_exact_suffixes() {
        let tmp = tempdir().unwrap();
        fs::create_dir(tmp.path().join("state")).unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::write(tmp.path().join("outside.txt"), "").unwrap();
        std::os::unix::fs::symlink(tmp.path(), root.join("link")).unwrap();
        let mut req = request(&root, "link/outside.txt");
        req.match_mode = Some(DirectoryMatchMode::Suffix);
        assert!(
            suggestions(req, &tmp.path().join("state"))
                .entries
                .is_empty()
        );
    }

    #[tokio::test]
    async fn overlapping_searches_share_daemon_home_lookup() {
        let state = tempdir().unwrap();
        let home = state.path().to_owned();
        let roots = [tempdir().unwrap(), tempdir().unwrap()];
        for root in &roots {
            fs::write(root.path().join("needle.txt"), "").unwrap();
        }

        // Hold one canonicalization until both searches subscribe to that task.
        let filesystem = SearchFs::default();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let mut lookup = Box::pin(filesystem.call(&home, move |path, _| {
            started.send(()).unwrap();
            wait.recv().ok()?;
            fs::canonicalize(path).ok()
        }));
        tokio::select! {
            result = &mut lookup => panic!("unexpected completion: {result:?}"),
            result = ready => result.unwrap(),
        }
        let searches = roots
            .each_ref()
            .map(|root| tokio::spawn(handle(home.clone(), request(root.path(), "needle"))));
        tokio::time::timeout(filesystem.timeout, async {
            while IN_FLIGHT.lock().unwrap()[&home].result.receiver_count() != 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        release.send(()).unwrap();
        assert!(lookup.await.is_some());
        for search in searches {
            let result = search.await.unwrap();
            assert_eq!(result.entries.len(), 1);
            assert_eq!(result.entries[0].path, "needle.txt");
        }
    }

    #[test]
    fn cancelled_ignore_scan_reaps_child() {
        let root = tempdir().unwrap();
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let mut command = Command::new("sh");
            command
                .current_dir(root.path())
                .args(["-c", "echo $$ > pid && exec sleep 30"]);
            let scan = scope.spawn(|| load_ignored_paths(root.path(), &cancelled, command));
            let start = Instant::now();
            let pid = loop {
                if let Ok(pid) = fs::read_to_string(root.path().join("pid"))
                    && let Ok(pid) = pid.trim().parse::<u32>()
                {
                    break pid;
                }
                assert!(start.elapsed() < Duration::from_secs(3));
                std::thread::sleep(Duration::from_millis(10));
            };
            let start = Instant::now();
            cancelled.store(true, Ordering::Relaxed);
            assert!(scan.join().unwrap().is_empty());
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(
                !Command::new("/bin/kill")
                    .arg("-0")
                    .arg(pid.to_string())
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        });
    }

    #[test]
    fn upstream_filesystem_limits() {
        assert_eq!((MAX_CALLS, MAX_WORKERS), (2, 32));
    }

    #[tokio::test]
    async fn queued_call_gets_full_timeout_after_slot_release() {
        static TEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_CALLS);
        let root = tempdir().unwrap();
        let holders = SearchFs {
            timeout: Duration::from_secs(10),
            ..SearchFs::default()
        };
        let mut blocked = Vec::new();
        for i in 0..2 {
            let path = root.path().join(i.to_string());
            let fs = holders.clone();
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let task = tokio::spawn(async move {
                fs.call_with_slots(&TEST_SLOTS, &path, move |_, _| {
                    started.send(()).unwrap();
                    wait.recv().ok()
                })
                .await
            });
            tokio::time::timeout(holders.timeout, ready)
                .await
                .unwrap()
                .unwrap();
            blocked.push((release, task));
        }

        let fs = SearchFs {
            timeout: Duration::from_secs(1),
            ..SearchFs::default()
        };
        let path = root.path().join("queued");
        let mut third = Box::pin(fs.call_with_slots(&TEST_SLOTS, &path, |_, _| Some(42)));
        // Keep polling past the operation budget while both slots are occupied.
        assert!(
            tokio::time::timeout(fs.timeout * 2, &mut third)
                .await
                .is_err()
        );

        let (release, first) = blocked.pop().unwrap();
        release.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(holders.timeout, third).await.unwrap(),
            Some(42)
        );
        assert_eq!(first.await.unwrap(), Some(()));
        let (release, second) = blocked.pop().unwrap();
        release.send(()).unwrap();
        assert_eq!(second.await.unwrap(), Some(()));
    }

    #[tokio::test]
    async fn waiting_for_other_operations_shares_one_deadline() {
        static TEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let root = tempdir().unwrap();
        let path = root.path().canonicalize().unwrap().join("shared");
        // Four completions spaced far enough apart that resetting the deadline
        // after any of them would extend the total wait well past `wait`.
        let step = Duration::from_millis(150);
        let wait = Duration::from_millis(400);
        let fs = SearchFs {
            timeout: Duration::from_secs(5),
            wait,
            ..SearchFs::default()
        };
        let waiters = Arc::new(Waiters {
            cancelled: Arc::default(),
            _permit: TEST_SLOTS.acquire().await.unwrap(),
        });
        let insert = |kind: TypeId| {
            let (result, _rx) = tokio::sync::watch::channel(None);
            IN_FLIGHT.lock().unwrap().insert(
                path.clone(),
                Flight {
                    kind,
                    result: result.clone(),
                    waiters: Arc::downgrade(&waiters),
                },
            );
            (Reservation(path.clone()), result)
        };
        let start = Instant::now();
        let mut waiter = tokio::spawn({
            let fs = fs.clone();
            let path = path.clone();
            async move {
                fs.call_with_slots(&TEST_SLOTS, &path, |_, _| Some(0usize))
                    .await
            }
        });
        let mut result = None;
        let mut elapsed = None;
        let mut current = insert(TypeId::of::<i32>());
        for i in 0..4u32 {
            let subscribe_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            while current.1.receiver_count() == 0 && !waiter.is_finished() {
                assert!(
                    tokio::time::Instant::now() < subscribe_deadline,
                    "waiter did not subscribe within the bound"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if waiter.is_finished() {
                break;
            }
            // Observe completion as soon as it happens instead of waiting for
            // the current step sleep to end, so wakeup delays cannot inflate
            // the measured elapsed time.
            tokio::select! {
                biased;
                joined = &mut waiter => {
                    elapsed = Some(start.elapsed());
                    result = Some(joined.unwrap());
                    break;
                }
                _ = tokio::time::sleep(step) => {}
            }
            let _ = current
                .1
                .send(Some(Arc::new(i as i32) as Arc<dyn Any + Send + Sync>));
            drop(current.0);
            current = insert(if i % 2 == 0 {
                TypeId::of::<u64>()
            } else {
                TypeId::of::<i32>()
            });
        }
        let (result, elapsed) = match (result, elapsed) {
            (Some(result), Some(elapsed)) => (result, elapsed),
            _ => {
                let result = tokio::time::timeout(Duration::from_secs(5), waiter)
                    .await
                    .unwrap()
                    .unwrap();
                (result, start.elapsed())
            }
        };
        drop(current);
        assert!(result.is_none());
        assert!(elapsed >= wait - Duration::from_millis(100), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(800), "{elapsed:?}");
    }

    #[tokio::test]
    async fn stalled_calls_leave_room_for_healthy_search() {
        let state = tempdir().unwrap();
        let root = tempdir().unwrap();
        let filesystem = SearchFs::default();
        let mut releases = Vec::new();
        for i in 0..MAX_CALLS {
            let path = state.path().join(i.to_string());
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            let call = filesystem.call(&path, move |_, _| {
                started.send(()).unwrap();
                wait.recv().ok()
            });
            tokio::select! {
                result = call => panic!("unexpected completion: {result:?}"),
                result = ready => result.unwrap(),
            }
        }
        fs::write(root.path().join("needle.txt"), "").unwrap();
        let result = handle(state.path().to_owned(), request(root.path(), "needle")).await;
        drop(releases);
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].path, "needle.txt");
    }

    #[tokio::test]
    async fn timed_out_call_keeps_path_reserved_until_return() {
        let root = tempdir().unwrap();
        let fs = SearchFs::default();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let mut call = Box::pin(fs.call(root.path(), move |_, _| {
            started.send(()).unwrap();
            wait.recv().ok()
        }));
        tokio::select! {
            result = &mut call => panic!("unexpected completion: {result:?}"),
            result = ready => result.unwrap(),
        }
        assert!(tokio::time::timeout(Duration::ZERO, call).await.is_err());
        let retry = SearchFs::default().metadata(root.path()).await;
        release.send(()).unwrap();
        assert!(retry.is_none());
    }

    #[tokio::test]
    async fn deadline_prevents_followup_filesystem_calls() {
        let root = tempdir().unwrap();
        let fs = SearchFs::default();
        let progress = Mutex::new(Some(Progress::default()));
        let worker = tokio::spawn(std::future::pending());
        finish_search(
            request(root.path(), ""),
            &progress,
            worker,
            fs.cancelled.clone(),
            Duration::ZERO,
        )
        .await;
        assert!(fs.resolve(root.path()).await.is_none());
        assert!(fs.metadata(root.path()).await.is_none());
        assert!(fs.call(root.path(), fs.read).await.is_none());
    }

    #[tokio::test]
    async fn stalled_other_operation_skips_to_healthy_sibling() {
        static TEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        for name in ["a-stalled", "b-healthy"] {
            let folder = root.path().join(name);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("needle.txt"), "").unwrap();
        }
        let path = root.path().canonicalize().unwrap().join("a-stalled");
        let owner = SearchFs::default();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let mut call = Box::pin(owner.call_with_slots(&TEST_SLOTS, &path, move |_, _| {
            started.send(()).unwrap();
            wait.recv().ok()
        }));
        tokio::select! {
            result = &mut call => panic!("unexpected completion: {result:?}"),
            result = ready => result.unwrap(),
        }

        let filesystem = SearchFs {
            timeout: Duration::from_millis(100),
            wait: Duration::from_millis(100),
            ..SearchFs::default()
        };
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            handle_with_fs(
                state.path().to_owned(),
                request(root.path(), "needle"),
                filesystem,
            ),
        )
        .await
        .unwrap();
        drop(call);
        drop(release);
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].path, "b-healthy/needle.txt");
    }

    #[tokio::test]
    async fn stalled_read_skips_to_healthy_sibling() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        for name in ["a-stalled", "b-healthy"] {
            let folder = root.path().join(name);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("needle.txt"), "").unwrap();
        }
        let filesystem = SearchFs {
            timeout: Duration::from_millis(100),
            read: |path, cancelled| {
                if path.ends_with("a-stalled") {
                    std::thread::sleep(Duration::from_millis(500));
                }
                read_children(path, cancelled)
            },
            ..SearchFs::default()
        };
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            handle_with_fs(
                state.path().to_owned(),
                request(root.path(), "needle"),
                filesystem,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].path, "b-healthy/needle.txt");
    }

    #[tokio::test]
    async fn deadline_returns_ranked_partial_results() {
        let root = tempdir().unwrap();
        let state = tempdir().unwrap();
        for name in ["afoo", "foo"] {
            fs::create_dir(root.path().join(name)).unwrap();
        }
        let mut req = request(root.path(), "foo");
        req.limit = Some(1);
        let progress = Mutex::new(Some(Progress::default()));
        search(&req, state.path(), None, &progress, SearchFs::default())
            .await
            .unwrap();
        // Model a walk stalled on the next read after publishing two matches.
        let worker = tokio::spawn(std::future::pending());
        let result = finish_search(req, &progress, worker, Arc::default(), Duration::ZERO).await;
        assert_eq!(result.directories, ["foo"]);
        assert!(progress.lock().unwrap().is_none());
    }

    fn suggestions_at(
        req: DirectorySuggestionsRequest,
        state: &Path,
        home: Option<PathBuf>,
    ) -> DirectorySuggestionsResponse {
        let progress = Mutex::new(Some(Progress::default()));
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(search(&req, state, home, &progress, SearchFs::default()));
        response(req, progress.into_inner().unwrap().unwrap())
    }

    fn suggestions(req: DirectorySuggestionsRequest, state: &Path) -> DirectorySuggestionsResponse {
        suggestions_at(req, state, std::env::home_dir())
    }

    #[test]
    fn palette_home_search() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        fs::create_dir(root.join("Work")).unwrap();
        let mut req = DirectorySuggestionsRequest {
            request_id: "test".into(),
            query: String::new(),
            cwd: None,
            include_files: None,
            include_directories: None,
            match_mode: None,
            limit: None,
        };
        for q in ["", "~", "~/Wo", "Wrk", "../Work", "/outside"] {
            req.query = q.to_owned();
            let entries = suggestions_at(req.clone(), &state, Some(root.to_owned())).entries;
            if matches!(q, "" | "../Work" | "/outside") {
                assert!(entries.is_empty());
            } else {
                assert_eq!(
                    entries,
                    vec![Entry {
                        kind: Kind::Directory,
                        path: root.join("Work").to_string_lossy().into_owned()
                    }]
                );
            }
        }
    }
}
