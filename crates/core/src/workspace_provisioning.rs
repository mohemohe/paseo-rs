use crate::atomic_file::write_json_file_atomic;
use crate::paths::{
    get_realpath_aware_relative_path, get_relative_path_inside_root, is_realpath_inside_root,
    last_path_segment, normalize_path_for_identity,
};
use crate::registry::{
    ProjectKind, UntrustedWorkspaceSource, UntrustedWorkspaceSourceKind, WorkspaceKind,
    WorkspaceRecord, create_workspace_record, derive_workspace_display_name,
};
use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, Strength};
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::locale;
use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::time::Duration;

/// Upstream bounds the background refresh of a remote base ref to 15 seconds
/// (utils/worktree-base-ref.ts:354).
pub const REMOTE_BASE_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Upstream `buildBackgroundFetchEnvOverlay` (workspace-git-fetch.ts:50): a background fetch
/// never prompts for credentials.
const BACKGROUND_FETCH_ENV: [(&str, &str); 5] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_ASKPASS", ""),
    ("GCM_INTERACTIVE", "0"),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
];

pub trait ProcessRunner: Send + Sync {
    fn run(&self, program: &str, args: &[&str], cwd: &Path) -> io::Result<Output>;

    /// Runs `program` with `stdin` written to its standard input and captures its output.
    fn run_with_stdin(
        &self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        stdin: &[u8],
    ) -> io::Result<Output> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut input) = child.stdin.take()
            && let Err(error) = input.write_all(stdin)
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(error);
        }
        child.wait_with_output()
    }

    /// Runs a non-interactive background command that must finish within `timeout`. Its output
    /// is discarded, never logged.
    fn run_bounded(
        &self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
    ) -> io::Result<ExitStatus> {
        run_bounded_discarding_output(program, args, cwd, timeout)
    }
}

/// Spawns `program` without a terminal in its own process group, discards its output, and kills
/// the whole group once `timeout` passes, so a transport helper it started (an SSH client stalled
/// in a handshake, for example) cannot outlive the deadline. A command still running at the
/// deadline is reported as `TimedOut`.
pub fn run_bounded_discarding_output(
    program: &str,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
) -> io::Result<ExitStatus> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .envs(BACKGROUND_FETCH_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let pid = Pid::from_child(&child);
    // The watcher only observes the exit (`WNOWAIT`): the child stays unreaped until
    // `child.wait()`, so its pid, which is also the group id, cannot be reused before the group
    // is killed.
    let (exited, wait_exited) = mpsc::channel();
    std::thread::spawn(move || {
        loop {
            match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            ) {
                Err(Errno::INTR) => {}
                Ok(_) => {
                    let _ = exited.send(());
                    return;
                }
                // Dropping the sender reports that the exit cannot be observed.
                Err(_) => return,
            }
        }
    });
    match wait_exited.recv_timeout(timeout) {
        Ok(()) => child.wait(),
        Err(error) => {
            let _ = kill_process_group(pid, Signal::KILL);
            let _ = child.wait();
            Err(match error {
                mpsc::RecvTimeoutError::Timeout => io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{program} did not finish within {timeout:?}"),
                ),
                mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::other(format!("could not observe {program} exiting"))
                }
            })
        }
    }
}

pub struct SystemProcessRunner;
impl ProcessRunner for SystemProcessRunner {
    fn run(&self, program: &str, args: &[&str], cwd: &Path) -> io::Result<Output> {
        Command::new(program).args(args).current_dir(cwd).output()
    }
}

pub struct GitClient<R: ProcessRunner> {
    pub runner: R,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UpstreamTrackingRef {
    local_ref: String,
    remote_ref: String,
    remote_name: String,
}

impl<R: ProcessRunner> GitClient<R> {
    fn git_output(&self, cwd: &Path, args: &[&str]) -> io::Result<Output> {
        self.runner.run("git", args, cwd)
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> io::Result<String> {
        let output = self.git_output(cwd, args)?;
        if !output.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn git_with_stdin(&self, cwd: &Path, args: &[&str], stdin: &[u8]) -> io::Result<String> {
        let output = self.runner.run_with_stdin("git", args, cwd, stdin)?;
        if !output.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn git_ok(&self, cwd: &Path, args: &[&str]) -> io::Result<bool> {
        Ok(self.git_output(cwd, args)?.status.success())
    }

    fn git_optional(&self, cwd: &Path, args: &[&str]) -> io::Result<Option<String>> {
        let output = self.git_output(cwd, args)?;
        if !output.status.success() {
            return Ok(None);
        }
        let mut value = String::from_utf8_lossy(&output.stdout).into_owned();
        if value.ends_with('\n') {
            value.pop();
            if value.ends_with('\r') {
                value.pop();
            }
        }
        Ok((!value.is_empty()).then_some(value))
    }

    /// Upstream `refreshRemoteBaseRef` (utils/worktree-base-ref.ts:345-366): fetch the branch a
    /// remote-tracking base ref stands for into that ref, with a bounded, non-interactive fetch.
    /// Local branches, tags, commits, and refs of remotes that are no longer configured are left
    /// alone, and a failed fetch keeps the cached ref usable.
    pub fn refresh_remote_base_ref(&self, repo_cwd: &Path, reference: &str) -> io::Result<()> {
        let Some(name) = reference.strip_prefix("refs/remotes/") else {
            return Ok(());
        };
        let mut remotes = self.remote_names(repo_cwd)?;
        remotes.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
        let Some((remote, branch)) = remotes.iter().find_map(|remote| {
            name.strip_prefix(remote.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .filter(|branch| !branch.is_empty())
                .map(|branch| (remote.as_str(), branch))
        }) else {
            return Ok(());
        };
        if remote.starts_with('-') {
            return Ok(());
        }
        let refspec = format!("+refs/heads/{branch}:{reference}");
        // Offline and authentication failures leave the cached ref usable.
        let _ = self.runner.run_bounded(
            "git",
            &["fetch", remote, &refspec],
            repo_cwd,
            REMOTE_BASE_FETCH_TIMEOUT,
        );
        Ok(())
    }

    fn worktree_entries(&self, cwd: &Path) -> io::Result<Vec<GitWorktreeEntry>> {
        let output = self.git(cwd, &["worktree", "list", "--porcelain"])?;
        Ok(parse_git_worktree_entries(&output))
    }

    pub fn checkout(&self, cwd: &Path) -> io::Result<GitCheckout> {
        let root = self.git(cwd, &["rev-parse", "--show-toplevel"])?;
        let common = self.git(cwd, &["rev-parse", "--git-common-dir"])?;
        let branch = self
            .git(cwd, &["branch", "--show-current"])
            .ok()
            .filter(|value| !value.is_empty());
        let remote = self
            .git(cwd, &["config", "--get", "remote.origin.url"])
            .ok()
            .filter(|value| !value.is_empty());
        let root_identity = normalize_path_for_identity(&root);
        let common_path = resolve_git_rev_parse_path(cwd, &common);
        let common_identity = normalize_path_for_identity(&common_path.to_string_lossy());
        let common_path = PathBuf::from(&common_identity);
        let main = if common_path.file_name().and_then(|value| value.to_str()) == Some(".git") {
            common_path
                .parent()
                .map(|value| normalize_path_for_identity(&value.to_string_lossy()))
                .filter(|main| main != &root_identity)
        } else {
            let selected = select_main_checkout(&self.worktree_entries(cwd)?, &common_identity);
            (selected != root_identity).then_some(selected)
        };
        Ok(GitCheckout {
            root_path: root_identity,
            branch,
            remote_url: remote,
            main_repo_root: main,
        })
    }

    /// The git directory of a bare repository when `cwd` is that directory itself; `None` for a
    /// checkout, a subdirectory of a git directory, or a path git does not recognize.
    fn verified_bare_git_dir(&self, cwd: &Path) -> io::Result<Option<String>> {
        let is_bare = self.git_optional(cwd, &["rev-parse", "--is-bare-repository"])?;
        if is_bare.as_deref() != Some("true") {
            return Ok(None);
        }
        let Some(git_dir) = self.git_optional(cwd, &["rev-parse", "--absolute-git-dir"])? else {
            return Ok(None);
        };
        let git_dir = normalize_path_for_identity(&git_dir);
        let cwd = normalize_path_for_identity(&cwd.to_string_lossy());
        Ok((git_dir == cwd).then_some(git_dir))
    }

    /// Upstream `createWorktree({ cwd: repoRoot })` runs at the main repository root, which
    /// `getMainRepoRoot` (utils/checkout-git.ts:1130-1180) resolves to the bare git directory
    /// when only linked checkouts exist. A verified bare git directory therefore stands as its own
    /// root; any other path must be a checkout.
    fn provisioning_root(&self, repo_root: &Path) -> io::Result<ProvisioningRoot> {
        if let Some(bare) = self.verified_bare_git_dir(repo_root)? {
            return Ok(ProvisioningRoot {
                root_path: bare.clone(),
                main_checkout_root: bare,
            });
        }
        let checkout = self.checkout(repo_root)?;
        let main_checkout_root = checkout
            .main_repo_root
            .unwrap_or_else(|| checkout.root_path.clone());
        Ok(ProvisioningRoot {
            root_path: checkout.root_path,
            main_checkout_root,
        })
    }

    pub fn validate_branch_name(&self, repo_cwd: &Path, branch: &str) -> io::Result<()> {
        if self.git_ok(repo_cwd, &["check-ref-format", "--branch", branch])? {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid git branch name: {branch}"),
            ))
        }
    }

    pub fn local_branch_exists(&self, repo_cwd: &Path, branch: &str) -> io::Result<bool> {
        let reference = format!("refs/heads/{branch}");
        self.ref_exists(repo_cwd, &reference)
    }

    pub fn ref_exists(&self, repo_cwd: &Path, reference: &str) -> io::Result<bool> {
        self.git_ok(repo_cwd, &["show-ref", "--verify", "--quiet", reference])
    }

    fn symbolic_ref(&self, repo_cwd: &Path, reference: &str) -> io::Result<Option<String>> {
        self.git_optional(repo_cwd, &["symbolic-ref", "--quiet", reference])
    }

    fn current_branch(&self, repo_cwd: &Path) -> io::Result<Option<String>> {
        self.git_optional(repo_cwd, &["branch", "--show-current"])
    }

    pub fn local_branches(&self, repo_cwd: &Path) -> io::Result<HashSet<String>> {
        let output = self.git(
            repo_cwd,
            &["for-each-ref", "--format=%(refname:strip=2)", "refs/heads/"],
        )?;
        Ok(output
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    pub fn branch_is_checked_out(&self, repo_cwd: &Path, branch: &str) -> io::Result<bool> {
        let output = self.git(repo_cwd, &["worktree", "list", "--porcelain"])?;
        let branch_line = format!("branch refs/heads/{branch}");
        let mut is_worktree = false;
        for line in output.lines() {
            if line.starts_with("worktree ") {
                is_worktree = true;
            } else if is_worktree && line == branch_line.as_str() {
                return Ok(true);
            } else if line.is_empty() {
                is_worktree = false;
            }
        }
        Ok(false)
    }

    pub fn resolve_unique_local_branch_name(
        &self,
        repo_cwd: &Path,
        desired: &str,
    ) -> io::Result<String> {
        let branches = self.local_branches(repo_cwd)?;
        Ok(resolve_unique_branch_name_from_set(desired, &branches))
    }

    pub fn local_branch_tip(&self, repo_cwd: &Path, branch: &str) -> io::Result<String> {
        self.git(repo_cwd, &["rev-parse", branch])
    }

    fn commit_tip(&self, repo_cwd: &Path, reference: &str) -> io::Result<String> {
        let revision = format!("{reference}^{{commit}}");
        self.git(repo_cwd, &["rev-parse", &revision])
    }

    fn commit_tip_optional(&self, repo_cwd: &Path, reference: &str) -> io::Result<Option<String>> {
        let revision = format!("{reference}^{{commit}}");
        self.git_optional(repo_cwd, &["rev-parse", "--verify", "--quiet", &revision])
    }

    fn remote_names(&self, repo_cwd: &Path) -> io::Result<Vec<String>> {
        let output = self.git_output(repo_cwd, &["remote"])?;
        if !output.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .filter(|remote| !remote.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn cached_remote_head_remotes(&self, repo_cwd: &Path) -> io::Result<Vec<String>> {
        let output = self.git(
            repo_cwd,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(symref)",
                "refs/remotes/",
            ],
        )?;
        Ok(output
            .lines()
            .filter_map(|line| {
                let (reference, symref) = line.split_once('\0')?;
                if symref.is_empty() {
                    return None;
                }
                reference
                    .strip_prefix("refs/remotes/")
                    .and_then(|name| name.strip_suffix("/HEAD"))
                    .filter(|remote| !remote.is_empty())
                    .map(str::to_owned)
            })
            .collect())
    }

    fn upstream_tracking_ref(
        &self,
        repo_cwd: &Path,
        branch: &str,
    ) -> io::Result<Option<UpstreamTrackingRef>> {
        let local_branch_ref = format!("refs/heads/{branch}");
        let output = self.git_optional(
            repo_cwd,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(upstream)%00%(upstream:remoteref)%00%(upstream:remotename)",
                &local_branch_ref,
            ],
        )?;
        let Some(output) = output else {
            return Ok(None);
        };
        for line in output.lines() {
            let mut fields = line.split('\0');
            if fields.next().unwrap_or_default() != local_branch_ref.as_str() {
                continue;
            }
            let local_ref = fields.next().unwrap_or_default();
            if !local_ref.starts_with("refs/remotes/") {
                return Ok(None);
            }
            let remote_ref = fields.next().unwrap_or_default().to_owned();
            let remote_name = fields.next().unwrap_or_default().to_owned();
            return Ok(Some(UpstreamTrackingRef {
                local_ref: local_ref.to_owned(),
                remote_ref,
                remote_name,
            }));
        }
        Ok(None)
    }

    pub fn unique_remote_tracking_branch(
        &self,
        repo_cwd: &Path,
        branch: &str,
    ) -> io::Result<Option<String>> {
        let mut candidates = Vec::new();
        for remote in self.remote_names(repo_cwd)? {
            let reference = format!("refs/remotes/{remote}/{branch}");
            if self.git_ok(repo_cwd, &["show-ref", "--verify", "--quiet", &reference])? {
                candidates.push(reference);
            }
        }
        Ok((candidates.len() == 1).then(|| candidates.remove(0)))
    }

    pub fn worktree_project_hash(&self, cwd: &Path) -> String {
        let fallback =
            || derive_short_alphanumeric_hash(&normalize_path_for_identity(&cwd.to_string_lossy()));
        let Ok(common) = self.git(cwd, &["rev-parse", "--git-common-dir"]) else {
            return fallback();
        };
        let common_path = resolve_git_rev_parse_path(cwd, &common);
        let common_identity = normalize_path_for_identity(&common_path.to_string_lossy());
        let common_path = PathBuf::from(&common_identity);
        let repository_root =
            if common_path.file_name().and_then(|value| value.to_str()) == Some(".git") {
                common_path
                    .parent()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or(common_identity)
            } else {
                common_identity
            };
        derive_short_alphanumeric_hash(&repository_root)
    }

    pub fn create_worktree(
        &self,
        repo_cwd: &Path,
        path: &Path,
        add_arguments: &[String],
    ) -> io::Result<()> {
        let path_text = path.to_string_lossy().into_owned();
        let mut args = vec!["worktree", "add", &path_text];
        args.extend(add_arguments.iter().map(String::as_str));
        self.git(repo_cwd, &args)?;
        Ok(())
    }
}

fn resolve_git_rev_parse_path(cwd: &Path, value: &str) -> PathBuf {
    let path = Path::new(value);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

#[derive(Clone, Debug)]
struct GitWorktreeEntry {
    path: String,
    is_bare: bool,
}

fn parse_git_worktree_entries(output: &str) -> Vec<GitWorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<GitWorktreeEntry> = None;
    for line in output.lines() {
        if line.is_empty() {
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(GitWorktreeEntry {
                path: path.to_owned(),
                is_bare: false,
            });
        } else if line == "bare"
            && let Some(entry) = current.as_mut()
        {
            entry.is_bare = true;
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

/// A placement hint. Deletion also requires checking the repository's worktree registration.
pub fn has_paseo_worktree_metadata(worktree_root: &Path) -> bool {
    let Ok(git_dir) = git_dir_for_worktree_root(worktree_root) else {
        return false;
    };
    has_paseo_worktree_metadata_in_git_dir(&git_dir)
}

/// Check the creation marker in a specific Git registration. A symlink to
/// another registration's marker does not establish ownership of this one.
pub fn has_paseo_worktree_metadata_in_git_dir(git_dir: &Path) -> bool {
    read_paseo_worktree_metadata_in_git_dir(git_dir).is_some()
}

/// Read a valid Paseo marker from a Git admin directory verified by the caller.
pub fn read_paseo_worktree_metadata_in_git_dir(git_dir: &Path) -> Option<serde_json::Value> {
    let directory = git_dir.join("paseo");
    let path = directory.join("worktree.json");
    if !directory.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 64 * 1024)
    {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let valid_version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|version| matches!(version, 1 | 2));
    let valid_base_ref = value
        .get("baseRefName")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|base_ref| !base_ref.is_empty());
    (valid_version && valid_base_ref).then_some(value)
}

fn is_default_paseo_worktree_path(path: &str) -> bool {
    path.replace('\\', "/").contains("/.paseo/worktrees/")
}

fn is_strictly_inside_path(root: &str, candidate: &str) -> bool {
    get_relative_path_inside_root(root, candidate).is_some_and(|relative| !relative.is_empty())
}

fn select_main_checkout(entries: &[GitWorktreeEntry], normalized_common_dir: &str) -> String {
    let non_bare_non_paseo: Vec<String> = entries
        .iter()
        .filter(|entry| !entry.is_bare)
        .filter(|entry| !has_paseo_worktree_metadata(Path::new(&entry.path)))
        .filter(|entry| !is_default_paseo_worktree_path(&entry.path))
        .map(|entry| normalize_path_for_identity(&entry.path))
        .collect();
    let children_of_bare_repo: Vec<String> = non_bare_non_paseo
        .iter()
        .filter(|path| is_strictly_inside_path(normalized_common_dir, path))
        .cloned()
        .collect();
    if let Some(main_child) = children_of_bare_repo
        .iter()
        .find(|path| last_path_segment(path) == "main")
    {
        return main_child.clone();
    }
    if let Some(child) = children_of_bare_repo.first() {
        return child.clone();
    }
    if let Some(path) = non_bare_non_paseo.first() {
        return path.clone();
    }
    normalized_common_dir.to_owned()
}

fn normalized_worktree_identity(path: &Path) -> String {
    normalize_path_for_identity(&path.to_string_lossy())
}

fn newly_registered_worktree_path(
    entries: &[GitWorktreeEntry],
    registered_before: &HashSet<String>,
    destination: &Path,
) -> Option<String> {
    let destination_identity = normalized_worktree_identity(destination);
    entries.iter().find_map(|entry| {
        let identity = normalize_path_for_identity(&entry.path);
        if identity == destination_identity && !registered_before.contains(&identity) {
            Some(entry.path.clone())
        } else {
            None
        }
    })
}

/// Where worktree provisioning runs: a checkout root, or a verified bare git directory.
struct ProvisioningRoot {
    root_path: String,
    /// The main checkout, or the bare git directory when the repository has none.
    main_checkout_root: String,
}

pub struct GitCheckout {
    pub root_path: String,
    pub branch: Option<String>,
    pub remote_url: Option<String>,
    pub main_repo_root: Option<String>,
}

pub fn ensure_local_directory(cwd: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = cwd.as_ref();
    if !path.exists() {
        fs::create_dir_all(path)?;
    }
    if !path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "workspace path exists and is not a directory",
        ));
    }
    Ok(path.to_path_buf())
}

pub fn directory_workspace_record(project_id: String, cwd: String, now: String) -> WorkspaceRecord {
    let display_name = derive_workspace_display_name(&cwd, None);
    create_workspace_record(project_id, cwd, WorkspaceKind::Directory, display_name, now)
}

pub fn checkout_workspace_record(
    project_id: String,
    checkout: &GitCheckout,
    now: String,
) -> WorkspaceRecord {
    let is_worktree = checkout
        .main_repo_root
        .as_ref()
        .is_some_and(|main| main != &checkout.root_path);
    let kind = if is_worktree {
        WorkspaceKind::Worktree
    } else {
        WorkspaceKind::LocalCheckout
    };
    let display_name =
        derive_workspace_display_name(&checkout.root_path, checkout.branch.as_deref());
    let mut record = create_workspace_record(
        project_id,
        checkout.root_path.clone(),
        kind,
        display_name,
        now,
    );
    record.branch = checkout.branch.clone();
    record.worktree_root = Some(checkout.root_path.clone());
    record.main_repo_root = checkout.main_repo_root.clone();
    record
}

pub fn project_kind_for_checkout(git: bool) -> ProjectKind {
    if git {
        ProjectKind::Git
    } else {
        ProjectKind::NonGit
    }
}

pub fn derive_short_alphanumeric_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    let mut number = u64::from_be_bytes(bytes);
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut encoded = Vec::new();
    loop {
        encoded.push(DIGITS[(number % 36) as usize]);
        number /= 36;
        if number == 0 {
            break;
        }
    }
    let encoded: String = encoded.iter().rev().map(|byte| *byte as char).collect();
    let padded = format!("{encoded:0>13}");
    padded.chars().take(8).collect()
}

pub fn validate_branch_slug(slug: &str) -> Result<(), String> {
    if slug.is_empty() {
        return Err("Branch name cannot be empty".into());
    }
    if slug.chars().count() > 100 {
        return Err("Branch name too long (max 100 characters)".into());
    }
    if !slug
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '/'))
    {
        return Err(
            "Branch name must contain only lowercase letters, numbers, hyphens, and forward slashes"
                .into(),
        );
    }
    if slug.starts_with('-') || slug.ends_with('-') {
        return Err("Branch name cannot start or end with a hyphen".into());
    }
    if Path::new(slug).is_absolute()
        || Path::new(slug)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("Branch name must be a relative path".into());
    }
    if slug.contains("--") {
        return Err("Branch name cannot have consecutive hyphens".into());
    }
    Ok(())
}

