//! Per-checkout git and forge runtime state (upstream v0.20.3
//! `WorkspaceGitService` + `workspaceRuntimeStore`).
//!
//! Snapshots are cached per cwd: the git half for 15 s on read paths (upstream
//! `DEFAULT_SHORTSTAT_CACHE_TTL_MS`) and re-checked by the workspace observer
//! every poll interval while anyone observes workspaces; the forge half is
//! polled on upstream's cadence (20 s while checks are pending, 120 s
//! otherwise, exponential error backoff up to 300 s) and immediately when the
//! branch, head commit or remote changes. A changed snapshot is announced to
//! the change sink (workspace upserts) and to `checkout_status_update`
//! subscribers.
//!
//! A missing `git`/`gh`, a non-git directory or a failing command degrades to
//! null fields. Watch failures are debug-only and polling continues.

mod auto_archive;
mod branch;
pub(crate) mod change_request;
// Used by the forthcoming worktree creation integration.
#[allow(dead_code)]
pub(crate) mod checkout_target;
mod commit_message;
mod diff;
mod diff_highlight;
mod diff_stream;
pub(crate) mod forge;
mod gitea;
mod github_batch;
mod gitlab;
pub(crate) mod mutation;
pub(crate) mod requests;
mod resolver;
pub(crate) mod snapshot;
mod ssh_alias;
pub(crate) mod watch;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use paseo_protocol::json::{JsonObject, OptionalNullable, RequiredNullable};
use paseo_protocol::{
    AheadBehind, CheckoutError, CheckoutErrorCode, CheckoutPrStatus, CheckoutPrStatusPayload,
    CheckoutStatusPayload, CheckoutStatusUpdatePayload, CheckoutUpstreamState, DiffStat, ForgeWeb,
    PullRequestCheckStatus, PullRequestChecksStatus, PullRequestMergeable,
    SessionEventSubscription, SessionOutboundMessage, WorkspaceForgeError, WorkspaceGitHubRuntime,
    WorkspaceGitRuntime,
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

pub(crate) use self::diff_stream::DiffSlots;
use self::forge::{ForgeAuthState, ForgeSnapshot, ForgeTarget, GhCli, forge_target};
use self::snapshot::{GitFacts, UpstreamStatus, collect_git_facts};
use super::events::EventSources;
use crate::router::unix_time_ms;

/// Upstream `DEFAULT_SHORTSTAT_CACHE_TTL_MS`.
pub(crate) const GIT_SNAPSHOT_TTL: Duration = Duration::from_secs(15);
/// Upstream `GITHUB_POLL_FAST_INTERVAL_MS`.
const FORGE_POLL_FAST: Duration = Duration::from_secs(20);
/// Upstream `GITHUB_POLL_SLOW_INTERVAL_MS`.
const FORGE_POLL_SLOW: Duration = Duration::from_secs(120);
/// Upstream caps the poll error backoff at 300 s.
const FORGE_POLL_MAX_BACKOFF: Duration = Duration::from_secs(300);
/// The observer re-reads a checkout whose fingerprint did not change at least
/// this often (changes the fingerprint cannot see, such as a moved base ref).
const OBSERVER_FULL_READ_INTERVAL: Duration = Duration::from_secs(60);
/// Upstream `DEFAULT_GITHUB_CACHE_TTL_MS` for a successful auth probe.
const GH_AUTH_TTL: Duration = Duration::from_secs(30);
/// Forge polls (`gh` runs) in flight at once across every checkout.
const FORGE_CONCURRENCY: usize = 4;
/// Full git reads in flight at once across every checkout and caller.
const GIT_READ_CONCURRENCY: usize = 8;

/// One checkout's runtime state (upstream `WorkspaceGitRuntimeSnapshot`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WorkspaceGitSnapshot {
    pub(crate) git: Option<GitFacts>,
    pub(crate) target: ForgeTarget,
    reference_repository: Option<String>,
    /// Missing until the first forge poll has finished.
    pub(crate) forge: Option<ForgeSnapshot>,
}

impl WorkspaceGitSnapshot {
    fn new(git: Option<GitFacts>, previous: Option<&WorkspaceGitSnapshot>) -> Self {
        let url = git.as_ref().and_then(|g| g.remote_url.as_deref());
        let same_origin =
            previous.filter(|prev| prev.git.as_ref().and_then(|g| g.remote_url.as_deref()) == url);
        let target = same_origin.map_or_else(|| forge_target(url), |prev| prev.target.clone());
        let reference_repository = same_origin.and_then(|prev| prev.reference_repository.clone());
        let forge = if target == ForgeTarget::None {
            Some(ForgeSnapshot::unavailable())
        } else {
            same_origin
                .filter(|prev| prev.forge_identity() == forge_identity(&target, git.as_ref()))
                .and_then(|prev| prev.forge.clone())
        };
        Self {
            git,
            target,
            forge,
            reference_repository,
        }
    }

    /// What a forge snapshot describes: [`Self::forge_key`] without the head
    /// commit, so a new commit keeps showing the branch's pull request while
    /// it is re-polled.
    fn forge_identity(&self) -> String {
        forge_identity(&self.target, self.git.as_ref())
    }

    /// The forge poll key (upstream `buildWorkspaceForgePrStatusPollKey`): a
    /// change restarts the poll immediately.
    fn forge_key(&self) -> String {
        format!(
            "{}\0{}",
            self.forge_identity(),
            self.git
                .as_ref()
                .and_then(|git| git.head_sha.as_deref())
                .unwrap_or_default(),
        )
    }

    pub(crate) fn current_branch(&self) -> Option<&str> {
        self.git.as_ref()?.current_branch.as_deref()
    }

    /// Descriptor `diffStat`.
    pub(crate) fn diff_stat(&self) -> Option<DiffStat> {
        let (additions, deletions) = self.git.as_ref()?.diff_stat?;
        Some(DiffStat {
            additions: additions as f64,
            deletions: deletions as f64,
        })
    }

    /// Upstream `buildWorkspaceGitRuntimePayload`.
    pub(crate) fn git_runtime(&self) -> Option<WorkspaceGitRuntime> {
        let git = self.git.as_ref()?;
        let (ahead_of_origin, behind_of_origin) = upstream_counts(&git.upstream);
        Some(WorkspaceGitRuntime {
            current_branch: nullable(git.current_branch.clone()),
            remote_url: nullable(git.remote_url.clone()),
            is_paseo_owned_worktree: Some(git.is_paseo_owned_worktree),
            is_dirty: match git.is_dirty {
                Some(dirty) => OptionalNullable::Value(dirty),
                None => OptionalNullable::Null,
            },
            ahead_behind: nullable(git.ahead_behind.map(ahead_behind)),
            ahead_of_origin: nullable(ahead_of_origin),
            behind_of_origin: nullable(behind_of_origin),
        })
    }

