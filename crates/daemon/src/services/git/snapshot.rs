//! Read-only git facts for one checkout: branch, dirty state, base ref,
//! ahead/behind counts, upstream tracking, push/pull remotes and the diff stat.
//!
//! Ported from upstream v0.20.3 `utils/checkout-git.ts`
//! (`collectCheckoutSnapshotFacts`, `getCheckoutStatus`,
//! `getCheckoutShortstatUncached`, `resolvePushTarget`) and
//! `utils/worktree-base-ref.ts` (`resolveCheckoutBase`). Every function here
//! blocks and must run on the blocking pool.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_core::workspace_provisioning::GitClient;
use paseo_protocol::CheckoutBaseRefBranch;
use paseo_protocol::RequiredNullable;

use crate::services::process::{BoundedProcessRunner, CommandOutput, run_bounded, run_bounded_raw};
use crate::services::workspace::remote::parse_git_remote_location;
use crate::services::workspace::worktree::{RefSnapshot, repository_default_base_ref};

/// Upstream `READ_ONLY_GIT_ENV`.
const READ_ONLY_GIT_ENV: [(&str, &str); 2] = [("GIT_OPTIONAL_LOCKS", "0"), ("LC_ALL", "C")];
const GIT_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Upstream `UNTRACKED_SHORTSTAT_MAX_FILES`.
const UNTRACKED_SHORTSTAT_MAX_FILES: usize = 500;
/// Upstream `PER_FILE_DIFF_MAX_BYTES`.
const PER_FILE_DIFF_MAX_BYTES: u64 = 1024 * 1024;
/// Upstream `UNTRACKED_BINARY_SNIFF_BYTES`.
const UNTRACKED_BINARY_SNIFF_BYTES: usize = 16 * 1024;
/// Upstream `PUBLISH_REMOTE`.
pub(crate) const PUBLISH_REMOTE: &str = "origin";

/// Upstream `UpstreamStatus`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpstreamStatus {
    Tracked {
        reference: String,
        ahead: u64,
        behind: u64,
    },
    Gone {
        reference: String,
    },
    None,
    Unknown,
}

impl UpstreamStatus {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Tracked { .. } => "tracked",
            Self::Gone { .. } => "gone",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }
}

/// Upstream `PushTarget` (plus `PushRefusal`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PushTarget {
    Configured { remote: String, head_ref: String },
    Upstream { remote: String, head_ref: String },
    Publish,
    Refused(String),
}

impl PushTarget {
    pub(crate) fn remote_name(&self) -> Option<&str> {
        match self {
            Self::Configured { remote, .. } | Self::Upstream { remote, .. } => Some(remote),
            Self::Publish => Some(PUBLISH_REMOTE),
            Self::Refused(_) => None,
        }
    }
}

/// The git half of upstream's `WorkspaceGitRuntimeSnapshot`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GitFacts {
    pub(crate) repo_root: String,
    /// The read directory relative to `repo_root`, `None` outside it.
    pub(crate) worktree_relative_cwd: Option<String>,
    /// As `getCheckoutStatus` reports it (a linked checkout's main root, or the
    /// worktree root for a Paseo-owned worktree).
    pub(crate) main_repo_root: Option<String>,
    pub(crate) current_branch: Option<String>,
    pub(crate) remote_url: Option<String>,
    pub(crate) is_paseo_owned_worktree: bool,
    /// `None` when `git status` failed and no earlier read knew the answer
    /// (upstream `isWorkingTreeDirty` throws rather than report clean).
    pub(crate) is_dirty: Option<bool>,
    /// The base's display name (`main`).
    pub(crate) base_ref: Option<String>,
    /// The base as stored or resolved (`main`, `refs/remotes/upstream/main`).
    pub(crate) base_ref_exact: Option<String>,
    /// Ownership alone does not imply that metadata supplied the base.
    pub(crate) has_stored_base_ref: bool,
    /// The fully qualified ref comparisons run against.
    pub(crate) comparison_base_ref: Option<String>,
    pub(crate) default_base_ref: Option<String>,
    pub(crate) base_ref_branch: Option<CheckoutBaseRefBranch>,
    pub(crate) ahead_behind: Option<(u64, u64)>,
    pub(crate) upstream: UpstreamStatus,
    pub(crate) pull_remote: Option<String>,
    pub(crate) push_remote: Option<String>,
    pub(crate) diff_stat: Option<(u64, u64)>,
    pub(crate) head_sha: Option<String>,
    /// The head branch a pull request lookup searches for (upstream
    /// `pullRequestLookupTarget.headRef`); `None` without a current branch.
    pub(crate) pull_request_target: Option<PullRequestTarget>,
    /// The checkout's git directory and the repository's common directory,
    /// for [`quick_fingerprint`].
    pub(crate) git_dirs: Option<(PathBuf, PathBuf)>,
}

/// Runs read-only git commands in one checkout.
pub(crate) struct GitCli {
    cwd: PathBuf,
    /// Read instead of the checkout's own index.
    index: Option<PathBuf>,
}