pub const MAX_SLUG_LENGTH: usize = 50;

pub fn slugify(input: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in input.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    if slug.chars().count() <= MAX_SLUG_LENGTH {
        return slug;
    }
    let truncated: String = slug.chars().take(MAX_SLUG_LENGTH).collect();
    if let Some(last_hyphen) = truncated.rfind('-')
        && last_hyphen > MAX_SLUG_LENGTH / 2
    {
        return truncated[..last_hyphen].to_owned();
    }
    truncated.trim_end_matches('-').to_owned()
}

pub fn expand_tilde(path: &str) -> String {
    if path == "~" {
        return dirs::home_dir()
            .map(|home| home.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.into());
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    path.into()
}

pub fn resolve_paseo_worktrees_base_root(
    paseo_home: &Path,
    worktrees_root: Option<&str>,
) -> PathBuf {
    let Some(configured) = worktrees_root.filter(|value| !value.trim().is_empty()) else {
        return paseo_home.join("worktrees");
    };
    let expanded = expand_tilde(configured.trim());
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        path
    } else {
        paseo_home.join(path)
    }
}

pub fn default_worktree_path(paseo_home: &Path, repo_root: &str, slug: &str) -> PathBuf {
    default_worktree_path_in_root(
        &resolve_paseo_worktrees_base_root(paseo_home, None),
        repo_root,
        slug,
    )
}

pub fn default_worktree_path_in_root(
    worktrees_root: &Path,
    repo_root: &str,
    slug: &str,
) -> PathBuf {
    let identity = normalize_path_for_identity(repo_root);
    let base = worktrees_root.join(derive_short_alphanumeric_hash(&identity));
    available_worktree_path(&base, slug)
}

fn available_worktree_path(base: &Path, slug: &str) -> PathBuf {
    let original = base.join(slug);
    let mut candidate = original.clone();
    let mut suffix = 1;
    while candidate.exists() {
        candidate = PathBuf::from(format!("{}-{suffix}", original.display()));
        suffix += 1;
    }
    candidate
}

pub fn resolve_unique_branch_name_from_set(desired: &str, branches: &HashSet<String>) -> String {
    let candidate_segments: Vec<String> = desired.split('/').map(str::to_owned).collect();
    let mut segments = candidate_segments.clone();
    let mut suffix = 1_u64;
    loop {
        let branch_name = segments.join("/");
        let parent_conflict =
            (0..segments.len()).find(|index| branches.contains(&segments[..=*index].join("/")));
        let child_conflict = branches
            .iter()
            .any(|branch| branch.starts_with(&format!("{branch_name}/")));
        if parent_conflict.is_none() && !child_conflict {
            return branch_name;
        }
        let conflict_index = parent_conflict.unwrap_or(segments.len() - 1);
        segments[conflict_index] = format!("{}-{suffix}", candidate_segments[conflict_index]);
        suffix += 1;
    }
}

/// Everything worktree creation needs to check out a GitHub PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRequestCheckoutTarget {
    pub forge: String,
    pub number: u64,
    pub base_ref: String,
    pub head_ref: String,
    pub head_repository_owner: Option<String>,
    /// Present for untrusted forks, even when the head repository was deleted.
    pub head_repository: Option<String>,
    pub is_cross_repository: bool,
    pub local_branch_name: String,
    pub checkout_refs: Vec<CheckoutRef>,
    pub push_remote_url: Option<String>,
    pub track_origin_head: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutRef {
    pub remote_name: Option<String>,
    pub remote_ref: String,
    pub expected_sha: Option<String>,
}