    /// Upstream `buildWorkspaceGitHubRuntimePayload`. Before the first forge
    /// poll of a GitHub checkout finished, features read as disabled.
    pub(crate) fn github_runtime(&self) -> WorkspaceGitHubRuntime {
        let (features_enabled, pull_request, error) = match &self.forge {
            Some(forge) => (
                forge.features_enabled(),
                forge.pull_request.clone(),
                forge.error.clone(),
            ),
            None => (false, None, None),
        };
        WorkspaceGitHubRuntime {
            features_enabled: Some(features_enabled),
            pull_request: nullable(pull_request),
            error: nullable(error.map(|message| WorkspaceForgeError { message })),
            refreshed_at: OptionalNullable::Missing,
            extra: JsonObject::new(),
        }
    }

    /// Descriptor `forge`.
    pub(crate) fn forge_id(&self) -> Option<String> {
        match &self.target {
            ForgeTarget::GitHub { .. } => Some("github".to_owned()),
            ForgeTarget::GitLab { .. } => Some("gitlab".to_owned()),
            ForgeTarget::Gitea { brand, .. } => Some((*brand).into()),
            ForgeTarget::Unresolved { host } => Some(host.clone()),
            _ => self.forge.as_ref().and_then(|forge| forge.forge.clone()),
        }
    }

    /// Descriptor and checkout status `forgeWeb`.
    pub(crate) fn forge_web(&self) -> Option<ForgeWeb> {
        match &self.target {
            ForgeTarget::GitHub { web_host }
            | ForgeTarget::GitLab { web_host }
            | ForgeTarget::Gitea { web_host, .. } => Some(ForgeWeb {
                host: web_host.clone(),
                reference_repository: self.reference_repository.clone(),
            }),
            _ => None,
        }
    }

    /// Upstream `buildCheckoutStatusPayloadFromSnapshot`.
    ///
    /// A git checkout whose `git status` failed (and no earlier read knew its
    /// dirty state) answers with the error branch: upstream's snapshot read
    /// throws there, and a git checkout status requires a boolean `isDirty`.
    pub(crate) fn checkout_status(&self, cwd: &str, request_id: &str) -> CheckoutStatusPayload {
        let Some(git) = &self.git else {
            return not_git_status(cwd, request_id, None);
        };
        let Some(is_dirty) = git.is_dirty else {
            return not_git_status(
                cwd,
                request_id,
                Some(CheckoutError {
                    code: CheckoutErrorCode::Unknown,
                    message: "Failed to read the git status of the checkout".to_owned(),
                }),
            );
        };
        let (ahead_of_origin, behind_of_origin) = upstream_counts(&git.upstream);
        let upstream_ref = match &git.upstream {
            UpstreamStatus::Tracked { reference, .. } => Some(reference.clone()),
            _ => None,
        };
        let push_remote = git.push_remote.clone();
        let first_push_remote = push_remote
            .clone()
            .filter(|remote| remote == snapshot::PUBLISH_REMOTE);
        CheckoutStatusPayload {
            cwd: cwd.to_owned(),
            error: RequiredNullable::null(),
            request_id: request_id.to_owned(),
            base_ref_exact: nullable(git.base_ref_exact.clone()),
            comparison_base_ref: nullable(git.comparison_base_ref.clone()),
            default_base_ref: nullable(git.default_base_ref.clone()),
            base_ref_branch: nullable(git.base_ref_branch.clone()),
            upstream_ref: nullable(upstream_ref),
            upstream_state: Some(CheckoutUpstreamState::from_wire(git.upstream.state())),
            pull_remote: nullable(git.pull_remote.clone()),
            push_remote: nullable(push_remote),
            first_push_remote: nullable(first_push_remote),
            worktree_relative_cwd: nullable(git.worktree_relative_cwd.clone()),
            forge_web: self.forge_web(),
            is_git: true,
            is_paseo_owned_worktree: git.is_paseo_owned_worktree,
            repo_root: RequiredNullable::value(git.repo_root.clone()),
            main_repo_root: nullable(git.main_repo_root.clone()),
            current_branch: RequiredNullable::from(git.current_branch.clone()),
            is_dirty: RequiredNullable::value(is_dirty),
            base_ref: RequiredNullable::from(git.base_ref.clone()),
            ahead_behind: RequiredNullable::from(git.ahead_behind.map(ahead_behind)),
            ahead_of_origin: RequiredNullable::from(ahead_of_origin),
            behind_of_origin: RequiredNullable::from(behind_of_origin),
            has_remote: git.remote_url.is_some(),
            remote_url: RequiredNullable::from(git.remote_url.clone()),
        }
    }

    /// Upstream `buildCheckoutPrStatusPayloadFromSnapshot`.
    pub(crate) fn pr_status(&self, cwd: &str, request_id: &str) -> CheckoutPrStatusPayload {
        let forge = self
            .forge
            .clone()
            .unwrap_or_else(ForgeSnapshot::unavailable);
        let forge_id = self.forge_id();
        CheckoutPrStatusPayload {
            cwd: cwd.to_owned(),
            status: RequiredNullable::from(
                forge
                    .pull_request
                    .as_ref()
                    .map(|status| normalize_pr_status(status, forge_id.as_deref())),
            ),
            github_features_enabled: forge.features_enabled(),
            auth_state: OptionalNullable::Value(Value::String(
                forge.auth_state.as_str().to_owned(),
            )),
            forge: forge_id.unwrap_or_else(|| "github".to_owned()),
            error: RequiredNullable::from(forge.error.map(|message| CheckoutError {
                code: CheckoutErrorCode::Unknown,
                message,
            })),
            request_id: request_id.to_owned(),
        }
    }

    /// Upstream `isGitHubStatusPending`: the rollup is pending or any single
    /// check still runs (a failed check makes the rollup `failure` while
    /// others are pending).
    fn has_pending_checks(&self) -> bool {
        let Some(pull_request) = self
            .forge
            .as_ref()
            .and_then(|forge| forge.pull_request.as_ref())
        else {
            return false;
        };
        pull_request.checks_status == Some(PullRequestChecksStatus::Pending)
            || pull_request.checks.as_ref().is_some_and(|checks| {
                checks
                    .iter()
                    .any(|check| check.status == PullRequestCheckStatus::Pending)
            })
    }
}

/// [`WorkspaceGitSnapshot::forge_identity`] of a snapshot being built.
fn forge_identity(target: &ForgeTarget, git: Option<&GitFacts>) -> String {
    format!(
        "{:?}\0{}\0{}\0{:?}",
        target,
        git.and_then(|git| git.remote_url.as_deref())
            .unwrap_or_default(),
        git.and_then(|git| git.current_branch.as_deref())
            .unwrap_or_default(),
        git.and_then(|git| git.pull_request_target.as_ref()),
    )
}

/// Upstream `computeGithubNextInterval`: 20 s while the last known status is
/// pending, 120 s otherwise; from the second consecutive error on, that base
/// doubles per error up to 300 s.
fn forge_poll_interval(pending: bool, consecutive_errors: u32) -> Duration {
    let base = if pending {
        FORGE_POLL_FAST
    } else {
        FORGE_POLL_SLOW
    };
    if consecutive_errors <= 1 {
        return base;
    }
    base.saturating_mul(1 << (consecutive_errors - 1).min(16))
        .min(FORGE_POLL_MAX_BACKOFF)
}