impl GitCli {
    pub(crate) fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            index: None,
        }
    }

    pub(super) fn with_index(&self, index: &Path) -> Self {
        Self {
            cwd: self.cwd.clone(),
            index: Some(index.to_path_buf()),
        }
    }

    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub(crate) fn run(&self, args: &[&str]) -> Option<CommandOutput> {
        self.run_with_input(args, None)
    }

    pub(super) fn run_with_input(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Option<CommandOutput> {
        let mut envs = READ_ONLY_GIT_ENV.to_vec();
        if let Some(index) = &self.index {
            envs.push(("GIT_INDEX_FILE", index.to_str()?));
        }
        run_bounded(
            Path::new("git"),
            args,
            &self.cwd,
            &envs,
            input,
            GIT_READ_TIMEOUT,
        )
        .ok()
    }

    /// Stdout of a successful command, as Git wrote it.
    pub(super) fn bytes_with_input(&self, args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
        let output = run_bounded_raw("git", args, &self.cwd, Some(input), GIT_READ_TIMEOUT).ok()?;
        output.status.success().then_some(output.stdout)
    }

    /// Stdout of a successful command, trailing newline removed.
    pub(crate) fn stdout(&self, args: &[&str]) -> Option<String> {
        let output = self.run(args)?;
        if !output.success {
            return None;
        }
        let mut value = output.stdout;
        while value.ends_with('\n') || value.ends_with('\r') {
            value.pop();
        }
        Some(value)
    }

    fn ok(&self, args: &[&str]) -> bool {
        self.run(args).is_some_and(|output| output.success)
    }

    /// Upstream `getGitConfigValue`: a set, non-empty value.
    pub(crate) fn config(&self, key: &str) -> Option<String> {
        self.stdout(&["config", "--get", key])
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    fn ref_exists(&self, full_ref: &str) -> bool {
        self.ok(&["show-ref", "--verify", "--quiet", full_ref])
    }
}

/// Upstream `branchNameFromRef`.
pub(crate) fn branch_name_from_ref(reference: &str) -> String {
    let trimmed = reference.trim();
    if let Some(branch) = trimmed.strip_prefix("refs/heads/") {
        return branch.to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("refs/remotes/") {
        return match rest.split_once('/') {
            Some((_, branch)) => branch.to_owned(),
            None => rest.to_owned(),
        };
    }
    if let Some(branch) = trimmed.strip_prefix("origin/") {
        return branch.to_owned();
    }
    trimmed.to_owned()
}

fn is_qualified_branch_ref(reference: &str) -> bool {
    reference.starts_with("refs/heads/") || reference.starts_with("refs/remotes/")
}

fn is_exact_commit_ref(reference: &str) -> bool {
    reference.starts_with("refs/tags/")
        || ((40..=64).contains(&reference.len())
            && reference.chars().all(|ch| ch.is_ascii_hexdigit()))
}

/// Upstream `readStoredBranchName`: the name git stores a branch's settings
/// and ref under. [`current_branch`] gains a `heads/` prefix when another ref
/// (a tag) shares the name; that spelling is right for a revision or refspec
/// and wrong for `branch.<name>.*` and `refs/heads/<name>` lookups.
pub(crate) fn stored_branch_name(git: &GitCli, current_branch: &str) -> String {
    if !current_branch.starts_with("heads/") && !current_branch.starts_with("refs/heads/") {
        return current_branch.to_owned();
    }
    git.stdout(&["symbolic-ref", "--quiet", "HEAD"])
        .and_then(|head| head.trim().strip_prefix("refs/heads/").map(str::to_owned))
        .unwrap_or_else(|| current_branch.to_owned())
}

/// Upstream `getCurrentBranch`: `rev-parse --abbrev-ref HEAD`, falling back to
/// the branch a rebase in progress works on.
pub(crate) fn current_branch(git: &GitCli) -> Option<String> {
    let branch = git.stdout(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let branch = branch.trim();
    if branch == "HEAD" {
        return rebase_head_branch(git);
    }
    (!branch.is_empty()).then(|| branch.to_owned())
}

fn rebase_head_branch(git: &GitCli) -> Option<String> {
    for name in ["rebase-merge/head-name", "rebase-apply/head-name"] {
        let Some(path) = git.stdout(&["rev-parse", "--git-path", name]) else {
            continue;
        };
        let path = git.cwd().join(path.trim());
        if let Ok(text) = fs::read_to_string(path) {
            let branch = branch_name_from_ref(text.trim());
            if !branch.is_empty() && branch != "HEAD" {
                return Some(branch);
            }
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PullRequestTarget {
    pub head_ref: String,
    pub owner: Option<String>,
    pub number: Option<u64>,
}

fn worktree_hint(
    dir: &Path,
    branch: &str,
    configured: &PullRequestTarget,
) -> Option<PullRequestTarget> {
    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("paseo/worktree.json")).ok()?).ok()?;
    let hint = metadata.get("changeRequestLookupTarget")?;
    let head_ref = hint.get("headRef")?.as_str().filter(|s| !s.is_empty())?;
    let owner = match hint.get("headRepositoryOwner") {
        Some(value) => Some(value.as_str().filter(|s| !s.is_empty())?),
        None => None,
    };
    let matches_branch = match hint.get("localBranchName") {
        Some(local) => !branch.is_empty() && local.as_str()? == branch,
        // Before v0.2.5 the branch binding was implicit in the stored head.
        None => match owner {
            None => branch == head_ref,
            Some(owner) => {
                let normalized = owner.trim().to_lowercase();
                branch == format!("{owner}/{head_ref}")
                    || (!normalized.is_empty()
                        && normalized
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        && branch == format!("{normalized}/{head_ref}"))
            }
        },
    };
    if !matches_branch {
        return None;
    }
    let number = hint
        .get("changeRequestNumber")
        .and_then(serde_json::Value::as_u64)
        .filter(|n| *n > 0);
    let owner = owner.map(str::to_owned).or_else(|| {
        if number.is_none() && configured.head_ref == head_ref {
            configured.owner.clone()
        } else {
            None
        }
    });
    Some(PullRequestTarget {
        head_ref: head_ref.to_owned(),
        owner,
        number,
    })
}

/// Prefer the exact ref so same-named local and remote branches stay distinct.
fn stored_paseo_base_ref(git: &GitCli) -> Option<String> {
    let git_dir = git.stdout(&["rev-parse", "--absolute-git-dir"])?;
    let text = fs::read_to_string(
        Path::new(git_dir.trim())
            .join("paseo")
            .join("worktree.json"),
    )
    .ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    ["baseRef", "baseRefName"].into_iter().find_map(|key| {
        value
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .map(str::to_owned)
    })
}

/// Where git sees `cwd` in the worktree. Resolving both paths first keeps the names on disk when
/// a link inside the repository, or another spelling of a Windows path, leads there.
fn worktree_relative_cwd(root: &str, cwd: &Path) -> Option<String> {
    let root = std::fs::canonicalize(root).ok()?;
    let cwd = std::fs::canonicalize(cwd).ok()?;
    let relative = cwd.strip_prefix(root).ok()?;
    Some(relative.to_string_lossy().replace('\\', "/"))
}

/// Collects the facts upstream's checkout status and workspace runtime need.
/// `None` when `cwd` is not inside a git checkout.
pub(crate) fn collect_git_facts(cwd: &Path, paseo_home: &Path) -> Option<GitFacts> {
    let git = GitCli::new(cwd);
    let root = git.stdout(&["rev-parse", "--show-toplevel"])?;
    let root = root.trim().to_owned();
    if root.is_empty() {
        return None;
    }
    let checkout = GitClient {
        runner: BoundedProcessRunner {
            timeout: GIT_READ_TIMEOUT,
        },
    }
    .checkout(cwd)
    .ok();
    let repo_root = checkout
        .as_ref()
        .map(|checkout| checkout.root_path.clone())
        .unwrap_or(root);
    let linked_main_root = checkout.and_then(|checkout| checkout.main_repo_root);
    let current_branch = current_branch(&git);
    let remote_url = git.config("remote.origin.url");
    let paseo_owned_path = crate::services::is_paseo_owned_worktree_path(&repo_root, paseo_home);
    let stored_base_ref = if paseo_owned_path {
        stored_paseo_base_ref(&git)
    } else {
        None
    };

    // Upstream `resolveCheckoutBase`.
    let refs = RefSnapshot::read(cwd).ok();
    let default_base_ref = refs
        .as_ref()
        .and_then(|refs| repository_default_base_ref(refs, cwd).ok().flatten());
    let resolved_base_ref = stored_base_ref.clone().or_else(|| {
        default_base_ref
            .as_deref()
            .map(|reference| default_branch_name(refs.as_ref(), reference))
    });
    let base_ref_branch = match (&resolved_base_ref, &refs) {
        (Some(base), Some(refs)) => checkout_base_branch(refs, base, current_branch.as_deref()),
        _ => None,
    };
    // Upstream `exactComparisonBaseRef` then `resolveBestComparisonBaseRef`.
    let facts_comparison_ref = resolved_base_ref.as_deref().and_then(|base| {
        let exact = match (&stored_base_ref, &default_base_ref) {
            (None, Some(default)) => default.as_str(),
            _ => base,
        };
        resolve_best_comparison_base_ref(&git, exact)
    });

    let is_dirty = git
        .run(&["status", "--porcelain", "--untracked-files=normal"])
        .filter(|output| output.success)
        .map(|output| !output.stdout.trim().is_empty());
    let is_paseo_owned_worktree = paseo_owned_path && resolved_base_ref.is_some();

    let comparison_base_ref = facts_comparison_ref
        .as_deref()
        .and_then(|reference| resolve_commit_comparison_ref(&git, reference));
    let ahead_behind = match (&resolved_base_ref, &current_branch) {
        (Some(base), Some(branch)) => {
            let normalized = branch_name_from_ref(base);
            if normalized.is_empty() || (!is_qualified_branch_ref(base) && &normalized == branch) {
                None
            } else {
                facts_comparison_ref
                    .as_deref()
                    .and_then(|comparison| ahead_behind_for(&git, comparison, branch))
            }
        }
        _ => None,
    };

    // Branch settings are read under the stored branch name.
    let stored_branch = current_branch
        .as_deref()
        .map(|branch| stored_branch_name(&git, branch));
    let (branch_remote, branch_merge) = match &stored_branch {
        Some(branch) => {
            let remote = git.config(&format!("branch.{branch}.remote"));
            let merge = remote
                .as_ref()
                .and_then(|_| git.config(&format!("branch.{branch}.merge")));
            (remote, merge)
        }
        None => (None, None),
    };
    let upstream = match &stored_branch {
        Some(branch) => resolve_upstream_status(
            read_upstream_tracking(&git, branch),
            branch_remote.is_some() && branch_merge.is_some(),
        ),
        None => resolve_upstream_status(Some((String::new(), String::new())), false),
    };
    let push_remote = stored_branch.as_deref().and_then(|branch| {
        resolve_push_target(&git, branch, paseo_owned_path)
            .remote_name()
            .map(str::to_owned)
    });
    let pull_remote = branch_merge.as_ref().and(branch_remote.clone());
    let pull_request_target = match (&current_branch, &stored_branch) {
        (Some(current), Some(stored)) => Some(pull_request_target(
            &git,
            &BranchLookupConfig {
                current_branch: current,
                stored_branch: stored,
                branch_remote: branch_remote.as_deref(),
                branch_merge: branch_merge.as_deref(),
                origin_url: remote_url.as_deref(),
                resolved_base_ref: resolved_base_ref.as_deref(),
            },
        )),
        _ => None,
    };

    let git_dirs = git
        .stdout(&["rev-parse", "--absolute-git-dir", "--git-common-dir"])
        .and_then(|dirs| {
            let mut lines = dirs.lines();
            let git_dir = PathBuf::from(lines.next()?.trim());
            let common = PathBuf::from(lines.next()?.trim());
            let common_dir = if common.is_absolute() {
                common
            } else {
                cwd.join(common)
            };
            Some((git_dir, common_dir))
        });
    let pull_request_target = pull_request_target.map(|target| {
        git_dirs
            .as_ref()
            .and_then(|(dir, _)| worktree_hint(dir, current_branch.as_deref()?, &target))
            .unwrap_or(target)
    });
    let diff_stat = checkout_shortstat(
        &git,
        current_branch.as_deref(),
        resolved_base_ref.as_deref(),
        facts_comparison_ref.as_deref(),
    );
    let head_sha = git
        .stdout(&["rev-parse", "HEAD"])
        .map(|sha| sha.trim().to_owned())
        .filter(|sha| !sha.is_empty());

    let main_repo_root = if is_paseo_owned_worktree {
        Some(
            linked_main_root
                .clone()
                .unwrap_or_else(|| repo_root.clone()),
        )
    } else {
        linked_main_root
    };
    let base_ref = resolved_base_ref.as_deref().map(branch_name_from_ref);

    Some(GitFacts {
        worktree_relative_cwd: worktree_relative_cwd(&repo_root, cwd),
        repo_root,
        main_repo_root,
        current_branch,
        remote_url,
        is_paseo_owned_worktree,
        is_dirty,
        base_ref,
        base_ref_exact: resolved_base_ref,
        has_stored_base_ref: stored_base_ref.is_some(),
        comparison_base_ref,
        default_base_ref,
        base_ref_branch,
        ahead_behind,
        upstream,
        pull_remote,
        push_remote,
        diff_stat,
        head_sha,
        pull_request_target,
        git_dirs,
    })
}

/// What [`pull_request_target`] reads besides git config.
struct BranchLookupConfig<'a> {
    current_branch: &'a str,
    stored_branch: &'a str,
    branch_remote: Option<&'a str>,
    branch_merge: Option<&'a str>,
    origin_url: Option<&'a str>,
    resolved_base_ref: Option<&'a str>,
}

/// Upstream `resolveFactsPullRequestLookupTarget`: the tracked branch,
/// unless it is the base branch a feature branch was started from (`git
/// checkout -b feature origin/main` tracks `main`), then the push refspec of
/// the branch's push remote, then the local branch.
fn pull_request_target(git: &GitCli, config: &BranchLookupConfig<'_>) -> PullRequestTarget {
    let current = config.current_branch;
    let normalized_base = config.resolved_base_ref.map(branch_name_from_ref);
    let origin_repo = config.origin_url.and_then(github_repository_identity);
    // Upstream `buildPullRequestLookupTargetFromBranchConfig`.
    if let (Some(remote), Some(tracked)) = (
        config.branch_remote,
        config.branch_merge.and_then(parse_branch_merge_head_ref),
    ) {
        let remote_url = if remote == "origin" {
            config.origin_url.map(str::to_owned)
        } else {
            resolve_git_remote_url(git, remote)
        };
        let remote_repo = remote_url.as_deref().and_then(github_repository_identity);
        let head_owner = head_repository_owner(remote_repo.as_deref(), origin_repo.as_deref());
        let identifies_head = current == tracked
            || head_owner.as_deref().is_some_and(|owner| {
                current == format!("{owner}/{tracked}")
                    || current == format!("{}/{tracked}", owner.to_lowercase())
            });
        let tracks_base = normalized_base.as_deref() == Some(tracked.as_str()) && !identifies_head;
        if !tracks_base && (tracked != current || head_owner.is_some()) {
            return PullRequestTarget {
                head_ref: tracked,
                owner: head_owner,
                number: None,
            };
        }
    }
    // Upstream `resolvePullRequestLookupTargetFromPushConfig`.
    push_config_head_ref(
        git,
        config.stored_branch,
        current,
        origin_repo.as_deref(),
        normalized_base.as_deref(),
    )
    .unwrap_or_else(|| PullRequestTarget {
        head_ref: current.to_owned(),
        owner: None,
        number: None,
    })
}

/// Upstream `buildPullRequestLookupTargetFromPushConfig`.
fn push_config_head_ref(
    git: &GitCli,
    stored_branch: &str,
    current_branch: &str,
    origin_repo: Option<&str>,
    normalized_base: Option<&str>,
) -> Option<PullRequestTarget> {
    let push_remote = git.config(&format!("branch.{stored_branch}.pushRemote"))?;
    let pushed = parse_head_push_refspec(&git.config(&format!("remote.{push_remote}.push"))?)?;

    let remote_repo =
        resolve_git_remote_url(git, &push_remote).and_then(|url| github_repository_identity(&url));
    let head_owner = head_repository_owner(remote_repo.as_deref(), origin_repo);
    if (pushed == current_branch || normalized_base == Some(pushed.as_str()))
        && head_owner.is_none()
    {
        return None;
    }
    Some(PullRequestTarget {
        head_ref: pushed,
        owner: head_owner,
        number: None,
    })
}

/// Upstream `resolveGitRemoteUrl`: a configured remote's URL, or the remote
/// setting itself when it is a repository URL.
fn resolve_git_remote_url(git: &GitCli, remote: &str) -> Option<String> {
    git.config(&format!("remote.{remote}.url"))
        .or_else(|| parse_git_remote_location(remote).map(|_| remote.to_owned()))
}

/// Upstream `parseRepositoryIdentityFromRemote`: `owner/name` of a remote
/// whose path has exactly two segments.
fn github_repository_identity(remote_url: &str) -> Option<String> {
    let location = parse_git_remote_location(remote_url)?;
    let segments: Vec<&str> = location
        .path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    (segments.len() == 2).then(|| segments.join("/"))
}

/// The owner of `remote_repo` when it is not the origin repository
/// (upstream `areSameGitHubRepository` is case-insensitive).
fn head_repository_owner(remote_repo: Option<&str>, origin_repo: Option<&str>) -> Option<String> {
    let remote_repo = remote_repo?;
    let same = origin_repo.is_some_and(|origin| origin.eq_ignore_ascii_case(remote_repo));
    (!same).then(|| remote_repo.split('/').next().unwrap_or_default().to_owned())
}

/// A one-process change detector for an already-read checkout: the
/// porcelain status (branch head, upstream counts, every changed or
/// untracked path) plus the size and modification time of those paths and of
/// the files and directories refs, HEAD and config live in. Equal
/// fingerprints mean a full re-read would almost certainly find nothing new.
pub(crate) fn quick_fingerprint(cwd: &Path, facts: &GitFacts) -> Option<String> {
    let git = GitCli::new(cwd);
    let output = git.run(&[
        "status",
        "--porcelain=v2",
        "--branch",
        "-z",
        "--untracked-files=all",
    ])?;
    if !output.success {
        return None;
    }
    let mut fingerprint = output.stdout.clone();
    let root = Path::new(&facts.repo_root);
    let mut tokens = output.stdout.split('\0');
    while let Some(entry) = tokens.next() {
        let (path, renamed) = match entry.split_once(' ') {
            Some(("1", rest)) => (rest.splitn(8, ' ').nth(7), false),
            Some(("2", rest)) => (rest.splitn(9, ' ').nth(8), true),
            Some(("u", rest)) => (rest.splitn(10, ' ').nth(9), false),
            Some(("?", rest)) => (Some(rest), false),
            _ => (None, false),
        };
        if renamed {
            tokens.next();
        }
        if let Some(path) = path {
            push_stat(&mut fingerprint, &root.join(path));
        }
    }
    if let Some((git_dir, common_dir)) = &facts.git_dirs {
        for path in [
            git_dir.join("HEAD"),
            git_dir.join("paseo/worktree.json"),
            git_dir.join("index"),
            common_dir.join("config"),
            common_dir.join("packed-refs"),
            common_dir.join("FETCH_HEAD"),
            common_dir.join("refs").join("heads"),
            common_dir.join("refs").join("remotes"),
        ] {
            push_stat(&mut fingerprint, &path);
        }
        if let Ok(remotes) = fs::read_dir(common_dir.join("refs").join("remotes")) {
            let mut remotes: Vec<PathBuf> = remotes.flatten().map(|entry| entry.path()).collect();
            remotes.sort();
            for remote in remotes {
                push_stat(&mut fingerprint, &remote);
            }
        }
    }
    Some(fingerprint)
}

fn push_stat(fingerprint: &mut String, path: &Path) {
    use std::fmt::Write as _;
    let stat = fs::symlink_metadata(path).ok().map(|metadata| {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos());
        (metadata.len(), modified)
    });
    let _ = write!(fingerprint, "\n{}={stat:?}", path.display());
}

/// Upstream `defaultBranchName`.
fn default_branch_name(refs: Option<&RefSnapshot>, default_base_ref: &str) -> String {
    refs.and_then(|refs| branch_of_qualified_ref(&refs.remotes, default_base_ref))
        .map(|(_, branch)| branch)
        .unwrap_or_else(|| branch_name_from_ref(default_base_ref))
}

/// Upstream `branchOfQualifiedRef`: `(remote, branch)` of a qualified ref.
fn branch_of_qualified_ref(
    remotes: &[String],
    reference: &str,
) -> Option<(Option<String>, String)> {
    if let Some(branch) = reference.strip_prefix("refs/heads/") {
        return Some((None, branch.to_owned()));
    }
    let rest = reference.strip_prefix("refs/remotes/")?;
    remotes.iter().find_map(|remote| {
        rest.strip_prefix(remote.as_str())
            .and_then(|tail| tail.strip_prefix('/'))
            .map(|branch| (Some(remote.clone()), branch.to_owned()))
    })
}

/// Upstream `checkoutBaseBranch`.
fn checkout_base_branch(
    refs: &RefSnapshot,
    base_ref: &str,
    checked_out: Option<&str>,
) -> Option<CheckoutBaseRefBranch> {
    if is_exact_commit_ref(base_ref) {
        return None;
    }
    let (remote, branch) = if base_ref.starts_with("refs/") {
        branch_of_qualified_ref(&refs.remotes, base_ref)?
    } else {
        (None, base_ref.to_owned())
    };
    let is_current = match (checked_out, &remote) {
        (None, _) => false,
        (Some(checked_out), None) => branch == checked_out,
        (Some(checked_out), Some(_)) => refs.tracked(checked_out).as_deref() == Some(base_ref),
    };
    Some(CheckoutBaseRefBranch {
        branch,
        remote: RequiredNullable::from(remote),
        is_current,
    })
}

/// Upstream `resolveBestComparisonBaseRef`, `None` where upstream throws.
pub(crate) fn resolve_best_comparison_base_ref(git: &GitCli, base_ref: &str) -> Option<String> {
    if is_exact_commit_ref(base_ref) {
        return resolve_commit_comparison_ref(git, base_ref);
    }
    if is_qualified_branch_ref(base_ref) {
        return git.ref_exists(base_ref).then(|| base_ref.to_owned());
    }
    let local_name = branch_name_from_ref(base_ref);
    if local_name == base_ref.trim()
        && let Some(tracked) = resolve_tracked_base_ref(git, &local_name)
        && git.ref_exists(&tracked)
    {
        return Some(tracked);
    }
    if git.ref_exists(&format!("refs/remotes/origin/{local_name}")) {
        return Some(format!("origin/{local_name}"));
    }
    if git.ref_exists(&format!("refs/heads/{local_name}")) {
        return Some(local_name);
    }
    // Upstream `resolveUnmatchedBareBaseRef`: a ref git itself resolves.
    resolve_commit_comparison_ref(git, base_ref)
}

/// Upstream `resolveTrackedBaseRef`.
fn resolve_tracked_base_ref(git: &GitCli, branch: &str) -> Option<String> {
    let local = format!("refs/heads/{branch}");
    let listing = git.stdout(&[
        "for-each-ref",
        "--format=%(refname)%00%(upstream)%00%(upstream:remoteref)",
        &local,
    ])?;
    listing.lines().find_map(|line| {
        let mut fields = line.split('\0');
        let reference = fields.next()?;
        let upstream = fields.next()?;
        let source = fields.next()?;
        (reference == local && source == local && upstream.starts_with("refs/remotes/"))
            .then(|| upstream.to_owned())
    })
}

/// Upstream `resolveCommitComparisonRef`.
fn resolve_commit_comparison_ref(git: &GitCli, name: &str) -> Option<String> {
    git.stdout(&["rev-parse", "--verify", &format!("{name}^{{commit}}")])?;
    let full = git
        .stdout(&["rev-parse", "--symbolic-full-name", name])
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    Some(if full.is_empty() {
        name.to_owned()
    } else {
        full
    })
}

/// Upstream `getAheadBehindForComparisonRef`: `(ahead, behind)`.
fn ahead_behind_for(git: &GitCli, comparison: &str, branch: &str) -> Option<(u64, u64)> {
    let output = git.stdout(&[
        "rev-list",
        "--left-right",
        "--count",
        &format!("{comparison}...{branch}"),
    ])?;
    let mut counts = output.split_whitespace();
    let behind = counts.next()?.parse().ok()?;
    let ahead = counts.next()?.parse().ok()?;
    Some((ahead, behind))
}

/// Same local tracking refs as aheadOfOrigin. Archive never fetches a remote.
pub(crate) fn archive_ahead(root: &Path, branch: &str) -> Option<u64> {
    let git = GitCli::new(root);
    let tracking = read_upstream_tracking(&git, branch)?;
    Some(match resolve_upstream_status(Some(tracking), false) {
        UpstreamStatus::Tracked { ahead, .. } => ahead,
        _ => 0,
    })
}

/// Upstream `readUpstreamTracking`: `(ref, track)`, `None` when the read fails.
fn read_upstream_tracking(git: &GitCli, branch: &str) -> Option<(String, String)> {
    let output = git.run(&[
        "for-each-ref",
        "--format=%(upstream)%00%(upstream:track,nobracket)",
        &format!("refs/heads/{branch}"),
    ])?;
    if !output.success {
        return None;
    }
    let line = output.stdout.trim();
    let mut fields = line.splitn(2, '\0');
    let reference = fields.next().unwrap_or_default().to_owned();
    let track = fields.next().unwrap_or_default().to_owned();
    Some((reference, track))
}

/// Upstream `resolveUpstreamStatus`.
fn resolve_upstream_status(
    tracking: Option<(String, String)>,
    has_configured_upstream: bool,
) -> UpstreamStatus {
    let Some((reference, track)) = tracking else {
        return UpstreamStatus::Unknown;
    };
    if reference.is_empty() {
        return if has_configured_upstream {
            UpstreamStatus::Unknown
        } else {
            UpstreamStatus::None
        };
    }
    if track == "gone" {
        return UpstreamStatus::Gone { reference };
    }
    let count = |word: &str| -> u64 {
        track
            .split(',')
            .filter_map(|part| part.trim().strip_prefix(word))
            .find_map(|rest| rest.trim().parse().ok())
            .unwrap_or(0)
    };
    UpstreamStatus::Tracked {
        reference,
        ahead: count("ahead "),
        behind: count("behind "),
    }
}

/// Upstream `parseBranchMergeHeadRef`.
pub(crate) fn parse_branch_merge_head_ref(merge_ref: &str) -> Option<String> {
    merge_ref
        .trim()
        .strip_prefix("refs/heads/")
        .map(str::trim)
        .filter(|head| !head.is_empty())
        .map(str::to_owned)
}

/// Upstream `parseHeadPushRefspec`.
fn parse_head_push_refspec(refspec: &str) -> Option<String> {
    let normalized = refspec.trim();
    let normalized = normalized.strip_prefix('+').unwrap_or(normalized);
    normalized
        .strip_prefix("HEAD:refs/heads/")
        .map(str::trim)
        .filter(|head| !head.is_empty())
        .map(str::to_owned)
}

/// Upstream `getCurrentBranchConfiguredPushTarget`.
fn configured_push_target(git: &GitCli, branch: &str) -> Option<(String, String)> {
    let remote = git.config(&format!("branch.{branch}.pushRemote"))?;
    let head_ref = parse_head_push_refspec(&git.config(&format!("remote.{remote}.push"))?)?;
    git.config(&format!("remote.{remote}.url"))?;
    Some((remote, head_ref))
}

/// Upstream `getCurrentBranchUpstreamPushTarget`.
fn upstream_push_target(git: &GitCli, branch: &str) -> Option<(String, String)> {
    let remote = git.config(&format!("branch.{branch}.remote"))?;
    let head_ref = parse_branch_merge_head_ref(&git.config(&format!("branch.{branch}.merge"))?)?;
    git.config(&format!("remote.{remote}.url"))?;
    Some((remote, head_ref))
}

/// Upstream `resolvePushTarget`.
pub(crate) fn resolve_push_target(git: &GitCli, branch: &str, paseo_owned: bool) -> PushTarget {
    if git.config("remote.origin.url").is_none() {
        return resolve_push_without_origin(git, branch, paseo_owned);
    }
    if let Some((remote, head_ref)) = configured_push_target(git, branch) {
        return PushTarget::Configured { remote, head_ref };
    }
    if let Some((remote, head_ref)) = upstream_push_target(git, branch) {
        return PushTarget::Upstream { remote, head_ref };
    }
    resolve_publish(git, branch, paseo_owned)
}

/// Upstream `resolvePushWithoutOrigin`.
fn resolve_push_without_origin(git: &GitCli, branch: &str, paseo_owned: bool) -> PushTarget {
    if paseo_owned && let Some((remote, head_ref)) = configured_push_target(git, branch) {
        return PushTarget::Configured { remote, head_ref };
    }
    let Some((remote, head_ref)) = upstream_push_target(git, branch) else {
        return PushTarget::Refused(format!("Remote '{PUBLISH_REMOTE}' is not configured."));
    };
    let upstream_name = format!("{remote}/{head_ref}");
    if head_ref != branch {
        return PushTarget::Refused(format!(
            "Push did not send '{branch}' to '{upstream_name}' because the branch names differ. Push it from a terminal instead."
        ));
    }
    if !git_push_updates_upstream(git, branch, &remote) {
        return PushTarget::Refused(format!(
            "Push did not send '{branch}' to '{upstream_name}' because Git's push settings do not confirm that destination. Push it from a terminal instead."
        ));
    }
    PushTarget::Upstream { remote, head_ref }
}

/// Upstream `doesGitPushUpdateUpstream`.
fn git_push_updates_upstream(git: &GitCli, branch: &str, upstream_remote: &str) -> bool {
    if git.config("push.default").as_deref() == Some("matching") {
        return false;
    }
    let Some(line) = git.stdout(&[
        "for-each-ref",
        "--format=%(push:remotename)%00%(push)%00%(upstream)",
        &format!("refs/heads/{branch}"),
    ]) else {
        return false;
    };
    let mut fields = line.trim().split('\0');
    let push_remote = fields.next().unwrap_or_default();
    let push_ref = fields.next().unwrap_or_default();
    let upstream_ref = fields.next().unwrap_or_default();
    push_remote == upstream_remote && !push_ref.is_empty() && push_ref == upstream_ref
}

/// Upstream `resolvePublish`.
fn resolve_publish(git: &GitCli, branch: &str, paseo_owned: bool) -> PushTarget {
    let branch_remote = git.config(&format!("branch.{branch}.remote"));
    let branch_merge = git.config(&format!("branch.{branch}.merge"));
    if branch_remote.is_some() && branch_merge.is_some() {
        return PushTarget::Publish;
    }
    if paseo_owned {
        return PushTarget::Publish;
    }
    // Upstream `readGitPushRemote`.
    let push_remote = git
        .config(&format!("branch.{branch}.pushRemote"))
        .or_else(|| git.config("remote.pushDefault"))
        .or(branch_remote)
        .unwrap_or_else(|| PUBLISH_REMOTE.to_owned());
    if push_remote != PUBLISH_REMOTE {
        return PushTarget::Refused(format!(
            "Git is set to push this branch to '{push_remote}', so Push did not publish it to '{PUBLISH_REMOTE}'. Push it from a terminal instead."
        ));
    }
    PushTarget::Publish
}

/// Upstream `getCheckoutShortstatUncached`: `(additions, deletions)` of the
/// working tree against its merge base with the comparison ref, untracked
/// files included; `None` without changes or on any git failure.
fn checkout_shortstat(
    git: &GitCli,
    current_branch: Option<&str>,
    local_base_ref: Option<&str>,
    facts_comparison_ref: Option<&str>,
) -> Option<(u64, u64)> {
    let current_branch = current_branch?;
    let comparison = match local_base_ref {
        Some(base) if current_branch != base => match facts_comparison_ref {
            Some(comparison) => comparison.to_owned(),
            None => resolve_best_comparison_base_ref(git, base)?,
        },
        _ => {
            // On the base branch, count against the remote branch Changes compares with.
            match facts_comparison_ref {
                Some(selected)
                    if branch_name_from_ref(selected) == current_branch
                        && (selected.starts_with("refs/remotes/")
                            || selected.starts_with("origin/")) =>
                {
                    selected.to_owned()
                }
                _ if git.ref_exists(&format!("refs/remotes/origin/{current_branch}")) => {
                    format!("origin/{current_branch}")
                }
                _ => return None,
            }
        }
    };
    let merge_base = git.stdout(&["merge-base", "HEAD", &comparison])?;
    let merge_base = merge_base.trim();
    if merge_base.is_empty() {
        return None;
    }
    let shortstat = git.stdout(&["diff", "--shortstat", merge_base])?;
    let untracked = count_untracked_additions(git);
    match parse_shortstat(&shortstat) {
        Some((additions, deletions)) => Some((additions + untracked, deletions)),
        None if untracked > 0 => Some((untracked, 0)),
        None => None,
    }
}

/// Upstream `parseCheckoutShortstat`.
pub(crate) fn parse_shortstat(text: &str) -> Option<(u64, u64)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let count = |word: &str| -> u64 {
        trimmed
            .split(',')
            .find_map(|part| {
                let mut tokens = part.split_whitespace();
                let number = tokens.next()?.parse::<u64>().ok()?;
                tokens
                    .next()
                    .filter(|token| token.starts_with(word))
                    .map(|_| number)
            })
            .unwrap_or(0)
    };
    let additions = count("insertion");
    let deletions = count("deletion");
    (additions != 0 || deletions != 0).then_some((additions, deletions))
}

/// Upstream `countUntrackedAdditions`: line counts of the first 500 untracked
/// files, skipping files over 1 MB and binary-looking files.
fn count_untracked_additions(git: &GitCli) -> u64 {
    let Some(output) = git.run(&["ls-files", "-z", "--others", "--exclude-standard"]) else {
        return 0;
    };
    if !output.success {
        return 0;
    }
    output
        .stdout
        .split('\0')
        .filter(|file| !file.is_empty())
        .take(UNTRACKED_SHORTSTAT_MAX_FILES)
        .map(|file| count_file_lines(&git.cwd().join(file)).unwrap_or(0))
        .sum()
}

/// Whether the start of a file looks binary, without reading the rest.
pub(super) fn starts_binary(path: &Path) -> std::io::Result<bool> {
    let mut sniff = Vec::new();
    fs::File::open(path)?
        .take(UNTRACKED_BINARY_SNIFF_BYTES as u64)
        .read_to_end(&mut sniff)?;
    Ok(is_likely_binary(&sniff))
}

fn count_file_lines(path: &Path) -> Option<u64> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > PER_FILE_DIFF_MAX_BYTES {
        return None;
    }
    if starts_binary(path).ok()? {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let content = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    let lines = content.split('\n').count() as u64;
    Some(if content.ends_with('\n') {
        lines - 1
    } else {
        lines
    })
}

/// Upstream `isLikelyBinaryFile`.
fn is_likely_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut suspicious = 0_usize;
    for &byte in bytes {
        if byte == 0 {
            return true;
        }
        if byte < 7 || (byte > 14 && byte < 32) || byte == 127 {
            suspicious += 1;
        }
    }
    suspicious as f64 / bytes.len() as f64 > 0.3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_only_inherits_the_owner_for_the_same_unnumbered_head() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("paseo")).unwrap();
        let configured = PullRequestTarget {
            head_ref: "topic".into(),
            owner: Some("fork".into()),
            number: None,
        };
        for (number, owner) in [(None, Some("fork")), (Some(42), None)] {
            let json = serde_json::json!({"changeRequestLookupTarget":{"localBranchName":"local","headRef":"topic","changeRequestNumber":number}});
            fs::write(root.path().join("paseo/worktree.json"), json.to_string()).unwrap();
            assert!(worktree_hint(root.path(), "other", &configured).is_none());
            assert!(worktree_hint(root.path(), "topic", &configured).is_none());
            let target = worktree_hint(root.path(), "local", &configured).unwrap();
            assert_eq!(target.owner.as_deref(), owner);
            assert_eq!(target.number, number);
        }
    }

    #[test]
    fn legacy_hint_matches_only_canonical_branches() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("paseo")).unwrap();
        let configured = PullRequestTarget {
            head_ref: "fix/Topic".into(),
            owner: Some("configured".into()),
            number: None,
        };
        for (owner, branch, accepted) in [
            (None, "fix/Topic", true),
            (None, "configured/fix/Topic", false),
            (Some("My-Fork2"), "My-Fork2/fix/Topic", true),
            (Some(" My-Fork2 "), "my-fork2/fix/Topic", true),
            (Some("My-Fork2"), "fix/Topic", false),
            (Some("My-Fork2"), "my-fork2/fix/topic", false),
            (Some("My_Fork"), "My_Fork/fix/Topic", true),
            (Some("My_Fork"), "my_fork/fix/Topic", false),
        ] {
            let mut hint = serde_json::json!({"headRef":"fix/Topic","changeRequestNumber":42});
            if let Some(owner) = owner {
                hint["headRepositoryOwner"] = owner.into();
            }
            let json = serde_json::json!({"changeRequestLookupTarget":hint});
            fs::write(root.path().join("paseo/worktree.json"), json.to_string()).unwrap();
            let expected = accepted.then(|| PullRequestTarget {
                head_ref: "fix/Topic".into(),
                owner: owner.map(str::to_owned),
                number: Some(42),
            });
            assert_eq!(
                worktree_hint(root.path(), branch, &configured),
                expected,
                "{branch}"
            );
        }
    }

    #[test]
    fn shortstat_parsing_matches_upstream() {
        assert_eq!(
            parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)\n"),
            Some((10, 2))
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 1 insertion(+)"),
            Some((1, 0))
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 4 deletions(-)"),
            Some((0, 4))
        );
        assert_eq!(parse_shortstat(""), None);
        assert_eq!(parse_shortstat(" 1 file changed"), None);
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    #[test]
    fn diff_display_name_selects_only_a_stored_worktree_base() {
        use paseo_protocol::{CheckoutDiffCompare, CheckoutDiffMode};

        let home = tempfile::tempdir().unwrap();
        let repo = home.path();
        let git = |args: &[&str]| git_in(repo, args);
        git(&["init", "-q", "-b", "main"]);
        git(&["remote", "add", "origin", "../origin"]);
        git(&["remote", "add", "upstream", "../upstream"]);
        git(&["commit", "--allow-empty", "-m", "base"]);
        let stored = "refs/remotes/upstream/main";
        git(&["update-ref", stored, "HEAD"]);
        fs::write(repo.join("change"), "added").unwrap();
        git(&["add", "change"]);
        git(&["commit", "-m", "change"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let tree = repo.join("worktrees/12345678/topic");
        let cwd = tree.to_str().unwrap();
        git(&["worktree", "add", "-b", "topic", cwd]);
        let diff = |facts: &GitFacts, mode, name: &str| {
            super::super::diff::get(
                cwd,
                CheckoutDiffCompare {
                    mode,
                    base_ref: Some(name.to_owned()),
                    ignore_whitespace: None,
                },
                facts,
            )
            .map(|(files, _)| files)
        };

        let inferred = collect_git_facts(&tree, repo).unwrap();
        assert!(inferred.is_paseo_owned_worktree);
        assert!(
            diff(&inferred, CheckoutDiffMode::Base, "main")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            diff(&inferred, CheckoutDiffMode::Base, stored).unwrap()[0].path,
            "change"
        );

        let admin = GitCli::new(&tree)
            .stdout(&["rev-parse", "--absolute-git-dir"])
            .unwrap();
        let metadata = Path::new(admin.trim()).join("paseo");
        fs::create_dir(&metadata).unwrap();
        fs::write(
            metadata.join("worktree.json"),
            serde_json::json!({"baseRef": stored}).to_string(),
        )
        .unwrap();
        let facts = collect_git_facts(&tree, repo).unwrap();
        for mode in [CheckoutDiffMode::Base, CheckoutDiffMode::All] {
            let files = diff(&facts, mode, "main").unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path, "change");
        }
        assert_eq!(
            diff(&facts, CheckoutDiffMode::Base, stored).unwrap()[0].path,
            "change"
        );
        for other in ["origin/main", "refs/remotes/origin/main"] {
            assert_eq!(
                diff(&facts, CheckoutDiffMode::Base, other).unwrap_err(),
                format!("Base ref mismatch: stored {stored}, requested {other}")
            );
        }
        assert!(
            diff(&facts, CheckoutDiffMode::Uncommitted, "origin/main")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_branch_sharing_a_tag_name_is_configured_under_its_stored_name() {
        let dir = tempfile::tempdir().expect("repo");
        git_in(dir.path(), &["init", "-q", "-b", "topic"]);
        git_in(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        git_in(dir.path(), &["tag", "topic"]);
        let git = GitCli::new(dir.path());
        let current = current_branch(&git).expect("branch");
        assert_eq!(current, "heads/topic");
        assert_eq!(stored_branch_name(&git, &current), "topic");
        assert_eq!(stored_branch_name(&git, "plain"), "plain");
    }

    #[test]
    fn github_repository_identity_and_head_owner() {
        assert_eq!(
            github_repository_identity("git@github.com:Acme/widgets.git").as_deref(),
            Some("Acme/widgets")
        );
        assert_eq!(
            github_repository_identity("https://github.com/acme/widgets/extra"),
            None
        );
        assert_eq!(
            head_repository_owner(Some("Acme/widgets"), Some("acme/WIDGETS")),
            None
        );
        assert_eq!(
            head_repository_owner(Some("fork/widgets"), Some("acme/widgets")).as_deref(),
            Some("fork")
        );
    }

    #[test]
    fn branch_names_from_refs() {
        assert_eq!(branch_name_from_ref("refs/heads/feature/x"), "feature/x");
        assert_eq!(branch_name_from_ref("refs/remotes/upstream/main"), "main");
        assert_eq!(branch_name_from_ref("origin/main"), "main");
        assert_eq!(branch_name_from_ref("main"), "main");
    }

    #[test]
    fn upstream_status_tracks_counts() {
        assert_eq!(
            resolve_upstream_status(
                Some((
                    "refs/remotes/origin/x".to_owned(),
                    "ahead 2, behind 1".to_owned()
                )),
                true
            ),
            UpstreamStatus::Tracked {
                reference: "refs/remotes/origin/x".to_owned(),
                ahead: 2,
                behind: 1
            }
        );
        assert_eq!(
            resolve_upstream_status(Some((String::new(), String::new())), false),
            UpstreamStatus::None
        );
        assert_eq!(
            resolve_upstream_status(Some((String::new(), String::new())), true),
            UpstreamStatus::Unknown
        );
        assert_eq!(
            resolve_upstream_status(
                Some(("refs/remotes/o/x".to_owned(), "gone".to_owned())),
                true
            ),
            UpstreamStatus::Gone {
                reference: "refs/remotes/o/x".to_owned()
            }
        );
        assert_eq!(
            resolve_upstream_status(None, false),
            UpstreamStatus::Unknown
        );
    }

    #[test]
    fn binary_sniffing() {
        assert!(is_likely_binary(b"abc\0def"));
        assert!(!is_likely_binary(b"plain text\n"));
        assert!(!is_likely_binary(b""));
    }

    #[test]
    fn push_refspecs() {
        assert_eq!(
            parse_head_push_refspec("+HEAD:refs/heads/feature"),
            Some("feature".to_owned())
        );
        assert_eq!(parse_head_push_refspec("refs/heads/*:refs/heads/*"), None);
    }
}