impl ChangeRequestCheckoutTarget {
    pub fn untrusted_source(&self) -> Option<UntrustedWorkspaceSource> {
        self.is_cross_repository.then(|| UntrustedWorkspaceSource {
            kind: UntrustedWorkspaceSourceKind::ChangeRequest,
            forge: self.forge.clone(),
            number: self.number,
            head_repository: self
                .head_repository
                .clone()
                .unwrap_or_else(|| "unknown repository".into()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeSource {
    ChangeRequest {
        target: Box<ChangeRequestCheckoutTarget>,
        branch_off: Option<String>,
    },
    BranchOff {
        base_ref: String,
        branch_name: String,
        start_point: Option<String>,
    },
    CheckoutBranch {
        branch_name: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedWorktree {
    /// Backwards-compatible worktree root field.
    pub path: PathBuf,
    pub worktree_root: PathBuf,
    pub workspace_cwd: PathBuf,
    pub branch_name: String,
    pub base_ref: Option<String>,
    pub base_ref_name: Option<String>,
    pub untrusted_source: Option<UntrustedWorkspaceSource>,
    pub worktree_manager_plugin_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorktreeAddPlan {
    serving_remote: Option<String>,
    branch_name: String,
    add_arguments: Vec<String>,
    created_branch_tip: Option<String>,
    base_ref: Option<String>,
    base_ref_name: Option<String>,
}

fn branch_name_from_ref(reference: &str) -> String {
    let trimmed = reference.trim();
    if let Some(rest) = trimmed.strip_prefix("refs/heads/") {
        return rest.to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("refs/remotes/") {
        return rest
            .split_once('/')
            .map(|(_, branch)| branch.to_owned())
            .unwrap_or_else(|| rest.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("refs/tags/") {
        return rest.to_owned();
    }
    trimmed
        .strip_prefix("origin/")
        .unwrap_or(trimmed)
        .to_owned()
}

fn validate_base_ref_name(value: &str) -> io::Result<&str> {
    let name = value.trim();
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Base branch is required",
        ));
    }
    if name == "HEAD" || name.contains("..") || name.contains("@{") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid base branch: {name}"),
        ));
    }
    Ok(name)
}

fn validated_branch_name_from_ref(reference: &str) -> io::Result<String> {
    let name = branch_name_from_ref(reference);
    validate_base_ref_name(&name)?;
    Ok(name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedComparisonBase {
    reference: String,
    name: String,
}

fn comparison_base_from_reference(reference: &str) -> io::Result<ResolvedComparisonBase> {
    Ok(ResolvedComparisonBase {
        reference: reference.to_owned(),
        name: validated_branch_name_from_ref(reference)?,
    })
}

fn local_comparison_base(branch: &str) -> io::Result<ResolvedComparisonBase> {
    let reference = format!("refs/heads/{branch}");
    comparison_base_from_reference(&reference)
}

fn configured_remote_prefix_len(name: &str, remotes: &[String]) -> Option<usize> {
    let mut longest: Option<usize> = None;
    for remote in remotes {
        if name.len() > remote.len() + 1
            && name.starts_with(remote.as_str())
            && name.as_bytes()[remote.len()] == b'/'
            && longest.is_none_or(|len| remote.len() > len)
        {
            longest = Some(remote.len());
        }
    }
    longest
}

fn same_name_upstream_tracking_ref<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    branch: &str,
) -> io::Result<Option<UpstreamTrackingRef>> {
    let Some(upstream) = git.upstream_tracking_ref(repo_cwd, branch)? else {
        return Ok(None);
    };
    if upstream.remote_ref != format!("refs/heads/{branch}") {
        return Ok(None);
    }
    if git.ref_exists(repo_cwd, &upstream.local_ref)? {
        Ok(Some(upstream))
    } else {
        Ok(None)
    }
}

fn same_name_upstream_ref<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    branch: &str,
) -> io::Result<Option<String>> {
    Ok(same_name_upstream_tracking_ref(git, repo_cwd, branch)?.map(|upstream| upstream.local_ref))
}

fn preferred_tracked_remote<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    valid_candidate_remotes: &HashSet<String>,
) -> io::Result<Option<String>> {
    let mut branches: Vec<String> = ["main", "master", "trunk", "develop"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if let Some(current) = git.current_branch(repo_cwd)?
        && !branches.iter().any(|branch| branch == &current)
    {
        branches.push(current);
    }

    let mut tracked_remotes = HashSet::new();
    for branch in branches {
        let Some(upstream) = same_name_upstream_tracking_ref(git, repo_cwd, &branch)? else {
            continue;
        };
        if git
            .commit_tip_optional(repo_cwd, &upstream.local_ref)?
            .is_none()
        {
            continue;
        }
        if valid_candidate_remotes.contains(&upstream.remote_name) {
            tracked_remotes.insert(upstream.remote_name);
        }
    }
    if tracked_remotes.len() == 1 {
        Ok(tracked_remotes.into_iter().next())
    } else {
        Ok(None)
    }
}

fn select_remote_branch_ref<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    branch: &str,
    remotes: &[String],
) -> io::Result<Option<String>> {
    if let Some(upstream) = same_name_upstream_ref(git, repo_cwd, branch)? {
        return Ok(Some(upstream));
    }

    let mut candidates = Vec::new();
    for remote in remotes {
        let reference = format!("refs/remotes/{remote}/{branch}");
        if git.ref_exists(repo_cwd, &reference)? {
            candidates.push(reference);
        }
    }
    let origin_reference = format!("refs/remotes/origin/{branch}");
    if candidates
        .iter()
        .any(|reference| reference == &origin_reference)
    {
        return Ok(Some(origin_reference));
    }
    if candidates.len() == 1 {
        return Ok(Some(candidates.remove(0)));
    }
    Ok(None)
}

fn missing_base_ref_error(requested: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("unable to resolve base ref '{requested}'"),
    )
}

fn invalid_base_ref_error(requested: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("Invalid base branch: {requested}"),
    )
}

fn validate_comparison_base_input(reference: &str) -> io::Result<()> {
    if reference == "@"
        || reference.contains('~')
        || reference.contains('^')
        || reference.ends_with("/HEAD")
    {
        return Err(invalid_base_ref_error(reference));
    }
    if reference.starts_with("refs/")
        && !["refs/heads/", "refs/remotes/", "refs/tags/"]
            .into_iter()
            .any(|prefix| {
                reference
                    .strip_prefix(prefix)
                    .is_some_and(|name| !name.is_empty())
            })
    {
        return Err(invalid_base_ref_error(reference));
    }
    Ok(())
}

fn is_ref_namespace_shorthand(reference: &str) -> bool {
    reference.starts_with("heads/") || reference.starts_with("remotes/")
}

fn resolve_exact_local_comparison_base<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    requested: &str,
) -> io::Result<Option<ResolvedComparisonBase>> {
    let branch_reference = format!("refs/heads/{requested}");
    if git.ref_exists(repo_cwd, &branch_reference)? {
        return validated_comparison_base_from_reference(git, repo_cwd, &branch_reference)
            .map(Some);
    }
    let tag_reference = format!("refs/tags/{requested}");
    if git.ref_exists(repo_cwd, &tag_reference)? {
        return validated_comparison_base_from_reference(git, repo_cwd, &tag_reference).map(Some);
    }
    Ok(None)
}

fn is_hexadecimal_commit_id(value: &str) -> bool {
    (4..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_reference_is_commit<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    reference: &str,
) -> io::Result<()> {
    if git.commit_tip_optional(repo_cwd, reference)?.is_some() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("base ref does not name a commit: {reference}"),
        ))
    }
}

fn validated_comparison_base_from_reference<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    reference: &str,
) -> io::Result<ResolvedComparisonBase> {
    validate_reference_is_commit(git, repo_cwd, reference)?;
    comparison_base_from_reference(reference)
}

fn resolve_explicit_comparison_base<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    requested: &str,
) -> io::Result<ResolvedComparisonBase> {
    if !git.ref_exists(repo_cwd, requested)? {
        return Err(missing_base_ref_error(requested));
    }
    validated_comparison_base_from_reference(git, repo_cwd, requested)
}

fn resolve_exact_remote_comparison_base<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    requested: &str,
    remotes: &[String],
) -> io::Result<Option<ResolvedComparisonBase>> {
    if configured_remote_prefix_len(requested, remotes).is_none() {
        return Ok(None);
    }
    let reference = format!("refs/remotes/{requested}");
    if git.ref_exists(repo_cwd, &reference)? {
        return validated_comparison_base_from_reference(git, repo_cwd, &reference).map(Some);
    }
    Ok(None)
}

pub fn resolve_plugin_base_ref<R: ProcessRunner>(
    git: &GitClient<R>,
    cwd: &Path,
    base_ref: &str,
) -> io::Result<String> {
    resolve_branch_off_comparison_base(git, cwd, base_ref).map(|base| base.reference)
}

fn resolve_branch_off_comparison_base<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    base_ref: &str,
) -> io::Result<ResolvedComparisonBase> {
    let requested = base_ref.trim();
    validate_comparison_base_input(requested)?;
    validated_branch_name_from_ref(requested)?;
    if requested.starts_with("refs/") {
        return resolve_explicit_comparison_base(git, repo_cwd, requested);
    }

    let remotes = git.remote_names(repo_cwd)?;
    if is_ref_namespace_shorthand(requested) {
        if let Some(base) =
            resolve_exact_remote_comparison_base(git, repo_cwd, requested, &remotes)?
        {
            return Ok(base);
        }
        if let Some(base) = resolve_exact_local_comparison_base(git, repo_cwd, requested)? {
            return Ok(base);
        }
        return Err(invalid_base_ref_error(requested));
    }

    if remotes.iter().any(|remote| remote.as_str() == requested) {
        return Err(invalid_base_ref_error(requested));
    }
    if let Some(base) = resolve_exact_remote_comparison_base(git, repo_cwd, requested, &remotes)? {
        return Ok(base);
    }
    if let Some(remote_ref) = select_remote_branch_ref(git, repo_cwd, requested, &remotes)? {
        return validated_comparison_base_from_reference(git, repo_cwd, &remote_ref);
    }
    if git.local_branch_exists(repo_cwd, requested)? {
        let reference = format!("refs/heads/{requested}");
        return validated_comparison_base_from_reference(git, repo_cwd, &reference);
    }

    let tag_reference = format!("refs/tags/{requested}");
    if git.ref_exists(repo_cwd, &tag_reference)? {
        return validated_comparison_base_from_reference(git, repo_cwd, &tag_reference);
    }
    if is_hexadecimal_commit_id(requested)
        && let Some(commit) = git.commit_tip_optional(repo_cwd, requested)?
    {
        return comparison_base_from_reference(&commit);
    }
    Err(missing_base_ref_error(requested))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteHeadCandidate {
    remote: String,
    remote_ref: String,
}

fn remote_head_candidate<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    remote: &str,
    remotes: &[String],
) -> io::Result<Option<RemoteHeadCandidate>> {
    let head_reference = remote_head_refname(remote);
    let Some(remote_ref) = git.symbolic_ref(repo_cwd, &head_reference)? else {
        return Ok(None);
    };
    let Some(remote_name) = remote_ref.strip_prefix("refs/remotes/") else {
        return Ok(None);
    };
    let remote_prefix = format!("{remote}/");
    if !remote_name.starts_with(&remote_prefix) {
        return Ok(None);
    }
    if remotes
        .iter()
        .any(|configured| configured.as_str() == remote)
        && configured_remote_prefix_len(remote_name, remotes) != Some(remote.len())
    {
        return Ok(None);
    }
    if remote_name.len() == remote_prefix.len()
        || git.commit_tip_optional(repo_cwd, &remote_ref)?.is_none()
    {
        return Ok(None);
    }
    Ok(Some(RemoteHeadCandidate {
        remote: remote.to_owned(),
        remote_ref,
    }))
}

fn push_unique_remote(remotes: &mut Vec<String>, remote: &str) {
    if !remotes.iter().any(|known| known.as_str() == remote) {
        remotes.push(remote.to_owned());
    }
}

fn en_us_collator() -> &'static CollatorBorrowed<'static> {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    COLLATOR.get_or_init(|| {
        let mut preferences: CollatorPreferences = locale!("en-US").into();
        preferences.case_first = Some(CollationCaseFirst::False);
        preferences.numeric_ordering = Some(CollationNumericOrdering::False);
        let mut options = CollatorOptions::default();
        options.strength = Some(Strength::Tertiary);
        options.alternate_handling = Some(AlternateHandling::NonIgnorable);
        options.case_level = Some(CaseLevel::Off);
        Collator::try_new(preferences, options)
            .expect("compiled en-US collation data must be available")
    })
}

pub fn fixed_locale_compare(left: &str, right: &str) -> Ordering {
    en_us_collator().compare(left, right)
}

fn remote_head_refname(remote: &str) -> String {
    format!("refs/remotes/{remote}/HEAD")
}

fn compare_remote_head_fallback_names(left: &str, right: &str) -> Ordering {
    fn pinned(remote: &str) -> u8 {
        match remote {
            "origin" => 0,
            "upstream" => 1,
            _ => 2,
        }
    }
    pinned(left)
        .cmp(&pinned(right))
        .then_with(|| fixed_locale_compare(left, right))
        .then_with(|| {
            let left_refname = remote_head_refname(left);
            let right_refname = remote_head_refname(right);
            left_refname.as_bytes().cmp(right_refname.as_bytes())
        })
}

fn select_remote_head_comparison_base<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    remotes: &[String],
) -> io::Result<Option<ResolvedComparisonBase>> {
    let mut candidate_remotes = Vec::new();
    push_unique_remote(&mut candidate_remotes, "origin");
    for remote in remotes {
        push_unique_remote(&mut candidate_remotes, remote);
    }
    for remote in git.cached_remote_head_remotes(repo_cwd)? {
        push_unique_remote(&mut candidate_remotes, &remote);
    }

    let mut candidates = Vec::new();
    for remote in &candidate_remotes {
        if let Some(candidate) = remote_head_candidate(git, repo_cwd, remote, remotes)? {
            candidates.push(candidate);
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    candidates
        .sort_by(|left, right| compare_remote_head_fallback_names(&left.remote, &right.remote));
    let valid_candidate_remotes: HashSet<String> = candidates
        .iter()
        .map(|candidate| candidate.remote.clone())
        .collect();

    if let Some(candidate) = candidates
        .iter()
        .find(|candidate| candidate.remote.as_str() == "origin")
    {
        return comparison_base_from_reference(&candidate.remote_ref).map(Some);
    }
    let preferred_remote = preferred_tracked_remote(git, repo_cwd, &valid_candidate_remotes)?;
    if let Some(preferred_remote) = preferred_remote
        && let Some(candidate) = candidates
            .iter()
            .find(|candidate| candidate.remote.as_str() == preferred_remote.as_str())
    {
        return comparison_base_from_reference(&candidate.remote_ref).map(Some);
    }
    if let Some(candidate) = candidates
        .iter()
        .find(|candidate| candidate.remote.as_str() == "upstream")
    {
        return comparison_base_from_reference(&candidate.remote_ref).map(Some);
    }
    if let Some(candidate) = candidates.first() {
        return comparison_base_from_reference(&candidate.remote_ref).map(Some);
    }
    Ok(None)
}

fn resolve_repository_default_comparison_base<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
) -> io::Result<Option<ResolvedComparisonBase>> {
    let remotes = git.remote_names(repo_cwd)?;
    if let Some(base) = select_remote_head_comparison_base(git, repo_cwd, &remotes)? {
        return Ok(Some(base));
    }

    for branch in ["main", "master", "trunk", "develop"] {
        if let Some(remote_ref) = select_remote_branch_ref(git, repo_cwd, branch, &remotes)? {
            return comparison_base_from_reference(&remote_ref).map(Some);
        }
    }
    let branches = git.local_branches(repo_cwd)?;
    for branch in ["main", "master", "trunk", "develop"] {
        if branches.contains(branch) {
            return local_comparison_base(branch).map(Some);
        }
    }
    Ok(None)
}

fn resolve_checkout_branch_comparison_base<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    fallback_cwd: &Path,
    branch_name: &str,
) -> io::Result<ResolvedComparisonBase> {
    if let Some(base) = resolve_repository_default_comparison_base(git, repo_cwd)? {
        return Ok(base);
    }
    let current_branch = git.current_branch(fallback_cwd)?;
    let fallback = current_branch
        .filter(|branch| branch.as_str() != branch_name)
        .unwrap_or_else(|| branch_name.to_owned());
    if git.local_branch_exists(repo_cwd, &fallback)? {
        return local_comparison_base(&fallback);
    }
    comparison_base_from_reference(&fallback)
}