/// Upstream `normalizeCheckoutPrStatusPayload`.
fn normalize_pr_status(
    status: &paseo_protocol::WorkspacePullRequest,
    forge: Option<&str>,
) -> CheckoutPrStatus {
    let facts = status.extra.get("forgeSpecific");
    let github = match &status.github {
        OptionalNullable::Value(value) => Some(value),
        _ => facts.filter(|value| value["forge"] == "github"),
    };
    CheckoutPrStatus {
        forge: forge.unwrap_or("github").to_owned(),
        project_path: match (&status.repo_owner, &status.repo_name) {
            (Some(owner), Some(name)) => Some(format!("{owner}/{name}")),
            _ => None,
        },
        number: status.number,
        url: status.url.clone(),
        title: status.title.clone(),
        state: status.state.clone(),
        base_ref_name: status.base_ref_name.clone(),
        head_ref_name: status.head_ref_name.clone(),
        is_merged: status.is_merged,
        is_draft: status.is_draft.unwrap_or(false),
        mergeable: status.mergeable.unwrap_or(PullRequestMergeable::Unknown),
        checks: status.checks.clone().unwrap_or_default(),
        checks_status: status.checks_status.clone(),
        review_decision: status.review_decision.clone(),
        repo_owner: status.repo_owner.clone(),
        repo_name: status.repo_name.clone(),
        github: github.and_then(|value| serde_json::from_value(value.clone()).ok()),
        forge_specific: facts
            .cloned()
            .map_or(OptionalNullable::Missing, OptionalNullable::Value),
    }
}

/// The `checkout_status_response` of a cwd that is not a git checkout, or
/// whose status could not be read (upstream's handler error branch).
pub(crate) fn not_git_status(
    cwd: &str,
    request_id: &str,
    error: Option<CheckoutError>,
) -> CheckoutStatusPayload {
    // A non-git snapshot reports these fields as null; a failed read omits them.
    let unknown = if error.is_some() {
        OptionalNullable::Missing
    } else {
        OptionalNullable::Null
    };
    CheckoutStatusPayload {
        cwd: cwd.to_owned(),
        error: RequiredNullable::from(error),
        request_id: request_id.to_owned(),
        base_ref_exact: OptionalNullable::Missing,
        comparison_base_ref: OptionalNullable::Missing,
        default_base_ref: OptionalNullable::Missing,
        base_ref_branch: OptionalNullable::Missing,
        upstream_ref: unknown.clone(),
        upstream_state: None,
        pull_remote: OptionalNullable::Missing,
        push_remote: OptionalNullable::Missing,
        first_push_remote: OptionalNullable::Missing,
        worktree_relative_cwd: unknown,
        forge_web: None,
        is_git: false,
        is_paseo_owned_worktree: false,
        repo_root: RequiredNullable::null(),
        main_repo_root: OptionalNullable::Missing,
        current_branch: RequiredNullable::null(),
        is_dirty: RequiredNullable::null(),
        base_ref: RequiredNullable::null(),
        ahead_behind: RequiredNullable::null(),
        ahead_of_origin: RequiredNullable::null(),
        behind_of_origin: RequiredNullable::null(),
        has_remote: false,
        remote_url: RequiredNullable::null(),
    }
}

fn nullable<T>(value: Option<T>) -> OptionalNullable<T> {
    match value {
        Some(value) => OptionalNullable::Value(value),
        None => OptionalNullable::Null,
    }
}

fn ahead_behind((ahead, behind): (u64, u64)) -> AheadBehind {
    AheadBehind {
        ahead: ahead as f64,
        behind: behind as f64,
    }
}

/// Whether a checkout's forge poll is due and none is claimed.
fn forge_due_now(state: &CwdState) -> bool {
    state.forge_polls == 0
        && state
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.target != ForgeTarget::None)
        && state.forge_due_at.is_none_or(|due| Instant::now() >= due)
}

/// A claimed forge poll of one cwd. While any claim lives the poll is not due
/// for other callers; dropping it (also when its task is cancelled or
/// panics) releases the claim, so a poll can never stay "in flight" forever.
struct ForgePollClaim {
    service: GitRuntimeService,
    cwd: String,
}

impl ForgePollClaim {
    fn new(service: &GitRuntimeService, cwd: &str, state: &mut CwdState) -> Self {
        state.forge_polls = state.forge_polls.saturating_add(1);
        Self {
            service: service.clone(),
            cwd: cwd.to_owned(),
        }
    }
}

impl Drop for ForgePollClaim {
    fn drop(&mut self) {
        if let Some(state) = self.service.states().get_mut(&self.cwd) {
            state.forge_polls = state.forge_polls.saturating_sub(1);
        }
    }
}

fn upstream_counts(upstream: &UpstreamStatus) -> (Option<f64>, Option<f64>) {
    match upstream {
        UpstreamStatus::Tracked { ahead, behind, .. } => {
            (Some(*ahead as f64), Some(*behind as f64))
        }
        _ => (None, None),
    }
}

#[derive(Default)]
struct CwdState {
    snapshot: Option<Arc<WorkspaceGitSnapshot>>,
    // Only explicit status replies describe the risk this client could have seen.
    // Background observer reads must never advance that baseline.
    observations: HashMap<u64, CheckoutObservation>,
    git_refreshed_at: Option<Instant>,
    forge_key: Option<String>,
    /// `None` means the next forge poll is due now.
    forge_due_at: Option<Instant>,
    forge_errors: u32,
    /// Forge polls claimed or running (see [`ForgePollClaim`]).
    forge_polls: u32,
    /// Announce the next git read whatever it finds.
    announce_pending: bool,
    /// [`snapshot::quick_fingerprint`] as of the last full read.
    fingerprint: Option<String>,
}

#[derive(Clone)]
pub(crate) struct CheckoutObservation {
    pub(crate) head: Option<String>,
    pub(crate) ahead: u64,
    disconnected: tokio::sync::watch::Receiver<bool>,
}

enum PollMode {
    Due,
    Missing,
    Force,
}

/// Receives the cwd of every snapshot that changed.
pub(crate) type GitChangeSink = Arc<dyn Fn(String) + Send + Sync>;

struct GitInner {
    paseo_home: PathBuf,
    gh_program: PathBuf,
    poll_interval: Duration,
    states: Mutex<HashMap<String, CwdState>>,
    git_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    forge_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    resolver: resolver::Resolver,
    github: github_batch::Poller,
    ssh_program: PathBuf,
    glab_program: PathBuf,
    tea_program: PathBuf,
    events: Arc<EventSources>,
    /// Shared limits on concurrent `gh` polls and full git reads.
    forge_permits: Semaphore,
    git_permits: Semaphore,
    /// The last `checkout_status_update` each (connection, cwd) received.
    status_fingerprints: Mutex<HashMap<(u64, String), String>>,
    merge_sink: OnceLock<auto_archive::MergeSink>,
    change_sink: OnceLock<GitChangeSink>,
    diff_targets: diff_stream::Targets,
}

#[derive(Clone)]
pub(crate) struct GitRuntimeService {
    inner: Arc<GitInner>,
    generator: Arc<dyn crate::integrations::CommitMessageGenerator>,
}