impl<R: ProcessRunner> GitClient<R> {
    /// Match worktree-core's intent lookup before handing the request to a manager or Git.
    pub fn worktree_ref_untrusted_source(
        &self,
        cwd: &Path,
        source: &WorktreeSource,
    ) -> io::Result<Option<UntrustedWorkspaceSource>> {
        self.resolved_ref_untrusted_source(cwd, source, None)
    }

    fn resolved_ref_untrusted_source(
        &self,
        cwd: &Path,
        source: &WorktreeSource,
        resolved_base: Option<&str>,
    ) -> io::Result<Option<UntrustedWorkspaceSource>> {
        let config = |key: &str| self.git_optional(cwd, &["config", "--get", "--", key]);
        let marker = |key: &str| -> io::Result<Option<UntrustedWorkspaceSource>> {
            config(&format!("{key}.paseoUntrustedSource"))?.map(|raw| {
                serde_json::from_str(&raw).map_err(|_| io::Error::other(format!("Invalid untrusted source provenance in git config key {key}.paseoUntrustedSource")))
            }).transpose()
        };
        let remote = |name: &str| -> io::Result<Option<UntrustedWorkspaceSource>> {
            if let Some(source) = marker(&format!("remote.{name}"))? {
                return Ok(Some(source));
            }
            // v0.20.3 fork remotes had a fetch refspec but no explicit marker.
            let Some(number) = name.strip_prefix("paseo-pr-").and_then(|n| n.parse().ok()) else {
                return Ok(None);
            };
            if config(&format!("remote.{name}.fetch"))?.is_none() {
                return Ok(None);
            }
            let url = config(&format!("remote.{name}.url"))?.unwrap_or_default();
            let mut parts = url
                .trim_end_matches(".git")
                .rsplit(['/', ':'])
                .filter(|s| !s.is_empty());
            let head_repository = match (parts.next(), parts.next()) {
                (Some(repo), Some(owner)) => format!("{owner}/{repo}"),
                _ => "unknown repository".into(),
            };
            Ok(Some(UntrustedWorkspaceSource {
                kind: UntrustedWorkspaceSourceKind::ChangeRequest,
                forge: "github".into(),
                number,
                head_repository,
            }))
        };
        let lookup = |reference: &str| -> io::Result<Option<UntrustedWorkspaceSource>> {
            let reference = reference.trim();
            if reference.is_empty() || reference.chars().any(char::is_control) {
                return Ok(None);
            }
            let qualified = reference.strip_prefix("refs/remotes/");
            if qualified.is_none() {
                let mut branch = match reference.strip_prefix("refs/heads/") {
                    Some(name) => name.to_owned(),
                    None if reference.starts_with("refs/") => return Ok(None),
                    None => reference.to_owned(),
                };
                let mut visited = HashSet::new();
                while visited.insert(branch.clone()) && self.local_branch_exists(cwd, &branch)? {
                    if let Some(source) = marker(&format!("branch.{branch}"))? {
                        return Ok(Some(source));
                    }
                    let Some(tracked) = config(&format!("branch.{branch}.remote"))? else {
                        break;
                    };
                    if tracked != "." {
                        return remote(&tracked);
                    }
                    let Some(merge) = config(&format!("branch.{branch}.merge"))? else {
                        break;
                    };
                    let Some(next) = merge.strip_prefix("refs/heads/") else {
                        break;
                    };
                    branch = next.to_owned();
                }
                if reference.starts_with("refs/")
                    || !reference.contains('/')
                    || !self.ref_exists(cwd, &format!("refs/remotes/{reference}"))?
                {
                    return Ok(None);
                }
            }
            let name = qualified.unwrap_or(reference);
            if let Some(len) = configured_remote_prefix_len(name, &self.remote_names(cwd)?) {
                return remote(&name[..len]);
            }
            if let Some((name, _)) = qualified.and_then(|s| s.split_once('/')) {
                return remote(name);
            }
            Ok(None)
        };
        match source {
            WorktreeSource::CheckoutBranch { branch_name } => {
                lookup(&format!("refs/heads/{branch_name}"))
            }
            WorktreeSource::BranchOff {
                branch_name,
                base_ref,
                start_point,
            } => {
                if let Some(source) = lookup(&format!("refs/heads/{branch_name}"))? {
                    return Ok(Some(source));
                }
                if let Some(start) = start_point
                    && let Some(source) = lookup(start)?
                {
                    return Ok(Some(source));
                }
                match resolved_base {
                    Some(reference) => lookup(reference),
                    None => {
                        let base = resolve_branch_off_comparison_base(self, cwd, base_ref)?;
                        lookup(&base.reference)
                    }
                }
            }
            WorktreeSource::ChangeRequest { .. } => Ok(None),
        }
    }
}

fn prepare_branch_off_plan<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    base_ref: &str,
    branch_name: &str,
    start_point: Option<&str>,
    desired_slug: &str,
) -> io::Result<WorktreeAddPlan> {
    git.validate_branch_name(repo_cwd, branch_name)?;
    let comparison_base = resolve_branch_off_comparison_base(git, repo_cwd, base_ref)?;
    // Upstream `prepareWorktreeBranchOff` (utils/worktree.ts:2645-2653) refreshes the selected
    // remote base, and a distinct start point, before the checkout reads their tips.
    git.refresh_remote_base_ref(repo_cwd, &comparison_base.reference)?;
    if let Some(start_point) = start_point
        && start_point != comparison_base.reference
    {
        git.refresh_remote_base_ref(repo_cwd, start_point)?;
    }
    // A PR start point is authoritative even when the requested name is taken.
    let branch_exists = !start_point.is_some_and(|r| r.starts_with("refs/paseo/change-requests/"))
        && git.local_branch_exists(repo_cwd, branch_name)?;
    let candidate_branch = if branch_exists {
        desired_slug
    } else {
        branch_name
    };
    let unique_branch = git.resolve_unique_local_branch_name(repo_cwd, candidate_branch)?;
    let checkout_ref = if branch_exists {
        format!("refs/heads/{branch_name}")
    } else {
        start_point
            .map(str::to_owned)
            .unwrap_or_else(|| comparison_base.reference.clone())
    };
    let created_branch_tip = git.commit_tip(repo_cwd, &checkout_ref)?;
    Ok(WorktreeAddPlan {
        serving_remote: None,
        branch_name: unique_branch.clone(),
        add_arguments: vec![
            "-b".into(),
            unique_branch,
            "--no-track".into(),
            checkout_ref,
        ],
        created_branch_tip: Some(created_branch_tip),
        base_ref: Some(comparison_base.reference),
        base_ref_name: Some(comparison_base.name),
    })
}

fn fetch_change_request<'a, R: ProcessRunner>(
    git: &GitClient<R>,
    cwd: &Path,
    sources: &'a [CheckoutRef],
    destination: &str,
) -> io::Result<&'a str> {
    let mut attempted = Vec::new();
    for source in sources {
        let remote = source.remote_name.as_deref().unwrap_or("origin");
        let fetched = match source.expected_sha.as_deref() {
            Some(expected) => {
                fetch_verified_change_request_ref(git, cwd, remote, source, destination, expected)?
            }
            None => {
                let refspec = format!("+{}:{destination}", source.remote_ref);
                git.runner
                    .run_bounded(
                        "git",
                        &["fetch", "--", remote, &refspec],
                        cwd,
                        Duration::from_secs(120),
                    )
                    .is_ok_and(|status| status.success())
            }
        };
        if fetched {
            return Ok(remote);
        }
        attempted.push(format!("{remote} {}", source.remote_ref));
    }
    Err(io::Error::other(format!(
        "Unable to fetch change request refs into {destination}: {}",
        attempted.join(", ")
    )))
}

/// A candidate with an expected SHA is fetched into a temporary ref first, so a
/// mismatched commit never reaches the destination ref.
fn fetch_verified_change_request_ref<R: ProcessRunner>(
    git: &GitClient<R>,
    cwd: &Path,
    remote: &str,
    source: &CheckoutRef,
    destination: &str,
    expected: &str,
) -> io::Result<bool> {
    static NEXT_TEMP_REF: AtomicU64 = AtomicU64::new(0);
    let temp_ref = format!(
        "refs/paseo/tmp/fetch-{}-{}",
        std::process::id(),
        NEXT_TEMP_REF.fetch_add(1, AtomicOrdering::Relaxed)
    );
    let refspec = format!("+{}:{temp_ref}", source.remote_ref);
    let delete_temp_ref = |error: Option<io::Error>| -> io::Result<bool> {
        match git.git(cwd, &["update-ref", "-d", &temp_ref]) {
            Ok(_) => error.map_or(Ok(false), Err),
            Err(cleanup) => {
                let message = format!("failed to delete temporary ref {temp_ref}: {cleanup}");
                Err(match error {
                    Some(error) => io::Error::other(format!("{error} ({message})")),
                    None => io::Error::other(message),
                })
            }
        }
    };
    let fetched = git
        .runner
        .run_bounded(
            "git",
            &["fetch", "--refmap=", "--", remote, &refspec],
            cwd,
            Duration::from_secs(120),
        )
        .is_ok_and(|status| status.success());
    if !fetched {
        let _ = git.git(cwd, &["update-ref", "-d", &temp_ref]);
        return Ok(false);
    }
    let commit = match git.commit_tip_optional(cwd, &temp_ref) {
        Ok(Some(commit)) => commit,
        Ok(None) => return delete_temp_ref(None),
        Err(error) => return delete_temp_ref(Some(error)),
    };
    if !commit.eq_ignore_ascii_case(expected) {
        return delete_temp_ref(None);
    }
    // Older Git releases may treat a dangling symbolic destination as absent in
    // `create` under `no-deref` and overwrite the symref, so reject it up front.
    match git.git_output(cwd, &["symbolic-ref", "--quiet", destination]) {
        Ok(output) if output.status.success() => {
            let error = io::Error::other(format!(
                "destination ref {destination} is an existing symbolic ref"
            ));
            return delete_temp_ref(Some(error));
        }
        Ok(output) if output.status.code() == Some(1) => {}
        Ok(output) => {
            let error = io::Error::other(format!(
                "failed to inspect destination ref {destination}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
            return delete_temp_ref(Some(error));
        }
        Err(error) => return delete_temp_ref(Some(error)),
    }
    let update_command = if destination.starts_with("refs/heads/") {
        "create"
    } else {
        "update"
    };
    // `option no-deref` applies only to the following command, so a symbolic
    // destination ref is rejected by `create` instead of updating its target.
    let transaction =
        format!("option no-deref\n{update_command} {destination} {commit}\ndelete {temp_ref}\n");
    match git.git_with_stdin(cwd, &["update-ref", "--stdin"], transaction.as_bytes()) {
        Ok(_) => Ok(true),
        Err(error) => delete_temp_ref(Some(error)),
    }
}

/// Resolve a PR branch-off to the same immutable start point exposed to hooks.
pub fn prepare_plugin_branch_off<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_root: &Path,
    target: &ChangeRequestCheckoutTarget,
    branch_name: String,
) -> io::Result<WorktreeSource> {
    git.validate_branch_name(repo_root, &target.head_ref)?;
    let destination = format!("refs/paseo/change-requests/{}", target.number);
    let remote = fetch_change_request(git, repo_root, &target.checkout_refs, &destination)?;
    let base = if target.track_origin_head {
        &target.head_ref
    } else {
        &target.base_ref
    };
    let reference = format!("refs/remotes/{remote}/{base}");
    git.refresh_remote_base_ref(repo_root, &reference)?;
    Ok(WorktreeSource::BranchOff {
        branch_name,
        base_ref: if git.ref_exists(repo_root, &reference)? {
            reference
        } else {
            base.clone()
        },
        start_point: Some(destination),
    })
}

fn prepare_change_request_plan<R: ProcessRunner>(
    git: &GitClient<R>,
    cwd: &Path,
    target: &ChangeRequestCheckoutTarget,
    branch_off: Option<&str>,
    slug: &str,
) -> io::Result<WorktreeAddPlan> {
    git.validate_branch_name(cwd, &target.head_ref)?;
    let (branch, destination) = if let Some(name) = branch_off {
        (
            name.to_owned(),
            format!("refs/paseo/change-requests/{}", target.number),
        )
    } else {
        git.validate_branch_name(cwd, &target.local_branch_name)?;
        let unique = git.resolve_unique_local_branch_name(cwd, &target.local_branch_name)?;
        let destination = format!("refs/heads/{unique}");
        (unique, destination)
    };
    let remote = fetch_change_request(git, cwd, &target.checkout_refs, &destination)?;
    let created_branch_tip = git.commit_tip(cwd, &destination).ok();
    let base = if branch_off.is_some() && target.track_origin_head {
        &target.head_ref
    } else {
        &target.base_ref
    };
    let reference = format!("refs/remotes/{remote}/{base}");
    // A missing comparison ref is legal for checkout. Defer fallible configuration
    // until the common rollback path owns the newly fetched branch.
    let _ = git.refresh_remote_base_ref(cwd, &reference);
    let exact = git
        .ref_exists(cwd, &reference)
        .unwrap_or(false)
        .then_some(reference);
    if branch_off.is_some() {
        return prepare_branch_off_plan(
            git,
            cwd,
            exact.as_deref().unwrap_or(base),
            &branch,
            Some(&destination),
            slug,
        );
    }
    Ok(WorktreeAddPlan {
        serving_remote: Some(remote.to_owned()),
        add_arguments: vec![branch.clone()],
        branch_name: branch,
        created_branch_tip,
        base_ref: exact,
        base_ref_name: Some(base.clone()),
    })
}

fn try_track_change_request_head<R: ProcessRunner>(
    git: &GitClient<R>,
    cwd: &Path,
    remote: &str,
    branch: &str,
    head: &str,
) -> io::Result<()> {
    let exact = format!("refs/heads/{head}:refs/remotes/{remote}/{head}");
    let fetch = format!("+{exact}");
    if !git
        .runner
        .run_bounded(
            "git",
            &["fetch", remote, &fetch],
            cwd,
            Duration::from_secs(120),
        )
        .is_ok_and(|status| status.success())
    {
        // The PR ref can outlive the source branch.
        return Ok(());
    }
    let key = format!("remote.{remote}.fetch");
    let wildcard = format!("refs/heads/*:refs/remotes/{remote}/*");
    let specs = git
        .git_optional(cwd, &["config", "--get-all", &key])?
        .unwrap_or_default();
    if !specs.lines().any(|spec| {
        let spec = spec.trim_start_matches('+');
        spec == exact || spec == wildcard
    }) {
        git.git(cwd, &["config", "--add", &key, &fetch])?;
    }
    git.git(
        cwd,
        &[
            "branch",
            "--set-upstream-to",
            &format!("{remote}/{head}"),
            branch,
        ],
    )?;
    Ok(())
}

fn configure_change_request_remote<R: ProcessRunner>(
    git: &GitClient<R>,
    cwd: &Path,
    branch: &str,
    target: &ChangeRequestCheckoutTarget,
    serving_remote: &str,
    untrusted: Option<&UntrustedWorkspaceSource>,
) -> io::Result<()> {
    let head = &target.head_ref;
    let mut push_url = target.push_remote_url.clone();
    if target.track_origin_head {
        try_track_change_request_head(git, cwd, serving_remote, branch, head)?;
        if branch != head {
            push_url = git.git_optional(cwd, &["remote", "get-url", "--push", serving_remote])?;
        }
    }
    if let Some(url) = push_url {
        let remote = format!("paseo-pr-{}", target.number);
        let set = |key: &str, value: &str| git.git(cwd, &["config", "--", key, value]);
        set(&format!("remote.{remote}.url"), &url)?;
        set(
            &format!("remote.{remote}.push"),
            &format!("HEAD:refs/heads/{head}"),
        )?;
        set(&format!("branch.{branch}.pushRemote"), &remote)?;
        if let Some(source) = untrusted {
            set(
                &format!("remote.{remote}.paseoUntrustedSource"),
                &serde_json::to_string(source)?,
            )?;
            set(
                &format!("remote.{remote}.fetch"),
                &format!("+refs/heads/{head}:refs/remotes/{remote}/{head}"),
            )?;
            try_track_change_request_head(git, cwd, &remote, branch, head)?;
        }
    }
    Ok(())
}

fn prepare_checkout_branch_plan<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    fallback_cwd: &Path,
    branch_name: &str,
) -> io::Result<WorktreeAddPlan> {
    git.validate_branch_name(repo_cwd, branch_name)?;
    if !git.local_branch_exists(repo_cwd, branch_name)? {
        let refspec = format!("{branch_name}:{branch_name}");
        // Upstream ensureLocalBranch gives origin two minutes before trying cached refs.
        let fetched = git.runner.run_bounded(
            "git",
            &["fetch", "origin", &refspec],
            repo_cwd,
            Duration::from_secs(120),
        );
        if !fetched.is_ok_and(|status| status.success()) {
            let Some(remote_branch) = git.unique_remote_tracking_branch(repo_cwd, branch_name)?
            else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("unknown branch '{branch_name}'"),
                ));
            };
            git.git(
                repo_cwd,
                &["branch", "--track", branch_name, &remote_branch],
            )?;
        }
    }
    let comparison_base =
        resolve_checkout_branch_comparison_base(git, repo_cwd, fallback_cwd, branch_name)?;
    if git.branch_is_checked_out(repo_cwd, branch_name)? {
        let unique = git.resolve_unique_local_branch_name(repo_cwd, branch_name)?;
        let checkout_ref = format!("refs/heads/{branch_name}");
        let created_branch_tip = git.commit_tip(repo_cwd, &checkout_ref)?;
        return Ok(WorktreeAddPlan {
            serving_remote: None,
            branch_name: unique.clone(),
            add_arguments: vec!["-b".into(), unique, "--no-track".into(), checkout_ref],
            created_branch_tip: Some(created_branch_tip),
            base_ref: Some(comparison_base.reference.clone()),
            base_ref_name: Some(comparison_base.name.clone()),
        });
    }
    Ok(WorktreeAddPlan {
        serving_remote: None,
        branch_name: branch_name.to_owned(),
        add_arguments: vec![branch_name.to_owned()],
        created_branch_tip: None,
        base_ref: Some(comparison_base.reference),
        base_ref_name: Some(comparison_base.name),
    })
}

fn git_dir_for_worktree_root(worktree_root: &Path) -> io::Result<PathBuf> {
    let git_path = worktree_root.join(".git");
    let metadata = fs::metadata(&git_path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Not a git repository: {}: {error}", worktree_root.display()),
        )
    })?;
    if metadata.is_dir() {
        return Ok(git_path);
    }
    let content = fs::read_to_string(&git_path)?;
    for line in content.lines() {
        if let Some(raw) = line.strip_prefix("gitdir:") {
            let raw = raw.trim();
            let path = PathBuf::from(raw);
            return Ok(if path.is_absolute() {
                path
            } else {
                worktree_root.join(path)
            });
        }
    }
    Ok(git_path)
}

/// Record the actual placeholder after Git resolves any branch collisions.
/// The caller serializes metadata mutations by worktree root.
pub fn write_first_agent_branch_auto_name_pending(
    worktree_root: &Path,
    placeholder_branch_name: &str,
) -> io::Result<()> {
    let placeholder = placeholder_branch_name.trim();
    if placeholder.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Placeholder branch name is required",
        ));
    }
    let git_dir = git_dir_for_worktree_root(worktree_root)?;
    let mut metadata = read_paseo_worktree_metadata_in_git_dir(&git_dir).ok_or_else(|| {
        io::Error::other(
            "Cannot persist first-agent branch auto-name metadata: missing base metadata",
        )
    })?;
    metadata["version"] = 2.into();
    metadata["firstAgentBranchAutoName"] = serde_json::json!({
        "status": "pending",
        "placeholderBranchName": placeholder,
    });
    write_json_file_atomic(&git_dir.join("paseo/worktree.json"), &metadata)
}

/// Return the placeholder only on the pending-to-attempted transition.
/// The caller serializes metadata mutations by worktree root.
pub fn mark_first_agent_branch_auto_name_attempted(
    worktree_root: &Path,
) -> io::Result<Option<String>> {
    let git_dir = git_dir_for_worktree_root(worktree_root)?;
    let Some(mut metadata) = read_paseo_worktree_metadata_in_git_dir(&git_dir) else {
        return Ok(None);
    };
    if metadata["version"] != 2 || metadata["firstAgentBranchAutoName"]["status"] != "pending" {
        return Ok(None);
    }
    let marker = &mut metadata["firstAgentBranchAutoName"];
    let Some(placeholder) = marker["placeholderBranchName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    let timestamp = time::OffsetDateTime::now_utc()
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .map_err(io::Error::other)?;
    marker["status"] = "attempted".into();
    marker["attemptedAt"] = timestamp.into();
    write_json_file_atomic(&git_dir.join("paseo/worktree.json"), &metadata)?;
    Ok(Some(placeholder))
}

/// Change only the base fields, restoring the previous metadata if publishing
/// the corresponding workspace records fails. The caller serializes by root.
pub fn update_paseo_worktree_base(
    worktree_root: &Path,
    base_ref: &str,
    publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let git_dir = git_dir_for_worktree_root(worktree_root)?;
    if !has_paseo_worktree_metadata_in_git_dir(&git_dir) {
        return Err(io::Error::other(
            "Cannot change base: missing worktree metadata",
        ));
    }
    let path = git_dir.join("paseo").join("worktree.json");
    let previous: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&fs::read(&path)?)?;
    let mut next = previous.clone();
    next.insert(
        "baseRefName".into(),
        validated_branch_name_from_ref(base_ref)?.into(),
    );
    next.insert("baseRef".into(), base_ref.into());
    write_json_file_atomic(&path, &next)?;
    if let Err(error) = publish() {
        write_json_file_atomic(&path, &previous)?;
        return Err(error);
    }
    Ok(())
}

pub fn write_paseo_worktree_metadata(
    worktree_root: &Path,
    base_ref_name: &str,
    base_ref: Option<&str>,
) -> io::Result<()> {
    write_worktree_metadata(worktree_root, base_ref_name, base_ref, None, None, None)
}

pub fn write_worktree_metadata(
    worktree_root: &Path,
    base_ref_name: &str,
    base_ref: Option<&str>,
    lookup: Option<serde_json::Value>,
    manager_id: Option<&str>,
    untrusted_source: Option<&UntrustedWorkspaceSource>,
) -> io::Result<()> {
    let git_dir = git_dir_for_worktree_root(worktree_root)?;
    let mut metadata = read_paseo_worktree_metadata_in_git_dir(&git_dir)
        .unwrap_or_else(|| serde_json::json!({"version": 1}));
    metadata["baseRefName"] = validate_base_ref_name(base_ref_name)?.into();
    if let Some(base_ref) = base_ref {
        validated_branch_name_from_ref(base_ref)?;
        metadata["baseRef"] = base_ref.into();
    } else if let Some(object) = metadata.as_object_mut() {
        object.remove("baseRef");
    }
    if let Some(id) = manager_id {
        metadata["worktreeManagerPluginId"] = id.into();
    }
    if let Some(lookup) = lookup {
        metadata["changeRequestLookupTarget"] = lookup;
    }
    if let Some(source) = untrusted_source {
        metadata["untrustedSource"] = serde_json::to_value(source)?;
    }
    write_json_file_atomic(&git_dir.join("paseo/worktree.json"), &metadata)
}

fn resolve_worktree_workspace_cwd(
    repo_cwd: &Path,
    repo_root: &str,
    worktree_root: &Path,
) -> PathBuf {
    let Some(relative) = get_realpath_aware_relative_path(repo_root, &repo_cwd.to_string_lossy())
    else {
        return worktree_root.to_path_buf();
    };
    if relative.is_empty()
        || relative
            .split(['/', '\\'])
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return worktree_root.to_path_buf();
    }
    worktree_root.join(Path::new(&relative))
}

fn validate_worktree_destination_inside_project_root(
    project_worktrees_root: &Path,
    candidate: &Path,
) -> io::Result<()> {
    let root_identity = normalize_path_for_identity(&project_worktrees_root.to_string_lossy());
    let candidate_identity = normalize_path_for_identity(&candidate.to_string_lossy());
    let inside = is_strictly_inside_path(&root_identity, &candidate_identity);
    if candidate.starts_with(project_worktrees_root) && inside {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "worktree destination escapes the project worktrees root: {}",
                candidate.display()
            ),
        ))
    }
}

struct WorktreePathReservation {
    path: PathBuf,
    disarmed: bool,
}