impl GitRuntimeService {
    #[cfg(test)]
    pub(crate) fn new(
        paseo_home: PathBuf,
        gh_program: PathBuf,
        poll_interval: Duration,
        events: Arc<EventSources>,
    ) -> Self {
        Self::with_programs(
            paseo_home,
            gh_program,
            "/nonexistent/paseo-tests/ssh".into(),
            "/nonexistent/paseo-tests/glab".into(),
            "/nonexistent/paseo-tests/tea".into(),
            poll_interval,
            events,
            Arc::new(crate::integrations::OfflineCommitMessageGenerator),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_programs(
        paseo_home: PathBuf,
        gh_program: PathBuf,
        ssh_program: PathBuf,
        glab_program: PathBuf,
        tea_program: PathBuf,
        poll_interval: Duration,
        events: Arc<EventSources>,
        generator: Arc<dyn crate::integrations::CommitMessageGenerator>,
    ) -> Self {
        Self {
            generator,
            inner: Arc::new(GitInner {
                paseo_home,
                gh_program,
                poll_interval,
                states: Mutex::new(HashMap::new()),
                git_locks: Mutex::new(HashMap::new()),
                forge_locks: Mutex::new(HashMap::new()),
                resolver: resolver::Resolver::default(),
                github: github_batch::Poller::default(),
                ssh_program,
                glab_program,
                tea_program,
                events,
                forge_permits: Semaphore::new(FORGE_CONCURRENCY),
                git_permits: Semaphore::new(GIT_READ_CONCURRENCY),
                status_fingerprints: Mutex::new(HashMap::new()),
                merge_sink: OnceLock::new(),
                change_sink: OnceLock::new(),
                diff_targets: Default::default(),
            }),
        }
    }

    pub(crate) fn poll_interval(&self) -> Duration {
        self.inner.poll_interval
    }

    pub(crate) fn paseo_home(&self) -> &Path {
        &self.inner.paseo_home
    }

    /// Installs the receiver of snapshot changes (once).
    pub(crate) fn set_change_sink(&self, sink: GitChangeSink) {
        let _ = self.inner.change_sink.set(sink);
    }

    fn states(&self) -> std::sync::MutexGuard<'_, HashMap<String, CwdState>> {
        self.inner.states.lock().expect("git states mutex poisoned")
    }

    /// The cached snapshot of `cwd`, without running git.
    pub(crate) fn cached(&self, cwd: &str) -> Option<Arc<WorkspaceGitSnapshot>> {
        self.states()
            .get(cwd)
            .and_then(|state| state.snapshot.clone())
    }

    /// Whether `cwd` has a snapshot younger than `max_age`.
    pub(crate) fn is_fresh(&self, cwd: &str, max_age: Duration) -> bool {
        self.states().get(cwd).is_some_and(|state| {
            state.snapshot.is_some()
                && state
                    .git_refreshed_at
                    .is_some_and(|at| at.elapsed() < max_age)
        })
    }

    fn git_lock(&self, cwd: &str) -> Arc<AsyncMutex<()>> {
        self.inner
            .git_locks
            .lock()
            .expect("git locks mutex poisoned")
            .entry(cwd.to_owned())
            .or_default()
            .clone()
    }

    fn announce(&self, cwd: &str) {
        if let Some(sink) = self.inner.merge_sink.get() {
            sink(self, cwd);
        }
        if let Some(sink) = self.inner.change_sink.get() {
            sink(cwd.to_owned());
        }
    }

    /// Re-reads the git half of `cwd` unless a snapshot younger than `max_age`
    /// exists. Concurrent refreshes of one cwd share a single git run.
    ///
    /// A changed snapshot always goes to the change sink, also when the read
    /// answers a request itself (fetch, create): the cache and fingerprint
    /// move on here, so the observer would never see the change again and
    /// other subscribers would keep the old state. The requester receiving a
    /// redundant upsert is harmless.
    pub(crate) async fn refresh_git(
        &self,
        cwd: &str,
        max_age: Option<Duration>,
    ) -> Arc<WorkspaceGitSnapshot> {
        self.read_git(cwd, max_age, true).await
    }

    pub(crate) fn checkout_observation(
        &self,
        cwd: &str,
        connection: u64,
    ) -> Option<CheckoutObservation> {
        self.states()
            .get(cwd)?
            .observations
            .get(&connection)
            .cloned()
    }

    async fn read_git(
        &self,
        cwd: &str,
        max_age: Option<Duration>,
        retain_dirty_on_error: bool,
    ) -> Arc<WorkspaceGitSnapshot> {
        let lock = self.git_lock(cwd);
        let _guard = lock.lock().await;
        if let Some(max_age) = max_age
            && self.is_fresh(cwd, max_age)
            && let Some(snapshot) = self.cached(cwd)
        {
            return snapshot;
        }
        let path = PathBuf::from(cwd);
        let home = self.inner.paseo_home.clone();
        let previous = self.cached(cwd).and_then(|snapshot| snapshot.git.clone());
        let _permit = self.inner.git_permits.acquire().await;
        let (facts, fingerprint) = tokio::task::spawn_blocking(move || {
            if !path.is_dir() {
                return (None, None);
            }
            // Taken before the read, so a change during the read shows up as
            // a different fingerprint on the next observer pass.
            let before = previous
                .as_ref()
                .and_then(|facts| snapshot::quick_fingerprint(&path, facts));
            let mut facts = collect_git_facts(&path, &home);
            // Observers can retain the previous value. An explicit archive
            // preflight must surface the error even after a successful read.
            if retain_dirty_on_error
                && let Some(facts) = facts.as_mut()
                && facts.is_dirty.is_none()
            {
                facts.is_dirty = previous.as_ref().and_then(|previous| previous.is_dirty);
            }
            let fingerprint = before.or_else(|| {
                facts
                    .as_ref()
                    .and_then(|facts| snapshot::quick_fingerprint(&path, facts))
            });
            (facts, fingerprint)
        })
        .await
        .unwrap_or_default();
        // An explicit failed status is a request error. Keep the last good
        // snapshot for observers without returning it to the caller.
        if !retain_dirty_on_error && facts.as_ref().is_some_and(|git| git.is_dirty.is_none()) {
            return Arc::new(WorkspaceGitSnapshot::new(facts, None));
        }
        let (snapshot, notify) = {
            let mut states = self.states();
            let state = states.entry(cwd.to_owned()).or_default();
            state.fingerprint = fingerprint;
            let next = WorkspaceGitSnapshot::new(facts, state.snapshot.as_deref());
            let key = next.forge_key();
            if state.forge_key.as_deref() != Some(key.as_str()) {
                state.forge_key = Some(key);
                state.forge_due_at = None;
                state.forge_errors = 0;
            }
            let changed = state.snapshot.as_deref() != Some(&next);
            let next = if changed {
                Arc::new(next)
            } else {
                state.snapshot.clone().unwrap_or_else(|| Arc::new(next))
            };
            state.snapshot = Some(next.clone());
            state.git_refreshed_at = Some(Instant::now());
            let pending = std::mem::take(&mut state.announce_pending);
            (next, pending || changed)
        };
        if notify {
            self.announce(cwd);
        }
        snapshot
    }

    /// The observer's re-check of `cwd`: a full read when the checkout's
    /// fingerprint changed (or none is known, or the last full read is a
    /// minute old), otherwise a single `git status`.
    pub(crate) async fn observe_git(&self, cwd: &str) {
        let known = {
            let states = self.states();
            states.get(cwd).and_then(|state| {
                let facts = state.snapshot.as_ref()?.git.clone()?;
                let fingerprint = state.fingerprint.clone()?;
                state
                    .git_refreshed_at
                    .is_some_and(|at| at.elapsed() < OBSERVER_FULL_READ_INTERVAL)
                    .then_some((facts, fingerprint))
            })
        };
        if let Some((facts, fingerprint)) = known {
            let path = PathBuf::from(cwd);
            let current =
                tokio::task::spawn_blocking(move || snapshot::quick_fingerprint(&path, &facts))
                    .await
                    .ok()
                    .flatten();
            if current.as_deref() == Some(fingerprint.as_str()) {
                return;
            }
        }
        self.refresh_git(cwd, None).await;
    }

    /// Announces the next git read of `cwd` whatever it finds: a request was
    /// answered before its own non-announcing read finished.
    pub(crate) fn mark_announce_pending(&self, cwd: &str) {
        self.states()
            .entry(cwd.to_owned())
            .or_default()
            .announce_pending = true;
    }

    /// [`Self::refresh_git`] bounded by `budget`; a read still running then
    /// announces when it finishes, whatever it finds.
    pub(crate) async fn warm(
        &self,
        cwd: &str,
        budget: Duration,
    ) -> Option<Arc<WorkspaceGitSnapshot>> {
        let service = self.clone();
        let owned = cwd.to_owned();
        let task = tokio::spawn(async move {
            let snapshot = service.refresh_git(&owned, Some(GIT_SNAPSHOT_TTL)).await;
            // A cold checkout has no forge target until this read completes,
            // which can be after the caller's warm-up budget expires.
            service.spawn_forge_refresh_if_due(&owned);
            snapshot
        });
        match tokio::time::timeout(budget, task).await {
            Ok(Ok(snapshot)) => Some(snapshot),
            Ok(Err(_)) => None,
            Err(_) => {
                self.mark_announce_pending(cwd);
                self.cached(cwd)
            }
        }
    }

    /// Makes the next forge poll of `cwd` due now (after a push, pull or
    /// commit, upstream `invalidateForge`).
    pub(crate) fn invalidate_forge(&self, cwd: &str) {
        if let Some(state) = self.states().get_mut(cwd) {
            state.forge_due_at = None;
            if let Some(ForgeTarget::GitHub { web_host }) =
                state.snapshot.as_ref().map(|s| &s.target)
            {
                self.inner.resolver.invalidate_auth(web_host);
            }
        }
    }

    /// Polls the forge in the background when due. The poll is claimed while
    /// the state lock is held, so two callers cannot both start it.
    pub(crate) fn spawn_forge_refresh_if_due(&self, cwd: &str) {
        let claim = {
            let mut states = self.states();
            match states.get_mut(cwd) {
                Some(state) if forge_due_now(state) => ForgePollClaim::new(self, cwd, state),
                _ => return,
            }
        };
        let service = self.clone();
        tokio::spawn(async move {
            service.poll_forge(claim, false).await;
        });
    }

    /// Loads the forge half now when a checkout has none yet, for
    /// requests that answer with it (`checkout_pr_status_request`). A poll
    /// that is already due or running supplies the result instead.
    pub(crate) async fn ensure_forge_loaded(&self, cwd: &str) {
        let claim = {
            let mut states = self.states();
            match states.get_mut(cwd) {
                Some(state)
                    if state.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot.target != ForgeTarget::None && snapshot.forge.is_none()
                    }) =>
                {
                    ForgePollClaim::new(self, cwd, state)
                }
                _ => return,
            }
        };
        // A daemon-owned task: cancelling the request that waits for it (its
        // connection closed) cannot stop the poll half way.
        let service = self.clone();
        let _ = tokio::spawn(async move { service.poll_forge(claim, true).await }).await;
    }

    /// Polls the forge half of `claim.cwd` once. Polls of one cwd run one at
    /// a time, and at most [`FORGE_CONCURRENCY`] run at once overall. A poll
    /// that waited for another one skips when that one already answered:
    /// with `only_if_missing` when the forge half is loaded, otherwise when
    /// the next poll is no longer due.
    async fn poll_forge(&self, claim: ForgePollClaim, only_if_missing: bool) {
        let mode = if only_if_missing {
            PollMode::Missing
        } else {
            PollMode::Due
        };
        self.run_poll(claim, mode).await;
    }

    // Force requests a new result after queued polls, even with a warm cache.
    async fn run_poll(
        &self,
        claim: ForgePollClaim,
        mode: PollMode,
    ) -> Option<Arc<WorkspaceGitSnapshot>> {
        let cwd = claim.cwd.clone();
        let cwd = cwd.as_str();
        let lock = self
            .inner
            .forge_locks
            .lock()
            .expect("forge locks mutex poisoned")
            .entry(cwd.to_owned())
            .or_default()
            .clone();
        let _guard = lock.lock().await;
        if matches!(mode, PollMode::Force) {
            let fresh = self.read_git(cwd, None, false).await;
            fresh.git.as_ref()?.is_dirty?;
        }
        let (facts, mut key, mut target, previous_due) = {
            let states = self.states();
            let state = states.get(cwd)?;
            let snapshot = state.snapshot.clone()?;
            let answered = match mode {
                PollMode::Missing => snapshot.forge.is_some(),
                PollMode::Due => state.forge_due_at.is_some_and(|due| Instant::now() < due),
                PollMode::Force => false,
            };
            if snapshot.target == ForgeTarget::None || answered {
                return None;
            }
            let facts = snapshot.git.clone()?;
            (
                facts,
                state.forge_key.clone(),
                snapshot.target.clone(),
                state.forge_due_at,
            )
        };
        if matches!(target, ForgeTarget::Unresolved { .. }) {
            let Ok(_permit) = self.inner.forge_permits.acquire().await else {
                return None;
            };
            let inner = self.inner.clone();
            let path = PathBuf::from(cwd);
            let url = facts.remote_url.clone().unwrap_or_default();
            let Ok(resolved) = tokio::task::spawn_blocking(move || {
                inner.resolver.resolve(
                    &url,
                    target,
                    &inner.gh_program,
                    &inner.glab_program,
                    &inner.tea_program,
                    &inner.ssh_program,
                    &path,
                )
            })
            .await
            else {
                return None;
            };
            target = resolved;
            if !matches!(target, ForgeTarget::Unresolved { .. }) {
                // Publish the host before requesting PR details or the fork parent.
                {
                    let mut states = self.states();
                    let state = states.get_mut(cwd)?;
                    if state.forge_key != key {
                        return None;
                    }
                    let current = state.snapshot.as_mut()?;
                    let next = Arc::make_mut(current);
                    next.target = target.clone();
                    next.forge = None;
                    key = Some(next.forge_key());
                    state.forge_key = key.clone();
                }
                self.announce(cwd);
            }
        }
        // Queue before taking a permit. One batch consumes one permit, even
        // when more than FORGE_CONCURRENCY checkouts are due together.
        let github = matches!(target, ForgeTarget::GitHub { .. });
        let loaded = if let ForgeTarget::GitHub { web_host } = &target {
            match github_batch::poll(&self.inner, web_host, cwd, &facts).await {
                Some(github_batch::Outcome::Loaded(snapshot, parent)) => {
                    Some((*snapshot, Some(parent)))
                }
                Some(github_batch::Outcome::Legacy) => self.poll_single(cwd, target, facts).await,
                Some(github_batch::Outcome::Paused(until)) => {
                    if let Some(state) = self.states().get_mut(cwd)
                        && state.forge_key == key
                    {
                        state.forge_due_at = Some(until);
                    }
                    return None;
                }
                None => None,
            }
        } else {
            self.poll_single(cwd, target, facts).await
        };
        let (changed, result) = {
            let mut states = self.states();
            let state = states.get_mut(cwd)?;
            if state.forge_key != key {
                // The checkout moved on while gh ran; the next poll is already due.
                return None;
            }
            let Some((loaded, parent)) = loaded else {
                state.forge_due_at = Some(Instant::now() + FORGE_POLL_FAST);
                return None;
            };
            let current = state.snapshot.clone()?;
            let failed = loaded.error.is_some();
            let mut next = (*current).clone();
            if let Some(Some(reference)) = &parent {
                next.reference_repository = Some(reference.clone());
            }
            // Upstream `retainGenericForgePrStatusPoll` keeps the last good
            // status across a failed poll (auth problems come from the auth
            // probe and replace it) and derives the cadence from it. Only a
            // checkout that never loaded shows the error.
            if !failed || current.forge.is_none() {
                next.forge = Some(loaded);
            }
            let pending = if failed {
                state.forge_errors = state.forge_errors.saturating_add(1);
                current.has_pending_checks()
            } else {
                state.forge_errors = 0;
                next.has_pending_checks()
            };
            let mut interval = forge_poll_interval(pending, state.forge_errors);
            if parent.is_none() {
                interval = interval.min(resolver::RETRY);
            }
            state.forge_due_at = Some(if github {
                github_batch::next_due(previous_due, interval)
            } else {
                Instant::now() + interval
            });
            let changed = *current != next;
            if changed {
                state.snapshot = Some(Arc::new(next));
            }
            (changed, state.snapshot.clone().filter(|_| !failed))
        };
        // The claim lasts until the result is stored and announced.
        if changed {
            self.announce(cwd);
        }
        drop(claim);
        result
    }

    async fn poll_single(
        &self,
        cwd: &str,
        target: ForgeTarget,
        facts: GitFacts,
    ) -> Option<(ForgeSnapshot, Option<Option<String>>)> {
        let _permit = self.inner.forge_permits.acquire().await.ok()?;
        let inner = self.inner.clone();
        let cwd_path = PathBuf::from(cwd);
        tokio::task::spawn_blocking(move || match target {
            ForgeTarget::None => (ForgeSnapshot::unavailable(), Some(None)),
            ForgeTarget::Unresolved { host } => (
                ForgeSnapshot::new(ForgeAuthState::Unauthenticated, Some(host)),
                None,
            ),
            ForgeTarget::Gitea { web_host, brand } => {
                gitea::poll_status(&inner.tea_program, &cwd_path, &web_host, brand, &facts)
            }
            ForgeTarget::GitLab { web_host } => {
                gitlab::poll_gitlab_status(&inner.glab_program, &cwd_path, &web_host, &facts)
            }
            ForgeTarget::GitHub { web_host } => {
                let gh = GhCli {
                    program: &inner.gh_program,
                    cwd: &cwd_path,
                    host: &web_host,
                };
                let auth = inner.resolver.github_auth(&gh);
                if auth != ForgeAuthState::Authenticated {
                    return (ForgeSnapshot::new(auth, Some("github".into())), Some(None));
                }
                let url = facts.remote_url.as_deref().unwrap_or_default();
                std::thread::scope(|scope| {
                    let parent = scope.spawn(|| inner.resolver.parent(&gh, url));
                    (
                        forge::load_github_pull_request(&gh, &facts, unix_time_ms()),
                        parent.join().unwrap_or_default(),
                    )
                })
            }
        })
        .await
        .ok()
    }

    /// The sessions that own daemon-wide event subscriptions.
    pub(crate) fn events(&self) -> &Arc<EventSources> {
        &self.inner.events
    }

    /// Forgets what `connection_id` was last sent, so its next observer pass
    /// sends every checkout status (a new `checkout_status_update`
    /// subscription).
    pub(crate) fn reset_status_fingerprints(&self, connection_id: u64) {
        self.inner
            .status_fingerprints
            .lock()
            .expect("status fingerprints mutex poisoned")
            .retain(|(connection, _), _| *connection != connection_id);
    }

    /// Whether any session wants `checkout_status_update`.
    pub(crate) fn has_checkout_subscribers(&self) -> bool {
        self.inner
            .events
            .any_selects(SessionEventSubscription::CheckoutStatusUpdate)
    }

    /// Upstream `CheckoutSession.emitStatusUpdate`: one update per event
    /// subscription selecting `checkout_status_update`, skipped when the
    /// session already received this exact status for `cwd`.
    pub(crate) async fn emit_checkout_status(&self, cwd: &str) {
        let Some(snapshot) = self.cached(cwd) else {
            return;
        };
        // Upstream never publishes a snapshot whose read failed; the status
        // of a checkout with an unknown dirty state would be the error branch.
        if snapshot
            .git
            .as_ref()
            .is_some_and(|git| git.is_dirty.is_none())
        {
            return;
        }
        let recipients = self
            .inner
            .events
            .recipients(SessionEventSubscription::CheckoutStatusUpdate);
        if recipients.is_empty() {
            return;
        }
        let request_id = format!("subscription:{cwd}");
        let payload = CheckoutStatusUpdatePayload {
            status: snapshot.checkout_status(cwd, &request_id),
            subscription_id: None,
            pr_status: Some(snapshot.pr_status(cwd, &request_id)),
        };
        let fingerprint = serde_json::to_string(&payload).unwrap_or_default();
        {
            let live: std::collections::HashSet<u64> = recipients
                .iter()
                .map(|(ctx, _)| ctx.connection_id())
                .collect();
            self.inner
                .status_fingerprints
                .lock()
                .expect("status fingerprints mutex poisoned")
                .retain(|(connection_id, _), _| live.contains(connection_id));
        }
        for (ctx, tags) in recipients {
            let key = (ctx.connection_id(), cwd.to_owned());
            {
                let mut fingerprints = self
                    .inner
                    .status_fingerprints
                    .lock()
                    .expect("status fingerprints mutex poisoned");
                if fingerprints.get(&key) == Some(&fingerprint) {
                    continue;
                }
                fingerprints.insert(key, fingerprint.clone());
            }
            for tag in tags {
                let mut payload = payload.clone();
                payload.subscription_id = tag;
                ctx.send_session(SessionOutboundMessage::CheckoutStatusUpdate {
                    payload: Box::new(payload),
                })
                .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(branch: &str, head: &str) -> GitFacts {
        GitFacts {
            repo_root: "/repo".to_owned(),
            worktree_relative_cwd: Some(String::new()),
            main_repo_root: None,
            current_branch: Some(branch.to_owned()),
            remote_url: Some("https://github.com/acme/widgets.git".to_owned()),
            is_paseo_owned_worktree: false,
            is_dirty: Some(false),
            base_ref: None,
            base_ref_exact: None,
            has_stored_base_ref: false,
            comparison_base_ref: None,
            default_base_ref: None,
            base_ref_branch: None,
            ahead_behind: None,
            upstream: UpstreamStatus::None,
            pull_remote: None,
            push_remote: None,
            diff_stat: None,
            head_sha: Some(head.to_owned()),
            pull_request_target: None,
            git_dirs: None,
        }
    }

    pub(super) fn with_pull_request(snapshot: &mut WorkspaceGitSnapshot, checks: Value) {
        let pull_request = serde_json::from_value(serde_json::json!({
            "number": 7,
            "url": "https://github.com/acme/widgets/pull/7",
            "title": "Widgets",
            "state": "open",
            "baseRefName": "main",
            "headRefName": "feature",
            "isMerged": false,
            "checks": checks,
            "checksStatus": "failure",
        }))
        .expect("pull request");
        snapshot.forge = Some(ForgeSnapshot {
            auth_state: ForgeAuthState::Authenticated,
            forge: Some("github".to_owned()),
            pull_request: Some(pull_request),
            error: None,
        });
    }

    #[test]
    fn changing_head_owner_invalidates_the_same_branch_and_sha() {
        let mut git = facts("feature", "aaa");
        git.pull_request_target = Some(snapshot::PullRequestTarget {
            head_ref: "feature".into(),
            owner: Some("one".into()),
            number: None,
        });
        let mut first = WorkspaceGitSnapshot::new(Some(git.clone()), None);
        with_pull_request(&mut first, serde_json::json!([]));
        git.pull_request_target.as_mut().unwrap().owner = Some("two".into());
        let next = WorkspaceGitSnapshot::new(Some(git), Some(&first));
        assert_ne!(first.forge_key(), next.forge_key());
        assert!(next.forge.is_none());
    }

    #[test]
    fn forge_snapshot_survives_new_commits_but_not_branch_switches() {
        let mut first = WorkspaceGitSnapshot::new(Some(facts("feature", "aaa")), None);
        assert!(first.forge.is_none());
        with_pull_request(&mut first, serde_json::json!([]));
        let committed = WorkspaceGitSnapshot::new(Some(facts("feature", "bbb")), Some(&first));
        assert_eq!(committed.forge, first.forge);
        assert_ne!(committed.forge_key(), first.forge_key());
        let switched = WorkspaceGitSnapshot::new(Some(facts("other", "bbb")), Some(&first));
        assert!(switched.forge.is_none(), "{switched:?}");
    }

    #[test]
    fn a_failed_rollup_with_a_running_check_counts_as_pending() {
        let mut snapshot = WorkspaceGitSnapshot::new(Some(facts("feature", "aaa")), None);
        with_pull_request(
            &mut snapshot,
            serde_json::json!([
                {"name": "lint", "status": "failure", "url": null},
                {"name": "build", "status": "pending", "url": null},
            ]),
        );
        assert!(snapshot.has_pending_checks());
        with_pull_request(
            &mut snapshot,
            serde_json::json!([{"name": "lint", "status": "failure", "url": null}]),
        );
        assert!(!snapshot.has_pending_checks());
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Paseo Test")
            .env("GIT_AUTHOR_EMAIL", "paseo@example.invalid")
            .env("GIT_COMMITTER_NAME", "Paseo Test")
            .env("GIT_COMMITTER_EMAIL", "paseo@example.invalid")
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    /// A read that answers a request (a fetch or create warm-up) moves the
    /// cache and fingerprint on, so the observer can never announce what it
    /// found: the read itself must.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_read_that_changes_the_snapshot_is_announced() {
        let home = tempfile::tempdir().expect("home");
        let root = tempfile::tempdir().expect("repo");
        let repo = root.path().canonicalize().expect("canonical repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("a.txt"), "1\n").expect("write");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let service = GitRuntimeService::new(
            home.path().to_path_buf(),
            home.path().join("no-gh"),
            Duration::from_secs(3_600),
            Arc::default(),
        );
        let announced = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&announced);
        service.set_change_sink(Arc::new(move |cwd| {
            sink.lock().expect("announced").push(cwd);
        }));
        let cwd = repo.to_string_lossy().into_owned();
        let count = || announced.lock().expect("announced").len();

        service.warm(&cwd, Duration::from_secs(30)).await;
        assert_eq!(count(), 1);
        service.refresh_git(&cwd, None).await;
        assert_eq!(count(), 1, "an unchanged read is not announced");

        std::fs::write(repo.join("b.txt"), "1\n2\n").expect("write");
        let snapshot = service.refresh_git(&cwd, None).await;
        assert!(
            snapshot
                .git
                .as_ref()
                .is_some_and(|git| git.is_dirty == Some(true))
        );
        assert_eq!(count(), 2);
        // The observer sees an up-to-date fingerprint and stays quiet.
        service.observe_git(&cwd).await;
        assert_eq!(count(), 2);
    }

    /// A GitHub checkout on `feature` and a `gh` stand-in that answers with
    /// open pull request 7 until `fail` exists next to it, then fails, after
    /// sleeping `delay` seconds per call.
    fn github_checkout(root: &Path, delay: &str) -> (PathBuf, PathBuf, PathBuf) {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("repo dir");
        let repo = repo.canonicalize().expect("canonical repo");
        git(&repo, &["init", "-q", "-b", "feature"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        );
        std::fs::write(repo.join("a.txt"), "1\n").expect("write");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let fail = root.join("fail");
        let gh = root.join("gh");
        let pr = serde_json::json!({
            "number": 7, "url": "https://github.com/acme/widgets/pull/7", "title": "Widgets",
            "state": "OPEN", "isDraft": false, "baseRefName": "main", "headRefName": "feature",
            "headRefOid": "0000000000000000000000000000000000000000",
            "updatedAt": "2026-12-01T00:00:00Z", "mergedAt": null, "reviewDecision": null,
            "mergeable": "MERGEABLE", "headRepositoryOwner": {"login": "acme"},
            "statusCheckRollup": []
        });
        let script = format!(
            "#!/bin/sh\nsleep {delay}\ncase \"$1 $2\" in\n  \"api --hostname\") exit 0 ;;\n  \"pr view\") if [ -e '{fail}' ]; then echo 'HTTP 502: Bad Gateway' >&2; exit 1; fi; cat <<'JSON'\n{pr}\nJSON\n  exit 0 ;;\n  *) echo \"unexpected gh $*\" >&2; exit 1 ;;\nesac\n",
            fail = fail.display(),
        );
        std::fs::write(&gh, script).expect("write gh");
        let mut permissions = std::fs::metadata(&gh).expect("gh metadata").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&gh, permissions).expect("chmod gh");
        (repo, gh, fail)
    }

    fn pull_request_number(service: &GitRuntimeService, cwd: &str) -> Option<u64> {
        service
            .cached(cwd)?
            .forge
            .as_ref()?
            .pull_request
            .as_ref()?
            .number
    }

    #[tokio::test]
    async fn cold_checkout_refreshes_forge_after_warm_budget_expires() {
        let root = tempfile::tempdir().expect("root");
        let (repo, gh, _fail) = github_checkout(root.path(), "0");
        let service = GitRuntimeService::new(
            root.path().to_path_buf(),
            gh,
            Duration::from_secs(3_600),
            Arc::default(),
        );
        let cwd = repo.to_string_lossy();
        let lock = service.git_lock(&cwd);
        let guard = lock.lock().await;
        assert!(service.warm(&cwd, Duration::ZERO).await.is_none());
        drop(guard);

        tokio::time::timeout(Duration::from_secs(10), async {
            while pull_request_number(&service, &cwd).is_none() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the detached read should start the forge poll");
        assert_eq!(pull_request_number(&service, &cwd), Some(7));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_request_does_not_leave_the_forge_poll_claimed() {
        let home = tempfile::tempdir().expect("home");
        let root = tempfile::tempdir().expect("root");
        let (repo, gh, _fail) = github_checkout(root.path(), "0.3");
        let service = GitRuntimeService::new(
            home.path().to_path_buf(),
            gh,
            Duration::from_secs(3_600),
            Arc::default(),
        );
        let cwd = repo.to_string_lossy().into_owned();
        service.refresh_git(&cwd, None).await;

        // The request waiting for the first poll goes away mid-poll.
        let request = tokio::spawn({
            let service = service.clone();
            let cwd = cwd.clone();
            async move { service.ensure_forge_loaded(&cwd).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        request.abort();
        let _ = request.await;

        let deadline = Instant::now() + Duration::from_secs(20);
        while pull_request_number(&service, &cwd).is_none() {
            assert!(Instant::now() < deadline, "the poll did not finish");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(pull_request_number(&service, &cwd), Some(7));
        let polls = service.states().get(&cwd).map(|state| state.forge_polls);
        assert_eq!(polls, Some(0), "the claim is released");
        service.invalidate_forge(&cwd);
        assert!(
            service.states().get(&cwd).is_some_and(forge_due_now),
            "the next poll can start"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_poll_keeps_the_last_good_pull_request() {
        let home = tempfile::tempdir().expect("home");
        let root = tempfile::tempdir().expect("root");
        let (repo, gh, fail) = github_checkout(root.path(), "0");
        let service = GitRuntimeService::new(
            home.path().to_path_buf(),
            gh,
            Duration::from_secs(3_600),
            Arc::default(),
        );
        let cwd = repo.to_string_lossy().into_owned();
        service.refresh_git(&cwd, None).await;
        service.ensure_forge_loaded(&cwd).await;
        assert_eq!(pull_request_number(&service, &cwd), Some(7));

        std::fs::write(&fail, "").expect("fail marker");
        service.invalidate_forge(&cwd);
        let claim = {
            let mut states = service.states();
            let state = states.get_mut(&cwd).expect("state");
            assert!(forge_due_now(state));
            ForgePollClaim::new(&service, &cwd, state)
        };
        service.poll_forge(claim, false).await;
        assert_eq!(pull_request_number(&service, &cwd), Some(7));
        let errors = service.states().get(&cwd).map(|state| state.forge_errors);
        assert_eq!(errors, Some(1));
    }

    fn decode_status(payload: &CheckoutStatusPayload) -> CheckoutStatusPayload {
        let json = serde_json::to_value(payload).expect("encode status");
        serde_json::from_value(json).expect("a checkout status that decodes")
    }

    #[test]
    fn a_git_checkout_with_an_unknown_dirty_state_answers_with_the_error_branch() {
        let mut unknown = facts("feature", "aaa");
        unknown.is_dirty = None;
        let snapshot = WorkspaceGitSnapshot::new(Some(unknown), None);
        let status = decode_status(&snapshot.checkout_status("/repo", "req-1"));
        assert!(!status.is_git);
        assert!(status.is_dirty.is_null());
        assert!(
            matches!(status.error.as_option(), Some(error) if error.code == CheckoutErrorCode::Unknown),
            "{status:?}"
        );
        assert!(
            snapshot
                .git_runtime()
                .is_some_and(|runtime| matches!(runtime.is_dirty, OptionalNullable::Null))
        );

        let known = WorkspaceGitSnapshot::new(Some(facts("feature", "aaa")), None);
        let status = decode_status(&known.checkout_status("/repo", "req-2"));
        assert!(status.is_git);
        assert_eq!(status.is_dirty.as_option(), Some(&false));
    }

    /// A corrupt index makes `git status` fail on the first read of a cwd;
    /// the status response must still decode.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_git_status_still_answers_with_a_valid_checkout_status() {
        let home = tempfile::tempdir().expect("home");
        let root = tempfile::tempdir().expect("repo");
        let repo = root.path().canonicalize().expect("canonical repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("a.txt"), "1\n").expect("write");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        std::fs::write(repo.join(".git").join("index"), "not an index").expect("corrupt index");

        let service = GitRuntimeService::new(
            home.path().to_path_buf(),
            home.path().join("no-gh"),
            Duration::from_secs(3_600),
            Arc::default(),
        );
        let cwd = repo.to_string_lossy().into_owned();
        let snapshot = service.refresh_git(&cwd, None).await;
        assert!(
            snapshot
                .git
                .as_ref()
                .is_some_and(|git| git.is_dirty.is_none()),
            "{snapshot:?}"
        );
        let status = decode_status(&snapshot.checkout_status(&cwd, "req"));
        assert!(!status.is_git, "{status:?}");
        assert!(status.error.as_option().is_some(), "{status:?}");
    }

    #[test]
    fn forge_poll_interval_matches_upstream() {
        // Upstream github-service.test.ts `computeGithubNextInterval`.
        assert_eq!(forge_poll_interval(true, 0), FORGE_POLL_FAST);
        assert_eq!(forge_poll_interval(false, 0), FORGE_POLL_SLOW);
        assert_eq!(forge_poll_interval(false, 1), FORGE_POLL_SLOW);
        assert_eq!(forge_poll_interval(false, 2), Duration::from_secs(240));
        assert_eq!(forge_poll_interval(false, 3), FORGE_POLL_MAX_BACKOFF);
        assert_eq!(forge_poll_interval(false, 40), FORGE_POLL_MAX_BACKOFF);
        assert_eq!(forge_poll_interval(true, 1), FORGE_POLL_FAST);
        assert_eq!(forge_poll_interval(true, 2), Duration::from_secs(40));
        assert_eq!(forge_poll_interval(true, 3), Duration::from_secs(80));
    }
}