impl WorktreePathReservation {
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WorktreePathReservation {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

fn reserve_unique_worktree_path(
    project_worktrees_root: &Path,
    repo_root: &str,
    slug: &str,
) -> io::Result<WorktreePathReservation> {
    let original = project_worktrees_root.join(slug);
    let mut suffix = 0_u64;
    loop {
        let candidate = if suffix == 0 {
            original.clone()
        } else {
            PathBuf::from(format!("{}-{suffix}", original.display()))
        };
        match validate_new_worktree_path(&candidate, repo_root) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                suffix += 1;
                continue;
            }
            Err(error) => return Err(error),
        }
        validate_worktree_destination_inside_project_root(project_worktrees_root, &candidate)?;
        if let Some(parent) = candidate.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::create_dir(&candidate) {
            Ok(()) => {
                return Ok(WorktreePathReservation {
                    path: candidate,
                    disarmed: false,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                suffix += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Select a path without reserving it. A plugin can replace it or create it itself.
pub fn resolve_default_worktree_path<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_root: &Path,
    paseo_home: &Path,
    worktrees_root: Option<&str>,
    slug: &str,
) -> io::Result<PathBuf> {
    validate_branch_slug(slug).map_err(io::Error::other)?;
    let base = resolve_paseo_worktrees_base_root(paseo_home, worktrees_root);
    let project = base.join(git.worktree_project_hash(repo_root));
    let path = available_worktree_path(&project, slug);
    validate_worktree_destination_inside_project_root(&project, &path)?;
    Ok(path)
}

/// Git state recorded before invoking a manager. Only a new checkout of this
/// repository can be adopted or rolled back.
#[derive(Clone)]
pub struct WorktreeManagerSnapshot {
    serving_remote: Option<String>,
    existing: HashSet<String>,
    pub head_sha: Option<String>,
    pub base_ref: Option<String>,
}

pub fn snapshot_worktree_restore<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_root: &Path,
) -> io::Result<WorktreeManagerSnapshot> {
    // NUL delimiters keep every path exact, including newlines and Git-quoted names.
    let existing = git
        .git(repo_root, &["worktree", "list", "--porcelain", "-z"])?
        .split('\0')
        .filter_map(|field| field.strip_prefix("worktree "))
        .map(normalize_path_for_identity)
        .collect();
    Ok(WorktreeManagerSnapshot {
        existing,
        serving_remote: None,
        head_sha: None,
        base_ref: None,
    })
}

pub fn snapshot_worktree_manager<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_root: &Path,
    source: &WorktreeSource,
) -> io::Result<WorktreeManagerSnapshot> {
    let snapshot = snapshot_worktree_restore(git, repo_root)?;
    let mut serving_remote = None;
    let mut head_sha = None;
    let base_ref = match source {
        WorktreeSource::BranchOff {
            base_ref,
            start_point,
            ..
        } => {
            let base = resolve_branch_off_comparison_base(git, repo_root, base_ref)?;
            git.refresh_remote_base_ref(repo_root, &base.reference)?;
            if let Some(start) = start_point
                && start != &base.reference
            {
                git.refresh_remote_base_ref(repo_root, start)?;
            }
            Some(base.reference)
        }
        WorktreeSource::ChangeRequest { target, .. } => {
            let destination = format!("refs/paseo/change-requests/{}", target.number);
            let remote = fetch_change_request(git, repo_root, &target.checkout_refs, &destination)?;
            serving_remote = Some(remote.to_owned());
            head_sha = Some(git.commit_tip(repo_root, &destination)?);
            let reference = format!("refs/remotes/{remote}/{}", target.base_ref);
            git.ref_exists(repo_root, &reference)?.then_some(reference)
        }
        WorktreeSource::CheckoutBranch { .. } => None,
    };
    Ok(WorktreeManagerSnapshot {
        serving_remote,
        head_sha,
        base_ref,
        ..snapshot
    })
}

impl WorktreeManagerSnapshot {
    pub fn verify_root<R: ProcessRunner>(
        &self,
        git: &GitClient<R>,
        repo_root: &Path,
        path: &Path,
        id: &str,
    ) -> io::Result<()> {
        let identity = normalized_worktree_identity(path);
        if self.existing.contains(&identity) {
            return Err(io::Error::other(format!(
                "Plugin {id} returned an already-existing worktree: {identity}"
            )));
        }
        let invalid_checkout = || {
            io::Error::other(format!(
                "Plugin {id} did not create a Git worktree at: {identity}"
            ))
        };
        let root = git
            .git(path, &["rev-parse", "--show-toplevel"])
            .map_err(|_| invalid_checkout())?;
        if normalize_path_for_identity(&root) != identity {
            return Err(io::Error::other(format!(
                "Plugin {id} created a worktree whose root is not the returned path: {identity}"
            )));
        }
        let common_dir = |cwd: &Path| -> io::Result<String> {
            let common = git.git(cwd, &["rev-parse", "--git-common-dir"])?;
            Ok(normalized_worktree_identity(&resolve_git_rev_parse_path(
                cwd, &common,
            )))
        };
        let common = common_dir(repo_root)?;
        if common_dir(path)? != common {
            return Err(io::Error::other(format!(
                "Plugin {id} created a worktree outside the repository: {identity}"
            )));
        }
        // A copied .git file can report the expected root and common directory.
        // Require a new registration linking back to this exact checkout.
        let registrations = git.git(repo_root, &["worktree", "list", "--porcelain", "-z"])?;
        let admin = fs::canonicalize(git.git(path, &["rev-parse", "--absolute-git-dir"])?)?;
        let dot_git = Path::new(&identity).join(".git");
        if !registrations
            .split('\0')
            .any(|field| field.strip_prefix("worktree ") == Some(identity.as_str()))
            || admin.parent() != Some(&Path::new(&common).join("worktrees"))
            || !dot_git.symlink_metadata()?.is_file()
            || admin
                .join(fs::read_to_string(admin.join("gitdir"))?.trim_end())
                .canonicalize()?
                != dot_git
        {
            return Err(invalid_checkout());
        }
        let main = Path::new(&common)
            .parent()
            .filter(|_| common.ends_with("/.git"));
        for existing in &self.existing {
            if is_strictly_inside_path(&identity, existing) {
                return Err(io::Error::other(format!(
                    "Plugin {id} created a worktree enclosing an existing worktree ({existing}): {identity}"
                )));
            }
            if Some(Path::new(existing)) != main && is_strictly_inside_path(existing, &identity) {
                return Err(io::Error::other(format!(
                    "Plugin {id} created a worktree nested inside an existing worktree ({existing}): {identity}"
                )));
            }
        }
        Ok(())
    }

    pub fn can_rollback<R: ProcessRunner>(
        &self,
        git: &GitClient<R>,
        repo_root: &Path,
        path: &Path,
    ) -> bool {
        self.verify_root(git, repo_root, path, "").is_ok()
    }

    fn adopt<R: ProcessRunner>(
        &self,
        git: &GitClient<R>,
        repo_root: &Path,
        path: &Path,
        id: &str,
        source: &WorktreeSource,
    ) -> io::Result<WorktreeAddPlan> {
        self.verify_root(git, repo_root, path, id)?;
        let branch_name = git.current_branch(path)?.ok_or_else(|| {
            io::Error::other(format!(
                "Plugin {id} created a worktree with a detached HEAD: {}",
                path.display()
            ))
        })?;
        if let Some(expected) = &self.head_sha {
            let actual = git.commit_tip(path, "HEAD")?;
            if actual != *expected {
                return Err(io::Error::other(format!(
                    "Plugin {id} checked out {actual}, expected change request head {expected}"
                )));
            }
        }
        let (base_ref, base_ref_name) = match source {
            WorktreeSource::CheckoutBranch { .. } => {
                let base = resolve_checkout_branch_comparison_base(
                    git,
                    repo_root,
                    repo_root,
                    &branch_name,
                )?;
                (Some(base.reference), Some(base.name))
            }
            WorktreeSource::ChangeRequest { target, .. } => {
                (self.base_ref.clone(), Some(target.base_ref.clone()))
            }
            WorktreeSource::BranchOff { .. } => (
                self.base_ref.clone(),
                self.base_ref.as_deref().map(branch_name_from_ref),
            ),
        };
        Ok(WorktreeAddPlan {
            serving_remote: self.serving_remote.clone(),
            branch_name,
            base_ref,
            base_ref_name,
            add_arguments: Vec::new(),
            created_branch_tip: None,
        })
    }
}

/// The caller validates the transformed path before staging and owns rollback
/// for a managed checkout, including errors returned during adoption.
pub struct WorktreeStageOptions {
    pub path: PathBuf,
    pub untrusted_source: Option<UntrustedWorkspaceSource>,
    pub manager: Option<(String, WorktreeManagerSnapshot)>,
}

enum WorktreePlacement<'a> {
    Default {
        paseo_home: &'a Path,
        worktrees_root: Option<&'a str>,
    },
    Explicit(Box<WorktreeStageOptions>),
}

/// Create or adopt a worktree, leaving config seeding until the after hook succeeds.
pub fn stage_paseo_worktree<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_root: &Path,
    source_cwd: &Path,
    slug: &str,
    source: WorktreeSource,
    options: WorktreeStageOptions,
) -> io::Result<CreatedWorktree> {
    provision_worktree(
        git,
        repo_root,
        source_cwd,
        slug,
        source,
        WorktreePlacement::Explicit(Box::new(options)),
    )
}

/// Creates a Paseo-owned worktree with every git command run in `repo_cwd`; the subdirectory
/// of `repo_cwd` is mapped into the new worktree and its `paseo.json` seeds the new checkout.
pub fn create_paseo_worktree<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    paseo_home: &Path,
    worktrees_root: Option<&str>,
    slug: &str,
    source: WorktreeSource,
) -> io::Result<CreatedWorktree> {
    create_paseo_worktree_from_source(
        git,
        repo_cwd,
        repo_cwd,
        paseo_home,
        worktrees_root,
        slug,
        source,
    )
}

/// Upstream `createWorktree({ cwd: repoRoot })` (worktree-core.ts:169-179) with the workspace cwd
/// plan of `createPaseoWorktree` (paseo-worktree-service.ts:83-110): git provisioning, including
/// the base refresh fetch and `worktree add`, runs at `repo_root`, so checkout-specific git
/// configuration of `source_cwd` cannot change which remote the base comes from. `repo_root` is a
/// checkout root or the git directory of a bare repository. `source_cwd` only selects the
/// subdirectory mapped into the new worktree and the `paseo.json` seeded into it.
pub fn create_paseo_worktree_from_source<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_root: &Path,
    source_cwd: &Path,
    paseo_home: &Path,
    worktrees_root: Option<&str>,
    slug: &str,
    source: WorktreeSource,
) -> io::Result<CreatedWorktree> {
    provision_worktree(
        git,
        repo_root,
        source_cwd,
        slug,
        source,
        WorktreePlacement::Default {
            paseo_home,
            worktrees_root,
        },
    )
}

fn provision_worktree<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_root: &Path,
    source_cwd: &Path,
    slug: &str,
    source: WorktreeSource,
    placement: WorktreePlacement<'_>,
) -> io::Result<CreatedWorktree> {
    validate_branch_slug(slug)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    let provisioning_root = git.provisioning_root(repo_root)?;
    // The source is always a checkout: a bare provisioning root maps no subdirectory.
    let source_checkout_root = if source_cwd == repo_root {
        provisioning_root.root_path.clone()
    } else {
        git.checkout(source_cwd)?.root_path
    };
    let seed_config = matches!(placement, WorktreePlacement::Default { .. });
    let finish = |path: &Path,
                  plan: &WorktreeAddPlan,
                  manager_id: Option<String>,
                  original_untrusted: Option<UntrustedWorkspaceSource>|
     -> io::Result<CreatedWorktree> {
        let normalized = normalize_path_for_identity(&path.to_string_lossy());
        let normalized_path = PathBuf::from(normalized);
        let workspace_cwd =
            resolve_worktree_workspace_cwd(source_cwd, &source_checkout_root, &normalized_path);
        if workspace_cwd != normalized_path && !workspace_cwd.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "selected project subdirectory does not exist in the new worktree: {}",
                    workspace_cwd.display()
                ),
            ));
        }
        if workspace_cwd != normalized_path {
            ensure_workspace_cwd_inside_worktree(&normalized_path, &workspace_cwd)?;
        }
        let mut lookup = None;
        // Checkout may have just created a local branch tracking the only cached remote.
        // Branch-off uses --no-track, so retain the exact base selected by the plan.
        let untrusted_source = match (&source, original_untrusted) {
            (_, Some(source)) => Some(source),
            (WorktreeSource::ChangeRequest { target, .. }, None) => target.untrusted_source(),
            (_, None) => {
                git.resolved_ref_untrusted_source(repo_root, &source, plan.base_ref.as_deref())?
            }
        };
        if let WorktreeSource::ChangeRequest { target, branch_off } = &source {
            let branch = &plan.branch_name;
            let mut hint = serde_json::json!({"headRef": branch, "localBranchName": branch});
            if branch_off.is_none() {
                configure_change_request_remote(
                    git,
                    repo_root,
                    branch,
                    target,
                    plan.serving_remote
                        .as_deref()
                        .ok_or_else(|| io::Error::other("Missing PR fetch remote"))?,
                    untrusted_source.as_ref(),
                )?;
                hint["headRef"] = target.head_ref.clone().into();
                hint["changeRequestNumber"] = target.number.into();
                if let Some(owner) = &target.head_repository_owner {
                    hint["headRepositoryOwner"] = owner.clone().into();
                }
            }
            lookup = Some(hint);
        }
        if let Some(source) = &untrusted_source {
            let branch = &plan.branch_name;
            git.git(
                repo_root,
                &[
                    "config",
                    "--",
                    &format!("branch.{branch}.paseoUntrustedSource"),
                    &serde_json::to_string(source)?,
                ],
            )?;
        }
        write_worktree_metadata(
            &normalized_path,
            plan.base_ref_name.as_deref().unwrap_or(slug),
            plan.base_ref.as_deref(),
            lookup,
            manager_id.as_deref(),
            untrusted_source.as_ref(),
        )?;
        if seed_config {
            seed_paseo_config_file(source_cwd, &workspace_cwd)?;
        }
        Ok(CreatedWorktree {
            path: normalized_path.clone(),
            worktree_root: normalized_path,
            workspace_cwd,
            branch_name: plan.branch_name.clone(),
            base_ref: plan.base_ref.clone(),
            base_ref_name: plan.base_ref_name.clone(),
            untrusted_source,
            worktree_manager_plugin_id: manager_id,
        })
    };

    let (mut reservation, original_untrusted) = match placement {
        WorktreePlacement::Default {
            paseo_home,
            worktrees_root,
        } => {
            let base_root = resolve_paseo_worktrees_base_root(paseo_home, worktrees_root);
            let project_hash = git.worktree_project_hash(repo_root);
            let reservation = reserve_unique_worktree_path(
                &base_root.join(project_hash),
                &provisioning_root.root_path,
                slug,
            )?;
            (reservation, None)
        }
        WorktreePlacement::Explicit(options) => {
            let WorktreeStageOptions {
                path,
                untrusted_source,
                manager,
            } = *options;
            if let Some((id, snapshot)) = manager {
                let plan = snapshot.adopt(git, repo_root, &path, &id, &source)?;
                return finish(&path, &plan, Some(id), untrusted_source);
            }
            // An explicit path must remain exact even when another creator wins a race.
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::create_dir(&path)?;
            (
                WorktreePathReservation {
                    path,
                    disarmed: false,
                },
                untrusted_source,
            )
        }
    };
    let path = reservation.path.clone();
    let registered_before = git
        .worktree_entries(repo_root)?
        .iter()
        .map(|entry| normalize_path_for_identity(&entry.path))
        .collect::<HashSet<_>>();

    let branches_before = git.local_branches(repo_root)?;
    let main_checkout_root = provisioning_root.main_checkout_root.as_str();
    let plan = match &source {
        WorktreeSource::ChangeRequest { target, branch_off } => {
            prepare_change_request_plan(git, repo_root, target, branch_off.as_deref(), slug)?
        }
        WorktreeSource::BranchOff {
            base_ref,
            branch_name,
            start_point,
        } => prepare_branch_off_plan(
            git,
            repo_root,
            base_ref,
            branch_name,
            start_point.as_deref(),
            slug,
        )?,
        WorktreeSource::CheckoutBranch { branch_name } => prepare_checkout_branch_plan(
            git,
            repo_root,
            Path::new(main_checkout_root),
            branch_name,
        )?,
    };
    let created_branch =
        (!branches_before.contains(&plan.branch_name)).then(|| plan.branch_name.clone());
    let pre_add_created_tip = created_branch
        .as_deref()
        .and_then(|branch| git.local_branch_tip(repo_root, branch).ok());
    let expected_created_tip = if matches!(
        &source,
        WorktreeSource::ChangeRequest {
            branch_off: None,
            ..
        }
    ) {
        plan.created_branch_tip.clone()
    } else {
        pre_add_created_tip.or_else(|| plan.created_branch_tip.clone())
    };

    reservation.disarm();
    let mut created = false;
    let result = (|| {
        git.create_worktree(repo_root, &path, &plan.add_arguments)?;
        created = true;
        finish(&path, &plan, None, original_untrusted)
    })();
    if result.is_err() {
        let registered_by_attempt = if created {
            None
        } else {
            git.worktree_entries(repo_root).ok().and_then(|entries| {
                newly_registered_worktree_path(&entries, &registered_before, &path)
            })
        };
        if created || registered_by_attempt.is_some() {
            let path_text = path.to_string_lossy().into_owned();
            let removal_path = registered_by_attempt
                .as_deref()
                .unwrap_or(path_text.as_str());
            let _ = git.git(repo_root, &["worktree", "remove", "--force", removal_path]);
            if path.exists() {
                let _ = fs::remove_dir_all(&path);
            }
        } else {
            let _ = fs::remove_dir(&path);
        }
        if let (Some(branch), Some(original_tip)) = (&created_branch, &expected_created_tip)
            && git.local_branch_tip(repo_root, branch).ok().as_deref()
                == Some(original_tip.as_str())
        {
            let _ = git.git(repo_root, &["branch", "-D", branch]);
        }
    }
    result
}

/// The selected project subdirectory, mapped into a new worktree, must stay inside it: a
/// symlink on the checked-out branch must not point config seeding, registration, or the
/// agent launch at a directory outside the isolated checkout.
fn ensure_workspace_cwd_inside_worktree(
    worktree_root: &Path,
    workspace_cwd: &Path,
) -> io::Result<()> {
    let root = fs::canonicalize(worktree_root)?;
    let cwd = fs::canonicalize(workspace_cwd)?;
    if cwd.starts_with(&root) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "selected project subdirectory resolves outside the new worktree: {}",
                workspace_cwd.display()
            ),
        ))
    }
}

pub fn seed_paseo_config_file(source_cwd: &Path, target_cwd: &Path) -> io::Result<()> {
    let source = source_cwd.join("paseo.json");
    let destination = target_cwd.join("paseo.json");
    let mut input = match fs::File::open(&source) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    let source_mode = {
        use std::os::unix::fs::PermissionsExt;
        input.metadata()?.permissions().mode() & 0o7777
    };
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(source_mode);
    }
    let mut output = match options.open(&destination) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(error),
    };
    io::copy(&mut input, &mut output)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        output.set_permissions(fs::Permissions::from_mode(source_mode))?;
    }
    Ok(())
}

pub fn validate_new_worktree_path(path: &Path, repo_root: &str) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree path must be absolute",
        ));
    }
    let candidate = normalize_path_for_identity(&path.to_string_lossy());
    let repository = normalize_path_for_identity(repo_root);
    if candidate == "/" || candidate == repository {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe worktree path",
        ));
    }
    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "worktree path already exists",
        ));
    }
    if is_realpath_inside_root(&repository, &candidate)
        || is_realpath_inside_root(&candidate, &repository)
        || is_realpath_inside_root(&format!("{repository}/.git"), &candidate)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree path overlaps the source repository",
        ));
    }
    if let Some(home) = dirs::home_dir() {
        let home = home.to_string_lossy().into_owned();
        if crate::paths::are_equivalent_paths(&candidate, &home) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "worktree path cannot be the home directory",
            ));
        }
    }
    Ok(())
}

pub fn is_paseo_owned_worktree_path(
    cwd: &str,
    paseo_home: &Path,
    worktrees_root: Option<&str>,
) -> bool {
    let base = resolve_paseo_worktrees_base_root(paseo_home, worktrees_root);
    let Some(relative) = get_realpath_aware_relative_path(&base.to_string_lossy(), cwd) else {
        return false;
    };
    let parts: Vec<&str> = relative
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    parts.len() >= 2
        && parts[0].len() == 8
        && parts[0]
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && validate_branch_slug(parts[1]).is_ok()
}

pub fn create_git_worktree<R: ProcessRunner>(
    git: &GitClient<R>,
    repo_cwd: &Path,
    paseo_home: &Path,
    slug: &str,
    branch: &str,
    base_ref: Option<&str>,
) -> io::Result<PathBuf> {
    let resolved_base = match base_ref {
        Some(base) => base.to_owned(),
        None => {
            let checkout = git.checkout(repo_cwd)?;
            checkout
                .branch
                .map(|branch| format!("refs/heads/{branch}"))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "base ref is required for a detached HEAD",
                    )
                })?
        }
    };
    let created = create_paseo_worktree(
        git,
        repo_cwd,
        paseo_home,
        None,
        slug,
        WorktreeSource::BranchOff {
            base_ref: resolved_base,
            branch_name: branch.to_owned(),
            start_point: None,
        },
    )?;
    Ok(created.path)
}

#[cfg(test)]
mod tests {
    use super::{compare_remote_head_fallback_names, fixed_locale_compare};
    use std::cmp::Ordering;
    use std::path::Path;
    use std::process::{Command, Output};

    #[test]
    fn workspace_naming_metadata_preserves_existing_fields_and_claims_once() -> std::io::Result<()>
    {
        use super::{
            mark_first_agent_branch_auto_name_attempted, write_first_agent_branch_auto_name_pending,
        };
        use serde_json::{Value, json};
        use std::fs;

        let root = tempfile::tempdir()?;
        let root = root.path();
        fs::write(root.join(".git"), "gitdir: admin\n")?;
        fs::create_dir_all(root.join("admin/paseo"))?;
        let path = root.join("admin/paseo/worktree.json");
        assert!(write_first_agent_branch_auto_name_pending(root, "placeholder").is_err());
        let mut expected = json!({
            "version": 1,
            "baseRefName": "main",
            "baseRef": "refs/heads/main",
            "changeRequestLookupTarget": {"number": 12},
            "runtime": {"worktreePort": 3000},
            "future": ["preserved"]
        });
        fs::write(&path, expected.to_string())?;
        assert_eq!(mark_first_agent_branch_auto_name_attempted(root)?, None);
        assert!(write_first_agent_branch_auto_name_pending(root, " ").is_err());
        write_first_agent_branch_auto_name_pending(root, " placeholder ")?;
        expected["version"] = 2.into();
        expected["firstAgentBranchAutoName"] = json!({
            "status": "pending", "placeholderBranchName": "placeholder"
        });
        let read = || -> std::io::Result<Value> { Ok(serde_json::from_slice(&fs::read(&path)?)?) };
        assert_eq!(read()?, expected);
        assert_eq!(
            mark_first_agent_branch_auto_name_attempted(root)?.as_deref(),
            Some("placeholder")
        );
        let attempted = read()?;
        let timestamp = attempted["firstAgentBranchAutoName"]["attemptedAt"]
            .as_str()
            .expect("attemptedAt");
        assert_eq!(timestamp.len(), 24);
        assert!(
            time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339)
                .is_ok()
        );
        expected["firstAgentBranchAutoName"]["status"] = "attempted".into();
        expected["firstAgentBranchAutoName"]["attemptedAt"] = timestamp.into();
        assert_eq!(attempted, expected);
        assert_eq!(mark_first_agent_branch_auto_name_attempted(root)?, None);
        assert_eq!(read()?, expected);
        Ok(())
    }

    #[test]
    fn workspace_naming_branch_slug_limits() {
        use super::validate_branch_slug;

        assert!(validate_branch_slug("feature/issue-123").is_ok());
        assert!(validate_branch_slug(&"a".repeat(100)).is_ok());
        assert!(validate_branch_slug(&"a".repeat(101)).is_err());
        for invalid in ["", "Upper", "a_b", "a.b", "a b", "-a", "a-", "a--b", "é"] {
            assert!(validate_branch_slug(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn fixed_locale_collation_matches_en_us_punctuation_and_case_order() {
        assert_eq!(
            fixed_locale_compare("alpha\u{2013}team", "alpha.team"),
            Ordering::Less
        );
        assert_eq!(
            fixed_locale_compare("alpha.team", "alpha\u{2013}team"),
            Ordering::Greater
        );
        assert_eq!(
            fixed_locale_compare("Alpha_Team", "alpha-team"),
            Ordering::Less
        );
        assert_eq!(fixed_locale_compare("ab", "AB"), Ordering::Less);
    }

    #[test]
    fn fetch_change_request_verifies_expected_sha() -> std::io::Result<()> {
        use super::{CheckoutRef, GitClient, ProcessRunner};
        use std::collections::VecDeque;
        use std::os::unix::process::ExitStatusExt;
        use std::path::Path;
        use std::process::{ExitStatus, Output};
        use std::sync::Mutex;
        use std::time::Duration;

        struct FetchRunner {
            fetched: Mutex<VecDeque<Option<String>>>,
            fetches: Mutex<Vec<String>>,
            stdin_calls: Mutex<Vec<(String, String)>>,
        }

        impl ProcessRunner for FetchRunner {
            fn run(&self, program: &str, args: &[&str], _cwd: &Path) -> std::io::Result<Output> {
                assert_eq!(program, "git");
                if args.first().copied() == Some("update-ref") {
                    return Ok(Output {
                        status: ExitStatus::from_raw(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    });
                }
                if args.first().copied() == Some("symbolic-ref") {
                    return Ok(Output {
                        status: ExitStatus::from_raw(1 << 8),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    });
                }
                assert_eq!(args.first().copied(), Some("rev-parse"), "{args:?}");
                let sha = self.fetched.lock().unwrap().pop_front().flatten();
                Ok(Output {
                    status: ExitStatus::from_raw(if sha.is_some() { 0 } else { 1 }),
                    stdout: sha.unwrap_or_default().into_bytes(),
                    stderr: Vec::new(),
                })
            }

            fn run_with_stdin(
                &self,
                program: &str,
                args: &[&str],
                _cwd: &Path,
                stdin: &[u8],
            ) -> std::io::Result<Output> {
                assert_eq!(program, "git");
                self.stdin_calls
                    .lock()
                    .unwrap()
                    .push((args.join(" "), String::from_utf8_lossy(stdin).into_owned()));
                Ok(Output {
                    status: ExitStatus::from_raw(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }

            fn run_bounded(
                &self,
                program: &str,
                args: &[&str],
                _cwd: &Path,
                _timeout: Duration,
            ) -> std::io::Result<ExitStatus> {
                assert_eq!(program, "git");
                self.fetches.lock().unwrap().push(args.join(" "));
                Ok(ExitStatus::from_raw(0))
            }
        }

        let sources = vec![
            CheckoutRef {
                remote_name: Some("upstream".into()),
                remote_ref: "refs/pull/42/head".into(),
                expected_sha: Some("aaaa".into()),
            },
            CheckoutRef {
                remote_name: Some("origin".into()),
                remote_ref: "refs/pull/42/head".into(),
                expected_sha: Some("cccc".into()),
            },
        ];
        let git = GitClient {
            runner: FetchRunner {
                fetched: Mutex::new(VecDeque::from([Some("bbbb".into()), Some("CCCC".into())])),
                fetches: Mutex::new(Vec::new()),
                stdin_calls: Mutex::new(Vec::new()),
            },
        };
        let remote = super::fetch_change_request(
            &git,
            Path::new("/repo"),
            &sources,
            "refs/paseo/change-requests/42",
        )?;
        assert_eq!(remote, "origin");
        let fetches = git.runner.fetches.lock().unwrap().clone();
        assert_eq!(fetches.len(), 2);
        assert!(
            fetches
                .iter()
                .all(|fetch| fetch.starts_with("fetch --refmap= -- ")),
            "{fetches:?}"
        );
        let temp_ref = fetches[1]
            .rsplit_once(':')
            .map(|(_, destination)| destination.to_owned())
            .expect("refspec destination");
        assert!(temp_ref.starts_with("refs/paseo/tmp/"), "{temp_ref}");
        let stdin_calls = git.runner.stdin_calls.lock().unwrap().clone();
        assert_eq!(
            stdin_calls,
            vec![(
                "update-ref --stdin".to_owned(),
                format!(
                    "option no-deref\nupdate refs/paseo/change-requests/42 CCCC\ndelete {temp_ref}\n"
                ),
            )]
        );

        let git = GitClient {
            runner: FetchRunner {
                fetched: Mutex::new(VecDeque::from([Some("aaaa".into())])),
                fetches: Mutex::new(Vec::new()),
                stdin_calls: Mutex::new(Vec::new()),
            },
        };
        let prefix_only = [CheckoutRef {
            remote_name: Some("upstream".into()),
            remote_ref: "refs/pull/42/head".into(),
            expected_sha: Some("aaaa1111".into()),
        }];
        assert!(
            super::fetch_change_request(
                &git,
                Path::new("/repo"),
                &prefix_only,
                "refs/paseo/change-requests/42",
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn fetch_change_request_only_updates_destination_after_sha_matches() -> std::io::Result<()> {
        use super::{CheckoutRef, GitClient, ProcessRunner};
        use std::os::unix::process::ExitStatusExt;
        use std::path::Path;
        use std::process::{ExitStatus, Output};
        use std::sync::Mutex;
        use std::time::Duration;

        struct RecordingRunner {
            fetched: Mutex<Vec<Option<String>>>,
            fetches: Mutex<Vec<String>>,
            ref_updates: Mutex<Vec<String>>,
            stdin_calls: Mutex<Vec<(String, String)>>,
            fail_delete: bool,
        }

        impl ProcessRunner for RecordingRunner {
            fn run(&self, program: &str, args: &[&str], _cwd: &Path) -> std::io::Result<Output> {
                assert_eq!(program, "git");
                match args.first().copied() {
                    Some("rev-parse") => {
                        let sha = self.fetched.lock().unwrap().pop().flatten();
                        Ok(Output {
                            status: ExitStatus::from_raw(if sha.is_some() { 0 } else { 1 }),
                            stdout: sha.unwrap_or_default().into_bytes(),
                            stderr: Vec::new(),
                        })
                    }
                    Some("symbolic-ref") => Ok(Output {
                        status: ExitStatus::from_raw(1 << 8),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    }),
                    Some("update-ref") => {
                        self.ref_updates.lock().unwrap().push(args.join(" "));
                        Ok(Output {
                            status: ExitStatus::from_raw(if self.fail_delete { 1 } else { 0 }),
                            stdout: Vec::new(),
                            stderr: if self.fail_delete {
                                b"delete failed".to_vec()
                            } else {
                                Vec::new()
                            },
                        })
                    }
                    other => panic!("unexpected git command: {other:?} {args:?}"),
                }
            }

            fn run_with_stdin(
                &self,
                program: &str,
                args: &[&str],
                _cwd: &Path,
                stdin: &[u8],
            ) -> std::io::Result<Output> {
                assert_eq!(program, "git");
                self.stdin_calls
                    .lock()
                    .unwrap()
                    .push((args.join(" "), String::from_utf8_lossy(stdin).into_owned()));
                Ok(Output {
                    status: ExitStatus::from_raw(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }

            fn run_bounded(
                &self,
                program: &str,
                args: &[&str],
                _cwd: &Path,
                _timeout: Duration,
            ) -> std::io::Result<ExitStatus> {
                assert_eq!(program, "git");
                self.fetches.lock().unwrap().push(args.join(" "));
                Ok(ExitStatus::from_raw(0))
            }
        }

        let destination = "refs/heads/feature";
        let sources = [CheckoutRef {
            remote_name: Some("origin".into()),
            remote_ref: "refs/pull/42/head".into(),
            expected_sha: Some("aaaa".into()),
        }];
        let git = GitClient {
            runner: RecordingRunner {
                fetched: Mutex::new(vec![Some("bbbb".into())]),
                fetches: Mutex::new(Vec::new()),
                ref_updates: Mutex::new(Vec::new()),
                stdin_calls: Mutex::new(Vec::new()),
                fail_delete: false,
            },
        };
        assert!(
            super::fetch_change_request(&git, Path::new("/repo"), &sources, destination).is_err()
        );
        let fetches = git.runner.fetches.lock().unwrap().clone();
        assert_eq!(fetches.len(), 1);
        assert!(fetches[0].starts_with("fetch --refmap= -- "), "{fetches:?}");
        assert!(!fetches[0].contains(destination), "{fetches:?}");
        let temp_ref = fetches[0]
            .rsplit_once(':')
            .map(|(_, destination)| destination.to_owned())
            .expect("refspec destination");
        assert!(temp_ref.starts_with("refs/paseo/tmp/"), "{temp_ref}");
        let updates = git.runner.ref_updates.lock().unwrap().clone();
        assert_eq!(
            updates,
            vec![format!("update-ref -d {temp_ref}")],
            "a mismatched commit must delete the fetched temporary ref once"
        );
        assert!(git.runner.stdin_calls.lock().unwrap().is_empty());

        let git = GitClient {
            runner: RecordingRunner {
                fetched: Mutex::new(vec![Some("AAAA".into())]),
                fetches: Mutex::new(Vec::new()),
                ref_updates: Mutex::new(Vec::new()),
                stdin_calls: Mutex::new(Vec::new()),
                fail_delete: false,
            },
        };
        assert_eq!(
            super::fetch_change_request(&git, Path::new("/repo"), &sources, destination)?,
            "origin"
        );
        let temp_ref = git.runner.fetches.lock().unwrap()[0]
            .rsplit_once(':')
            .map(|(_, destination)| destination.to_owned())
            .expect("refspec destination");
        let stdin_calls = git.runner.stdin_calls.lock().unwrap().clone();
        assert_eq!(
            stdin_calls,
            vec![(
                "update-ref --stdin".to_owned(),
                format!("option no-deref\ncreate {destination} AAAA\ndelete {temp_ref}\n"),
            )]
        );
        assert!(git.runner.ref_updates.lock().unwrap().is_empty());

        let git = GitClient {
            runner: RecordingRunner {
                fetched: Mutex::new(vec![Some("bbbb".into())]),
                fetches: Mutex::new(Vec::new()),
                ref_updates: Mutex::new(Vec::new()),
                stdin_calls: Mutex::new(Vec::new()),
                fail_delete: true,
            },
        };
        let error = super::fetch_change_request(&git, Path::new("/repo"), &sources, destination)
            .expect_err("a failed temporary ref cleanup must surface");
        assert!(
            error.to_string().contains("delete failed"),
            "unexpected error: {error}"
        );
        Ok(())
    }

    #[test]
    fn remote_head_fallback_collation_ties_use_git_refname_order() {
        let alpha_zwsp = "alpha\u{200b}";
        assert_eq!(fixed_locale_compare("alpha", alpha_zwsp), Ordering::Equal);
        assert_eq!(
            compare_remote_head_fallback_names("alpha", alpha_zwsp),
            Ordering::Less
        );
        assert_eq!(
            compare_remote_head_fallback_names(alpha_zwsp, "alpha"),
            Ordering::Greater
        );
    }

    struct IsolatedGitRunner;

    fn isolate_git_env(command: &mut Command) -> &mut Command {
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
    }

    fn isolated_command(program: &str, args: &[&str], cwd: &Path) -> Command {
        let mut command = Command::new(program);
        command.args(args).current_dir(cwd);
        isolate_git_env(&mut command);
        command
    }

    impl super::ProcessRunner for IsolatedGitRunner {
        fn run(&self, program: &str, args: &[&str], cwd: &Path) -> std::io::Result<Output> {
            isolated_command(program, args, cwd).output()
        }

        fn run_with_stdin(
            &self,
            program: &str,
            args: &[&str],
            cwd: &Path,
            stdin: &[u8],
        ) -> std::io::Result<Output> {
            use std::io::Write;

            let mut child = isolated_command(program, args, cwd)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?;
            if let Some(mut input) = child.stdin.take()
                && let Err(error) = input.write_all(stdin)
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
            child.wait_with_output()
        }

        fn run_bounded(
            &self,
            program: &str,
            args: &[&str],
            cwd: &Path,
            timeout: std::time::Duration,
        ) -> std::io::Result<std::process::ExitStatus> {
            let mut child = isolated_command(program, args, cwd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("{program} did not finish within {timeout:?}"),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    fn run_test_git(cwd: &Path, args: &[&str]) -> std::io::Result<Output> {
        let mut command = Command::new("git");
        command
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(cwd);
        isolate_git_env(&mut command).output()
    }

    #[cfg(unix)]
    #[test]
    fn isolated_git_runner_ignores_global_config_and_locale() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let tmp = root.path();
        let gitconfig = tmp.join("gitconfig");
        std::fs::write(&gitconfig, "[protocol \"file\"]\n\tallow = never\n")?;

        let unisolated = Command::new("git")
            .args(["config", "--global", "--get", "protocol.file.allow"])
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .current_dir(tmp)
            .output()?;
        assert!(
            unisolated.status.success(),
            "the fixture config must be readable: {}",
            String::from_utf8_lossy(&unisolated.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&unisolated.stdout).trim(),
            "never",
            "the fixture config must be read without isolation"
        );

        let mut command = Command::new("git");
        command
            .args(["config", "--global", "--get", "protocol.file.allow"])
            .env("GIT_CONFIG_GLOBAL", &gitconfig)
            .env("LC_ALL", "ja_JP.UTF-8")
            .env("LANGUAGE", "ja")
            .current_dir(tmp);
        let isolated = isolate_git_env(&mut command).output()?;
        let isolated_stdout = String::from_utf8_lossy(&isolated.stdout);
        assert!(
            !isolated_stdout.contains("never"),
            "isolation must ignore the injected global config: {isolated_stdout}"
        );

        let mut command = Command::new("sh");
        command
            .args(["-c", "printf '%s %s' \"$LC_ALL\" \"$LANGUAGE\""])
            .env("LC_ALL", "ja_JP.UTF-8")
            .env("LANGUAGE", "ja");
        let locale = isolate_git_env(&mut command).output()?;
        assert!(locale.status.success());
        assert_eq!(
            String::from_utf8_lossy(&locale.stdout).trim(),
            "C C",
            "isolation must force the C locale"
        );
        Ok(())
    }

    fn run_test_git_ok(cwd: &Path, args: &[&str]) -> std::io::Result<String> {
        let output = run_test_git(cwd, args)?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn init_pull_ref_remote(root: &Path) -> std::io::Result<(String, String)> {
        let remote_path = root.join("remote.git").to_string_lossy().into_owned();
        let work = root.join("work");
        run_test_git_ok(root, &["init", "--bare", "--quiet", &remote_path])?;
        std::fs::create_dir_all(&work)?;
        run_test_git_ok(&work, &["init", "--quiet"])?;
        std::fs::write(work.join("change.txt"), "change request")?;
        run_test_git_ok(&work, &["add", "change.txt"])?;
        run_test_git_ok(&work, &["commit", "--quiet", "-m", "change request"])?;
        let sha = run_test_git_ok(&work, &["rev-parse", "HEAD"])?;
        run_test_git_ok(
            &work,
            &["push", "--quiet", &remote_path, "HEAD:refs/pull/42/head"],
        )?;
        Ok((remote_path, sha))
    }

    #[test]
    fn fetch_change_request_does_not_overwrite_existing_local_branch() -> std::io::Result<()> {
        use super::{CheckoutRef, GitClient};

        let root = tempfile::tempdir()?;
        let (remote_path, expected_sha) = init_pull_ref_remote(root.path())?;
        let local = root.path().join("local");
        std::fs::create_dir_all(&local)?;
        run_test_git_ok(&local, &["init", "--quiet"])?;
        run_test_git_ok(&local, &["remote", "add", "origin", &remote_path])?;
        std::fs::write(local.join("local.txt"), "local")?;
        run_test_git_ok(&local, &["add", "local.txt"])?;
        run_test_git_ok(&local, &["commit", "--quiet", "-m", "local"])?;
        let original = run_test_git_ok(&local, &["rev-parse", "HEAD"])?;
        run_test_git_ok(&local, &["branch", "feature"])?;

        let sources = [CheckoutRef {
            remote_name: None,
            remote_ref: "refs/pull/42/head".into(),
            expected_sha: Some(expected_sha),
        }];
        let git = GitClient {
            runner: IsolatedGitRunner,
        };
        let error = super::fetch_change_request(&git, &local, &sources, "refs/heads/feature")
            .expect_err("an existing branch must not be overwritten");
        let message = error.to_string();
        assert!(
            !message.contains("Unable to fetch change request refs"),
            "the fetch itself must succeed before the ref update is rejected: {message}"
        );
        assert!(
            message.contains("reference already exists"),
            "the error must be git's update-ref conflict: {message}"
        );
        assert_eq!(
            run_test_git_ok(&local, &["rev-parse", "refs/heads/feature"])?,
            original,
            "the existing branch must keep its commit"
        );
        assert_eq!(
            run_test_git_ok(
                &local,
                &["for-each-ref", "--format=%(refname)", "refs/paseo/tmp/"]
            )?,
            "",
            "the temporary ref must be removed"
        );
        Ok(())
    }

    #[test]
    fn fetch_change_request_does_not_create_symref_target_branch() -> std::io::Result<()> {
        use super::{CheckoutRef, GitClient};

        let root = tempfile::tempdir()?;
        let (remote_path, expected_sha) = init_pull_ref_remote(root.path())?;
        let local = root.path().join("local");
        std::fs::create_dir_all(&local)?;
        run_test_git_ok(&local, &["init", "--quiet"])?;
        run_test_git_ok(&local, &["remote", "add", "origin", &remote_path])?;
        std::fs::write(local.join("local.txt"), "local")?;
        run_test_git_ok(&local, &["add", "local.txt"])?;
        run_test_git_ok(&local, &["commit", "--quiet", "-m", "local"])?;
        run_test_git_ok(
            &local,
            &["symbolic-ref", "refs/heads/feature", "refs/heads/missing"],
        )?;

        let sources = [CheckoutRef {
            remote_name: None,
            remote_ref: "refs/pull/42/head".into(),
            expected_sha: Some(expected_sha),
        }];
        let git = GitClient {
            runner: IsolatedGitRunner,
        };
        assert!(
            super::fetch_change_request(&git, &local, &sources, "refs/heads/feature").is_err(),
            "an existing symbolic branch must not be overwritten"
        );
        assert!(
            !run_test_git(
                &local,
                &["show-ref", "--verify", "--quiet", "refs/heads/missing"]
            )?
            .status
            .success(),
            "the symref target must not be created"
        );
        assert_eq!(
            run_test_git_ok(&local, &["symbolic-ref", "refs/heads/feature"])?,
            "refs/heads/missing",
            "the symbolic ref must be left intact"
        );
        assert_eq!(
            run_test_git_ok(
                &local,
                &["for-each-ref", "--format=%(refname)", "refs/paseo/tmp/"]
            )?,
            "",
            "the temporary ref must be removed"
        );
        Ok(())
    }

    #[test]
    fn fetch_change_request_ignores_configured_refmap_for_verified_fetch() -> std::io::Result<()> {
        use super::{CheckoutRef, GitClient};

        let root = tempfile::tempdir()?;
        let (remote_path, expected_sha) = init_pull_ref_remote(root.path())?;
        let local = root.path().join("local");
        std::fs::create_dir_all(&local)?;
        run_test_git_ok(&local, &["init", "--quiet"])?;
        run_test_git_ok(&local, &["remote", "add", "origin", &remote_path])?;
        run_test_git_ok(
            &local,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/pull/42/head:refs/paseo/change-requests/42",
            ],
        )?;

        let git = GitClient {
            runner: IsolatedGitRunner,
        };
        let matching_destination = "refs/paseo/change-requests/43";
        assert_eq!(
            super::fetch_change_request(
                &git,
                &local,
                &[CheckoutRef {
                    remote_name: Some("origin".into()),
                    remote_ref: "refs/pull/42/head".into(),
                    expected_sha: Some(expected_sha.clone()),
                }],
                matching_destination,
            )?,
            "origin",
            "fetching with a matching SHA must succeed in this repository"
        );
        assert_eq!(
            run_test_git_ok(&local, &["rev-parse", matching_destination])?,
            expected_sha,
            "the fetched destination must match the expected SHA"
        );
        let destination = "refs/paseo/change-requests/42";
        let sources = [CheckoutRef {
            remote_name: Some("origin".into()),
            remote_ref: "refs/pull/42/head".into(),
            expected_sha: Some("0000000000000000000000000000000000000000".into()),
        }];
        assert!(
            super::fetch_change_request(&git, &local, &sources, destination).is_err(),
            "a mismatched SHA must reject the candidate"
        );
        let destination_ref =
            run_test_git(&local, &["show-ref", "--verify", "--quiet", destination])?;
        assert!(
            !destination_ref.status.success(),
            "the configured refmap must not create the destination ref"
        );
        assert_eq!(
            run_test_git_ok(
                &local,
                &["for-each-ref", "--format=%(refname)", "refs/paseo/tmp/"]
            )?,
            "",
            "the temporary ref must be removed"
        );
        Ok(())
    }
}
